//! LSP main loop.
//!
//! The main thread owns the open documents and applies notifications in order. The
//! workspace (project model, index, annotation processing) loads on a background
//! thread; requests then run on a thread pool against the shared database and are
//! answered through the task channel.

use crate::convert::{path_to_uri, uri_to_path, Encoding};
use crate::handlers::{self, Snap};
use crate::javac;
use crate::vfs::{Document, Edit, Vfs};
use anyhow::Result;
use crossbeam_channel::{select, unbounded, Receiver, Sender};
use coffee_crab_analysis::Db;
use coffee_crab_ide::diagnostics::{self as diag, Diag, Severity};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::Notification as _;
use lsp_types::request::Request as _;
use lsp_types::*;
use rustc_hash::FxHashMap;
use serde_json::Value;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Messages from background work back to the main loop.
pub enum Task {
    Respond(Response),
    /// The workspace finished loading (or reloading).
    DbReady(Arc<Db>),
    /// Background loading ended (annotation processing included).
    LoadDone,
    /// The Rust diagnostics layer for a document version.
    Semantic { path: PathBuf, version: i32, diags: Vec<Diag> },
    /// javac's diagnostics for a document version.
    Javac(javac::JavacResult),
    /// The javac worker cannot run.
    JavacFailed(String),
    /// Files changed on disk were re-indexed.
    FilesChanged,
}

/// How long javac waits after the last edit.
const JAVAC_DEBOUNCE: Duration = Duration::from_millis(750);

/// The diagnostic layers of an open document. Layers computed for an older version are
/// kept, moved through the edits since, until the new results arrive.
#[derive(Default)]
struct DiagState {
    version: i32,
    syntax: Vec<Diag>,
    semantic: Vec<Diag>,
    javac: Vec<Diag>,
    javac_fresh: bool,
}

/// javac codes of syntax errors (tree-sitter reports those for the current text).
fn is_parse_error(d: &Diag) -> bool {
    d.code.as_deref().is_some_and(|c| {
        ["compiler.err.expected", "compiler.err.illegal.start", "compiler.err.premature.eof", "compiler.err.not.stmt", "compiler.err.orphaned", "compiler.err.else.without.if"]
            .iter()
            .any(|p| c.starts_with(p))
    })
}

fn shift(diags: &mut Vec<Diag>, edits: &[Edit]) {
    diags.retain_mut(|d| {
        let (mut s, mut e) = (d.range.start, d.range.end);
        for ed in edits {
            match ed.map(s, e) {
                Some((a, b)) => (s, e) = (a, b),
                None => return false,
            }
        }
        d.range = coffee_crab_syntax::TextRange::new(s, e);
        true
    });
}

/// Settings from `initializationOptions` / `workspace/didChangeConfiguration`.
#[derive(Clone, Debug)]
pub struct Config {
    pub java_home: Option<PathBuf>,
    pub gradle_use_daemon: Option<bool>,
    pub gradle_extra_args: Vec<String>,
    pub javac_enabled: bool,
    pub javac_max_heap: String,
    pub javac_idle_minutes: u64,
    pub unused_imports: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            java_home: None,
            gradle_use_daemon: Some(false),
            gradle_extra_args: vec![],
            javac_enabled: true,
            javac_max_heap: "1g".into(),
            javac_idle_minutes: 10,
            unused_imports: true,
        }
    }
}

impl Config {
    fn update(&mut self, v: &Value) {
        let v = v.get("coffeeCrab").unwrap_or(v);
        if let Some(h) = v.pointer("/java/home").and_then(Value::as_str) {
            self.java_home = Some(PathBuf::from(h));
        }
        if let Some(b) = v.pointer("/gradle/useDaemon").and_then(Value::as_bool) {
            self.gradle_use_daemon = Some(b);
        }
        if let Some(a) = v.pointer("/gradle/extraArgs").and_then(Value::as_array) {
            self.gradle_extra_args = a.iter().filter_map(|x| x.as_str().map(String::from)).collect();
        }
        if let Some(b) = v.pointer("/javac/enabled").and_then(Value::as_bool) {
            self.javac_enabled = b;
        }
        if let Some(h) = v.pointer("/javac/maxHeap").and_then(Value::as_str) {
            self.javac_max_heap = h.to_string();
        }
        if let Some(m) = v.pointer("/javac/idleTimeoutMinutes").and_then(Value::as_u64) {
            self.javac_idle_minutes = m;
        }
        if let Some(b) = v.pointer("/diagnostics/unusedImports").and_then(Value::as_bool) {
            self.unused_imports = b;
        }
    }
}

