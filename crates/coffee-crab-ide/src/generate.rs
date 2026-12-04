//! Annotation processing (Immutables, Dagger, ...) through the javac worker, for source
//! sets whose generated sources Gradle has not produced.

use anyhow::Result;
use coffee_crab_analysis::Db;
use coffee_crab_javac::{path_strings, Worker};
use coffee_crab_project::{ProjectModel, SourceSetId};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Default, Debug)]
pub struct GenReport {
    pub ran: usize,
    pub skipped: usize,
    pub up_to_date: usize,
    pub files: Vec<PathBuf>,
    pub errors: Vec<String>,
    /// Output directories that were regenerated.
    pub dirs: Vec<PathBuf>,
}

pub(crate) fn java_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !dir.is_dir() {
        return out;
    }
    for e in ignore::WalkBuilder::new(dir).hidden(false).git_ignore(false).build().flatten() {
        if e.file_type().is_some_and(|t| t.is_file()) && e.path().extension().is_some_and(|x| x == "java") {
            out.push(e.into_path());
        }
    }
    out
}

fn stamp_for(model: &ProjectModel, id: SourceSetId) -> String {
    let ss = model.source_set(id);
    let mut s = String::new();
    for p in &ss.annotation_processor_path {
        s.push_str(&p.to_string_lossy());
        s.push('\n');
    }
    for a in &ss.processor_args {
        s.push_str(a);
        s.push('\n');
    }
    format!("{:016x}", xxhash_rust::xxh3::xxh3_64(s.as_bytes()))
}

/// Source sets that need generation into the cache.
pub fn generation_targets(model: &ProjectModel, cache: &Path) -> Vec<(SourceSetId, PathBuf)> {
    model
        .topo_order()
        .into_iter()
        .filter_map(|id| {
            let ss = model.source_set(id);
            let dir = ProjectModel::cache_gen_dir(cache, ss);
            ss.roots.iter().any(|r| r.path == dir).then_some((id, dir))
        })
        .collect()
}

/// Whether any source set needs (re)generation (its stamp is missing or stale).
pub fn needs_generation(model: &ProjectModel, cache: &Path) -> bool {
    generation_targets(model, cache).iter().any(|(id, dir)| std::fs::read_to_string(dir.join(".coffee-crab-stamp")).ok() != Some(stamp_for(model, *id)))
}

/// Brings the index in line with regenerated directories: new files are added, changed
/// ones re-read, vanished ones removed.
pub fn sync_generated(db: &Db, dirs: &[PathBuf]) {
    for dir in dirs {
        let on_disk: Vec<PathBuf> = java_files(dir);
        let indexed: Vec<(coffee_crab_analysis::FileId, PathBuf)> = db.files().into_iter().filter(|(_, p)| p.starts_with(dir)).collect();
        for (_, p) in &indexed {
            if !on_disk.contains(p) {
                db.remove_file(p);
            }
        }
        for p in on_disk {
            if let Ok(text) = std::fs::read_to_string(&p) {
                db.update_file(&p, &text, None);
            }
        }
    }
}

/// Runs annotation processing for `targets` (all if `None`). Returns the generated files.
pub fn generate(
    db: &Db,
    worker: &mut Worker,
    cache: &Path,
    force: bool,
    only: Option<&[SourceSetId]>,
    mut progress: impl FnMut(usize, usize, &str),
) -> Result<GenReport> {
    let model = &db.model;
    let targets: Vec<(SourceSetId, PathBuf)> =
        generation_targets(model, cache).into_iter().filter(|(id, _)| only.is_none_or(|o| o.contains(id))).collect();
    let mut rep = GenReport::default();
    let total = targets.len();
    for (i, (id, dir)) in targets.iter().enumerate() {
        let ss = model.source_set(*id);
        progress(i, total, &ss.display());
        let stamp = stamp_for(model, *id);
        let stamp_file = dir.join(".coffee-crab-stamp");
        if !force && std::fs::read_to_string(&stamp_file).is_ok_and(|s| s == stamp) {
            rep.up_to_date += 1;
            continue;
        }
        let mut sources = Vec::new();
        for r in &ss.roots {
            if r.path == *dir || Some(&r.path) == ss.apt_output_dir.as_ref() {
                continue;
            }
            sources.extend(java_files(&r.path));
        }
        let mut sourcepath: Vec<PathBuf> = Vec::new();
        for d in &ss.deps {
            for r in &model.source_set(*d).roots {
                if r.path.is_dir() {
                    sourcepath.push(r.path.clone());
                }
            }
        }
        let classpath: Vec<PathBuf> = ss.jars.iter().map(|j| model.jars[j.0 as usize].path.clone()).collect();
        let _ = std::fs::remove_dir_all(dir);
        let out_class = cache.join("gen-out").join(dir.strip_prefix(cache.join("gen")).unwrap_or(dir));
        let t0 = Instant::now();
        let res = worker.request(
            "generate",
            json!({
                "release": ss.release,
                "sources": path_strings(sources.iter().map(|p| p.as_path())),
                "sourcepath": path_strings(sourcepath.iter().map(|p| p.as_path())),
                "classpath": path_strings(classpath.iter().map(|p| p.as_path())),
                "processorpath": path_strings(ss.annotation_processor_path.iter().map(|p| p.as_path())),
                "options": ss.processor_args,
                "outSource": dir,
                "outClass": out_class,
            }),
            Duration::from_secs(900),
        );
        match res {
            Ok(v) => {
                if v["skipped"].as_bool() == Some(true) {
                    rep.skipped += 1;
                } else {
                    rep.ran += 1;
                    let files = java_files(dir);
                    tracing::info!("generated {} files for {} in {:?}", files.len(), ss.display(), t0.elapsed());
                    if let Some(errs) = v["errors"].as_array() {
                        for e in errs.iter().take(3) {
                            tracing::debug!("  {}: {}", e["path"].as_str().unwrap_or(""), e["message"].as_str().unwrap_or(""));
                        }
                    }
                    rep.files.extend(files);
                }
                std::fs::create_dir_all(dir)?;
                std::fs::write(&stamp_file, &stamp)?;
                rep.dirs.push(dir.clone());
            }
            Err(e) => {
                tracing::warn!("annotation processing failed for {}: {e:#}", ss.display());
                rep.errors.push(format!("{}: {e:#}", ss.display()));
            }
        }
    }
    Ok(rep)
}
