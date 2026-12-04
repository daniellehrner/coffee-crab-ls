//! Developer / verification subcommands.

use anyhow::Result;
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub fn java_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(false)
        .filter_entry(|e| {
            let n = e.file_name().to_string_lossy();
            !(n == ".git" || n == ".gradle" || n == "node_modules" || n == ".idea")
        })
        .build();
    for e in walker.flatten() {
        if e.file_type().is_some_and(|t| t.is_file()) && e.path().extension().is_some_and(|x| x == "java") {
            files.push(e.into_path());
        }
    }
    files
}

pub fn parse_check(root: &Path, verbose: bool) -> Result<()> {
    let t0 = Instant::now();
    let files = java_files(root);
    let t_walk = t0.elapsed();
    let t1 = Instant::now();
    let results: Vec<(PathBuf, usize, Vec<coffee_crab_syntax::SyntaxError>, String)> = files
        .par_iter()
        .filter_map(|p| {
            let text = std::fs::read_to_string(p).ok()?;
            let tree = coffee_crab_syntax::parse(&text, None);
            let errs = coffee_crab_syntax::syntax_errors(&tree, &text);
            Some((p.clone(), text.len(), errs, if verbose { text } else { String::new() }))
        })
        .collect();
    let t_parse = t1.elapsed();
    let bytes: usize = results.iter().map(|r| r.1).sum();
    let mut bad = 0;
    for (p, _, errs, text) in &results {
        if errs.is_empty() {
            continue;
        }
        bad += 1;
        let rel = p.strip_prefix(root).unwrap_or(p);
        let first = &errs[0];
        let (line, col) = if verbose {
            let li = coffee_crab_syntax::LineIndex::new(text);
            let lc = li.line_col(text, first.range.start);
            (lc.line + 1, lc.col + 1)
        } else {
            (0, 0)
        };
        println!("{}:{}:{}: {} ({} errors)", rel.display(), line, col, first.message, errs.len());
    }
    println!(
        "{} files, {:.1} MB, {} with syntax errors; walk {:?}, parse {:?}",
        results.len(),
        bytes as f64 / 1e6,
        bad,
        t_walk,
        t_parse
    );
    Ok(())
}

pub fn model(root: &Path, force: bool, verbose: bool) -> Result<()> {
    let t0 = Instant::now();
    let root = std::fs::canonicalize(root)?;
    let m = coffee_crab_project::load_or_import_gradle(&root, &Default::default(), force)?;
    println!(
        "{} source sets, {} external jars, release {}, java home {:?} ({:?})",
        m.source_sets.len(),
        m.jars.len(),
        m.release(),
        m.java_home(),
        t0.elapsed()
    );
    let with_sources = m.jars.iter().filter(|j| coffee_crab_classfile::find_sources_jar(&j.path).is_some()).count();
    let missing = m.jars.iter().filter(|j| !j.path.is_file()).count();
    println!("{with_sources} jars have -sources.jar, {missing} jars missing on disk");
    if verbose {
        for s in &m.source_sets {
            let roots: Vec<String> = s
                .roots
                .iter()
                .filter(|r| r.path.exists())
                .map(|r| format!("{}{}", r.path.strip_prefix(&root).unwrap_or(&r.path).display(), if r.generated { " (gen)" } else { "" }))
                .collect();
            if roots.is_empty() {
                continue;
            }
            let deps: Vec<String> = s.deps.iter().map(|d| m.source_set(*d).display()).collect();
            println!("{}  roots={:?}  jars={}  apt={}  deps={}", s.display(), roots, s.jars.len(), s.annotation_processor_path.len(), deps.join(","));
        }
    }
    Ok(())
}

fn peak_rss_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("VmHWM:")).and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok()))
        .map(|kb| kb / 1024.0)
        .unwrap_or(0.0)
}

fn rss_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("VmRSS:")).and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok()))
        .map(|kb| kb / 1024.0)
        .unwrap_or(0.0)
}

