//! Hover: the declaration's signature, its container and its documentation.

use crate::javadoc;
use crate::nav::{self, file_of};
use coffee_crab_analysis::body::Body;
use coffee_crab_analysis::db::{Db, TypeId};
use coffee_crab_analysis::sema::Sema;
use coffee_crab_analysis::summary::{flags, TypeKind};
use coffee_crab_analysis::symbol::Symbol;
use coffee_crab_analysis::types::{MethodInfo, TvOwner, Type, TypeParamInfo};
use coffee_crab_syntax::TextRange;
use std::fmt::Write as _;
use std::path::Path;

pub struct HoverInfo {
    pub markdown: String,
    pub range: TextRange,
}

pub fn hover(db: &Db, path: &Path, offset: u32) -> Option<HoverInfo> {
    let (sym, range) = nav::symbol_at(db, path, offset)?;
    let sema = Sema::new(db);
    let mut md = String::new();
    let sig = signature(db, &sema, &sym)?;
    let _ = write!(md, "```java\n{sig}\n```");
    if let Some(c) = container(&sema, &sym) {
        let _ = write!(md, "\n\n{c}");
    }
    if let Some(doc) = documentation(db, &sym) {
        if !doc.is_empty() {
            let _ = write!(md, "\n\n---\n\n{doc}");
        }
    }
    Some(HoverInfo { markdown: md, range })
}

/// Java-like declaration of a symbol.
pub fn signature(db: &Db, sema: &Sema, sym: &Symbol) -> Option<String> {
    let mut out = String::new();
    match sym {
        Symbol::Type(t) => type_signature(sema, *t, &mut out),
        Symbol::Method(m) => {
            let members = sema.members(m.owner);
            let mi = members.methods.get(m.index as usize)?;
            let h = sema.header(m.owner);
            let mut mi = mi.clone();
            if matches!(m.owner, TypeId::Lib { .. }) {
                if let Some(names) = source_param_names(db, sym).filter(|n| n.len() == mi.params.len()) {
                    mi.param_names = names;
                }
            }
            method_signature(sema, &h.name, h.is_interface(), &mi, &mut out);
        }
        Symbol::Field(f) => {
            let members = sema.members(f.owner);
            let fi = members.fields.get(f.index as usize)?;
            let h = sema.header(f.owner);
            if fi.flags & flags::ENUM_CONSTANT != 0 {
                let _ = write!(out, "{}.{}", h.name, fi.name);
            } else {
                let mut fl = fi.flags;
                if h.is_interface() {
                    fl &= !(flags::PUBLIC | flags::STATIC | flags::FINAL);
                }
                modifiers(fl, &mut out);
                let _ = write!(out, "{} {}", sema.display(&fi.ty), fi.name);
                if let Some(c) = &fi.constant {
                    let _ = write!(out, " = {c}");
                }
            }
        }
        Symbol::Local { file, decl, name } => {
            let pf = db.parse(*file)?;
            let body = Body::new(Sema::new(db), &pf);
            let id = coffee_crab_syntax::node_at_offset(&pf.tree, decl.start)?;
            let ty = body.decl_type(id);
            let fin = id.parent().and_then(|p| p.parent()).and_then(|d| d.named_child(0)).is_some_and(|m| {
                m.kind() == "modifiers" && pf.text[m.start_byte()..m.end_byte()].split_whitespace().any(|w| w == "final")
            });
            let _ = write!(out, "{}{} {name}", if fin { "final " } else { "" }, sema.display(&ty));
        }
        Symbol::TypeParam { owner, index, name } => {
            let tp = match owner {
                TvOwner::Class(t) => sema.header(*t).type_params.get(*index as usize).cloned(),
                TvOwner::Method(m) => sema.members(m.owner).methods.get(m.index as usize).and_then(|x| x.type_params.get(*index as usize).cloned()),
                _ => None,
            };
            out.push_str(name);
            if let Some(tp) = tp {
                bounds(sema, &tp, &mut out);
            }
        }
        Symbol::Package(p) => {
            let _ = write!(out, "package {p}");
        }
    }
    Some(out)
}

/// Parameter names of a library method from its mirrored source (class files often
/// lack them).
fn source_param_names(db: &Db, sym: &Symbol) -> Option<Vec<smol_str::SmolStr>> {
    let loc = nav::declaration(db, sym)?;
    let summary = db.summary(file_of(db, &loc.path)?)?;
    let m = summary.types.iter().flat_map(|t| t.methods.iter()).find(|m| m.name_range == loc.name)?;
    Some(m.params.iter().map(|p| p.name.clone()).collect())
}

fn container(sema: &Sema, sym: &Symbol) -> Option<String> {
    let owner = match sym {
        Symbol::Method(m) => m.owner,
        Symbol::Field(f) => f.owner,
        Symbol::Type(t) => {
            let h = sema.header(*t);
            return match h.outer {
                Some(o) => Some(format!("in `{}`", sema.header(o).qualified)),
                None => {
                    let p = sema.package_of(*t);
                    (!p.is_empty()).then(|| format!("in `{p}`"))
                }
            };
        }
        _ => return None,
    };
    Some(format!("in `{}`", sema.header(owner).qualified))
}

fn documentation(db: &Db, sym: &Symbol) -> Option<String> {
    if matches!(sym, Symbol::Local { .. } | Symbol::Package(_) | Symbol::TypeParam { .. }) {
        return None;
    }
    let loc = nav::declaration(db, sym)?;
    let file = file_of(db, &loc.path)?;
    let pf = db.parse(file)?;
    let decl = nav::decl_node(&pf.tree, loc.name)?;
    let doc = coffee_crab_syntax::doc::doc_comment(decl, &pf.text)?;
    Some(javadoc::to_markdown(&doc))
}

