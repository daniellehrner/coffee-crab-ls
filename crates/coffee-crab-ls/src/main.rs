use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

mod cli;
mod convert;
mod handlers;
mod javac;
mod server;
mod vfs;

#[derive(Parser)]
#[command(name = "coffee-crab-ls", version, about = "Lightweight Java language server")]
struct Args {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the language server on stdio (default).
    Lsp,
    /// Parse every .java file under ROOT and report files with syntax errors.
    ParseCheck {
        root: PathBuf,
        #[arg(long)]
        verbose: bool,
    },
    /// Import (or load the cached) project model and print it.
    Model {
        root: PathBuf,
        /// Re-run Gradle even if the cached model is current.
        #[arg(long)]
        force: bool,
        /// Print every source set with its dependencies.
        #[arg(long)]
        verbose: bool,
    },
    /// Load the model and index all sources; print timings and memory.
    Index { root: PathBuf },
    /// Run annotation processors (Immutables, Dagger, ...) into the coffee-crab-ls cache.
    Generate {
        root: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Compile source sets into the cache's class files, which javac diagnostics read
    /// instead of the sources (the server does this in the background).
    BuildClasses {
        root: PathBuf,
        /// Only this project's source sets and their dependencies (e.g. `:core`).
        #[arg(long)]
        module: Option<String>,
        /// Only this file's source set and its dependencies.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Compile even what is up to date.
        #[arg(long)]
        force: bool,
    },
    /// Report how many references resolve (and list the ones that do not).
    CheckResolution {
        root: PathBuf,
        /// Only check files of this project (e.g. `:core`).
        #[arg(long)]
        module: Option<String>,
        /// Print up to N unresolved sites.
        #[arg(long, default_value_t = 30)]
        show: usize,
    },
    /// Resolve the identifier at `file:line:col` (1-based) and print its symbol and type.
    Query {
        root: PathBuf,
        /// `path/to/File.java:line:col`
        location: String,
    },
    /// Run an IDE feature: def|hover|refs|impl|supertypes|subtypes|incoming|outgoing
    /// at `file:line:col` (1-based), or `symbols <query>`.
    Ide {
        root: PathBuf,
        kind: String,
        arg: String,
    },
    /// Run the diagnostics (Rust layer and javac) on files, or on a sample of a module.
    Diagnose {
        root: PathBuf,
        files: Vec<PathBuf>,
        #[arg(long)]
        module: Option<String>,
        /// Files per source set with `--module`.
        #[arg(long, default_value_t = 5)]
        limit: usize,
        /// Run javac this many times per file (warm timings).
        #[arg(long, default_value_t = 1)]
        repeat: usize,
        /// Only the Rust layer.
        #[arg(long)]
        rust_only: bool,
    },
    /// Compare symbol resolution with javac (`--module :core`).
    OracleDiff {
        root: PathBuf,
        #[arg(long)]
        module: String,
        /// Only this source set (e.g. `main`).
        #[arg(long)]
        source_set: Option<String>,
        /// At most N files per source set.
        #[arg(long, default_value_t = usize::MAX)]
        limit: usize,
        #[arg(long, default_value_t = 40)]
        show: usize,
    },
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("COFFEE_CRAB_LOG").unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).with_ansi(false).init();
}

fn main() -> Result<()> {
    init_logging();
    let args = Args::parse();
    match args.cmd.unwrap_or(Cmd::Lsp) {
        Cmd::Lsp => server::run_stdio(),
        Cmd::ParseCheck { root, verbose } => cli::parse_check(&root, verbose),
        Cmd::Model { root, force, verbose } => cli::model(&root, force, verbose),
        Cmd::Index { root } => cli::index(&root),
        Cmd::Generate { root, force } => cli::generate(&root, force),
        Cmd::BuildClasses { root, module, file, force } => cli::build_classes(&root, module.as_deref(), file.as_deref(), force),
        Cmd::CheckResolution { root, module, show } => cli::check_resolution(&root, module.as_deref(), show),
        Cmd::Query { root, location } => cli::query(&root, &location),
        Cmd::Ide { root, kind, arg } => cli::ide(&root, &kind, &arg),
        Cmd::Diagnose { root, files, module, limit, repeat, rust_only } => cli::diagnose(&root, &files, module.as_deref(), limit, repeat, rust_only),
        Cmd::OracleDiff { root, module, source_set, limit, show } => cli::oracle_diff(&root, &module, source_set.as_deref(), limit, show),
    }
}