pub fn open_db(root: &Path) -> Result<coffee_crab_analysis::Db> {
    let root = std::fs::canonicalize(root)?;
    let t0 = Instant::now();
    let model = coffee_crab_ide::workspace::load_model(&root, &Default::default());
    let t1 = Instant::now();
    let db = coffee_crab_ide::workspace::open_db(model, &Default::default());
    eprintln!(
        "model {:?}, libraries+index {:?}: {} files, {} archives; rss {:.0} MB (peak {:.0} MB)",
        t1 - t0,
        t1.elapsed(),
        db.file_count(),
        db.libs.archives.len(),
        rss_mb(),
        peak_rss_mb()
    );
    Ok(db)
}

pub fn index(root: &Path) -> Result<()> {
    let db = open_db(root)?;
    let idx = db.index.read();
    println!(
        "types {}, packages {}, identifiers {}, supertype names {}",
        idx.types_by_fqn.len(),
        idx.packages.len(),
        idx.idents.len(),
        idx.subtypes_by_name.len()
    );
    Ok(())
}

pub fn check_resolution(root: &Path, module: Option<&str>, show: usize) -> Result<()> {
    let db = open_db(root)?;
    let files: Vec<coffee_crab_analysis::FileId> = {
        let idx = db.index.read();
        idx.files
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                let f = f.as_ref()?;
                if let Some(m) = module {
                    let ss = f.source_set?;
                    if db.model.source_set(ss).project != m {
                        return None;
                    }
                }
                Some(coffee_crab_analysis::FileId(i as u32))
            })
            .collect()
    };
    let t0 = Instant::now();
    let st = coffee_crab_analysis::check::check_types(&db, &files);
    println!(
        "{} files: imports {}/{} resolved, type refs {}/{} resolved ({:.3}%) in {:?}; rss {:.0} MB",
        files.len(),
        st.imports - st.imports_unresolved,
        st.imports,
        st.type_refs - st.type_unresolved,
        st.type_refs,
        100.0 * (st.type_refs - st.type_unresolved) as f64 / st.type_refs.max(1) as f64,
        t0.elapsed(),
        rss_mb()
    );
    let mut by_name: std::collections::BTreeMap<String, usize> = Default::default();
    for (_, _, n) in &st.unresolved {
        *by_name.entry(n.clone()).or_default() += 1;
    }
    let mut top: Vec<_> = by_name.into_iter().collect();
    top.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
    for (n, c) in top.iter().take(show) {
        let example = st.unresolved.iter().find(|u| &u.2 == n).unwrap();
        println!("  {c:5}  {n}   e.g. {}@{}", example.0.strip_prefix(root).unwrap_or(&example.0).display(), example.1);
    }
    let t0 = Instant::now();
    let bs = coffee_crab_analysis::check::check_bodies(&db, &files, show > 0);
    let (total, ok) = bs.total();
    println!("member/name refs {ok}/{total} resolved ({:.2}%) in {:?}; rss {:.0} MB", 100.0 * ok as f64 / total.max(1) as f64, t0.elapsed(), rss_mb());
    for (k, (t, r)) in &bs.kinds {
        println!("  {k:6} {r}/{t} ({:.2}%)", 100.0 * *r as f64 / (*t).max(1) as f64);
    }
    // a deterministic sample of unresolved sites
    let mut un = bs.unresolved;
    un.sort();
    let step = (un.len() / show.max(1)).max(1);
    for (p, off, k, line) in un.iter().step_by(step).take(show) {
        let line: String = line.chars().take(140).collect();
        println!("  {k:5} {}@{off}: {line}", p.strip_prefix(root).unwrap_or(p).display());
    }
    Ok(())
}

