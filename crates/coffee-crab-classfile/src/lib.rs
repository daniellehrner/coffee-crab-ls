//! Reading compiled classes: zip/jar archives, the JDK's ct.sym, class files and signatures.

pub mod classfile;
pub mod signature;
pub mod zip;

pub use classfile::{acc, ClassFile};

use anyhow::{Context, Result};
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};

/// An archive of class files: a jar, or the JDK's ct.sym restricted to one release.
pub struct Archive {
    pub path: PathBuf,
    pub zip: zip::ZipArchive,
    /// Binary class name (`java/util/Map$Entry`) -> zip entry index.
    pub classes: FxHashMap<Box<str>, u32>,
    /// For ct.sym: binary name -> module name (used to locate sources in src.zip).
    pub modules: FxHashMap<Box<str>, Box<str>>,
    /// Sources: a `-sources.jar` (jar layout) or the JDK `src.zip` (module/pkg layout).
    pub sources: Option<PathBuf>,
    pub is_jdk: bool,
}

impl Archive {
    pub fn open_jar(path: &Path) -> Result<Self> {
        let zip = zip::ZipArchive::open(path)?;
        let mut classes = FxHashMap::default();
        for (i, e) in zip.entries().iter().enumerate() {
            let n = &*e.name;
            if let Some(stem) = n.strip_suffix(".class") {
                if stem.ends_with("module-info") || stem.ends_with("package-info") {
                    continue;
                }
                // multi-release jars: prefer the base version (META-INF/versions/N/... ignored)
                if stem.starts_with("META-INF/") {
                    continue;
                }
                classes.insert(stem.into(), i as u32);
            }
        }
        Ok(Archive {
            path: path.to_path_buf(),
            zip,
            classes,
            modules: FxHashMap::default(),
            sources: find_sources_jar(path),
            is_jdk: false,
        })
    }

    /// Opens `<java_home>/lib/ct.sym` for the given release (e.g. 25).
    pub fn open_ct_sym(java_home: &Path, release: u32) -> Result<Self> {
        let path = java_home.join("lib/ct.sym");
        let zip = zip::ZipArchive::open(&path)?;
        let rc = release_char(release);
        let mut classes = FxHashMap::default();
        let mut modules = FxHashMap::default();
        for (i, e) in zip.entries().iter().enumerate() {
            let n = &*e.name;
            let Some(stem) = n.strip_suffix(".sig") else { continue };
            let mut parts = stem.splitn(3, '/');
            let (Some(rels), Some(module), Some(class)) = (parts.next(), parts.next(), parts.next()) else { continue };
            if !rels.contains(rc) {
                continue;
            }
            if class.ends_with("module-info") || class.ends_with("package-info") {
                continue;
            }
            classes.insert(class.into(), i as u32);
            modules.insert(class.into(), module.into());
        }
        anyhow::ensure!(!classes.is_empty(), "ct.sym has no classes for release {release}");
        let src = java_home.join("lib/src.zip");
        let sources = std::fs::canonicalize(&src).ok().filter(|p| p.is_file());
        Ok(Archive { path, zip, classes, modules, sources, is_jdk: true })
    }

    pub fn read_class(&self, binary_name: &str) -> Result<ClassFile> {
        let idx = *self.classes.get(binary_name).with_context(|| format!("{binary_name} not in {}", self.path.display()))?;
        let bytes = self.zip.read(idx as usize)?;
        classfile::parse(&bytes).with_context(|| format!("parse {binary_name}"))
    }

    /// Path of the source file for a top-level class inside the sources archive.
    pub fn source_entry_name(&self, top_level_binary: &str) -> String {
        match self.modules.get(top_level_binary) {
            Some(m) if self.is_jdk => format!("{m}/{top_level_binary}.java"),
            _ => format!("{top_level_binary}.java"),
        }
    }
}

pub fn release_char(release: u32) -> char {
    if release < 10 {
        (b'0' + release as u8) as char
    } else {
        (b'A' + (release - 10) as u8) as char
    }
}

/// `<g>/<a>/<v>/<hash>/<a>-<v>.jar` -> `<g>/<a>/<v>/*/<a>-<v>-sources.jar` (Gradle cache layout),
/// or a sibling `-sources.jar` (Maven layout).
pub fn find_sources_jar(jar: &Path) -> Option<PathBuf> {
    let file = jar.file_name()?.to_str()?;
    let stem = file.strip_suffix(".jar")?;
    let src_name = format!("{stem}-sources.jar");
    let sibling = jar.with_file_name(&src_name);
    if sibling.is_file() {
        return Some(sibling);
    }
    let version_dir = jar.parent()?.parent()?;
    for e in std::fs::read_dir(version_dir).ok()?.flatten() {
        let p = e.path().join(&src_name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Information about a JDK installation.
#[derive(Clone, Debug)]
pub struct Jdk {
    pub home: PathBuf,
    pub version: u32,
}

impl Jdk {
    pub fn from_home(home: &Path) -> Result<Self> {
        let release = std::fs::read_to_string(home.join("release")).with_context(|| format!("no JDK at {}", home.display()))?;
        let v = release
            .lines()
            .find_map(|l| l.strip_prefix("JAVA_VERSION="))
            .context("JAVA_VERSION missing")?
            .trim_matches('"');
        let major = v.split(['.', '-', '+']).next().unwrap_or("0");
        let major: u32 = if major == "1" { v.split('.').nth(1).unwrap_or("8").parse()? } else { major.parse()? };
        Ok(Jdk { home: home.to_path_buf(), version: major })
    }

    /// `$JAVA_HOME`, else the `java` found on `PATH`.
    pub fn discover() -> Option<Self> {
        if let Ok(h) = std::env::var("JAVA_HOME") {
            if let Ok(j) = Jdk::from_home(Path::new(&h)) {
                return Some(j);
            }
        }
        let path = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path) {
            let java = dir.join("java");
            if java.is_file() {
                let real = std::fs::canonicalize(&java).ok()?;
                let home = real.parent()?.parent()?;
                if let Ok(j) = Jdk::from_home(home) {
                    return Some(j);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_jdk_classes_from_ct_sym() {
        let Some(jdk) = Jdk::discover() else { return };
        let a = Archive::open_ct_sym(&jdk.home, jdk.version).unwrap();
        assert!(a.classes.len() > 5000, "{}", a.classes.len());
        let s = a.read_class("java/lang/String").unwrap();
        assert_eq!(s.name, "java/lang/String");
        assert_eq!(s.super_name.as_deref(), Some("java/lang/Object"));
        assert!(s.methods.iter().any(|m| m.name == "substring"));
        let m = a.read_class("java/util/Map").unwrap();
        assert!(m.signature.is_some());
        let sig = signature::parse_class_sig(m.signature.as_ref().unwrap()).unwrap();
        assert_eq!(sig.type_params.len(), 2);
        let entry = a.read_class("java/util/Map$Entry").unwrap();
        assert!(entry.inner_classes.iter().any(|ic| ic.simple_name.as_deref() == Some("Entry")));
        // every method signature in java.base parses
        let mut n = 0;
        for name in a.classes.keys().filter(|k| k.starts_with("java/util/")) {
            let cf = a.read_class(name).unwrap();
            for m in &cf.methods {
                signature::parse_method_sig(m.signature.as_deref().unwrap_or(&m.descriptor)).unwrap();
                n += 1;
            }
            if let Some(s) = &cf.signature {
                signature::parse_class_sig(s).unwrap();
            }
        }
        assert!(n > 1000);
    }
}
