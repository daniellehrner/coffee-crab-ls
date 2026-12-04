//! Diagnostics beyond syntax errors.
//!
//! Two layers: a fast Rust one (unresolved imports and type names, unused imports) that
//! runs on every edit, and javac's own, through the worker's `diagnose` mode, which the
//! server runs shortly after edits and on save.

use coffee_crab_analysis::check::is_prefix_segment;
use coffee_crab_analysis::db::Db;
use coffee_crab_analysis::sema::{type_node_for_identifier, Sema, TypeName};
use coffee_crab_analysis::summary::{type_syntax, TypeSyntax};
use coffee_crab_analysis::db::ParsedFile;
use coffee_crab_syntax::{Node, TextRange};
use rustc_hash::FxHashSet;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
    Info,
    Hint,
}

#[derive(Clone, Debug)]
pub struct Diag {
    pub range: TextRange,
    pub severity: Severity,
    pub message: String,
    pub code: Option<String>,
    pub source: &'static str,
    /// Rendered faded (unused code).
    pub unnecessary: bool,
    /// Rendered struck through (use of a deprecated API).
    pub deprecated: bool,
}

impl Diag {
    fn new(range: TextRange, severity: Severity, message: String) -> Diag {
        Diag { range, severity, message, code: None, source: "coffee-crab", unnecessary: false, deprecated: false }
    }

    pub fn is_unused_import(&self) -> bool {
        self.code.as_deref() == Some(UNUSED_IMPORT)
    }
}

pub const UNUSED_IMPORT: &str = "unused-import";
pub const UNRESOLVED_IMPORT: &str = "unresolved-import";
pub const UNRESOLVED_TYPE: &str = "unresolved-type";

// ---------------------------------------------------------------------------------------
// Rust layer

/// Unresolved imports and type names (with `resolve`, and only with a build model: in
/// fallback mode the classpath is a guess) and unused imports.
pub fn semantic(db: &Db, path: &Path, resolve: bool, unused_imports: bool) -> Vec<Diag> {
    let Some(file) = db.file_id(path) else { return vec![] };
    let Some(pf) = db.parse(file) else { return vec![] };
    if path.file_name().is_some_and(|n| n == "module-info.java" || n == "package-info.java") {
        return vec![];
    }
    let mut out = Vec::new();
    if resolve && !db.model.fallback && db.file_source_set(file).is_some() {
        unresolved(db, &pf, &mut out);
    }
    if unused_imports {
        out.extend(unused(&pf));
    }
    out
}

fn in_error(mut n: Node) -> bool {
    while let Some(p) = n.parent() {
        if p.is_error() || p.is_missing() {
            return true;
        }
        n = p;
    }
    false
}

/// The dotted name of an import declaration (without `static` and `.*`).
fn import_name_range(pf: &ParsedFile, decl: TextRange) -> TextRange {
    let root = pf.tree.root_node();
    let Some(n) = root.descendant_for_byte_range(decl.start as usize, decl.end as usize) else { return decl };
    let mut c = n.walk();
    let name = n.named_children(&mut c).find(|ch| matches!(ch.kind(), "scoped_identifier" | "identifier"));
    name.map(TextRange::of).unwrap_or(decl)
}