pub fn generate(root: &Path, force: bool) -> Result<()> {
    let db = open_db(root)?;
    let cfg = coffee_crab_ide::workspace::worker_config(&db, "2g").ok_or_else(|| anyhow::anyhow!("no JDK found"))?;
    let t0 = Instant::now();
    let mut worker = coffee_crab_javac::Worker::start(&cfg)?;
    eprintln!("worker started in {:?}", t0.elapsed());
    let cache = coffee_crab_project::cache_dir(&db.model.root);
    let rep = coffee_crab_ide::generate::generate(&db, &mut worker, &cache, force, None, |i, n, name| eprint!("\r[{}/{}] {name:60}", i + 1, n))?;
    eprintln!();
    println!(
        "ran {}, skipped {} (no relevant annotations), up to date {}, {} files, {} errors in {:?}",
        rep.ran,
        rep.skipped,
        rep.up_to_date,
        rep.files.len(),
        rep.errors.len(),
        t0.elapsed()
    );
    for e in &rep.errors {
        println!("  {e}");
    }
    worker.shutdown();
    Ok(())
}

pub fn build_classes(root: &Path, module: Option<&str>, file: Option<&Path>, force: bool) -> Result<()> {
    use coffee_crab_ide::classes;
    let db = open_db(root)?;
    let model = &db.model;
    let mut wanted = Vec::new();
    if let Some(f) = file {
        let p = std::fs::canonicalize(f).unwrap_or_else(|_| f.to_path_buf());
        let (id, _) = model.owner(&p).ok_or_else(|| anyhow::anyhow!("{} is not in a source set", f.display()))?;
        wanted = classes::closure(model, id);
    } else if let Some(m) = module {
        for ss in model.source_sets.iter().filter(|s| s.project == m) {
            wanted.extend(classes::closure(model, ss.id));
        }
        if wanted.is_empty() {
            anyhow::bail!("no source sets in {m}");
        }
    }
    let order: Vec<_> = model.topo_order().into_iter().filter(|id| file.is_none() && module.is_none() || wanted.contains(id)).collect();
    let cache = coffee_crab_project::cache_dir(&model.root);
    let cfg = coffee_crab_ide::workspace::worker_config(&db, "1g").ok_or_else(|| anyhow::anyhow!("no JDK found"))?;
    let t0 = Instant::now();
    let mut worker: Option<coffee_crab_javac::Worker> = None;
    let (mut built, mut current, mut failed, mut files) = (0usize, 0usize, 0usize, 0usize);
    for (i, id) in order.iter().enumerate() {
        let name = model.source_set(*id).display();
        if !force && !classes::needs_build(model, &cache, *id) {
            current += 1;
            continue;
        }
        let t = Instant::now();
        let w = match &mut worker {
            Some(w) => w,
            None => worker.insert(coffee_crab_javac::Worker::start(&cfg)?),
        };
        match classes::build(model, w, &cache, *id) {
            Ok(rep) => {
                built += 1;
                files += rep.files;
                println!("[{}/{}] {name}: {} files, {} classes in {:?}, {} errors", i + 1, order.len(), rep.files, rep.classes, t.elapsed(), rep.errors.len());
                for e in rep.errors.iter().take(5) {
                    println!("    {e}");
                }
            }
            Err(e) => {
                failed += 1;
                println!("[{}/{}] {name}: failed: {e:#}", i + 1, order.len());
            }
        }
    }
    println!("compiled {built} source sets ({files} files), {current} up to date, {failed} failed in {:?}", t0.elapsed());
    if let Some(w) = worker {
        w.shutdown();
    }
    Ok(())
}

