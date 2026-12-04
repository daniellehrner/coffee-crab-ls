//! Project model: source sets, their source roots and classpaths.
//!
//! The model comes from Gradle (an embedded init script exports one JSON file per
//! project) and is cached until a build file changes. Without Gradle, a fallback layout
//! treats every `src/*/java` directory as a source set.

mod gradle;

pub use gradle::{cache_dir, gradle_model_stamp, is_gradle_project, load_cached, load_or_import_gradle, run_gradle_export, GradleOptions};

use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SourceSetId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JarId(pub u32);

#[derive(Clone, Debug)]
pub struct SourceRoot {
    pub path: PathBuf,
    /// Produced by a build step (annotation processing, code generators).
    pub generated: bool,
}

#[derive(Clone, Debug)]
pub struct SourceSet {
    pub id: SourceSetId,
    /// Gradle project path, e.g. `:lib:core`.
    pub project: String,
    /// Source set name, e.g. `main`, `testFixtures`.
    pub name: String,
    pub project_dir: PathBuf,
    pub roots: Vec<SourceRoot>,
    /// Source sets on the compile classpath, in classpath order.
    pub deps: Vec<SourceSetId>,
    /// External jars on the compile classpath, in classpath order.
    pub jars: Vec<JarId>,
    pub annotation_processor_path: Vec<PathBuf>,
    /// `-A...` and `--enable-preview` compiler arguments.
    pub processor_args: Vec<String>,
    /// `-Xlint...` compiler arguments (what the build reports as warnings).
    pub lint_args: Vec<String>,
    /// Where Gradle puts annotation-processor output.
    pub apt_output_dir: Option<PathBuf>,
    pub release: u32,
    pub java_home: Option<PathBuf>,
}

impl SourceSet {
    pub fn display(&self) -> String {
        format!("{}.{}", self.project, self.name)
    }
}

#[derive(Clone, Debug)]
pub struct JarInfo {
    pub path: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct ProjectModel {
    pub root: PathBuf,
    pub source_sets: Vec<SourceSet>,
    pub jars: Vec<JarInfo>,
    /// True when no build-tool model is available.
    pub fallback: bool,
    /// Source roots sorted by descending path length, for ownership lookups.
    roots_by_len: Vec<(PathBuf, SourceSetId, bool)>,
}

impl ProjectModel {
    pub fn new(root: PathBuf, source_sets: Vec<SourceSet>, jars: Vec<JarInfo>, fallback: bool) -> Self {
        let mut roots_by_len: Vec<(PathBuf, SourceSetId, bool)> = source_sets
            .iter()
            .flat_map(|s| s.roots.iter().map(move |r| (r.path.clone(), s.id, r.generated)))
            .collect();
        roots_by_len.sort_by_key(|(p, _, _)| std::cmp::Reverse(p.as_os_str().len()));
        ProjectModel { root, source_sets, jars, fallback, roots_by_len }
    }

    pub fn source_set(&self, id: SourceSetId) -> &SourceSet {
        &self.source_sets[id.0 as usize]
    }

    /// The source set owning a file, and the root it is under.
    pub fn owner(&self, file: &Path) -> Option<(SourceSetId, &Path)> {
        self.roots_by_len
            .iter()
            .find(|(r, _, _)| file.starts_with(r))
            .map(|(r, id, _)| (*id, r.as_path()))
    }

    /// Release level used for the whole project (max over source sets).
    pub fn release(&self) -> u32 {
        self.source_sets.iter().map(|s| s.release).max().unwrap_or(21)
    }

    pub fn java_home(&self) -> Option<&Path> {
        self.source_sets.iter().find_map(|s| s.java_home.as_deref())
    }

    /// Adds an extra generated root to a source set (e.g. annotation-processing output in the cache).
    pub fn add_generated_root(&mut self, id: SourceSetId, path: PathBuf) {
        let ss = &mut self.source_sets[id.0 as usize];
        if ss.roots.iter().any(|r| r.path == path) {
            return;
        }
        ss.roots.push(SourceRoot { path, generated: true });
        let sets = std::mem::take(&mut self.source_sets);
        let jars = std::mem::take(&mut self.jars);
        *self = ProjectModel::new(self.root.clone(), sets, jars, self.fallback);
    }