pub(crate) fn modifiers(f: u32, out: &mut String) {
    for (bit, kw) in [
        (flags::PUBLIC, "public "),
        (flags::PROTECTED, "protected "),
        (flags::PRIVATE, "private "),
        (flags::ABSTRACT, "abstract "),
        (flags::DEFAULT, "default "),
        (flags::STATIC, "static "),
        (flags::FINAL, "final "),
        (flags::SEALED, "sealed "),
        (flags::NON_SEALED, "non-sealed "),
        (flags::SYNCHRONIZED, "synchronized "),
        (flags::NATIVE, "native "),
    ] {
        if f & bit != 0 {
            out.push_str(kw);
        }
    }
}

fn bounds(sema: &Sema, tp: &TypeParamInfo, out: &mut String) {
    let obj = sema.object_type();
    let bs: Vec<&Type> = tp.bounds.iter().filter(|b| !(b.class_id().is_some() && b.class_id() == obj)).collect();
    for (j, b) in bs.iter().enumerate() {
        out.push_str(if j == 0 { " extends " } else { " & " });
        out.push_str(&sema.display(b));
    }
}

fn type_params(sema: &Sema, tps: &[TypeParamInfo], out: &mut String) {
    if tps.is_empty() {
        return;
    }
    out.push('<');
    for (i, tp) in tps.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&tp.name);
        bounds(sema, tp, out);
    }
    out.push('>');
}

fn type_signature(sema: &Sema, t: TypeId, out: &mut String) {
    let h = sema.header(t);
    let kw = match h.kind {
        TypeKind::Class => "class",
        TypeKind::Interface => "interface",
        TypeKind::Enum => "enum",
        TypeKind::Record => "record",
        TypeKind::Annotation => "@interface",
    };
    let mut f = h.flags & (flags::PUBLIC | flags::PROTECTED | flags::PRIVATE | flags::ABSTRACT | flags::STATIC | flags::FINAL | flags::SEALED | flags::NON_SEALED);
    if h.is_interface() || h.kind == TypeKind::Enum {
        f &= !flags::ABSTRACT;
    }
    if matches!(h.kind, TypeKind::Enum | TypeKind::Record) {
        f &= !flags::FINAL;
    }
    if h.outer.is_none() {
        f &= !flags::STATIC;
    }
    modifiers(f, out);
    let _ = write!(out, "{kw} {}", h.name);
    if let TypeKind::Record = h.kind {
        // components are the record's canonical constructor parameters
        let members = sema.members(t);
        if let Some(c) = members.methods.iter().find(|m| m.is_ctor && m.param_names.len() == m.params.len() && !m.params.is_empty()) {
            type_params(sema, &h.type_params, out);
            out.push('(');
            for (i, (p, n)) in c.params.iter().zip(c.param_names.iter()).enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{} {n}", sema.display(p));
            }
            out.push(')');
        } else {
            type_params(sema, &h.type_params, out);
        }
    } else {
        type_params(sema, &h.type_params, out);
    }
    if !h.is_interface() {
        if let Some(s) = &h.superclass {
            let d = sema.display(s);
            if !(d == "Object" || d.starts_with("Enum<") || d == "Record") {
                let _ = write!(out, "\n    extends {d}");
            }
        }
    }
    let ifaces: Vec<String> = h.interfaces.iter().map(|i| sema.display(i)).filter(|i| !(h.kind == TypeKind::Annotation && i == "Annotation")).collect();
    if !ifaces.is_empty() {
        let _ = write!(out, "\n    {} {}", if h.is_interface() { "extends" } else { "implements" }, ifaces.join(", "));
    }
}

fn method_signature(sema: &Sema, class_name: &str, in_interface: bool, mi: &MethodInfo, out: &mut String) {
    let mut f = mi.flags & !(flags::VARARGS | flags::DEPRECATED | flags::SYNTHETIC | flags::TRANSIENT | flags::VOLATILE);
    if in_interface {
        f &= !(flags::PUBLIC | flags::ABSTRACT);
    }
    modifiers(f, out);
    if !mi.type_params.is_empty() {
        type_params(sema, &mi.type_params, out);
        out.push(' ');
    }
    if mi.is_ctor {
        out.push_str(class_name);
    } else {
        let _ = write!(out, "{} {}", sema.display(&mi.ret), mi.name);
    }
    out.push('(');
    let n = mi.params.len();
    let multiline = n > 3;
    for (i, p) in mi.params.iter().enumerate() {
        if i > 0 {
            out.push(',');
            if !multiline {
                out.push(' ');
            }
        }
        if multiline {
            out.push_str("\n    ");
        }
        let name = mi.param_names.get(i).filter(|s| !s.is_empty()).map(|s| s.to_string()).unwrap_or_else(|| format!("arg{i}"));
        match p {
            Type::Array(e) if i + 1 == n && mi.is_varargs() => {
                let _ = write!(out, "{}... {name}", sema.display(e));
            }
            _ => {
                let _ = write!(out, "{} {name}", sema.display(p));
            }
        }
    }
    if multiline {
        out.push('\n');
    }
    out.push(')');
    if !mi.throws.is_empty() {
        let ts: Vec<String> = mi.throws.iter().map(|t| sema.display(t)).collect();
        let _ = write!(out, " throws {}", ts.join(", "));
    }
}