/// Compares Rust symbol resolution with javac's at every identifier javac attributes.
pub fn oracle_diff(root: &Path, module: &str, source_set: Option<&str>, limit: usize, show: usize) -> Result<()> {
    use coffee_crab_analysis::body::Body;
    use coffee_crab_analysis::sema::Sema;
    use std::collections::BTreeMap;
    let db = open_db(root)?;
    let cfg = coffee_crab_ide::workspace::worker_config(&db, "3g").ok_or_else(|| anyhow::anyhow!("no JDK found"))?;
    let mut worker = coffee_crab_javac::Worker::start(&cfg)?;
    let model = db.model.clone();
    let sema = Sema::new(&db);
    // per javac key kind: (sites, agree, ours unresolved, disagree)
    let mut stats: BTreeMap<String, [usize; 4]> = BTreeMap::new();
    let mut samples: Vec<(String, String, String, String)> = Vec::new();
    let mut no_node = 0usize;
    for ss in model.source_sets.iter().filter(|s| s.project == module && source_set.is_none_or(|n| s.name == n)) {
        let mut files: Vec<(PathBuf, coffee_crab_analysis::FileId)> = {
            let idx = db.index.read();
            idx.files
                .iter()
                .enumerate()
                .filter_map(|(i, f)| {
                    let f = f.as_ref()?;
                    (f.source_set == Some(ss.id) && !f.generated).then(|| (f.path.clone(), coffee_crab_analysis::FileId(i as u32)))
                })
                .collect()
        };
        if files.is_empty() {
            continue;
        }
        files.sort();
        files.truncate(limit);
        let mut sourcepath: Vec<PathBuf> = ss.roots.iter().map(|r| r.path.clone()).collect();
        for d in &ss.deps {
            sourcepath.extend(model.source_set(*d).roots.iter().map(|r| r.path.clone()));
        }
        sourcepath.retain(|p| p.is_dir());
        let classpath: Vec<PathBuf> = ss.jars.iter().map(|j| model.jars[j.0 as usize].path.clone()).collect();
        let t0 = Instant::now();
        let resp = worker.request(
            "oracle",
            serde_json::json!({
                "key": format!("oracle:{}", ss.display()),
                "release": ss.release,
                "sources": coffee_crab_javac::path_strings(files.iter().map(|f| f.0.as_path())),
                "sourcepath": coffee_crab_javac::path_strings(sourcepath.iter().map(|p| p.as_path())),
                "classpath": coffee_crab_javac::path_strings(classpath.iter().map(|p| p.as_path())),
            }),
            std::time::Duration::from_secs(3600),
        )?;
        eprintln!("{}: javac oracle for {} files in {:?}", ss.display(), files.len(), t0.elapsed());
        let t1 = Instant::now();
        let by_path: std::collections::HashMap<&Path, coffee_crab_analysis::FileId> = files.iter().map(|(p, f)| (p.as_path(), *f)).collect();
        let empty = vec![];
        for f in resp["files"].as_array().unwrap_or(&empty) {
            let Some(fid) = f["path"].as_str().and_then(|p| by_path.get(Path::new(p))) else { continue };
            let Some(pf) = db.parse(*fid) else { continue };
            let body = Body::new(sema, &pf);
            let conv = Utf16ToByte::new(&pf.text);
            for site in f["sites"].as_array().unwrap_or(&empty) {
                let (Some(s), Some(e), Some(key)) = (site[0].as_u64(), site[1].as_u64(), site[2].as_str()) else { continue };
                let (s, e) = (conv.get(s as usize) as u64, conv.get(e as usize) as u64);
                let decl = key.starts_with('D');
                let key = key.trim_start_matches('D');
                if key == "F:Array#length" {
                    continue;
                }
                let key = &fix_local_key(key, &pf.text, &conv);
                let node = pf.tree.root_node().descendant_for_byte_range(s as usize, e as usize);
                let Some(node) = node.filter(|n| n.start_byte() == s as usize && n.end_byte() == e as usize && matches!(n.kind(), "identifier" | "type_identifier")) else {
                    no_node += 1;
                    continue;
                };
                // implicit trees (compact constructor parameters, record accessors) carry
                // positions of other identifiers
                if key_name(key).is_some_and(|k| k != &pf.text[node.start_byte()..node.end_byte()]) {
                    no_node += 1;
                    continue;
                }
                let ours = body.symbol_of(node).map(|s| s.key(&sema));
                let kind = format!("{}{}", if decl { "decl " } else { "" }, &key[..1]);
                let st = stats.entry(kind.clone()).or_default();
                st[0] += 1;
                // javac attributes array members to a pseudo class `Array`
                let same = ours.as_deref().is_some_and(|o| {
                    normalize_key(o) == normalize_key(key) || (key.starts_with("M:Array#") && o.strip_prefix("M:java/lang/Object#") == key.strip_prefix("M:Array#"))
                });
                if same {
                    st[1] += 1;
                } else {
                    if ours.is_none() {
                        st[2] += 1;
                    } else {
                        st[3] += 1;
                    }
                    let src = &pf.text;
                    let ls = src[..s as usize].rfind('\n').map(|i| i + 1).unwrap_or(0);
                    let le = src[s as usize..].find('\n').map(|i| i + s as usize).unwrap_or(src.len());
                    let line_no = src[..s as usize].matches('\n').count() + 1;
                    let rel = pf_path(&db, *fid, root);
                    samples.push((
                        format!("{rel}:{line_no}"),
                        src[ls..le].trim().chars().take(120).collect(),
                        key.to_string(),
                        ours.unwrap_or_else(|| "-".into()),
                    ));
                }
            }
        }
        eprintln!("  compared in {:?}", t1.elapsed());
    }
    worker.shutdown();
    let (mut tot, mut agree) = (0, 0);
    println!("kind        sites    agree  unresolved  disagree");
    for (k, [n, a, u, d]) in &stats {
        println!("{k:8} {n:9} {:7.2}% {u:10} {d:9}", 100.0 * *a as f64 / (*n).max(1) as f64);
        if !k.starts_with("decl") {
            tot += n;
            agree += a;
        }
    }
    println!("references: {agree}/{tot} agree ({:.2}%); {no_node} sites without a matching identifier", 100.0 * agree as f64 / tot.max(1) as f64);
    samples.sort();
    let step = (samples.len() / show.max(1)).max(1);
    for (loc, line, theirs, ours) in samples.iter().step_by(step).take(show) {
        println!("{loc}: {line}\n    javac {theirs}\n    rust  {ours}");
    }
    Ok(())
}