fn unresolved(db: &Db, pf: &ParsedFile, out: &mut Vec<Diag>) {
    let sema = Sema::new(db);
    let vis = db.visibility(db.file_source_set(pf.file));
    for imp in &pf.summary.imports {
        if imp.is_module {
            continue;
        }
        let ok = if imp.wildcard {
            sema.package_exists(&imp.path, vis) || sema.resolve_fqn(&imp.path, vis).is_some()
        } else if imp.is_static {
            imp.path.rfind('.').is_some_and(|p| sema.resolve_fqn(&imp.path[..p], vis).is_some())
        } else {
            sema.resolve_fqn(&imp.path, vis).is_some()
        };
        if !ok {
            let mut d = Diag::new(import_name_range(pf, imp.range), Severity::Error, format!("Cannot resolve import `{}`", imp.path));
            d.code = Some(UNRESOLVED_IMPORT.into());
            out.push(d);
        }
    }
    let src = &*pf.text;
    let mut stack = vec![pf.tree.root_node()];
    while let Some(n) = stack.pop() {
        if n.kind() == "import_declaration" || n.kind() == "package_declaration" || n.is_error() {
            continue;
        }
        if n.kind() == "type_identifier" {
            let parent = n.parent().map(|p| p.kind()).unwrap_or("");
            let t = &src[n.start_byte()..n.end_byte()];
            if parent != "type_parameter" && t != "var" && !t.is_empty() {
                let tn = type_node_for_identifier(n);
                if !is_prefix_segment(tn) && !in_error(n) {
                    let ctx = sema.ctx_at(pf, n.start_byte() as u32);
                    let ts = type_syntax(tn, src);
                    let names: Vec<&str> = match &ts {
                        TypeSyntax::Named { segments, .. } => segments.iter().map(|s| s.0.as_str()).collect(),
                        _ => vec![],
                    };
                    if !names.is_empty() {
                        let r = sema.resolve_type_segments(&ctx, &names);
                        if !matches!(r, Some(TypeName::Class(_)) | Some(TypeName::Var(_))) {
                            let range = if names.len() > 1 { TextRange::new(tn.start_byte() as u32, n.end_byte() as u32) } else { TextRange::of(n) };
                            let mut d = Diag::new(range, Severity::Error, format!("Cannot resolve symbol `{}`", names.join(".")));
                            d.code = Some(UNRESOLVED_TYPE.into());
                            out.push(d);
                        }
                    }
                }
            }
        }
        let mut c = n.walk();
        for ch in n.named_children(&mut c) {
            stack.push(ch);
        }
    }
}

/// Imports whose name is never used in the file (Javadoc references count as uses).
fn unused(pf: &ParsedFile) -> Vec<Diag> {
    let src = &*pf.text;
    let mut used: FxHashSet<&str> = FxHashSet::default();
    let mut stack = vec![pf.tree.root_node()];
    while let Some(n) = stack.pop() {
        match n.kind() {
            "import_declaration" | "package_declaration" => continue,
            "identifier" | "type_identifier" => {
                used.insert(&src[n.start_byte()..n.end_byte()]);
            }
            "block_comment" | "line_comment" => doc_references(&src[n.start_byte()..n.end_byte()], &mut used),
            _ => {}
        }
        let mut c = n.walk();
        for ch in n.children(&mut c) {
            stack.push(ch);
        }
    }
    let mut seen: FxHashSet<(&str, bool)> = FxHashSet::default();
    let mut out = Vec::new();
    for imp in &pf.summary.imports {
        if imp.wildcard || imp.is_module {
            continue;
        }
        let simple = imp.path.rsplit('.').next().unwrap_or(&imp.path);
        let dup = !seen.insert((imp.path.as_str(), imp.is_static));
        if dup || !used.contains(simple) {
            let mut d = Diag::new(imp.range, Severity::Hint, if dup { "Duplicate import".into() } else { "Unused import".into() });
            d.code = Some(UNUSED_IMPORT.into());
            d.unnecessary = true;
            out.push(d);
        }
    }
    out
}

/// Names referenced from a doc comment: `{@link X#m(Y)}`, `@see X`, `@throws X`, and
/// Markdown (`///`) reference links `[X]`.
fn doc_references<'a>(c: &'a str, used: &mut FxHashSet<&'a str>) {
    let idents = |s: &'a str, used: &mut FxHashSet<&'a str>| {
        for w in s.split(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '$')) {
            if !w.is_empty() {
                used.insert(w);
            }
        }
    };
    if c.starts_with("/**") {
        let b = c.as_bytes();
        let mut i = 0;
        while let Some(at) = c[i..].find('@').map(|k| k + i) {
            let tag_end = c[at + 1..].find(|ch: char| !ch.is_ascii_alphabetic()).map(|k| at + 1 + k).unwrap_or(c.len());
            let tag = &c[at + 1..tag_end];
            i = tag_end;
            match tag {
                "link" | "linkplain" | "value" => {
                    let end = c[tag_end..].find('}').map(|k| tag_end + k).unwrap_or(c.len());
                    idents(&c[tag_end..end], used);
                    i = end;
                }
                "see" | "throws" | "exception" => {
                    let mut s = tag_end;
                    while s < b.len() && b[s].is_ascii_whitespace() {
                        s += 1;
                    }
                    let mut e = s;
                    let mut depth = 0;
                    while e < b.len() && (depth > 0 || !b[e].is_ascii_whitespace()) {
                        match b[e] {
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            b'*' if depth > 0 && b.get(e + 1) == Some(&b'/') => break,
                            _ => {}
                        }
                        e += 1;
                    }
                    idents(&c[s..e], used);
                    i = e;
                }
                _ => {}
            }
        }
    } else if c.starts_with("///") {
        let mut rest = c;
        while let Some(o) = rest.find('[') {
            let Some(cl) = rest[o..].find(']') else { break };
            idents(&rest[o + 1..o + cl], used);
            rest = &rest[o + cl..];
        }
    }
}

