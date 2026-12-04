//! The javac diagnostics thread: owns the worker JVM, debounces requests per file,
//! starts the JVM on first use and stops it when idle.
//!
//! A second thread, with its own JVM, compiles the source sets that checked files read
//! into class files in the cache (see `coffee_crab_ide::classes`), so that later checks
//! read the rest of the project from class files instead of sources. It runs only while
//! there is something to compile.

use crate::server::Task;
use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use coffee_crab_analysis::Db;
use coffee_crab_ide::classes;
use coffee_crab_ide::diagnostics::{self, Diag};
use coffee_crab_project::{ProjectModel, SourceSetId};
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Job {
    pub db: Arc<Db>,
    pub path: PathBuf,
    pub version: i32,
    pub text: Arc<str>,
    /// Other open documents (compiled from memory when on the file's sourcepath).
    pub open: Vec<(PathBuf, Arc<str>)>,
    pub due: Instant,
}

pub enum Msg {
    Check(Job),
    /// The document was closed: drop pending work.
    Forget(PathBuf),
}

#[derive(Clone)]
pub struct Settings {
    pub max_heap: String,
    pub idle: Duration,
}

pub struct JavacResult {
    pub path: PathBuf,
    pub version: i32,
    pub diags: Vec<Diag>,
}

pub fn spawn(settings: Settings, tasks: Sender<Task>) -> Sender<Msg> {
    let (tx, rx) = unbounded();
    std::thread::Builder::new()
        .name("coffee-crab-javac".into())
        .spawn(move || run(rx, settings, tasks))
        .expect("spawn javac thread");
    tx
}

fn run(rx: Receiver<Msg>, settings: Settings, tasks: Sender<Task>) {
    let builder = spawn_builder(settings.clone());
    let mut pending: FxHashMap<PathBuf, Job> = FxHashMap::default();
    let mut worker: Option<coffee_crab_javac::Worker> = None;
    let mut start_failed = false;
    loop {
        let next = pending.values().map(|j| j.due).min();
        let msg = match (next, &worker) {
            (Some(due), _) => rx.recv_deadline(due),
            (None, Some(w)) => rx.recv_deadline(w.last_used + settings.idle),
            (None, None) => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match msg {
            Ok(Msg::Check(job)) => {
                pending.insert(job.path.clone(), job);
            }
            Ok(Msg::Forget(p)) => {
                pending.remove(&p);
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                if pending.is_empty()
                    && let Some(w) = worker.take()
                {
                    tracing::info!("javac worker idle: stopping it");
                    w.shutdown();
                }
            }
        }
        // more requests may be queued: take them before running anything
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Check(job) => {
                    pending.insert(job.path.clone(), job);
                }
                Msg::Forget(p) => {
                    pending.remove(&p);
                }
            }
        }
        let now = Instant::now();
        let Some(path) = pending.iter().filter(|(_, j)| j.due <= now).min_by_key(|(_, j)| j.due).map(|(p, _)| p.clone()) else { continue };
        let job = pending.remove(&path).unwrap();
        let Some(params) = diagnostics::javac_request(&job.db, &job.path, &job.text, &job.open) else { continue };
        if let Some((id, _)) = job.db.model.owner(&job.path) {
            let _ = builder.send(Want { db: job.db.clone(), id });
        }
        if worker.as_mut().is_some_and(|w| !w.is_alive()) {
            tracing::warn!("javac worker exited: restarting it");
            worker = None;
        }
        if worker.is_none() {
            if start_failed {
                continue;
            }
            let Some(cfg) = coffee_crab_ide::workspace::worker_config(&job.db, &settings.max_heap) else {
                start_failed = true;
                let _ = tasks.send(Task::JavacFailed("no JDK found to run javac".into()));
                continue;
            };
            let t0 = Instant::now();
            match coffee_crab_javac::Worker::start(&cfg) {
                Ok(w) => {
                    tracing::info!("javac worker started in {:?}", t0.elapsed());
                    worker = Some(w);
                }
                Err(e) => {
                    start_failed = true;
                    let _ = tasks.send(Task::JavacFailed(format!("{e:#}")));
                    continue;
                }
            }
        }
        let w = worker.as_mut().unwrap();
        let t0 = Instant::now();
        match w.request("diagnose", params, Duration::from_secs(300)) {
            Ok(res) => {
                let diags = diagnostics::parse_javac(&res, &job.text);
                tracing::debug!("javac: {} diagnostics for {} in {:?}", diags.len(), job.path.display(), t0.elapsed());
                let _ = tasks.send(Task::Javac(JavacResult { path: job.path, version: job.version, diags }));
            }
            Err(e) => {
                tracing::warn!("javac diagnose failed for {}: {e:#}", job.path.display());
                // a hung or dead JVM is replaced on the next request
                if !w.is_alive() || format!("{e}").contains("no response") {
                    worker = None;
                }
            }
        }
    }
    if let Some(w) = worker {
        w.shutdown();
    }
}