fn pf_path(db: &coffee_crab_analysis::Db, f: coffee_crab_analysis::FileId, root: &Path) -> String {
    let p = db.file_path(f).unwrap_or_default();
    p.strip_prefix(root).unwrap_or(&p).display().to_string()
}

/// Local and anonymous class binary names differ in numbering between javac and coffee-crab-ls.
fn normalize_key(k: &str) -> String {
    let mut out = String::with_capacity(k.len());
    let mut chars = k.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '$' {
            while chars.peek().is_some_and(|c| c.is_ascii_digit()) {
                chars.next();
            }
        }
    }
    out
}

/// javac positions count UTF-16 units; tree-sitter counts bytes.
struct Utf16ToByte(Option<Vec<u32>>);

impl Utf16ToByte {
    fn new(text: &str) -> Self {
        if text.is_ascii() {
            return Utf16ToByte(None);
        }
        let mut v = Vec::with_capacity(text.len() + 1);
        for (b, c) in text.char_indices() {
            for _ in 0..c.len_utf16() {
                v.push(b as u32);
            }
        }
        v.push(text.len() as u32);
        Utf16ToByte(Some(v))
    }
    fn get(&self, u: usize) -> usize {
        match &self.0 {
            None => u,
            Some(v) => v.get(u).copied().unwrap_or(*v.last().unwrap()) as usize,
        }
    }
}

/// `V:name@pos`: converts pos to bytes and moves it onto the name (javac puts implicit
/// parameters at the start of the declaration).
fn fix_local_key(key: &str, text: &str, conv: &Utf16ToByte) -> String {
    let Some(rest) = key.strip_prefix("V:") else { return key.to_string() };
    let Some((name, pos)) = rest.rsplit_once('@') else { return key.to_string() };
    let Ok(pos) = pos.parse::<usize>() else { return key.to_string() };
    let mut b = conv.get(pos);
    if !text[b.min(text.len())..].starts_with(name) {
        if let Some(i) = text[b.min(text.len())..].find(name) {
            b += i;
        }
    }
    format!("V:{name}@{b}")
}

