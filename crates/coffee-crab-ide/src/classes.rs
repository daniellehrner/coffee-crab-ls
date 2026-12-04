//! Class files compiled once per source set into the cache.
//!
//! javac diagnostics put them on the classpath next to the sources, so a check reads the
//! rest of the project from class files instead of parsing hundreds of source files each
//! time. javac uses whichever of a class file and its source is newer, and every class
//! file carries the time its compile started: a source edited since then is read from
//! source, so the results stay those of the sources.

use anyhow::{bail, Result};
use coffee_crab_javac::{path_strings, Worker};
use coffee_crab_project::{ProjectModel, SourceSetId};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const STAMP: &str = ".coffee-crab-stamp";

/// A source set is compiled again once more than this many of its sources are newer than
/// its class files (below that, javac reading those few from source costs little).
const MAX_NEWER: usize = 20;

struct Stamp {
    /// When the compile started (the class files' modification time), in ms.
    built_ms: u64,
    key: u64,
}

fn read_stamp(dir: &Path) -> Option<Stamp> {
    let text = std::fs::read_to_string(dir.join(STAMP)).ok()?;
    let mut built_ms = None;
    let mut key = None;
    for line in text.lines() {
        match line.split_once(' ') {
            Some(("built", v)) => built_ms = v.parse().ok(),
            Some(("key", v)) => key = u64::from_str_radix(v, 16).ok(),
            _ => {}
        }
    }
    Some(Stamp { built_ms: built_ms?, key: key? })
}

/// `id` and every source set it depends on, directly or through others, upstream first:
/// what has to be compiled before a javac check of a file in `id` reads only class files.
/// (A source set's dependencies are its compile classpath, which leaves out the
/// `implementation` dependencies of its dependencies.)
pub fn closure(model: &ProjectModel, id: SourceSetId) -> Vec<SourceSetId> {
    let mut seen = vec![false; model.source_sets.len()];
    let mut stack = vec![id];
    while let Some(s) = stack.pop() {
        if !std::mem::replace(&mut seen[s.0 as usize], true) {
            stack.extend(model.source_set(s).deps.iter().copied());
        }
    }
    model.topo_order().into_iter().filter(|s| seen[s.0 as usize]).collect()
}

/// What compiling `id` reads: the source sets below it (upstream first), and the
/// libraries of all of them, its own first. The extra libraries are there for sources of
/// dependencies that javac reads instead of their class files (edited since their build):
/// their imports must resolve, or javac writes no class files at all.
fn inputs(model: &ProjectModel, id: SourceSetId) -> (Vec<SourceSetId>, Vec<PathBuf>) {
    let deps: Vec<SourceSetId> = closure(model, id).into_iter().filter(|s| *s != id).collect();
    let mut seen = rustc_hash::FxHashSet::default();
    let jars = std::iter::once(&id)
        .chain(deps.iter().rev())
        .flat_map(|s| &model.source_set(*s).jars)
        .filter(|j| seen.insert(**j))
        .map(|j| model.jars[j.0 as usize].path.clone())
        .collect();
    (deps, jars)
}

/// The class directories of `ids` that hold a finished build.
pub fn built_dirs(model: &ProjectModel, cache: &Path, ids: &[SourceSetId]) -> Vec<PathBuf> {
    ids.iter()
        .map(|id| ProjectModel::cache_classes_dir(cache, model.source_set(*id)))
        .filter(|d| d.join(STAMP).is_file())
        .collect()
}

fn sources(model: &ProjectModel, id: SourceSetId) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = model
        .source_set(id)
        .roots
        .iter()
        .flat_map(|r| crate::generate::java_files(&r.path))
        .filter(|p| p.file_name().is_some_and(|n| n != "module-info.java"))
        .collect();
    out.sort();
    out.dedup();
    out
}

fn options(model: &ProjectModel, id: SourceSetId) -> Vec<String> {
    model.source_set(id).processor_args.iter().filter(|a| *a == "--enable-preview").cloned().collect()
}

