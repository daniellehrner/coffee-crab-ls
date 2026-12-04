//! The analysis database: files, summaries, indexes and libraries.

use crate::summary::{self, FileSummary, Name, TypeSyntax};
use coffee_crab_classfile::{Archive, Jdk};
use coffee_crab_project::{ProjectModel, SourceSetId};
use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use smol_str::SmolStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ArchiveId(pub u32);

/// Identity of a class or interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TypeId {
    /// `types[idx]` of a source file summary.
    Source { file: FileId, idx: u32 },
    /// Zip entry of a library archive.
    Lib { archive: ArchiveId, entry: u32 },
}

pub struct FileEntry {
    pub path: PathBuf,
    pub source_set: Option<SourceSetId>,
    pub generated: bool,
    pub summary: Arc<FileSummary>,
    pub idents: Box<[Name]>,
    /// A library source mirror (extracted sources or a generated stub): analysable, but
    /// not part of the global tables.
    pub detached: bool,
}

/// An open editor buffer.
#[derive(Clone)]
pub struct Overlay {
    pub version: i32,
    pub text: Arc<str>,
    pub tree: coffee_crab_syntax::Tree,
}

/// A parsed file (from an overlay or disk).
pub struct ParsedFile {
    pub file: FileId,
    pub text: Arc<str>,
    pub tree: coffee_crab_syntax::Tree,
    pub summary: Arc<FileSummary>,
}

#[derive(Default)]
pub struct SourceIndex {
    pub files: Vec<Option<FileEntry>>,
    pub by_path: FxHashMap<PathBuf, FileId>,
    /// Dotted qualified name of top-level and member types -> declarations.
    pub types_by_fqn: FxHashMap<SmolStr, Vec<TypeId>>,
    /// Package -> files declaring it.
    pub packages: FxHashMap<SmolStr, Vec<FileId>>,
    /// Simple name of a supertype in an extends/implements clause -> declaring types.
    pub subtypes_by_name: FxHashMap<Name, Vec<TypeId>>,
    /// Identifier -> files containing it.
    pub idents: FxHashMap<Name, Vec<FileId>>,
}

pub struct Libraries {
    pub archives: Vec<Archive>,
    /// Model jar -> archive (None if unreadable).
    pub jar_archive: Vec<Option<ArchiveId>>,
    pub jdk_archive: Option<ArchiveId>,
    /// Binary package (`java/util`) -> archives containing classes in it.
    pub packages: FxHashMap<Box<str>, Vec<ArchiveId>>,
}

impl Libraries {
    pub fn load(model: &ProjectModel, jdk: Option<&Jdk>, release: u32) -> Libraries {
        let mut archives = Vec::new();
        let mut jdk_archive = None;
        if let Some(jdk) = jdk {
            match Archive::open_ct_sym(&jdk.home, release.min(jdk.version)) {
                Ok(a) => {
                    jdk_archive = Some(ArchiveId(0));
                    archives.push(a);
                }
                Err(e) => tracing::warn!("cannot read JDK classes: {e:#}"),
            }
        }
        let opened: Vec<Option<Archive>> = model
            .jars
            .par_iter()
            .map(|j| match Archive::open_jar(&j.path) {
                Ok(a) => Some(a),
                Err(e) => {
                    tracing::warn!("cannot read {}: {e:#}", j.path.display());
                    None
                }
            })
            .collect();
        let mut jar_archive = Vec::with_capacity(opened.len());
        for a in opened {
            match a {
                Some(a) => {
                    jar_archive.push(Some(ArchiveId(archives.len() as u32)));
                    archives.push(a);
                }
                None => jar_archive.push(None),
            }
        }
        let mut packages: FxHashMap<Box<str>, Vec<ArchiveId>> = FxHashMap::default();
        for (i, a) in archives.iter().enumerate() {
            let mut seen: FxHashSet<&str> = FxHashSet::default();
            for k in a.classes.keys() {
                let pkg = k.rfind('/').map(|p| &k[..p]).unwrap_or("");
                if seen.insert(pkg) {
                    packages.entry(pkg.into()).or_default().push(ArchiveId(i as u32));
                }
            }
        }
        Libraries { archives, jar_archive, jdk_archive, packages }
    }