/// The simple name a key refers to (None for constructors and packages).
fn key_name(key: &str) -> Option<&str> {
    let (kind, rest) = key.split_once(':')?;
    match kind {
        "V" => rest.rsplit_once('@').map(|x| x.0).or(Some(rest)),
        "F" => rest.rsplit_once('#').map(|x| x.1),
        "M" => {
            let name = rest.split_once('#')?.1.split('(').next()?;
            (name != "<init>").then_some(name)
        }
        "C" => rest.rsplit(['/', '$']).next(),
        "T" => Some(rest),
        _ => None,
    }
}

pub fn query(root: &Path, location: &str) -> Result<()> {
    use coffee_crab_analysis::body::Body;
    use coffee_crab_analysis::sema::Sema;
    let mut parts = location.rsplitn(3, ':');
    let col: u32 = parts.next().and_then(|c| c.parse().ok()).ok_or_else(|| anyhow::anyhow!("expected file:line:col"))?;
    let line: u32 = parts.next().and_then(|c| c.parse().ok()).ok_or_else(|| anyhow::anyhow!("expected file:line:col"))?;
    let file = PathBuf::from(parts.next().unwrap_or(""));
    let file = if file.is_absolute() { file } else { root.join(file) };
    let file = file.canonicalize()?;
    let db = open_db(root)?;
    let fid = db.ensure_file(&file);
    let pf = db.parse(fid).ok_or_else(|| anyhow::anyhow!("cannot parse {}", file.display()))?;
    let li = coffee_crab_syntax::LineIndex::new(&pf.text);
    let off = li.offset(&pf.text, coffee_crab_syntax::LineCol { line: line - 1, col: col - 1 });
    let sema = Sema::new(&db);
    let body = Body::new(sema, &pf);
    let t0 = Instant::now();
    let node = coffee_crab_syntax::node_at_offset(&pf.tree, off).ok_or_else(|| anyhow::anyhow!("no node"))?;
    println!("node {} {:?} parent {:?}", node.kind(), &pf.text[node.start_byte()..node.end_byte()], node.parent().map(|p| p.kind()));
    let sym = body.symbol_of(node);
    println!("symbol {:?}", sym.as_ref().map(|s| s.key(&sema)));
    let mut n = Some(node);
    let mut shown = 0;
    while let Some(x) = n {
        if shown < 3 && (x.kind().ends_with("expression") || matches!(x.kind(), "identifier" | "field_access" | "method_invocation" | "object_creation_expression")) {
            let t = body.type_of(x);
            let txt: String = pf.text[x.start_byte()..x.end_byte()].split_whitespace().collect::<Vec<_>>().join(" ");
            let txt: String = if txt.chars().count() > 70 { format!("…{}", txt.chars().rev().take(69).collect::<Vec<_>>().into_iter().rev().collect::<String>()) } else { txt };
            println!("type of {} `{}`: {}", x.kind(), txt, sema.display(&t));
            shown += 1;
        }
        if matches!(x.kind(), "block" | "class_body" | "variable_declarator" | "expression_statement") {
            break;
        }
        n = x.parent();
    }
    println!("in {:?}", t0.elapsed());
    Ok(())
}