    /// Directory where coffee-crab-ls writes annotation-processor output for a source set.
    pub fn cache_gen_dir(cache: &Path, ss: &SourceSet) -> PathBuf {
        cache.join("gen").join(Self::cache_project_dir(ss)).join(&ss.name)
    }

    /// Directory of the class files coffee-crab-ls compiles for a source set (used by
    /// javac diagnostics instead of re-reading the sources).
    pub fn cache_classes_dir(cache: &Path, ss: &SourceSet) -> PathBuf {
        cache.join("classes").join(Self::cache_project_dir(ss)).join(&ss.name)
    }

    fn cache_project_dir(ss: &SourceSet) -> String {
        let proj = ss.project.trim_start_matches(':').replace(':', "_");
        if proj.is_empty() { "_root".to_string() } else { proj }
    }

    /// Adds the cache's annotation-processing output directories as generated roots for every
    /// source set that has annotation processors but no Gradle-generated output on disk.
    pub fn add_cache_generated_roots(&mut self, cache: &Path) {
        let mut sets = std::mem::take(&mut self.source_sets);
        for ss in &mut sets {
            if ss.annotation_processor_path.is_empty() {
                continue;
            }
            let gradle_output = ss.apt_output_dir.as_ref().is_some_and(|d| std::fs::read_dir(d).is_ok_and(|mut r| r.next().is_some()));
            if gradle_output {
                continue;
            }
            let dir = Self::cache_gen_dir(cache, ss);
            if !ss.roots.iter().any(|r| r.path == dir) {
                ss.roots.push(SourceRoot { path: dir, generated: true });
            }
        }
        let jars = std::mem::take(&mut self.jars);
        *self = ProjectModel::new(self.root.clone(), sets, jars, self.fallback);
    }

    /// Source sets in dependency order (dependencies first).
    pub fn topo_order(&self) -> Vec<SourceSetId> {
        let n = self.source_sets.len();
        let mut state = vec![0u8; n];
        let mut out = Vec::with_capacity(n);
        fn visit(m: &ProjectModel, i: usize, state: &mut [u8], out: &mut Vec<SourceSetId>) {
            if state[i] != 0 {
                return;
            }
            state[i] = 1;
            for d in &m.source_sets[i].deps {
                visit(m, d.0 as usize, state, out);
            }
            state[i] = 2;
            out.push(SourceSetId(i as u32));
        }
        for i in 0..n {
            visit(self, i, &mut state, &mut out);
        }
        out
    }
}

/// Fallback layout: every `<dir>/src/<name>/java` directory is a source set that sees all
/// others. No external jars.
pub fn fallback_model(root: &Path) -> ProjectModel {
    let mut sets = Vec::new();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(false)
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !(n == ".git" || n == ".gradle" || n == "node_modules" || n == ".idea" || n == "build" || n == "target" || n == "out")
        })
        .build();
    for e in walker.flatten() {
        if !e.file_type().is_some_and(|t| t.is_dir()) || e.file_name() != "java" {
            continue;
        }
        let p = e.path();
        let Some(name_dir) = p.parent() else { continue };
        let Some(src) = name_dir.parent() else { continue };
        if src.file_name().is_none_or(|n| n != "src") {
            continue;
        }
        let project_dir = src.parent().unwrap_or(root).to_path_buf();
        let rel = project_dir.strip_prefix(root).unwrap_or(&project_dir);
        let project = format!(":{}", rel.to_string_lossy().replace('/', ":"));
        let id = SourceSetId(sets.len() as u32);
        sets.push(SourceSet {
            id,
            project,
            name: name_dir.file_name().unwrap().to_string_lossy().into_owned(),
            project_dir,
            roots: vec![SourceRoot { path: p.to_path_buf(), generated: false }],
            deps: vec![],
            jars: vec![],
            annotation_processor_path: vec![],
            processor_args: vec![],
            lint_args: vec![],
            apt_output_dir: None,
            release: 25,
            java_home: None,
        });
    }
    let all: Vec<SourceSetId> = sets.iter().map(|s| s.id).collect();
    for s in &mut sets {
        s.deps = all.iter().copied().filter(|d| *d != s.id).collect();
    }
    ProjectModel::new(root.to_path_buf(), sets, vec![], true)
}

