//! Gradle import: run the embedded init script and cache its output.

use crate::ProjectModel;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Command;
use xxhash_rust::xxh3::Xxh3;

const INIT_SCRIPT: &str = include_str!("coffee-crab-model.gradle");

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProjectExport {
    pub path: String,
    pub dir: String,
    pub build_dir: String,
    #[serde(default)]
    pub source_sets: Vec<SourceSetExport>,
    #[serde(default)]
    pub jars: Vec<JarExport>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SourceSetExport {
    pub name: String,
    #[serde(default)]
    pub src_dirs: Vec<String>,
    #[serde(default)]
    pub classes_dirs: Vec<String>,
    pub resources_out_dir: Option<String>,
    #[serde(default)]
    pub apt_generated_dirs: Vec<String>,
    #[serde(default)]
    pub compile_classpath: Vec<String>,
    #[serde(default)]
    pub annotation_processor_path: Vec<String>,
    #[serde(default)]
    pub compiler_args: Vec<String>,
    pub release: Option<u32>,
    pub source_compatibility: Option<String>,
    pub generated_source_output_dir: Option<String>,
    pub java_home: Option<String>,
    pub language_version: Option<u32>,
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct JarExport {
    pub archive: Option<String>,
    #[serde(default)]
    pub source_sets: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct GradleOptions {
    /// `Some(true)` -> `--daemon`, `Some(false)` -> `--no-daemon`, `None` -> Gradle's own setting.
    pub use_daemon: Option<bool>,
    pub extra_args: Vec<String>,
}

/// `$XDG_CACHE_HOME/coffee-crab-ls/<hash(root)>` (or `~/.cache/coffee-crab-ls/...`).
pub fn cache_dir(root: &Path) -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let h = xxhash_rust::xxh3::xxh3_64(canon.to_string_lossy().as_bytes());
    let name = canon.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    base.join("coffee-crab-ls").join(format!("{name}-{h:016x}"))
}

pub fn is_gradle_project(root: &Path) -> bool {
    ["settings.gradle", "settings.gradle.kts", "build.gradle", "build.gradle.kts"].iter().any(|f| root.join(f).is_file())
}

fn is_build_file(name: &str) -> bool {
    matches!(
        name,
        "settings.gradle"
            | "settings.gradle.kts"
            | "build.gradle"
            | "build.gradle.kts"
            | "gradle.properties"
            | "gradle-wrapper.properties"
            | "gradle-daemon-jvm.properties"
    ) || name.ends_with(".versions.toml")
        || name.ends_with(".gradle")
        || name.ends_with(".gradle.kts")
}

/// Hash of all build files (and of the init script itself).
pub fn gradle_model_stamp(root: &Path) -> String {
    let mut files: Vec<PathBuf> = Vec::new();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(false)
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !(n == ".git" || n == ".gradle" || n == "node_modules" || n == ".idea" || n == "build" || n == "src" || n == "out")
        })
        .build();
    for e in walker.flatten() {
        if e.file_type().is_some_and(|t| t.is_file()) && is_build_file(&e.file_name().to_string_lossy()) {
            files.push(e.into_path());
        }
    }
    files.sort();
    let mut h = Xxh3::new();
    h.update(INIT_SCRIPT.as_bytes());
    for f in files {
        h.update(f.to_string_lossy().as_bytes());
        if let Ok(b) = std::fs::read(&f) {
            h.update(&b);
        }
    }
    format!("{:016x}", h.digest())
}

/// Runs the export and returns the directory containing the per-project JSON files.
pub fn run_gradle_export(root: &Path, cache: &Path, opts: &GradleOptions) -> Result<PathBuf> {
    std::fs::create_dir_all(cache)?;
    let script = cache.join("coffee-crab-model.gradle");
    std::fs::write(&script, INIT_SCRIPT)?;
    let tmp = cache.join("model.tmp");
    let _ = std::fs::remove_dir_all(&tmp);
    let wrapper = root.join("gradlew");
    let mut cmd = if wrapper.is_file() { Command::new(&wrapper) } else { Command::new("gradle") };
    cmd.current_dir(root)
        .arg("--init-script")
        .arg(&script)
        .arg(format!("-PcoffeeCrab.outDir={}", tmp.display()))
        .arg("coffeeCrabModel")
        .arg("-q")
        .arg("--no-configuration-cache")
        .stdin(std::process::Stdio::null());
    match opts.use_daemon {
        Some(true) => {
            cmd.arg("--daemon");
        }
        Some(false) => {
            cmd.arg("--no-daemon");
        }
        None => {}
    }
    cmd.args(&opts.extra_args);
    tracing::info!("running gradle model export in {}", root.display());
    let t0 = std::time::Instant::now();
    let out = cmd.output().context("failed to start gradle")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = err.lines().rev().take(30).collect::<Vec<_>>().into_iter().rev().collect();
        bail!("gradle export failed ({}):\n{}", out.status, tail.join("\n"));
    }
    tracing::info!("gradle model export took {:?}", t0.elapsed());
    let dst = cache.join("model");
    let _ = std::fs::remove_dir_all(&dst);
    std::fs::rename(&tmp, &dst)?;
    Ok(dst)
}

fn read_exports(dir: &Path) -> Result<Vec<ProjectExport>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir)? {
        let p = e?.path();
        if p.extension().is_some_and(|x| x == "json") {
            let text = std::fs::read_to_string(&p)?;
            out.push(serde_json::from_str(&text).with_context(|| format!("parse {}", p.display()))?);
        }
    }
    if out.is_empty() {
        bail!("empty model export in {}", dir.display());
    }
    Ok(out)
}

/// Returns the cached model if build files are unchanged; otherwise runs Gradle.
/// `force` re-runs Gradle unconditionally.
pub fn load_or_import_gradle(root: &Path, opts: &GradleOptions, force: bool) -> Result<ProjectModel> {
    let cache = cache_dir(root);
    let stamp_file = cache.join("model.stamp");
    let stamp = gradle_model_stamp(root);
    let model_dir = cache.join("model");
    if !force && std::fs::read_to_string(&stamp_file).is_ok_and(|s| s.trim() == stamp) && model_dir.is_dir() {
        if let Ok(exports) = read_exports(&model_dir) {
            tracing::info!("using cached gradle model ({} projects)", exports.len());
            return Ok(crate::merge_gradle_exports(root, exports));
        }
    }
    if !is_gradle_project(root) {
        bail!("{} is not a Gradle project", root.display());
    }
    let dir = run_gradle_export(root, &cache, opts)?;
    let exports = read_exports(&dir)?;
    std::fs::write(&stamp_file, &stamp)?;
    Ok(crate::merge_gradle_exports(root, exports))
}

/// Cached model only (never runs Gradle).
pub fn load_cached(root: &Path) -> Option<ProjectModel> {
    let cache = cache_dir(root);
    let stamp = std::fs::read_to_string(cache.join("model.stamp")).ok()?;
    if stamp.trim() != gradle_model_stamp(root) {
        return None;
    }
    read_exports(&cache.join("model")).ok().map(|e| crate::merge_gradle_exports(root, e))
}