#[derive(Default)]
struct ClientCaps {
    progress: bool,
    watch_dynamic: bool,
    link_support: bool,
}

pub struct Server {
    sender: Sender<Message>,
    task_tx: Sender<Task>,
    task_rx: Receiver<Task>,
    enc: Encoding,
    vfs: Vfs,
    root: Option<PathBuf>,
    db: Option<Arc<Db>>,
    loading: bool,
    reload_pending: bool,
    pool: Arc<rayon::ThreadPool>,
    /// Background re-indexing, kept off the request pool.
    bg_pool: Arc<rayon::ThreadPool>,
    inflight: FxHashMap<RequestId, Arc<AtomicBool>>,
    config: Config,
    caps: ClientCaps,
    shutdown_requested: bool,
    next_id: i32,
    diags: FxHashMap<PathBuf, DiagState>,
    javac: Option<crossbeam_channel::Sender<javac::Msg>>,
    javac_failed: bool,
}

pub fn run_stdio() -> Result<()> {
    let (conn, io) = Connection::stdio();
    run(conn)?;
    io.join()?;
    Ok(())
}

pub fn run(conn: Connection) -> Result<()> {
    let (id, params) = conn.initialize_start()?;
    let init: InitializeParams = serde_json::from_value(params)?;
    let enc = if init
        .capabilities
        .general
        .as_ref()
        .and_then(|g| g.position_encodings.as_ref())
        .is_some_and(|e| e.contains(&PositionEncodingKind::UTF8))
    {
        Encoding::Utf8
    } else {
        Encoding::Utf16
    };
    #[allow(deprecated)]
    let root = init
        .workspace_folders
        .as_ref()
        .and_then(|f| f.first())
        .and_then(|f| uri_to_path(&f.uri))
        .or_else(|| init.root_uri.as_ref().and_then(uri_to_path))
        .map(|p| p.canonicalize().unwrap_or(p));
    let caps = ClientCaps {
        progress: init.capabilities.window.as_ref().and_then(|w| w.work_done_progress).unwrap_or(false),
        watch_dynamic: init
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.did_change_watched_files.as_ref())
            .and_then(|d| d.dynamic_registration)
            .unwrap_or(false),
        link_support: init
            .capabilities
            .text_document
            .as_ref()
            .and_then(|t| t.definition.as_ref())
            .and_then(|d| d.link_support)
            .unwrap_or(false),
    };
    let mut config = Config::default();
    if let Some(o) = &init.initialization_options {
        config.update(o);
    }
    let mut server_caps = serde_json::to_value(capabilities(enc))?;
    // not modelled by lsp-types
    server_caps["typeHierarchyProvider"] = Value::Bool(true);
    let result = serde_json::json!({
        "capabilities": server_caps,
        "serverInfo": { "name": "coffee-crab-ls", "version": env!("CARGO_PKG_VERSION") }
    });
    conn.initialize_finish(id, result)?;
    tracing::info!(?root, ?enc, "initialized");
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 16);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(64 << 20)
        .thread_name(|i| format!("crab-req-{i}"))
        .build()?;
    let bg_pool = rayon::ThreadPoolBuilder::new()
        .num_threads((threads / 4).clamp(1, 4))
        .stack_size(16 << 20)
        .thread_name(|i| format!("crab-bg-{i}"))
        .build()?;
    let (task_tx, task_rx) = unbounded();
    let mut server = Server {
        sender: conn.sender.clone(),
        task_tx,
        task_rx,
        enc,
        vfs: Vfs::default(),
        root,
        db: None,
        loading: false,
        reload_pending: false,
        pool: Arc::new(pool),
        bg_pool: Arc::new(bg_pool),
        inflight: FxHashMap::default(),
        config,
        caps,
        shutdown_requested: false,
        next_id: 0,
        diags: FxHashMap::default(),
        javac: None,
        javac_failed: false,
    };
    server.main_loop(&conn)
}

