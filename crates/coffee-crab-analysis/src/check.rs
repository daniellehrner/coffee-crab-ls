//! Whole-project resolution statistics (used by `coffee-crab-ls check-resolution` and corpus tests).

use crate::db::{Db, FileId};
use crate::sema::{type_node_for_identifier, Sema, TypeName};
use crate::summary::type_syntax;
use rayon::prelude::*;
use std::path::PathBuf;

#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub type_refs: usize,
    pub type_unresolved: usize,
    pub imports: usize,
    pub imports_unresolved: usize,
    pub unresolved: Vec<(PathBuf, u32, String)>,
}

impl Stats {
    fn merge(mut self, o: Stats) -> Stats {
        self.type_refs += o.type_refs;
        self.type_unresolved += o.type_unresolved;
        self.imports += o.imports;
        self.imports_unresolved += o.imports_unresolved;
        self.unresolved.extend(o.unresolved);
        self
    }
}

pub fn check_types(db: &Db, files: &[FileId]) -> Stats {
    files
        .par_iter()
        .map(|f| check_file(db, *f))
        .reduce(Stats::default, Stats::merge)
}

fn check_file(db: &Db, file: FileId) -> Stats {
    let mut st = Stats::default();
    let sema = Sema::new(db);
    let Some(pf) = db.parse(file) else { return st };
    let path = db.file_path(file).unwrap_or_default();
    let vis = db.visibility(db.file_source_set(file));
    for imp in &pf.summary.imports {
        if imp.is_module {
            continue;
        }
        st.imports += 1;
        let ok = if imp.wildcard {
            sema.package_exists(&imp.path, vis) || sema.resolve_fqn(&imp.path, vis).is_some()
        } else if imp.is_static {
            imp.path.rfind('.').is_some_and(|p| sema.resolve_fqn(&imp.path[..p], vis).is_some())
        } else {
            sema.resolve_fqn(&imp.path, vis).is_some()
        };
        if !ok {
            st.imports_unresolved += 1;
            st.unresolved.push((path.clone(), imp.range.start, format!("import {}", imp.path)));
        }
    }
    let src = &*pf.text;
    let mut cursor = pf.tree.walk();
    let mut stack = vec![pf.tree.root_node()];
    let _ = &mut cursor;
    while let Some(n) = stack.pop() {
        if n.kind() == "type_identifier" {
            let parent = n.parent().map(|p| p.kind()).unwrap_or("");
            let t = &src[n.start_byte()..n.end_byte()];
            if parent != "type_parameter" && t != "var" {
                let tn = type_node_for_identifier(n);
                // only count the full type (the last segment); prefixes are counted via it
                if !is_prefix_segment(tn) {
                    {
                        st.type_refs += 1;
                        let ctx = sema.ctx_at(&pf, n.start_byte() as u32);
                        let ts = type_syntax(tn, src);
                        let names: Vec<&str> = match &ts {
                            crate::summary::TypeSyntax::Named { segments, .. } => segments.iter().map(|s| s.0.as_str()).collect(),
                            _ => vec![],
                        };
                        let r = sema.resolve_type_segments(&ctx, &names);
                        if !matches!(r, Some(TypeName::Class(_)) | Some(TypeName::Var(_))) {
                            st.type_unresolved += 1;
                            st.unresolved.push((path.clone(), n.start_byte() as u32, names.join(".")));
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
    st
}

/// A non-last segment of a qualified type name (a package or an outer class).
pub fn is_prefix_segment(n: coffee_crab_syntax::Node) -> bool {
    match n.parent() {
        Some(p) if p.kind() == "scoped_type_identifier" => {
            let mut c = p.walk();
            let last = p.named_children(&mut c).filter(|x| !matches!(x.kind(), "annotation" | "marker_annotation")).last();
            last.is_none_or(|l| l.id() != n.id())
        }
        Some(p) if p.kind() == "generic_type" => p.parent().is_some_and(|gp| gp.kind() == "scoped_type_identifier" && is_prefix_segment(p)),
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------
// Member / name references inside bodies

#[derive(Default, Debug, Clone)]
pub struct BodyStats {
    /// Per kind (`call`, `field`, `name`, `new`, `mref`): (total, resolved).
    pub kinds: std::collections::BTreeMap<&'static str, (usize, usize)>,
    /// Unresolved sites: (path, offset, kind, source line).
    pub unresolved: Vec<(PathBuf, u32, &'static str, String)>,
}

impl BodyStats {
    fn merge(mut self, o: BodyStats) -> BodyStats {
        for (k, (t, r)) in o.kinds {
            let e = self.kinds.entry(k).or_default();
            e.0 += t;
            e.1 += r;
        }
        self.unresolved.extend(o.unresolved);
        self
    }
    pub fn total(&self) -> (usize, usize) {
        self.kinds.values().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    }
}

/// Classifies an identifier as a reference site to check, or `None` (declarations,
/// labels, type names, import paths).
pub fn ref_kind(n: coffee_crab_syntax::Node) -> Option<&'static str> {
    let p = n.parent()?;
    let is = |f: &str| p.child_by_field_name(f).is_some_and(|x| x.id() == n.id());
    Some(match p.kind() {
        "method_invocation" if is("name") => "call",
        "field_access" if is("field") => "field",
        "method_reference" => {
            let last = p.named_child(p.named_child_count().saturating_sub(1) as u32)?;
            if last.id() == n.id() && p.named_child_count() > 1 {
                "mref"
            } else {
                "name"
            }
        }
        "method_declaration" | "constructor_declaration" | "compact_constructor_declaration" | "annotation_type_element_declaration"
        | "class_declaration" | "interface_declaration" | "enum_declaration" | "record_declaration" | "annotation_type_declaration"
        | "enum_constant" | "formal_parameter" | "catch_formal_parameter" | "inferred_parameters" | "type_pattern"
        | "record_pattern_component" | "labeled_statement" | "break_statement" | "continue_statement" | "scoped_identifier"
        | "import_declaration" | "package_declaration" | "marker_annotation" | "annotation" | "receiver_parameter"
        | "module_declaration" | "requires_module_directive" | "exports_module_directive" | "opens_module_directive"
        | "uses_module_directive" | "provides_module_directive" => return None,
        "variable_declarator" | "resource" | "enhanced_for_statement" | "instanceof_expression" if is("name") => return None,
        "lambda_expression" if is("parameters") => return None,
        "element_value_pair" if is("key") => return None,
        _ => "name",
    })
}

pub fn check_bodies(db: &Db, files: &[FileId], keep_unresolved: bool) -> BodyStats {
    let pool = rayon::ThreadPoolBuilder::new().stack_size(64 << 20).build().expect("thread pool");
    pool.install(|| files.par_iter().map(|f| check_body_file(db, *f, keep_unresolved)).reduce(BodyStats::default, BodyStats::merge))
}

fn check_body_file(db: &Db, file: FileId, keep: bool) -> BodyStats {
    let mut st = BodyStats::default();
    let sema = Sema::new(db);
    let Some(pf) = db.parse(file) else { return st };
    let path = db.file_path(file).unwrap_or_default();
    let body = crate::body::Body::new(sema, &pf);
    let src = &*pf.text;
    let mut stack = vec![pf.tree.root_node()];
    while let Some(n) = stack.pop() {
        let mut kind = None;
        let mut ok = false;
        match n.kind() {
            "identifier" => {
                if let Some(k) = ref_kind(n) {
                    kind = Some(k);
                    ok = body.symbol_of(n).is_some() || is_array_length(&body, n);
                }
            }
            "object_creation_expression" if coffee_crab_syntax::child_of_kind(n, "class_body").is_none() => {
                kind = Some("new");
                ok = body.call(n).is_some_and(|c| c.method.is_some());
            }
            _ => {}
        }
        if let Some(k) = kind {
            let e = st.kinds.entry(k).or_default();
            e.0 += 1;
            if ok {
                e.1 += 1;
            } else if keep {
                let start = src[..n.start_byte()].rfind('\n').map(|i| i + 1).unwrap_or(0);
                let end = src[n.start_byte()..].find('\n').map(|i| i + n.start_byte()).unwrap_or(src.len());
                st.unresolved.push((path.clone(), n.start_byte() as u32, k, src[start..end].trim().to_string()));
            }
        }
        let mut c = n.walk();
        for ch in n.named_children(&mut c) {
            stack.push(ch);
        }
    }
    st
}

fn is_array_length(body: &crate::body::Body, n: coffee_crab_syntax::Node) -> bool {
    n.parent().is_some_and(|p| p.kind() == "field_access" && matches!(body.resolve_name(p), Some(crate::body::NameRes::ArrayLength)))
}
