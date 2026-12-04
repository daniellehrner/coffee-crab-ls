//! Opening a workspace: project model, JDK, libraries, initial index.

use anyhow::Result;
use coffee_crab_analysis::Db;
use coffee_crab_classfile::Jdk;
use coffee_crab_project::{GradleOptions, ProjectModel};
use std::path::Path;
use std::time::Instant;

#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    pub java_home: Option<std::path::PathBuf>,
    pub gradle: GradleOptions,
    /// Never run Gradle (use the cache or the fallback layout).
    pub no_import: bool,
}

pub fn load_model(root: &Path, opts: &OpenOptions) -> ProjectModel {
    let mut m = load_model_raw(root, opts);
    if !m.fallback {
        m.add_cache_generated_roots(&coffee_crab_project::cache_dir(root));
    }
    m
}

fn load_model_raw(root: &Path, opts: &OpenOptions) -> ProjectModel {
    if opts.no_import {
        return coffee_crab_project::load_cached(root).unwrap_or_else(|| coffee_crab_project::fallback_model(root));
    }
    if coffee_crab_project::is_gradle_project(root) {
        match coffee_crab_project::load_or_import_gradle(root, &opts.gradle, false) {
            Ok(m) => return m,
            Err(e) => tracing::error!("gradle import failed, using fallback layout: {e:#}"),
        }
    }
    coffee_crab_project::fallback_model(root)
}

/// Worker configuration for a database (the project's JDK).
pub fn worker_config(db: &Db, max_heap: &str) -> Option<coffee_crab_javac::WorkerConfig> {
    let jdk = db.jdk.as_ref()?;
    let cache_root = coffee_crab_project::cache_dir(&db.model.root).parent()?.to_path_buf();
    Some(coffee_crab_javac::WorkerConfig { java_home: jdk.home.clone(), cache_root, max_heap: max_heap.to_string() })
}

pub fn find_jdk(model: &ProjectModel, opts: &OpenOptions) -> Option<Jdk> {
    opts.java_home
        .as_deref()
        .and_then(|h| Jdk::from_home(h).ok())
        .or_else(|| model.java_home().and_then(|h| Jdk::from_home(h).ok()))
        .or_else(Jdk::discover)
}

/// Builds the database for a model and indexes all sources.
pub fn open_db(model: ProjectModel, opts: &OpenOptions) -> Db {
    let t0 = Instant::now();
    let jdk = find_jdk(&model, opts);
    let db = Db::new(model, jdk);
    let t1 = Instant::now();
    let n = db.index_all();
    tracing::info!("libraries loaded in {:?}; indexed {n} files in {:?}", t1 - t0, t1.elapsed());
    db
}

pub fn open(root: &Path, opts: &OpenOptions) -> Result<Db> {
    let model = load_model(root, opts);
    Ok(open_db(model, opts))
}
