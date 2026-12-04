//! The javac diagnostics thread: owns the worker JVM, debounces requests per file,
//! starts the JVM on first use and stops it when idle.

use crate::server::Task;
use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use coffee_crab_analysis::Db;
use coffee_crab_ide::diagnostics::{self, Diag};
use rustc_hash::FxHashMap;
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