/// Builds a model from per-project export files (see `coffee-crab-model.gradle`).
pub fn merge_gradle_exports(root: &Path, exports: Vec<gradle::ProjectExport>) -> ProjectModel {
    let mut sets: Vec<SourceSet> = Vec::new();
    let mut raw: Vec<(SourceSetId, Vec<String>)> = Vec::new();
    // classes/resources dirs and jar archives -> source sets
    let mut outputs: FxHashMap<PathBuf, Vec<SourceSetId>> = FxHashMap::default();
    let mut exports = exports;
    exports.sort_by(|a, b| a.path.cmp(&b.path));
    for p in &exports {
        let build_dir = PathBuf::from(&p.build_dir);
        let mut by_name: FxHashMap<&str, SourceSetId> = FxHashMap::default();
        for ss in &p.source_sets {
            let id = SourceSetId(sets.len() as u32);
            by_name.insert(&ss.name, id);
            let mut roots: Vec<SourceRoot> = Vec::new();
            for d in &ss.src_dirs {
                let path = PathBuf::from(d);
                let generated = path.starts_with(&build_dir);
                roots.push(SourceRoot { path, generated });
            }
            for d in ss.apt_generated_dirs.iter().chain(ss.generated_source_output_dir.iter()) {
                let path = PathBuf::from(d);
                if !roots.iter().any(|r| r.path == path) {
                    roots.push(SourceRoot { path, generated: true });
                }
            }
            for d in &ss.classes_dirs {
                outputs.entry(PathBuf::from(d)).or_default().push(id);
            }
            if let Some(r) = &ss.resources_out_dir {
                outputs.entry(PathBuf::from(r)).or_default().push(id);
            }
            let release = ss
                .release
                .or(ss.language_version)
                .or_else(|| ss.source_compatibility.as_deref().and_then(parse_java_version))
                .unwrap_or(21);
            let processor_args = ss
                .compiler_args
                .iter()
                .filter(|a| a.starts_with("-A") || *a == "--enable-preview")
                .cloned()
                .collect();
            let lint_args = ss.compiler_args.iter().filter(|a| a.starts_with("-Xlint")).cloned().collect();
            sets.push(SourceSet {
                id,
                project: p.path.clone(),
                name: ss.name.clone(),
                project_dir: PathBuf::from(&p.dir),
                roots,
                deps: vec![],
                jars: vec![],
                annotation_processor_path: ss.annotation_processor_path.iter().map(PathBuf::from).collect(),
                processor_args,
                lint_args,
                apt_output_dir: ss.generated_source_output_dir.as_ref().map(PathBuf::from),
                release,
                java_home: ss.java_home.as_ref().map(PathBuf::from),
            });
            raw.push((id, ss.compile_classpath.clone()));
        }
        for j in &p.jars {
            if let Some(a) = &j.archive {
                let ids: Vec<SourceSetId> = j.source_sets.iter().filter_map(|n| by_name.get(n.as_str()).copied()).collect();
                if !ids.is_empty() {
                    outputs.entry(PathBuf::from(a)).or_default().extend(ids);
                }
            }
        }
    }
    let mut jars: Vec<JarInfo> = Vec::new();
    let mut jar_ids: FxHashMap<PathBuf, JarId> = FxHashMap::default();
    for (id, cp) in raw {
        let mut deps: Vec<SourceSetId> = Vec::new();
        let mut sjars: Vec<JarId> = Vec::new();
        for e in cp {
            let path = PathBuf::from(e);
            if let Some(ids) = outputs.get(&path) {
                for d in ids {
                    if *d != id && !deps.contains(d) {
                        deps.push(*d);
                    }
                }
            } else if path.extension().is_some_and(|x| x == "jar") {
                let jid = *jar_ids.entry(path.clone()).or_insert_with(|| {
                    jars.push(JarInfo { path: path.clone() });
                    JarId(jars.len() as u32 - 1)
                });
                if !sjars.contains(&jid) {
                    sjars.push(jid);
                }
            }
        }
        let ss = &mut sets[id.0 as usize];
        ss.deps = deps;
        ss.jars = sjars;
    }
    ProjectModel::new(root.to_path_buf(), sets, jars, false)
}

fn parse_java_version(s: &str) -> Option<u32> {
    let s = s.strip_prefix("1.").unwrap_or(s);
    s.split('.').next()?.parse().ok()
}