    pub fn archive(&self, id: ArchiveId) -> &Archive {
        &self.archives[id.0 as usize]
    }

    /// Binary name of a library type.
    pub fn binary_name(&self, archive: ArchiveId, entry: u32) -> &str {
        let e = &self.archive(archive).zip.entries()[entry as usize].name;
        e.strip_suffix(".class")
            .or_else(|| e.strip_suffix(".sig"))
            .map(|s| if self.archive(archive).is_jdk { s.splitn(3, '/').nth(2).unwrap_or(s) } else { s })
            .unwrap_or(e)
    }
}

/// Which source sets and archives a source set can see.
#[derive(Clone)]
pub struct Visibility {
    pub sets: Vec<u64>,
    pub archives: Vec<u64>,
}

impl Visibility {
    fn all(n_sets: usize, n_archives: usize) -> Self {
        Visibility { sets: vec![u64::MAX; n_sets.div_ceil(64).max(1)], archives: vec![u64::MAX; n_archives.div_ceil(64).max(1)] }
    }
    fn none(n_sets: usize, n_archives: usize) -> Self {
        Visibility { sets: vec![0; n_sets.div_ceil(64).max(1)], archives: vec![0; n_archives.div_ceil(64).max(1)] }
    }
    fn set(bits: &mut [u64], i: u32) {
        bits[(i / 64) as usize] |= 1 << (i % 64);
    }
    fn get(bits: &[u64], i: u32) -> bool {
        bits.get((i / 64) as usize).is_some_and(|w| w & (1 << (i % 64)) != 0)
    }
    pub fn sees_set(&self, s: SourceSetId) -> bool {
        Self::get(&self.sets, s.0)
    }
    pub fn sees_archive(&self, a: ArchiveId) -> bool {
        Self::get(&self.archives, a.0)
    }
}

pub struct Db {
    pub model: Arc<ProjectModel>,
    pub libs: Arc<Libraries>,
    pub jdk: Option<Jdk>,
    pub index: RwLock<SourceIndex>,
    pub overlays: RwLock<FxHashMap<PathBuf, Overlay>>,
    visibility: Vec<Visibility>,
    global_visibility: Visibility,
    /// Bumped whenever any summary's API changes.
    pub api_revision: AtomicU64,
    pub caches: crate::cache::Caches,
    parse_cache: Mutex<lru::Lru<FileId, Arc<ParsedFile>>>,
    /// Where library sources and stubs are mirrored; files below it are detached.
    pub mirror_dir: PathBuf,
}

mod lru {
    use std::collections::VecDeque;
    pub struct Lru<K, V> {
        cap: usize,
        items: VecDeque<(K, V)>,
    }
    impl<K: PartialEq + Copy, V: Clone> Lru<K, V> {
        pub fn new(cap: usize) -> Self {
            Lru { cap, items: VecDeque::new() }
        }
        pub fn get(&mut self, k: K) -> Option<V> {
            let pos = self.items.iter().position(|(kk, _)| *kk == k)?;
            let item = self.items.remove(pos)?;
            let v = item.1.clone();
            self.items.push_front(item);
            Some(v)
        }
        pub fn put(&mut self, k: K, v: V) {
            if let Some(pos) = self.items.iter().position(|(kk, _)| *kk == k) {
                self.items.remove(pos);
            }
            self.items.push_front((k, v));
            self.items.truncate(self.cap);
        }
        pub fn remove(&mut self, k: K) {
            self.items.retain(|(kk, _)| *kk != k);
        }
        pub fn clear(&mut self) {
            self.items.clear();
        }
    }
}

