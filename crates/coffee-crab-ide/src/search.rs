//! Searches over the workspace: references, implementations, type and call
//! hierarchies.
//!
//! References use the identifier index to find candidate files (narrowed by source-set
//! visibility), then resolve every matching identifier in them with the body analyser,
//! in parallel.

use crate::nav::{self, file_of, DeclLoc};
use coffee_crab_analysis::body::Body;
use coffee_crab_analysis::db::{Db, FileId, TypeId};
use coffee_crab_analysis::sema::Sema;
use coffee_crab_analysis::summary::flags;
use coffee_crab_analysis::symbol::Symbol;
use coffee_crab_analysis::types::{DeclRef, MethodId, TvOwner, Type};
use coffee_crab_syntax::{Node, TextRange};
use rayon::prelude::*;
use rustc_hash::FxHashSet;
use smol_str::SmolStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug)]
pub struct Cancelled;

/// A reference to a symbol.
#[derive(Clone, Debug)]
pub struct RefSite {
    pub path: PathBuf,
    pub range: TextRange,
    /// The enclosing method, constructor, field or type declaration.
    pub container: Option<Symbol>,
}

/// The identifier that references to `sym` are spelled with.
fn search_name(sema: &Sema, sym: &Symbol) -> Option<SmolStr> {
    Some(match sym {
        Symbol::Type(t) => sema.header(*t).name.clone(),
        Symbol::Method(m) => {
            let members = sema.members(m.owner);
            let mi = members.methods.get(m.index as usize)?;
            if mi.is_ctor { sema.header(m.owner).name.clone() } else { mi.name.clone() }
        }
        Symbol::Field(f) => sema.members(f.owner).fields.get(f.index as usize)?.name.clone(),
        Symbol::Local { name, .. } => name.clone(),
        Symbol::TypeParam { name, .. } => name.clone(),
        Symbol::Package(_) => return None,
    })
}

fn decl_file(sema: &Sema, t: TypeId) -> Option<FileId> {
    match t {
        TypeId::Source { file, .. } => Some(file),
        TypeId::Lib { .. } => {
            let _ = sema;
            None
        }
    }
}

/// Files that can contain references to `sym`.
fn candidate_files(db: &Db, sema: &Sema, sym: &Symbol, name: &str) -> Vec<FileId> {
    let (owner, private) = match sym {
        Symbol::Local { file, .. } => return vec![*file],
        Symbol::TypeParam { owner, .. } => {
            let t = match owner {
                TvOwner::Class(t) => *t,
                TvOwner::Method(m) => m.owner,
                _ => return vec![],
            };
            return decl_file(sema, t).into_iter().collect();
        }
        Symbol::Package(_) => return vec![],
        Symbol::Type(t) => (*t, sema.header(*t).flags & flags::PRIVATE != 0),
        Symbol::Method(m) => (m.owner, sema.members(m.owner).methods.get(m.index as usize).is_some_and(|x| x.flags & flags::PRIVATE != 0)),
        Symbol::Field(f) => (f.owner, sema.members(f.owner).fields.get(f.index as usize).is_some_and(|x| x.flags & flags::PRIVATE != 0)),
    };
    if private {
        if let Some(f) = decl_file(sema, owner) {
            return vec![f];
        }
    }
    let mut files = db.files_with_ident(name);
    match owner {
        TypeId::Source { file, .. } => {
            if let Some(s) = db.file_source_set(file) {
                files.retain(|f| db.visibility(db.file_source_set(*f)).sees_set(s));
            }
        }
        TypeId::Lib { archive, .. } => files.retain(|f| db.visibility(db.file_source_set(*f)).sees_archive(archive)),
    }
    files
}

/// All references to `sym` in the workspace (declarations included).
pub fn find_references(db: &Db, sym: &Symbol, cancel: &AtomicBool) -> Result<Vec<RefSite>, Cancelled> {
    let sema = Sema::new(db);
    let Some(name) = search_name(&sema, sym) else { return Ok(vec![]) };
    let files = candidate_files(db, &sema, sym, &name);
    let ctor = match sym {
        Symbol::Method(m) => sema.members(m.owner).methods.get(m.index as usize).is_some_and(|x| x.is_ctor),
        _ => false,
    };
    let mut sites: Vec<RefSite> = files
        .par_iter()
        .flat_map_iter(|f| if cancel.load(Ordering::Relaxed) { vec![] } else { refs_in_file(db, *f, sym, &name, ctor) })
        .collect();
    if cancel.load(Ordering::Relaxed) {
        return Err(Cancelled);
    }
    sites.sort_by(|a, b| a.path.cmp(&b.path).then(a.range.start.cmp(&b.range.start)));
    sites.dedup_by(|a, b| a.path == b.path && a.range == b.range);
    Ok(sites)
}