/// Identifies what a build compiled: a different source list, classpath or release
/// means the class files are compiled again.
fn build_key(model: &ProjectModel, id: SourceSetId, sources: &[PathBuf]) -> u64 {
    let ss = model.source_set(id);
    let (deps, jars) = inputs(model, id);
    let mut s = format!("{}\n", ss.release);
    for o in options(model, id) {
        s.push_str(&o);
        s.push('\n');
    }
    for d in &deps {
        s.push_str(&model.source_set(*d).display());
        s.push('\n');
    }
    for j in &jars {
        s.push_str(&j.to_string_lossy());
        s.push('\n');
    }
    for p in sources {
        s.push_str(&p.to_string_lossy());
        s.push('\n');
    }
    xxhash_rust::xxh3::xxh3_64(s.as_bytes())
}

/// Whether the class files of a source set are missing or out of date.
pub fn needs_build(model: &ProjectModel, cache: &Path, id: SourceSetId) -> bool {
    let srcs = sources(model, id);
    if srcs.is_empty() {
        return false;
    }
    let Some(stamp) = read_stamp(&ProjectModel::cache_classes_dir(cache, model.source_set(id))) else { return true };
    if stamp.key != build_key(model, id, &srcs) {
        return true;
    }
    let built = UNIX_EPOCH + Duration::from_millis(stamp.built_ms);
    srcs.iter().filter(|p| std::fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t > built)).count() > MAX_NEWER
}

#[derive(Debug)]
pub struct BuildReport {
    pub files: usize,
    pub classes: u64,
    pub millis: u64,
    /// The first compile errors (the class files of the rest are still written).
    pub errors: Vec<String>,
}

/// Compiles a source set into its class directory, replacing the previous build. Its
/// dependencies' finished builds are used; the others are read from source.
pub fn build(model: &ProjectModel, worker: &mut Worker, cache: &Path, id: SourceSetId) -> Result<BuildReport> {
    let ss = model.source_set(id);
    let srcs = sources(model, id);
    let key = build_key(model, id, &srcs);
    let dir = ProjectModel::cache_classes_dir(cache, ss);
    let Some(parent) = dir.parent() else { bail!("bad class directory {}", dir.display()) };
    let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let tmp = parent.join(format!(".{name}.tmp{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (deps, jars) = inputs(model, id);
    let mut sourcepath: Vec<&Path> = Vec::new();
    for s in std::iter::once(&id).chain(&deps) {
        for r in &model.source_set(*s).roots {
            if r.path.is_dir() && !sourcepath.contains(&r.path.as_path()) {
                sourcepath.push(&r.path);
            }
        }
    }
    let mut classpath = built_dirs(model, cache, &deps);
    classpath.extend(jars);
    let res = worker.request(
        "compile",
        json!({
            "release": ss.release,
            "sources": path_strings(srcs.iter().map(|p| p.as_path())),
            "sourcepath": path_strings(sourcepath),
            "classpath": path_strings(classpath.iter().map(|p| p.as_path())),
            "options": options(model, id),
            "outClass": tmp,
        }),
        Duration::from_secs(1800),
    );
    let v = match res {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(e);
        }
    };
    let built_ms = v["start"].as_u64().unwrap_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64));
    std::fs::write(tmp.join(STAMP), format!("built {built_ms}\nkey {key:016x}\n"))?;
    // swap the new build in; a check running meanwhile still reads the old files it has open
    let old = parent.join(format!(".{name}.old{}", std::process::id()));
    let had_old = std::fs::rename(&dir, &old).is_ok();
    let swapped = std::fs::rename(&tmp, &dir);
    if had_old {
        let _ = std::fs::remove_dir_all(&old);
    }
    if let Err(e) = swapped {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e.into());
    }
    let errors = v["errors"]
        .as_array()
        .map(|a| a.iter().map(|e| format!("{}:{}: {}", e["path"].as_str().unwrap_or("?"), e["line"], e["message"].as_str().unwrap_or(""))).collect())
        .unwrap_or_default();
    Ok(BuildReport { files: srcs.len(), classes: v["classes"].as_u64().unwrap_or(0), millis: v["millis"].as_u64().unwrap_or(0), errors })
}