// ---------------------------------------------------------------------------------------
// javac layer

/// Parameters of a worker `diagnose` request for `path` (with its current `text`).
/// `open` are the other open documents: those on the file's sourcepath are compiled
/// from memory as well. `None` if the file is outside every source set.
pub fn javac_request(db: &Db, path: &Path, text: &str, open: &[(PathBuf, Arc<str>)]) -> Option<Value> {
    let model = &db.model;
    if model.fallback {
        return None;
    }
    let (id, _) = model.owner(path)?;
    let ss = model.source_set(id);
    let mut sets = vec![id];
    sets.extend(ss.deps.iter().copied());
    let mut sourcepath: Vec<&Path> = Vec::new();
    for s in &sets {
        for r in &model.source_set(*s).roots {
            if r.path.is_dir() && !sourcepath.contains(&r.path.as_path()) {
                sourcepath.push(&r.path);
            }
        }
    }
    // compiled classes of the project, where built (javac prefers a source edited since)
    let mut classpath = crate::classes::built_dirs(model, &coffee_crab_project::cache_dir(&model.root), &sets);
    classpath.extend(ss.jars.iter().map(|j| model.jars[j.0 as usize].path.clone()));
    let mut files = vec![json!({ "path": path, "text": text })];
    for (p, t) in open {
        if p != path && model.owner(p).is_some_and(|(o, _)| sets.contains(&o)) {
            files.push(json!({ "path": p, "text": &**t, "analyze": false }));
        }
    }
    let mut options: Vec<String> = ss.lint_args.clone();
    if options.is_empty() {
        options.push("-Xlint:all,-serial,-processing,-options,-path,-classfile,-this-escape".into());
    }
    if !options.iter().any(|o| o.contains("deprecation")) {
        options.push("-Xlint:deprecation".into());
    }
    options.extend(ss.processor_args.iter().filter(|a| *a == "--enable-preview").cloned());
    Some(json!({
        "key": format!("diag:{}", ss.display()),
        "release": ss.release,
        "sourcepath": coffee_crab_javac::path_strings(sourcepath),
        "classpath": coffee_crab_javac::path_strings(classpath.iter().map(|p| p.as_path())),
        "files": files,
        "options": options,
    }))
}

/// Byte offsets for the UTF-16 offsets javac reports.
struct Utf16Map<'a> {
    text: &'a str,
    /// byte offset of each UTF-16 unit, plus the end (only for non-ASCII text)
    map: Option<Vec<u32>>,
}

impl<'a> Utf16Map<'a> {
    fn new(text: &'a str) -> Self {
        if text.is_ascii() {
            return Utf16Map { text, map: None };
        }
        let mut map = Vec::with_capacity(text.len() + 1);
        for (b, ch) in text.char_indices() {
            for _ in 0..ch.len_utf16() {
                map.push(b as u32);
            }
        }
        map.push(text.len() as u32);
        Utf16Map { text, map: Some(map) }
    }