/// `coffee-crab-ls ide`: runs one IDE feature and prints the result with timings.
pub fn ide(root: &Path, kind: &str, arg: &str) -> Result<()> {
    use coffee_crab_analysis::sema::Sema;
    use coffee_crab_ide::{hover, nav, search, symbols};
    use std::sync::atomic::AtomicBool;
    let db = open_db(root)?;
    let sema = Sema::new(&db);
    let show = |path: &Path, r: coffee_crab_syntax::TextRange| -> String {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let li = coffee_crab_syntax::LineIndex::new(&text);
        let lc = li.line_col(&text, r.start);
        let line = text.lines().nth(lc.line as usize).unwrap_or("").trim();
        let p = path.strip_prefix(root).unwrap_or(path);
        format!("{}:{}:{}  {}", p.display(), lc.line + 1, lc.col + 1, line.chars().take(110).collect::<String>())
    };
    let cancel = AtomicBool::new(false);
    let t0 = Instant::now();
    if kind == "symbols" {
        for h in symbols::workspace_symbols(&db, arg, 30) {
            let loc = match &h.loc {
                symbols::HitLoc::Source { path, range } => show(path, *range),
                symbols::HitLoc::Lib { .. } => "<library>".into(),
            };
            println!("{:?} {} [{}]  {loc}", h.kind, h.name, h.container);
        }
        println!("in {:?}", t0.elapsed());
        return Ok(());
    }
    let mut parts = arg.rsplitn(3, ':');
    let col: u32 = parts.next().and_then(|c| c.parse().ok()).ok_or_else(|| anyhow::anyhow!("expected file:line:col"))?;
    let line: u32 = parts.next().and_then(|c| c.parse().ok()).ok_or_else(|| anyhow::anyhow!("expected file:line:col"))?;
    let file = PathBuf::from(parts.next().unwrap_or(""));
    let file = if file.is_absolute() { file } else { root.join(file) };
    let file = file.canonicalize()?;
    let text = std::fs::read_to_string(&file)?;
    let li = coffee_crab_syntax::LineIndex::new(&text);
    let off = li.offset(&text, coffee_crab_syntax::LineCol { line: line - 1, col: col - 1 });
    let t0 = Instant::now();
    if kind == "hover" {
        match hover::hover(&db, &file, off) {
            Some(h) => println!("{}", h.markdown),
            None => println!("(no hover)"),
        }
        println!("in {:?}", t0.elapsed());
        return Ok(());
    }
    let Some((sym, _)) = nav::symbol_at(&db, &file, off) else {
        println!("no symbol at {arg}");
        return Ok(());
    };
    println!("symbol {} ({:?})", sym.key(&sema), t0.elapsed());
    match kind {
        "def" => match nav::declaration(&db, &sym) {
            Some(d) => println!("{}", show(&d.path, d.name)),
            None => println!("(no declaration)"),
        },
        "refs" => {
            let sites = search::references(&db, &sym, true, &cancel).map_err(|_| anyhow::anyhow!("cancelled"))?;
            println!("{} references", sites.len());
            for s in sites.iter().take(40) {
                let c = s.container.as_ref().map(|c| c.key(&sema)).unwrap_or_default();
                println!("  {}   <- {c}", show(&s.path, s.range));
            }
        }
        "impl" => {
            let ds = search::implementations(&db, &sym);
            println!("{} implementations", ds.len());
            for d in ds.iter().take(40) {
                println!("  {}", show(&d.path, d.name));
            }
        }
        "supertypes" | "subtypes" => {
            let coffee_crab_analysis::symbol::Symbol::Type(t) = sym else { anyhow::bail!("not a type") };
            let ts = if kind == "supertypes" { search::supertypes(&db, t) } else { search::direct_subtypes(&db, t) };
            for t in ts {
                println!("  {}", sema.header(t).qualified);
            }
        }
        "incoming" | "outgoing" => {
            let coffee_crab_analysis::symbol::Symbol::Method(m) = sym else { anyhow::bail!("not a method") };
            let calls = if kind == "incoming" {
                search::incoming_calls(&db, m, &cancel).map_err(|_| anyhow::anyhow!("cancelled"))?
            } else {
                search::outgoing_calls(&db, m)
            };
            for (s, path, ranges) in calls.iter().take(40) {
                println!("  {} ({} sites, first {})", s.key(&sema), ranges.len(), show(path, ranges[0]));
            }
        }
        k => anyhow::bail!("unknown kind {k}"),
    }
    println!("in {:?}", t0.elapsed());
    Ok(())
}