fn capabilities(enc: Encoding) -> ServerCapabilities {
    ServerCapabilities {
        position_encoding: Some(match enc {
            Encoding::Utf8 => PositionEncodingKind::UTF8,
            Encoding::Utf16 => PositionEncodingKind::UTF16,
        }),
        text_document_sync: Some(TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
            open_close: Some(true),
            change: Some(TextDocumentSyncKind::INCREMENTAL),
            save: Some(TextDocumentSyncSaveOptions::Supported(true)),
            ..Default::default()
        })),
        document_symbol_provider: Some(OneOf::Left(true)),
        definition_provider: Some(OneOf::Left(true)),
        declaration_provider: Some(DeclarationCapability::Simple(true)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        references_provider: Some(OneOf::Left(true)),
        implementation_provider: Some(ImplementationProviderCapability::Simple(true)),
        workspace_symbol_provider: Some(OneOf::Left(true)),
        call_hierarchy_provider: Some(CallHierarchyServerCapability::Simple(true)),
        ..Default::default()
    }
}

impl Server {
    fn main_loop(&mut self, conn: &Connection) -> Result<()> {
        self.start_loading();
        loop {
            select! {
                recv(conn.receiver) -> msg => {
                    let Ok(msg) = msg else { return Ok(()) };
                    match msg {
                        Message::Request(req) => {
                            if req.method == request::Shutdown::METHOD {
                                self.shutdown_requested = true;
                                self.respond(Response::new_ok(req.id, ()));
                                continue;
                            }
                            if self.shutdown_requested {
                                self.respond(Response::new_err(req.id, ErrorCode::InvalidRequest as i32, "shutdown requested".into()));
                                continue;
                            }
                            self.on_request(req);
                        }
                        Message::Notification(n) => {
                            if n.method == notification::Exit::METHOD {
                                return Ok(());
                            }
                            if let Err(e) = self.on_notification(n) {
                                tracing::warn!("notification failed: {e:#}");
                            }
                        }
                        Message::Response(_) => {}
                    }
                }
                recv(self.task_rx) -> task => {
                    match task? {
                        Task::Respond(r) => {
                            if self.inflight.remove(&r.id).is_some() {
                                self.respond(r);
                            }
                        }
                        Task::DbReady(db) => self.on_db_ready(db),
                        Task::LoadDone => {
                            self.loading = false;
                            if std::mem::take(&mut self.reload_pending) {
                                self.start_loading();
                            } else {
                                // generated sources are in place: check every open file
                                self.recheck_open_docs(Duration::ZERO);
                            }
                        }
                        Task::Semantic { path, version, diags } => {
                            if let Some(st) = self.diags.get_mut(&path).filter(|st| st.version == version) {
                                st.semantic = diags;
                                self.publish(&path);
                            }
                        }
                        Task::Javac(r) => {
                            if let Some(st) = self.diags.get_mut(&r.path).filter(|st| st.version == r.version) {
                                st.javac = r.diags;
                                st.javac_fresh = true;
                                self.publish(&r.path);
                            }
                        }
                        Task::FilesChanged => self.recheck_open_docs(JAVAC_DEBOUNCE),
                        Task::JavacFailed(e) => {
                            if !std::mem::replace(&mut self.javac_failed, true) {
                                tracing::error!("javac worker: {e}");
                                show_message(&self.sender, MessageType::WARNING, format!("coffee-crab-ls: javac diagnostics are unavailable: {e}"));
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn respond(&self, r: Response) {
        let _ = self.sender.send(Message::Response(r));
    }

    pub fn notify<N: notification::Notification>(&self, params: N::Params) {
        let _ = self.sender.send(Message::Notification(Notification::new(N::METHOD.to_string(), params)));
    }

    fn send_request<R: request::Request>(&mut self, params: R::Params) {
        self.next_id += 1;
        let id = RequestId::from(format!("coffee-crab-{}", self.next_id));
        let _ = self.sender.send(Message::Request(Request::new(id, R::METHOD.to_string(), params)));
    }

    // ------------------------------------------------------------------ loading

    fn start_loading(&mut self) {
        let Some(root) = self.root.clone() else { return };
        if self.loading {
            self.reload_pending = true;
            return;
        }
        self.loading = true;
        let progress = Progress::new(self.sender.clone(), self.caps.progress, &mut self.next_id);
        let cfg = self.config.clone();
        let tx = self.task_tx.clone();
        let sender = self.sender.clone();
        std::thread::Builder::new()
            .name("crab-load".into())
            .stack_size(64 << 20)
            .spawn(move || {
                let r = std::panic::catch_unwind(AssertUnwindSafe(|| load_workspace(&root, &cfg, &progress, &tx, &sender)));
                if let Err(e) = r.map_err(|_| anyhow::anyhow!("panic")).and_then(|x| x) {
                    tracing::error!("loading the workspace failed: {e:#}");
                    show_message(&sender, MessageType::ERROR, format!("coffee-crab-ls: loading the workspace failed: {e:#}"));
                }
                progress.end("ready");
                let _ = tx.send(Task::LoadDone);
            })
            .expect("spawn loader");
        if self.caps.watch_dynamic {
            self.register_watchers();
        }
    }

    fn on_db_ready(&mut self, db: Arc<Db>) {
        for doc in self.vfs.docs() {
            db.set_overlay(&doc.path, overlay(&doc));
        }
        self.db = Some(db);
        for doc in self.vfs.docs() {
            self.run_semantic(&doc);
        }
    }

    fn register_watchers(&mut self) {
        let globs = ["**/*.java", "**/*.gradle", "**/*.gradle.kts", "**/gradle.properties", "**/libs.versions.toml"];
        let watchers: Vec<FileSystemWatcher> =
            globs.iter().map(|g| FileSystemWatcher { glob_pattern: GlobPattern::String(g.to_string()), kind: None }).collect();
        let opts = DidChangeWatchedFilesRegistrationOptions { watchers };
        let reg = Registration {
            id: "coffee-crab-watch".into(),
            method: notification::DidChangeWatchedFiles::METHOD.into(),
            register_options: Some(serde_json::to_value(opts).unwrap()),
        };
        self.send_request::<request::RegisterCapability>(RegistrationParams { registrations: vec![reg] });
        self.caps.watch_dynamic = false; // once
    }

    // ------------------------------------------------------------------ requests

    fn on_request(&mut self, req: Request) {
        use lsp_types::request::*;
        let id = req.id.clone();
        match req.method.as_str() {
            DocumentSymbolRequest::METHOD => {
                let r = self.handle_sync::<DocumentSymbolRequest>(req, handlers::document_symbol);
                match r {
                    Ok(v) => self.respond(Response::new_ok(id, v)),
                    Err(e) => self.respond(Response::new_err(id, e.code, e.message)),
                }
            }
            GotoDefinition::METHOD => self.spawn::<GotoDefinition>(req, handlers::definition),
            GotoDeclaration::METHOD => self.spawn::<GotoDeclaration>(req, handlers::declaration),
            HoverRequest::METHOD => self.spawn::<HoverRequest>(req, handlers::hover),
            References::METHOD => self.spawn::<References>(req, handlers::references),
            GotoImplementation::METHOD => self.spawn::<GotoImplementation>(req, handlers::implementation),
            WorkspaceSymbolRequest::METHOD => self.spawn::<WorkspaceSymbolRequest>(req, handlers::workspace_symbol),
            TypeHierarchyPrepare::METHOD => self.spawn::<TypeHierarchyPrepare>(req, handlers::type_hierarchy_prepare),
            TypeHierarchySupertypes::METHOD => self.spawn::<TypeHierarchySupertypes>(req, handlers::type_hierarchy_supertypes),
            TypeHierarchySubtypes::METHOD => self.spawn::<TypeHierarchySubtypes>(req, handlers::type_hierarchy_subtypes),
            CallHierarchyPrepare::METHOD => self.spawn::<CallHierarchyPrepare>(req, handlers::call_hierarchy_prepare),
            CallHierarchyIncomingCalls::METHOD => self.spawn::<CallHierarchyIncomingCalls>(req, handlers::call_hierarchy_incoming),
            CallHierarchyOutgoingCalls::METHOD => self.spawn::<CallHierarchyOutgoingCalls>(req, handlers::call_hierarchy_outgoing),
            _ => self.respond(Response::new_err(id, ErrorCode::MethodNotFound as i32, format!("unhandled method {}", req.method))),
        }
    }

    fn handle_sync<R: request::Request>(
        &mut self,
        req: Request,
        f: fn(&mut Server, R::Params) -> Result<R::Result>,
    ) -> Result<Value, ResponseError> {
        let params: R::Params = serde_json::from_value(req.params).map_err(|e| ResponseError::invalid_params(e.to_string()))?;
        let res = f(self, params).map_err(|e| ResponseError::internal(format!("{e:#}")))?;
        Ok(serde_json::to_value(res).unwrap())
    }

    /// Runs a request on the pool against the current database.
    fn spawn<R>(&mut self, req: Request, f: fn(&Snap, R::Params) -> Result<R::Result>)
    where
        R: request::Request,
        R::Params: Send + 'static,
    {
        let id = req.id.clone();
        let params: R::Params = match serde_json::from_value(req.params) {
            Ok(p) => p,
            Err(e) => return self.respond(Response::new_err(id, ErrorCode::InvalidParams as i32, e.to_string())),
        };
        let Some(db) = self.db.clone() else {
            // still loading: nothing to navigate yet
            return self.respond(Response::new_ok(id, Value::Null));
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.inflight.insert(id.clone(), cancel.clone());
        let snap = Snap::new(db, self.vfs.snapshot(), self.enc, cancel.clone(), self.root.clone(), self.caps.link_support);
        let tx = self.task_tx.clone();
        let method = req.method;
        self.pool.spawn(move || {
            let t0 = Instant::now();
            let r = std::panic::catch_unwind(AssertUnwindSafe(|| f(&snap, params)));
            let resp = if cancel.load(Ordering::Relaxed) {
                Response::new_err(id, ErrorCode::RequestCanceled as i32, "cancelled".into())
            } else {
                match r {
                    Ok(Ok(v)) => Response::new_ok(id, v),
                    Ok(Err(e)) => Response::new_err(id, ErrorCode::InternalError as i32, format!("{e:#}")),
                    Err(p) => {
                        let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
                        tracing::error!("{method} panicked: {msg}");
                        Response::new_err(id, ErrorCode::InternalError as i32, format!("internal error: {msg}"))
                    }
                }
            };
            tracing::debug!("{method} in {:?}", t0.elapsed());
            let _ = tx.send(Task::Respond(resp));
        });
    }

    // ------------------------------------------------------------------ notifications

    fn on_notification(&mut self, n: Notification) -> Result<()> {
        match n.method.as_str() {
            notification::DidOpenTextDocument::METHOD => {
                let p: DidOpenTextDocumentParams = serde_json::from_value(n.params)?;
                let Some(path) = uri_to_path(&p.text_document.uri) else { return Ok(()) };
                let doc = Document::new(path, p.text_document.version, p.text_document.text);
                let doc = self.vfs.open(doc);
                if let Some(db) = &self.db {
                    db.set_overlay(&doc.path, overlay(&doc));
                }
                self.diags.remove(&doc.path);
                self.on_doc_changed(&doc, &[], Duration::ZERO);
            }
            notification::DidChangeTextDocument::METHOD => {
                let p: DidChangeTextDocumentParams = serde_json::from_value(n.params)?;
                let Some(path) = uri_to_path(&p.text_document.uri) else { return Ok(()) };
                if let Some((doc, edits)) = self.vfs.update(&path, p.text_document.version, p.content_changes, self.enc) {
                    if let Some(db) = &self.db {
                        db.set_overlay(&doc.path, overlay(&doc));
                    }
                    self.on_doc_changed(&doc, &edits, JAVAC_DEBOUNCE);
                }
            }
            notification::DidCloseTextDocument::METHOD => {
                let p: DidCloseTextDocumentParams = serde_json::from_value(n.params)?;
                if let Some(path) = uri_to_path(&p.text_document.uri) {
                    self.vfs.close(&path);
                    if let Some(db) = &self.db {
                        db.remove_overlay(&path);
                    }
                    self.diags.remove(&path);
                    if let Some(j) = &self.javac {
                        let _ = j.send(javac::Msg::Forget(path));
                    }
                }
                self.notify::<notification::PublishDiagnostics>(PublishDiagnosticsParams::new(p.text_document.uri, vec![], None));
            }
            notification::DidSaveTextDocument::METHOD => {
                let p: DidSaveTextDocumentParams = serde_json::from_value(n.params)?;
                if let Some(doc) = uri_to_path(&p.text_document.uri).and_then(|p| self.vfs.get(&p)) {
                    self.run_javac(&doc, Duration::ZERO);
                }
            }
            notification::DidChangeWatchedFiles::METHOD => {
                let p: DidChangeWatchedFilesParams = serde_json::from_value(n.params)?;
                self.on_watched_files(p.changes);
            }
            notification::DidChangeConfiguration::METHOD => {
                let p: DidChangeConfigurationParams = serde_json::from_value(n.params)?;
                self.config.update(&p.settings);
                if !self.config.javac_enabled {
                    self.javac = None; // the thread stops its worker and exits
                }
            }
            notification::Cancel::METHOD => {
                let p: CancelParams = serde_json::from_value(n.params)?;
                let id: RequestId = match p.id {
                    NumberOrString::Number(n) => n.into(),
                    NumberOrString::String(s) => s.into(),
                };
                if let Some(c) = self.inflight.get(&id) {
                    c.store(true, Ordering::Relaxed);
                }
            }
            notification::Initialized::METHOD | notification::SetTrace::METHOD => {}
            _ => tracing::debug!("unhandled notification {}", n.method),
        }
        Ok(())
    }

    fn on_watched_files(&mut self, changes: Vec<FileEvent>) {
        let mut build_changed = false;
        let mut java: Vec<(PathBuf, bool)> = Vec::new();
        for ch in changes {
            let Some(path) = uri_to_path(&ch.uri) else { continue };
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with(".gradle") || name.ends_with(".gradle.kts") || name == "gradle.properties" || name == "libs.versions.toml" {
                build_changed = true;
                continue;
            }
            if !name.ends_with(".java") || self.vfs.get(&path).is_some() {
                continue; // open documents are tracked through the overlays
            }
            java.push((path, ch.typ == FileChangeType::DELETED));
        }
        if build_changed {
            tracing::info!("build files changed: reloading the project model");
            self.start_loading();
        }
        let Some(db) = self.db.clone() else { return };
        java.retain(|(p, _)| !p.starts_with(&db.mirror_dir));
        if java.is_empty() {
            return;
        }
        // a branch switch changes hundreds of files: re-index them off the main thread
        let tx = self.task_tx.clone();
        self.bg_pool.spawn(move || {
            use rayon::prelude::*;
            let t0 = Instant::now();
            java.par_iter().for_each(|(path, deleted)| {
                if *deleted {
                    db.remove_file(path);
                } else if db.file_id(path).is_some() || db.model.owner(path).is_some() {
                    match std::fs::read_to_string(path) {
                        Ok(text) => {
                            db.update_file(path, &text, None);
                        }
                        Err(_) => db.remove_file(path),
                    }
                }
            });
            tracing::info!("re-indexed {} changed files in {:?}", java.len(), t0.elapsed());
            let _ = tx.send(Task::FilesChanged);
        });
    }

    // ------------------------------------------------------------------ diagnostics

    /// A document was opened or edited: syntax errors now, the other layers soon.
    fn on_doc_changed(&mut self, doc: &Arc<Document>, edits: &[Edit], javac_delay: Duration) {
        let syntax = coffee_crab_syntax::syntax_errors(&doc.tree, &doc.text)
            .into_iter()
            .map(|e| Diag {
                range: e.range,
                severity: Severity::Error,
                message: e.message,
                code: None,
                source: "coffee-crab",
                unnecessary: false,
                deprecated: false,
            })
            .collect();
        let st = self.diags.entry(doc.path.clone()).or_default();
        st.version = doc.version;
        st.syntax = syntax;
        shift(&mut st.semantic, edits);
        shift(&mut st.javac, edits);
        if !edits.is_empty() {
            st.javac_fresh = false;
        }
        self.publish(&doc.path);
        self.run_semantic(doc);
        self.run_javac(doc, javac_delay);
    }

    fn recheck_open_docs(&mut self, javac_delay: Duration) {
        for doc in self.vfs.docs() {
            self.run_semantic(&doc);
            self.run_javac(&doc, javac_delay);
        }
    }

    fn run_semantic(&self, doc: &Arc<Document>) {
        let Some(db) = self.db.clone() else { return };
        let (path, version) = (doc.path.clone(), doc.version);
        let resolve = !self.loading;
        let unused = self.config.unused_imports;
        let tx = self.task_tx.clone();
        self.pool.spawn(move || {
            let r = std::panic::catch_unwind(AssertUnwindSafe(|| diag::semantic(&db, &path, resolve, unused)));
            match r {
                Ok(diags) => {
                    let _ = tx.send(Task::Semantic { path, version, diags });
                }
                Err(_) => tracing::error!("diagnostics for {} panicked", path.display()),
            }
        });
    }

    /// Schedules javac for a document (replacing a pending run). Not while loading:
    /// generated sources may still be missing.
    fn run_javac(&mut self, doc: &Arc<Document>, delay: Duration) {
        if !self.config.javac_enabled || self.javac_failed || self.loading {
            return;
        }
        let Some(db) = self.db.clone() else { return };
        if db.model.fallback || db.model.owner(&doc.path).is_none() {
            return;
        }
        let tx = self.javac.get_or_insert_with(|| {
            let settings = javac::Settings {
                max_heap: self.config.javac_max_heap.clone(),
                idle: Duration::from_secs(self.config.javac_idle_minutes.max(1) * 60),
            };
            javac::spawn(settings, self.task_tx.clone())
        });
        let open = self.vfs.docs().into_iter().filter(|d| d.path != doc.path).map(|d| (d.path.clone(), d.text.clone())).collect();
        let job = javac::Job { db, path: doc.path.clone(), version: doc.version, text: doc.text.clone(), open, due: Instant::now() + delay };
        let _ = tx.send(javac::Msg::Check(job));
    }

    /// Publishes the merged layers. A javac result for the current text replaces the
    /// syntax and resolution errors; unused-import hints stay.
    fn publish(&self, path: &Path) {
        let (Some(st), Some(doc)) = (self.diags.get(path), self.vfs.get(path)) else { return };
        let mut out: Vec<&Diag> = Vec::new();
        if st.javac_fresh {
            out.extend(&st.javac);
            out.extend(st.semantic.iter().filter(|d| d.is_unused_import()));
        } else {
            out.extend(&st.syntax);
            let javac_errors: rustc_hash::FxHashSet<u32> =
                st.javac.iter().filter(|d| d.severity == Severity::Error).map(|d| d.range.start).collect();
            out.extend(st.semantic.iter().filter(|d| d.is_unused_import() || !javac_errors.contains(&d.range.start)));
            out.extend(st.javac.iter().filter(|d| !is_parse_error(d)));
        }
        let conv = doc.conv(self.enc);
        let diags = out
            .into_iter()
            .map(|d| {
                let mut tags = Vec::new();
                if d.unnecessary {
                    tags.push(DiagnosticTag::UNNECESSARY);
                }
                if d.deprecated {
                    tags.push(DiagnosticTag::DEPRECATED);
                }
                Diagnostic {
                    range: conv.range(d.range),
                    severity: Some(match d.severity {
                        Severity::Error => DiagnosticSeverity::ERROR,
                        Severity::Warning => DiagnosticSeverity::WARNING,
                        Severity::Info => DiagnosticSeverity::INFORMATION,
                        Severity::Hint => DiagnosticSeverity::HINT,
                    }),
                    code: d.code.clone().map(NumberOrString::String),
                    source: Some(d.source.into()),
                    message: d.message.clone(),
                    tags: (!tags.is_empty()).then_some(tags),
                    ..Default::default()
                }
            })
            .collect();
        self.notify::<notification::PublishDiagnostics>(PublishDiagnosticsParams::new(path_to_uri(path), diags, Some(doc.version)));
    }

    pub fn doc(&self, uri: &Uri) -> Result<Arc<Document>> {
        let path = uri_to_path(uri).ok_or_else(|| anyhow::anyhow!("not a file uri: {}", uri.as_str()))?;
        if let Some(d) = self.vfs.get(&path) {
            return Ok(d);
        }
        let text = std::fs::read_to_string(&path)?;
        Ok(Arc::new(Document::new(path, 0, text)))
    }

    pub fn encoding(&self) -> Encoding {
        self.enc
    }
}

fn overlay(doc: &Document) -> coffee_crab_analysis::db::Overlay {
    coffee_crab_analysis::db::Overlay { version: doc.version, text: doc.text.clone(), tree: doc.tree.clone() }
}

fn show_message(sender: &Sender<Message>, typ: MessageType, message: String) {
    let params = ShowMessageParams { typ, message };
    let _ = sender.send(Message::Notification(Notification::new(notification::ShowMessage::METHOD.to_string(), params)));
}

/// Loads the project model, indexes it and runs annotation processing where needed.
fn load_workspace(root: &Path, cfg: &Config, progress: &Progress, tx: &Sender<Task>, sender: &Sender<Message>) -> Result<()> {
    let t0 = Instant::now();
    let opts = coffee_crab_ide::workspace::OpenOptions {
        java_home: cfg.java_home.clone(),
        gradle: coffee_crab_project::GradleOptions { use_daemon: cfg.gradle_use_daemon, extra_args: cfg.gradle_extra_args.clone() },
        no_import: false,
    };
    progress.begin("Loading project model");
    let model = coffee_crab_ide::workspace::load_model(root, &opts);
    if model.fallback {
        show_message(sender, MessageType::WARNING, "coffee-crab-ls: no Gradle model; using the default source layout".into());
    }
    progress.report("Indexing sources");
    let db = Arc::new(coffee_crab_ide::workspace::open_db(model, &opts));
    tracing::info!("workspace ready in {:?}: {} files", t0.elapsed(), db.file_count());
    let _ = tx.send(Task::DbReady(db.clone()));
    if !cfg.javac_enabled || db.model.fallback {
        return Ok(());
    }
    let cache = coffee_crab_project::cache_dir(&db.model.root);
    if !coffee_crab_ide::generate::needs_generation(&db.model, &cache) {
        return Ok(());
    }
    let Some(wcfg) = coffee_crab_ide::workspace::worker_config(&db, &cfg.javac_max_heap) else { return Ok(()) };
    progress.report("Annotation processing");
    let mut worker = coffee_crab_javac::Worker::start(&wcfg)?;
    let rep = coffee_crab_ide::generate::generate(&db, &mut worker, &cache, false, None, |i, n, name| {
        progress.report(&format!("Annotation processing {}/{n}: {name}", i + 1));
    });
    worker.shutdown();
    let rep = rep?;
    coffee_crab_ide::generate::sync_generated(&db, &rep.dirs);
    tracing::info!("annotation processing: ran {}, {} files, {} errors", rep.ran, rep.files.len(), rep.errors.len());
    Ok(())
}

/// `$/progress` reporting for the workspace load (if the client supports it).
struct Progress {
    sender: Sender<Message>,
    token: Option<NumberOrString>,
}

impl Progress {
    fn new(sender: Sender<Message>, enabled: bool, next_id: &mut i32) -> Progress {
        if !enabled {
            return Progress { sender, token: None };
        }
        *next_id += 1;
        let token = NumberOrString::String(format!("coffee-crab-load-{next_id}"));
        let req = Request::new(
            RequestId::from(format!("coffee-crab-{next_id}")),
            request::WorkDoneProgressCreate::METHOD.to_string(),
            WorkDoneProgressCreateParams { token: token.clone() },
        );
        let _ = sender.send(Message::Request(req));
        Progress { sender, token: Some(token) }
    }

    fn send(&self, v: WorkDoneProgress) {
        let Some(token) = &self.token else { return };
        let p = ProgressParams { token: token.clone(), value: ProgressParamsValue::WorkDone(v) };
        let _ = self.sender.send(Message::Notification(Notification::new(notification::Progress::METHOD.to_string(), p)));
    }

    fn begin(&self, msg: &str) {
        tracing::info!("{msg}");
        self.send(WorkDoneProgress::Begin(WorkDoneProgressBegin { title: "Coffee Crab LS".into(), message: Some(msg.into()), ..Default::default() }));
    }

    fn report(&self, msg: &str) {
        tracing::info!("{msg}");
        self.send(WorkDoneProgress::Report(WorkDoneProgressReport { message: Some(msg.into()), ..Default::default() }));
    }

    fn end(&self, msg: &str) {
        self.send(WorkDoneProgress::End(WorkDoneProgressEnd { message: Some(msg.into()) }));
    }
}

pub struct ResponseError {
    pub code: i32,
    pub message: String,
}

impl ResponseError {
    fn invalid_params(m: String) -> Self {
        ResponseError { code: ErrorCode::InvalidParams as i32, message: m }
    }
    fn internal(m: String) -> Self {
        ResponseError { code: ErrorCode::InternalError as i32, message: m }
    }
}