    fn byte(&self, off: i64) -> Option<u32> {
        if off < 0 {
            return None;
        }
        match &self.map {
            None => Some((off as usize).min(self.text.len()) as u32),
            Some(m) => Some(*m.get(off as usize).unwrap_or(m.last().unwrap())),
        }
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// The identifier at `pos`, the one after a `.` or before a `(` there.
fn token_at(text: &str, pos: u32) -> TextRange {
    let b = text.as_bytes();
    let mut p = pos as usize;
    if p >= b.len() {
        return TextRange::new(pos, pos);
    }
    if b[p] == b'.' && b.get(p + 1).is_some_and(|c| is_ident_byte(*c)) {
        p += 1;
    } else if !is_ident_byte(b[p]) && p > 0 && is_ident_byte(b[p - 1]) {
        p -= 1;
    }
    if !is_ident_byte(b[p]) {
        let end = text[p..].chars().next().map(|c| p + c.len_utf8()).unwrap_or(p);
        return TextRange::new(p as u32, end as u32);
    }
    let mut s = p;
    while s > 0 && is_ident_byte(b[s - 1]) {
        s -= 1;
    }
    let mut e = p;
    while e < b.len() && is_ident_byte(b[e]) {
        e += 1;
    }
    TextRange::new(s as u32, e as u32)
}

/// Diagnostics from a `diagnose` result, for the text that was sent.
pub fn parse_javac(result: &Value, text: &str) -> Vec<Diag> {
    let map = Utf16Map::new(text);
    let mut out = Vec::new();
    for d in result["diagnostics"].as_array().into_iter().flatten() {
        let kind = d["kind"].as_str().unwrap_or("");
        let code = d["code"].as_str().unwrap_or("").to_string();
        let mut severity = match kind {
            "ERROR" => Severity::Error,
            "WARNING" | "MANDATORY_WARNING" => Severity::Warning,
            _ => Severity::Info,
        };
        let pos = map.byte(d["pos"].as_i64().unwrap_or(-1));
        let start = map.byte(d["start"].as_i64().unwrap_or(-1)).or(pos);
        let end = map.byte(d["end"].as_i64().unwrap_or(-1));
        let Some(start) = start else {
            if severity == Severity::Info {
                continue; // file-level notes ("recompile with -Xlint")
            }
            out.push(Diag { code: Some(code), source: "javac", ..Diag::new(TextRange::new(0, 0), severity, message(d)) });
            continue;
        };
        let pos = pos.unwrap_or(start);
        let end = end.filter(|e| *e > start).unwrap_or(start);
        // a statement- or block-sized span says little: point at the token instead
        let multiline = text[start as usize..end as usize].contains('\n');
        let range = if multiline || end == start { token_at(text, pos) } else { TextRange::new(start, end) };
        let deprecated = code.starts_with("compiler.warn.has.been.deprecated");
        if deprecated && severity == Severity::Warning && code.contains("removal") {
            // keep: scheduled for removal
        } else if deprecated && severity == Severity::Warning {
            severity = Severity::Hint;
        }
        out.push(Diag { range, severity, message: message(d), code: Some(code), source: "javac", unnecessary: false, deprecated });
    }
    out
}

fn message(d: &Value) -> String {
    let m = d["message"].as_str().unwrap_or("").trim_end();
    // javac appends the source line and a caret on later lines for some messages
    m.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_heuristics() {
        let t = "foo.bar(x);";
        assert_eq!(token_at(t, 3), TextRange::new(4, 7));
        assert_eq!(token_at(t, 7), TextRange::new(4, 7));
        assert_eq!(token_at(t, 1), TextRange::new(0, 3));
    }

    #[test]
    fn utf16() {
        let t = "a\u{1F600}b = é;";
        let m = Utf16Map::new(t);
        assert_eq!(m.byte(0), Some(0));
        assert_eq!(m.byte(3), Some(5)); // after the surrogate pair
        assert_eq!(m.byte(7), Some(9)); // é
    }

    #[test]
    fn javadoc_refs() {
        let mut u = FxHashSet::default();
        doc_references("/** See {@link Foo#bar(Baz, int)} and\n * @throws QuxException when\n * @see Other */", &mut u);
        for w in ["Foo", "bar", "Baz", "QuxException", "Other"] {
            assert!(u.contains(w), "{w}");
        }
        assert!(!u.contains("when"));
        let mut u = FxHashSet::default();
        doc_references("/// Uses [List] and [the map][java.util.Map]", &mut u);
        assert!(u.contains("List") && u.contains("Map"));
    }
}