/// Runs both diagnostic layers on files (or on up to `limit` files of every source set
/// of `module`) and prints what they report, with timings.
pub fn diagnose(root: &Path, files: &[PathBuf], module: Option<&str>, limit: usize, repeat: usize, rust_only: bool) -> Result<()> {
    use coffee_crab_ide::diagnostics::{self, Severity};
    let db = open_db(root)?;
    let mut targets: Vec<PathBuf> = files.iter().map(|f| std::fs::canonicalize(f).unwrap_or_else(|_| f.clone())).collect();
    if let Some(m) = module {
        let idx = db.index.read();
        for ss in db.model.source_sets.iter().filter(|s| m == "*" || s.project == m) {
            let mut fs: Vec<PathBuf> =
                idx.files.iter().flatten().filter(|f| f.source_set == Some(ss.id) && !f.generated && !f.detached).map(|f| f.path.clone()).collect();
            fs.sort();
            // spread the sample over the source set
            let step = (fs.len() / limit.max(1)).max(1);
            targets.extend(fs.into_iter().step_by(step).take(limit));
        }
    }
    let cfg = coffee_crab_ide::workspace::worker_config(&db, "1g").ok_or_else(|| anyhow::anyhow!("no JDK found"))?;
    let t0 = Instant::now();
    let mut worker = if rust_only { None } else { Some(coffee_crab_javac::Worker::start(&cfg)?) };
    eprintln!("worker started in {:?}", t0.elapsed());
    let (mut errors, mut warnings, mut sem_errors) = (0usize, 0usize, 0usize);
    for path in &targets {
        let text = std::fs::read_to_string(path)?;
        let rel = path.strip_prefix(&db.model.root).unwrap_or(path).display().to_string();
        let li = coffee_crab_syntax::LineIndex::new(&text);
        let at = |o: u32| {
            let lc = li.line_col(&text, o);
            format!("{}:{}", lc.line + 1, lc.col + 1)
        };
        let t = Instant::now();
        let sem = diagnostics::semantic(&db, path, true, true);
        let sem_t = t.elapsed();
        for d in &sem {
            if d.severity == Severity::Error {
                sem_errors += 1;
            }
            println!("  rust  {rel}:{} {:?} {}", at(d.range.start), d.severity, d.message);
        }
        if rust_only {
            continue;
        }
        let Some(params) = diagnostics::javac_request(&db, path, &text, &[]) else {
            println!("{rel}: not in a source set");
            continue;
        };
        for i in 0..repeat.max(1) {
            let t = Instant::now();
            let res = worker.as_mut().unwrap().request("diagnose", params.clone(), std::time::Duration::from_secs(600))?;
            let wall = t.elapsed();
            let ds = diagnostics::parse_javac(&res, &text);
            if i + 1 == repeat.max(1) {
                for d in &ds {
                    match d.severity {
                        Severity::Error => errors += 1,
                        Severity::Warning => warnings += 1,
                        _ => {}
                    }
                    if d.severity != Severity::Hint {
                        let r = &text[d.range.start as usize..d.range.end as usize];
                        println!("  javac {rel}:{} {:?} [{}] {} `{}`", at(d.range.start), d.severity, d.code.as_deref().unwrap_or(""), d.message.lines().next().unwrap_or(""), r);
                    }
                }
            }
            println!("{rel}: javac {} diagnostics in {wall:?} (javac {} ms), rust layer {} in {sem_t:?}", ds.len(), res["millis"], sem.len());
        }
    }
    println!("{} files: javac {errors} errors, {warnings} warnings; rust layer {sem_errors} errors", targets.len());
    if let Some(w) = worker {
        w.shutdown();
    }
    Ok(())
}