fn read_source(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

impl Db {
    pub fn new(model: ProjectModel, jdk: Option<Jdk>) -> Db {
        let release = model.release();
        let libs = Libraries::load(&model, jdk.as_ref(), release);
        let n_sets = model.source_sets.len();
        let n_arch = libs.archives.len();
        let mut visibility = Vec::with_capacity(n_sets);
        for ss in &model.source_sets {
            let mut v = Visibility::none(n_sets, n_arch);
            Visibility::set(&mut v.sets, ss.id.0);
            if model.fallback {
                v = Visibility::all(n_sets, n_arch);
            }
            for d in &ss.deps {
                Visibility::set(&mut v.sets, d.0);
            }
            for j in &ss.jars {
                if let Some(a) = libs.jar_archive[j.0 as usize] {
                    Visibility::set(&mut v.archives, a.0);
                }
            }
            if let Some(a) = libs.jdk_archive {
                Visibility::set(&mut v.archives, a.0);
            }
            visibility.push(v);
        }
        let mirror_dir = coffee_crab_project::cache_dir(&model.root).join("lib");
        Db {
            mirror_dir,
            model: Arc::new(model),
            libs: Arc::new(libs),
            jdk,
            index: RwLock::new(SourceIndex::default()),
            overlays: RwLock::new(FxHashMap::default()),
            visibility,
            global_visibility: Visibility::all(n_sets, n_arch),
            api_revision: AtomicU64::new(0),
            caches: Default::default(),
            parse_cache: Mutex::new(lru::Lru::new(256)),
        }
    }

    pub fn visibility(&self, ss: Option<SourceSetId>) -> &Visibility {
        match ss {
            Some(s) => &self.visibility[s.0 as usize],
            None => &self.global_visibility,
        }
    }

    /// All `.java` files under the model's existing source roots.
    pub fn source_files(&self) -> Vec<(PathBuf, Option<SourceSetId>, bool)> {
        let mut roots: Vec<(PathBuf, SourceSetId, bool)> = Vec::new();
        for ss in &self.model.source_sets {
            for r in &ss.roots {
                if r.path.is_dir() {
                    roots.push((r.path.clone(), ss.id, r.generated));
                }
            }
        }
        let files: Vec<Vec<(PathBuf, Option<SourceSetId>, bool)>> = roots
            .par_iter()
            .map(|(root, id, generated)| {
                let mut out = Vec::new();
                for e in ignore::WalkBuilder::new(root).hidden(false).git_ignore(false).build().flatten() {
                    if e.file_type().is_some_and(|t| t.is_file()) && e.path().extension().is_some_and(|x| x == "java") {
                        out.push((e.into_path(), Some(*id), *generated));
                    }
                }
                out
            })
            .collect();
        let mut seen = FxHashSet::default();
        files.into_iter().flatten().filter(|(p, _, _)| seen.insert(p.clone())).collect()
    }

    /// Parses and indexes all source files (parallel). Returns the number of files.
    pub fn index_all(&self) -> usize {
        let files = self.source_files();
        let entries: Vec<FileEntry> = files
            .into_par_iter()
            .filter_map(|(path, ss, generated)| {
                let text = read_source(&path)?;
                let tree = coffee_crab_syntax::parse(&text, None);
                let summary = Arc::new(summary::summarize(&tree, &text));
                let idents = summary::identifiers(&tree, &text).into_boxed_slice();
                Some(FileEntry { path, source_set: ss, generated, summary, idents, detached: false })
            })
            .collect();
        let n = entries.len();
        let mut idx = self.index.write();
        for e in entries {
            let id = FileId(idx.files.len() as u32);
            idx.by_path.insert(e.path.clone(), id);
            add_to_index(&mut idx, id, &e);
            idx.files.push(Some(e));
        }
        for v in idx.idents.values_mut() {
            v.sort_unstable();
            v.dedup();
        }
        self.bump_api();
        n
    }

    pub fn bump_api(&self) {
        self.api_revision.fetch_add(1, Ordering::SeqCst);
        self.caches.clear();
    }

    pub fn file_id(&self, path: &Path) -> Option<FileId> {
        self.index.read().by_path.get(path).copied()
    }

    pub fn file_path(&self, id: FileId) -> Option<PathBuf> {
        self.index.read().files.get(id.0 as usize)?.as_ref().map(|e| e.path.clone())
    }

    pub fn summary(&self, id: FileId) -> Option<Arc<FileSummary>> {
        self.index.read().files.get(id.0 as usize)?.as_ref().map(|e| e.summary.clone())
    }

    pub fn is_detached(&self, id: FileId) -> bool {
        self.index.read().files.get(id.0 as usize).and_then(|e| e.as_ref()).is_some_and(|e| e.detached)
    }

    /// All indexed (non-detached) files with their paths.
    pub fn files(&self) -> Vec<(FileId, PathBuf)> {
        let idx = self.index.read();
        idx.files.iter().enumerate().filter_map(|(i, e)| e.as_ref().filter(|e| !e.detached).map(|e| (FileId(i as u32), e.path.clone()))).collect()
    }

    pub fn file_source_set(&self, id: FileId) -> Option<SourceSetId> {
        self.index.read().files.get(id.0 as usize)?.as_ref().and_then(|e| e.source_set)
    }

    /// Adds a file that is not under any source root (or a new file) and returns its id.
    pub fn ensure_file(&self, path: &Path) -> FileId {
        if let Some(id) = self.file_id(path) {
            return id;
        }
        let detached = path.starts_with(&self.mirror_dir);
        let owner = if detached { None } else { self.model.owner(path) };
        let ss = owner.map(|o| o.0);
        let text = self.overlay_text(path).map(|t| t.to_string()).or_else(|| read_source(path)).unwrap_or_default();
        let tree = coffee_crab_syntax::parse(&text, None);
        let summary = Arc::new(summary::summarize(&tree, &text));
        let idents = summary::identifiers(&tree, &text).into_boxed_slice();
        let generated = owner.is_some_and(|(s, root)| {
            self.model.source_set(s).roots.iter().any(|r| r.path == root && r.generated)
        });
        let mut idx = self.index.write();
        if let Some(id) = idx.by_path.get(path) {
            return *id;
        }
        let id = FileId(idx.files.len() as u32);
        let e = FileEntry { path: path.to_path_buf(), source_set: ss, generated, summary, idents, detached };
        idx.by_path.insert(path.to_path_buf(), id);
        add_to_index(&mut idx, id, &e);
        idx.files.push(Some(e));
        drop(idx);
        if !detached {
            self.bump_api();
        }
        id
    }

    fn overlay_text(&self, path: &Path) -> Option<Arc<str>> {
        self.overlays.read().get(path).map(|o| o.text.clone())
    }

    /// Re-summarizes a file after its content changed (overlay or disk). Returns true if
    /// its API changed.
    pub fn update_file(&self, path: &Path, text: &str, tree: Option<&coffee_crab_syntax::Tree>) -> bool {
        let id = self.ensure_file(path);
        self.parse_cache.lock().remove(id);
        let parsed;
        let tree = match tree {
            Some(t) => t,
            None => {
                parsed = coffee_crab_syntax::parse(text, None);
                &parsed
            }
        };
        let summary = Arc::new(summary::summarize(tree, text));
        let idents = summary::identifiers(tree, text).into_boxed_slice();
        let mut idx = self.index.write();
        let Some(old) = idx.files[id.0 as usize].take() else { return false };
        let api_changed = old.summary.api_hash != summary.api_hash;
        remove_from_index(&mut idx, id, &old);
        let e = FileEntry { path: old.path, source_set: old.source_set, generated: old.generated, summary, idents, detached: old.detached };
        add_to_index(&mut idx, id, &e);
        for n in e.idents.iter() {
            if let Some(v) = idx.idents.get_mut(n) {
                v.sort_unstable();
                v.dedup();
            }
        }
        idx.files[id.0 as usize] = Some(e);
        drop(idx);
        if api_changed {
            self.bump_api();
        } else {
            self.caches.invalidate_file(id);
        }
        api_changed
    }

    /// File deleted on disk.
    pub fn remove_file(&self, path: &Path) {
        let mut idx = self.index.write();
        let Some(id) = idx.by_path.remove(path) else { return };
        if let Some(old) = idx.files[id.0 as usize].take() {
            remove_from_index(&mut idx, id, &old);
        }
        drop(idx);
        self.parse_cache.lock().remove(id);
        self.bump_api();
    }

    pub fn set_overlay(&self, path: &Path, ov: Overlay) {
        let text = ov.text.clone();
        let tree = ov.tree.clone();
        self.overlays.write().insert(path.to_path_buf(), ov);
        self.update_file(path, &text, Some(&tree));
    }

    pub fn remove_overlay(&self, path: &Path) {
        if self.overlays.write().remove(path).is_some() {
            match read_source(path) {
                Some(t) => {
                    self.update_file(path, &t, None);
                }
                None => self.remove_file(path),
            }
        }
    }

    /// Parsed file (overlay text if open, else disk), cached.
    pub fn parse(&self, id: FileId) -> Option<Arc<ParsedFile>> {
        let path = self.file_path(id)?;
        if let Some(ov) = self.overlays.read().get(&path) {
            let summary = self.summary(id)?;
            return Some(Arc::new(ParsedFile { file: id, text: ov.text.clone(), tree: ov.tree.clone(), summary }));
        }
        if let Some(p) = self.parse_cache.lock().get(id) {
            return Some(p);
        }
        let text = read_source(&path)?;
        let tree = coffee_crab_syntax::parse(&text, None);
        let summary = self.summary(id)?;
        let p = Arc::new(ParsedFile { file: id, text: text.into(), tree, summary });
        self.parse_cache.lock().put(id, p.clone());
        Some(p)
    }

    pub fn file_count(&self) -> usize {
        self.index.read().files.iter().filter(|f| f.is_some()).count()
    }

    /// Files whose text contains the identifier.
    pub fn files_with_ident(&self, name: &str) -> Vec<FileId> {
        self.index.read().idents.get(name).cloned().unwrap_or_default()
    }

    pub fn clear_parse_cache(&self) {
        self.parse_cache.lock().clear();
    }
}

fn add_to_index(idx: &mut SourceIndex, id: FileId, e: &FileEntry) {
    if e.detached {
        return;
    }
    let s = &e.summary;
    idx.packages.entry(s.package.clone()).or_default().push(id);
    for (i, t) in s.types.iter().enumerate() {
        let tid = TypeId::Source { file: id, idx: i as u32 };
        if !t.local {
            idx.types_by_fqn.entry(t.qualified.clone()).or_default().push(tid);
        }
        for st in t.superclass.iter().chain(t.interfaces.iter()) {
            if let Some(n) = super_simple_name(st) {
                idx.subtypes_by_name.entry(n.clone()).or_default().push(tid);
            }
        }
    }
    for n in e.idents.iter() {
        idx.idents.entry(n.clone()).or_default().push(id);
    }
}

fn super_simple_name(t: &TypeSyntax) -> Option<&Name> {
    match t {
        TypeSyntax::Named { segments, .. } => segments.last().map(|s| &s.0),
        _ => None,
    }
}

fn remove_from_index(idx: &mut SourceIndex, id: FileId, e: &FileEntry) {
    if e.detached {
        return;
    }
    let s = &e.summary;
    if let Some(v) = idx.packages.get_mut(&s.package) {
        v.retain(|f| *f != id);
    }
    for t in &s.types {
        if !t.local {
            if let Some(v) = idx.types_by_fqn.get_mut(&t.qualified) {
                v.retain(|x| !matches!(x, TypeId::Source { file, .. } if *file == id));
                if v.is_empty() {
                    idx.types_by_fqn.remove(&t.qualified);
                }
            }
        }
        for st in t.superclass.iter().chain(t.interfaces.iter()) {
            if let Some(n) = super_simple_name(st) {
                if let Some(v) = idx.subtypes_by_name.get_mut(n) {
                    v.retain(|x| !matches!(x, TypeId::Source { file, .. } if *file == id));
                }
            }
        }
    }
    for n in e.idents.iter() {
        if let Some(v) = idx.idents.get_mut(n) {
            v.retain(|f| *f != id);
        }
    }
}
