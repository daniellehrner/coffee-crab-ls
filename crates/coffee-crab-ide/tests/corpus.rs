//! Gates on a real project whose Gradle model coffee-crab-ls has already imported (run
//! `coffee-crab-ls model <root>` once). Ignored by default:
//!
//!     COFFEE_CRAB_CORPUS=/path/to/project cargo test --release -p coffee-crab-ide --test corpus -- --ignored
//!
//! `COFFEE_CRAB_CORPUS_MIN_RATE` (default 0.999) is the share of type and member references
//! that must resolve. Sources that Gradle tasks generate and the project has not built
//! yet are the usual reason a project stays below 1.

use coffee_crab_ide::diagnostics::{self, Severity};
use coffee_crab_ide::workspace::{self, OpenOptions};
use rayon::prelude::*;
use std::path::PathBuf;

#[test]
#[ignore]
fn corpus() {
    let Some(root) = std::env::var_os("COFFEE_CRAB_CORPUS").map(PathBuf::from) else {
        eprintln!("COFFEE_CRAB_CORPUS is not set: skipping");
        return;
    };
    let min_rate: f64 = std::env::var("COFFEE_CRAB_CORPUS_MIN_RATE").ok().and_then(|v| v.parse().ok()).unwrap_or(0.999);
    let root = std::fs::canonicalize(root).unwrap();
    let opts = OpenOptions { no_import: true, ..Default::default() };
    let t0 = std::time::Instant::now();
    let db = workspace::open(&root, &opts).unwrap();
    assert!(!db.model.fallback, "no cached Gradle model: run `coffee-crab-ls model {}` first", root.display());
    eprintln!("loaded {} files in {:?}", db.file_count(), t0.elapsed());

    let files: Vec<coffee_crab_analysis::FileId> = db.files().into_iter().map(|(f, _)| f).collect();

    // every file parses
    let syntax: Vec<PathBuf> = db
        .files()
        .into_par_iter()
        .filter_map(|(f, p)| {
            let pf = db.parse(f)?;
            (!coffee_crab_syntax::syntax_errors(&pf.tree, &pf.text).is_empty()).then_some(p)
        })
        .collect();
    assert!(syntax.is_empty(), "files with syntax errors: {syntax:?}");

    // type names
    let st = coffee_crab_analysis::check::check_types(&db, &files);
    let rate = (st.type_refs - st.type_unresolved) as f64 / st.type_refs.max(1) as f64;
    eprintln!("type refs {}/{} ({:.3}%)", st.type_refs - st.type_unresolved, st.type_refs, rate * 100.0);
    assert!(rate >= min_rate, "type refs resolved: {rate}; e.g. {:?}", &st.unresolved[..st.unresolved.len().min(20)]);

    // member references in bodies
    let bs = coffee_crab_analysis::check::check_bodies(&db, &files, false);
    let (total, ok) = bs.total();
    let rate = ok as f64 / total.max(1) as f64;
    eprintln!("member refs {ok}/{total} ({:.3}%)", rate * 100.0);
    assert!(rate >= min_rate, "member refs resolved: {rate}");

    // the Rust diagnostics layer only reports errors where resolution failed
    let errors: Vec<(PathBuf, String)> = db
        .files()
        .into_par_iter()
        .flat_map_iter(|(_, p)| {
            diagnostics::semantic(&db, &p, true, true)
                .into_iter()
                .filter(|d| d.severity == Severity::Error)
                .map(move |d| (p.clone(), d.message))
        })
        .collect();
    eprintln!("diagnostic errors: {}", errors.len());
    assert!(
        errors.len() <= st.type_unresolved + st.imports_unresolved,
        "more diagnostic errors than unresolved names: {:?}",
        &errors[..errors.len().min(20)]
    );
}