/// Keep the class files of a source set and its dependencies current.
struct Want {
    db: Arc<Db>,
    id: SourceSetId,
}

/// How long a source set counts as current after it was checked or compiled.
const RECHECK: Duration = Duration::from_secs(60);

struct Build {
    db: Arc<Db>,
    id: SourceSetId,
    dir: PathBuf,
}

fn spawn_builder(settings: Settings) -> Sender<Want> {
    let (tx, rx) = unbounded();
    std::thread::Builder::new()
        .name("coffee-crab-build".into())
        .spawn(move || run_builder(rx, settings))
        .expect("spawn class build thread");
    tx
}

fn run_builder(rx: Receiver<Want>, settings: Settings) {
    let mut checked: FxHashMap<PathBuf, Instant> = FxHashMap::default();
    let mut failed: FxHashSet<PathBuf> = FxHashSet::default();
    let mut queue: VecDeque<Build> = VecDeque::new();
    let mut worker: Option<coffee_crab_javac::Worker> = None;
    let mut start_failed = false;
    loop {
        if queue.is_empty() {
            if let Some(w) = worker.take() {
                tracing::info!("class files compiled: stopping the build JVM");
                w.shutdown();
            }
            match rx.recv() {
                Ok(w) => want(w, &mut checked, &failed, &mut queue),
                Err(_) => break,
            }
        }
        while let Ok(w) = rx.try_recv() {
            want(w, &mut checked, &failed, &mut queue);
        }
        let Some(b) = queue.pop_front() else { continue };
        if worker.as_mut().is_some_and(|w| !w.is_alive()) {
            worker = None;
        }
        if worker.is_none() {
            if start_failed {
                continue;
            }
            let Some(cfg) = coffee_crab_ide::workspace::worker_config(&b.db, &settings.max_heap) else {
                start_failed = true;
                continue;
            };
            match coffee_crab_javac::Worker::start(&cfg) {
                Ok(w) => worker = Some(w),
                Err(e) => {
                    tracing::warn!("cannot start the build JVM: {e:#}");
                    start_failed = true;
                    continue;
                }
            }
        }
        let w = worker.as_mut().unwrap();
        let model = &b.db.model;
        let name = model.source_set(b.id).display();
        let cache = coffee_crab_project::cache_dir(&model.root);
        match classes::build(model, w, &cache, b.id) {
            Ok(rep) => {
                tracing::info!("compiled {name}: {} files, {} classes in {} ms", rep.files, rep.classes, rep.millis);
                for e in rep.errors.iter().take(3) {
                    tracing::debug!("  {e}");
                }
            }
            Err(e) => {
                tracing::warn!("compiling {name} failed: {e:#}");
                failed.insert(b.dir.clone());
                if !w.is_alive() || format!("{e}").contains("no response") {
                    worker = None;
                }
            }
        }
        checked.insert(b.dir, Instant::now());
    }
    if let Some(w) = worker {
        w.shutdown();
    }
}

/// Queues the source sets of a request whose class files are missing or out of date,
/// upstream first.
fn want(w: Want, checked: &mut FxHashMap<PathBuf, Instant>, failed: &FxHashSet<PathBuf>, queue: &mut VecDeque<Build>) {
    let model = &w.db.model;
    let cache = coffee_crab_project::cache_dir(&model.root);
    for id in classes::closure(model, w.id) {
        let dir = ProjectModel::cache_classes_dir(&cache, model.source_set(id));
        if failed.contains(&dir) || queue.iter().any(|b| b.dir == dir) || checked.get(&dir).is_some_and(|t| t.elapsed() < RECHECK) {
            continue;
        }
        checked.insert(dir.clone(), Instant::now());
        if classes::needs_build(model, &cache, id) {
            queue.push_back(Build { db: w.db.clone(), id, dir });
        }
    }
}
