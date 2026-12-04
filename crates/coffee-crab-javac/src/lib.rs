//! Client for the javac worker JVM (`java/CoffeeCrabWorker.java`).

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const WORKER_SOURCE: &str = include_str!("../java/CoffeeCrabWorker.java");

const EXPORTS: &[&str] = &[
    "--add-exports",
    "jdk.compiler/com.sun.tools.javac.api=ALL-UNNAMED",
    "--add-exports",
    "jdk.compiler/com.sun.tools.javac.tree=ALL-UNNAMED",
];

#[derive(Clone, Debug)]
pub struct WorkerConfig {
    pub java_home: PathBuf,
    /// Directory for the compiled worker (shared by all projects).
    pub cache_root: PathBuf,
    pub max_heap: String,
}

pub struct Worker {
    child: Child,
    stdin: ChildStdin,
    responses: mpsc::Receiver<Value>,
    next_id: u64,
    pub last_used: Instant,
}

/// Compiles the embedded worker source once per (source hash, JDK).
fn ensure_compiled(cfg: &WorkerConfig) -> Result<PathBuf> {
    let h = xxhash_rust::xxh3::xxh3_64(format!("{}{}", WORKER_SOURCE, cfg.java_home.display()).as_bytes());
    let dir = cfg.cache_root.join(format!("worker-{h:016x}"));
    if dir.join("CoffeeCrabWorker.class").is_file() {
        return Ok(dir);
    }
    let tmp = cfg.cache_root.join(format!("worker-{h:016x}.tmp{}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    let src = tmp.join("CoffeeCrabWorker.java");
    std::fs::write(&src, WORKER_SOURCE)?;
    let javac = cfg.java_home.join("bin/javac");
    let out = Command::new(&javac)
        .args(EXPORTS)
        .arg("-nowarn")
        .arg("-d")
        .arg(&tmp)
        .arg(&src)
        .output()
        .with_context(|| format!("run {}", javac.display()))?;
    if !out.status.success() {
        bail!("compiling javac worker failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(e) = std::fs::rename(&tmp, &dir) {
        // another process compiled it at the same time
        let _ = std::fs::remove_dir_all(&tmp);
        if !dir.join("CoffeeCrabWorker.class").is_file() {
            return Err(e.into());
        }
    }
    Ok(dir)
}

impl Worker {
    pub fn start(cfg: &WorkerConfig) -> Result<Worker> {
        let dir = ensure_compiled(cfg)?;
        let java = cfg.java_home.join("bin/java");
        let mut child = Command::new(&java)
            .arg("-XX:+UseSerialGC")
            .arg(format!("-Xmx{}", cfg.max_heap))
            .arg("-Xss8m")
            .args(EXPORTS)
            .arg("-cp")
            .arg(&dir)
            .arg("CoffeeCrabWorker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("start {}", java.display()))?;
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name("javac-worker-out".into()).spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                match serde_json::from_str::<Value>(&line) {
                    Ok(v) => {
                        if tx.send(v).is_err() {
                            break;
                        }
                    }
                    Err(e) => tracing::warn!("bad worker output: {e}: {line:.200}"),
                }
            }
        })?;
        std::thread::Builder::new().name("javac-worker-err".into()).spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                tracing::debug!("javac worker: {line}");
            }
        })?;
        let mut w = Worker { child, stdin, responses: rx, next_id: 1, last_used: Instant::now() };
        w.request("ping", json!({}), Duration::from_secs(60))?;
        Ok(w)
    }

    pub fn request(&mut self, method: &str, mut params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        params["id"] = json!(id);
        params["method"] = json!(method);
        let mut line = serde_json::to_string(&params)?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).context("write to javac worker")?;
        self.stdin.flush()?;
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let v = self.responses.recv_timeout(left).map_err(|_| anyhow::anyhow!("javac worker: no response to {method}"))?;
            if v["id"] != json!(id) {
                continue;
            }
            self.last_used = Instant::now();
            if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
                bail!("javac worker {method} failed: {e}");
            }
            return Ok(v["result"].clone());
        }
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn shutdown(mut self) {
        let _ = self.stdin.write_all(b"{\"id\":0,\"method\":\"shutdown\"}\n");
        let _ = self.stdin.flush();
        std::thread::sleep(Duration::from_millis(50));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn path_strings<'a>(it: impl IntoIterator<Item = &'a Path>) -> Vec<String> {
    it.into_iter().map(|p| p.to_string_lossy().into_owned()).collect()
}