fn refs_in_file(db: &Db, file: FileId, sym: &Symbol, name: &str, ctor: bool) -> Vec<RefSite> {
    let (Some(pf), Some(path)) = (db.parse(file), db.file_path(file)) else { return vec![] };
    let body = Body::new(Sema::new(db), &pf);
    let ctor_of_type = |s: &Symbol| match (sym, s) {
        (Symbol::Type(t), Symbol::Method(m)) if m.owner == *t => body.sema.members(m.owner).methods.get(m.index as usize).is_some_and(|x| x.is_ctor),
        _ => false,
    };
    let mut out = Vec::new();
    let mut stack = vec![pf.tree.root_node()];
    while let Some(n) = stack.pop() {
        let k = n.kind();
        let hit = match k {
            "identifier" | "type_identifier" if &pf.text[n.start_byte()..n.end_byte()] == name => {
                body.symbol_of(n).filter(|s| s == sym || ctor_of_type(s)).map(|_| n)
            }
            "explicit_constructor_invocation" if ctor => body
                .call(n)
                .filter(|c| c.method.map(Symbol::Method).as_ref() == Some(sym))
                .and_then(|_| n.child_by_field_name("constructor")),
            "enum_constant" if ctor => {
                body.call(n).filter(|c| c.method.map(Symbol::Method).as_ref() == Some(sym)).and_then(|_| n.child_by_field_name("name"))
            }
            _ => None,
        };
        if let Some(h) = hit {
            out.push(RefSite { path: path.clone(), range: TextRange::of(h), container: container_of(&body, h) });
        }
        let mut c = n.walk();
        stack.extend(n.children(&mut c));
    }
    out
}

/// The method, constructor, field or type whose declaration encloses `n`.
pub fn container_of<'a>(body: &Body<'a>, n: Node<'a>) -> Option<Symbol> {
    let mut cur = n.parent();
    let mut prev = n;
    while let Some(p) = cur {
        match p.kind() {
            "method_declaration" | "constructor_declaration" | "compact_constructor_declaration" | "annotation_type_element_declaration" => {
                if let Some(name) = p.child_by_field_name("name") {
                    if name.id() != prev.id() {
                        return body.symbol_of(name);
                    }
                }
            }
            "field_declaration" | "constant_declaration" => {
                let mut c = p.walk();
                let decl = p.children_by_field_name("declarator", &mut c).find(|d| d.start_byte() <= n.start_byte() && n.end_byte() <= d.end_byte());
                if let Some(name) = decl.and_then(|d| d.child_by_field_name("name")) {
                    if name.id() != n.id() {
                        return body.symbol_of(name);
                    }
                }
            }
            "enum_constant" => {
                if let Some(name) = p.child_by_field_name("name") {
                    if name.id() != n.id() {
                        return body.symbol_of(name);
                    }
                }
            }
            "class_declaration" | "interface_declaration" | "enum_declaration" | "record_declaration" | "annotation_type_declaration" => {
                if let Some(name) = p.child_by_field_name("name") {
                    if name.id() != n.id() {
                        return body.symbol_of(name);
                    }
                }
            }
            _ => {}
        }
        prev = p;
        cur = p.parent();
    }
    None
}

/// References as locations, optionally without the declaration itself.
pub fn references(db: &Db, sym: &Symbol, include_decl: bool, cancel: &AtomicBool) -> Result<Vec<RefSite>, Cancelled> {
    let mut sites = find_references(db, sym, cancel)?;
    let decl = nav::declaration(db, sym);
    match (&decl, include_decl) {
        (Some(d), false) => sites.retain(|s| !(s.path == d.path && s.range == d.name)),
        (Some(d), true) if !sites.iter().any(|s| s.path == d.path && s.range == d.name) => {
            sites.insert(0, RefSite { path: d.path.clone(), range: d.name, container: None })
        }
        _ => {}
    }
    Ok(sites)
}

// ---------------------------------------------------------------------- hierarchies

/// Direct subtypes among the source types (confirmed by resolution).
pub fn direct_subtypes(db: &Db, t: TypeId) -> Vec<TypeId> {
    let sema = Sema::new(db);
    let name = sema.header(t).name.clone();
    let cands = db.index.read().subtypes_by_name.get(&name).cloned().unwrap_or_default();
    let mut out: Vec<TypeId> = cands.into_iter().filter(|c| sema.header(*c).supertypes().any(|s| s.class_id() == Some(t))).collect();
    out.sort();
    out.dedup();
    out
}

/// Transitive source subtypes.
pub fn all_subtypes(db: &Db, t: TypeId) -> Vec<TypeId> {
    let mut seen = FxHashSet::default();
    let mut out = Vec::new();
    let mut queue = vec![t];
    while let Some(c) = queue.pop() {
        for s in direct_subtypes(db, c) {
            if seen.insert(s) {
                out.push(s);
                queue.push(s);
            }
        }
    }
    out
}

/// Direct supertypes (superclass first).
pub fn supertypes(db: &Db, t: TypeId) -> Vec<TypeId> {
    let sema = Sema::new(db);
    let h = sema.header(t);
    h.supertypes().filter_map(Type::class_id).collect()
}

/// Methods overriding `m` in source subtypes of its class.
pub fn overriders(db: &Db, m: MethodId) -> Vec<MethodId> {
    let sema = Sema::new(db);
    let members = sema.members(m.owner);
    let Some(mi) = members.methods.get(m.index as usize) else { return vec![] };
    if mi.is_ctor || mi.is_static() || mi.flags & flags::PRIVATE != 0 {
        return vec![];
    }
    let mut out = Vec::new();
    for s in all_subtypes(db, m.owner) {
        let this = sema.header(s).this_type();
        let Some(sup) = sema.as_super(&this, m.owner) else { continue };
        let subst = sup.as_class().map(|c| sema.class_subst(c)).unwrap_or_default();
        let want = sema.erased_params(&mi.params.iter().map(|p| sema.subst(p, &subst)).collect::<Vec<_>>());
        let sm = sema.members(s);
        for (i, x) in sm.methods.iter().enumerate() {
            if x.is_ctor || x.is_static() || x.name != mi.name || x.params.len() != mi.params.len() {
                continue;
            }
            if x.erased_params == want || x.erased_params == mi.erased_params || !mi.type_params.is_empty() {
                out.push(MethodId { owner: s, index: i as u32 });
            }
        }
    }
    out
}

/// Implementations of a type (subtypes) or method (overriders).
pub fn implementations(db: &Db, sym: &Symbol) -> Vec<DeclLoc> {
    let syms: Vec<Symbol> = match sym {
        Symbol::Type(t) => all_subtypes(db, *t).into_iter().map(Symbol::Type).collect(),
        Symbol::Method(m) => overriders(db, *m).into_iter().map(Symbol::Method).collect(),
        _ => vec![],
    };
    syms.iter().filter_map(|s| nav::declaration(db, s)).collect()
}

/// Calls made from a method's body, grouped by callee (in order of first call).
pub fn outgoing_calls(db: &Db, m: MethodId) -> Vec<(Symbol, PathBuf, Vec<TextRange>)> {
    let sema = Sema::new(db);
    let members = sema.members(m.owner);
    let Some(mi) = members.methods.get(m.index as usize) else { return vec![] };
    let DeclRef::Source { file, name_range, .. } = mi.decl else { return vec![] };
    let (Some(pf), Some(path)) = (db.parse(file), db.file_path(file)) else { return vec![] };
    let Some(decl) = nav::decl_node(&pf.tree, name_range) else { return vec![] };
    let Some(bnode) = decl.child_by_field_name("body") else { return vec![] };
    let body = Body::new(Sema::new(db), &pf);
    let mut out: Vec<(Symbol, PathBuf, Vec<TextRange>)> = Vec::new();
    let mut add = |s: Symbol, r: TextRange| match out.iter_mut().find(|(x, _, _)| *x == s) {
        Some((_, _, rs)) => rs.push(r),
        None => out.push((s, path.clone(), vec![r])),
    };
    let mut stack = vec![bnode];
    let mut order: Vec<Node> = Vec::new();
    while let Some(n) = stack.pop() {
        order.push(n);
        let mut c = n.walk();
        let kids: Vec<Node> = n.children(&mut c).collect();
        stack.extend(kids.into_iter().rev());
    }
    for n in order {
        match n.kind() {
            "method_invocation" => {
                if let (Some(c), Some(name)) = (body.call(n), n.child_by_field_name("name")) {
                    if let Some(mm) = c.method {
                        add(Symbol::Method(mm), TextRange::of(name));
                    }
                }
            }
            "object_creation_expression" => {
                if let (Some(c), Some(t)) = (body.call(n), n.child_by_field_name("type")) {
                    if let Some(mm) = c.method {
                        add(Symbol::Method(mm), TextRange::of(t));
                    }
                }
            }
            "explicit_constructor_invocation" => {
                if let (Some(c), Some(k)) = (body.call(n), n.child_by_field_name("constructor")) {
                    if let Some(mm) = c.method {
                        add(Symbol::Method(mm), TextRange::of(k));
                    }
                }
            }
            "method_reference" => {
                if let Some((mm, _)) = body.mref(n) {
                    let last = n.named_child(n.named_child_count().saturating_sub(1) as u32).unwrap_or(n);
                    add(Symbol::Method(mm), TextRange::of(last));
                }
            }
            _ => {}
        }
    }
    out
}

/// Callers of a method, grouped by the enclosing declaration.
pub fn incoming_calls(db: &Db, m: MethodId, cancel: &AtomicBool) -> Result<Vec<(Symbol, PathBuf, Vec<TextRange>)>, Cancelled> {
    let sym = Symbol::Method(m);
    let sites = find_references(db, &sym, cancel)?;
    let decl = nav::declaration(db, &sym);
    let mut out: Vec<(Symbol, PathBuf, Vec<TextRange>)> = Vec::new();
    for s in sites {
        if decl.as_ref().is_some_and(|d| d.path == s.path && d.name == s.range) {
            continue;
        }
        let Some(c) = s.container else { continue };
        match out.iter_mut().find(|(x, p, _)| *x == c && *p == s.path) {
            Some((_, _, rs)) => rs.push(s.range),
            None => out.push((c, s.path.clone(), vec![s.range])),
        }
    }
    let _ = file_of;
    Ok(out)
}
