//! Navigation basics: the symbol under the cursor, where symbols are declared, and
//! stable handles for symbols that cross the LSP boundary.

use crate::libsrc::{self, Member};
use coffee_crab_analysis::body::Body;
use coffee_crab_analysis::db::{ArchiveId, Db, FileId, TypeId};
use coffee_crab_analysis::sema::Sema;
use coffee_crab_analysis::summary::is_type_decl;
use coffee_crab_analysis::symbol::Symbol;
use coffee_crab_analysis::types::{DeclRef, FieldId, MethodId, TvOwner};
use coffee_crab_syntax::{Node, TextRange};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// A byte range in a file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileRange {
    pub path: PathBuf,
    pub range: TextRange,
}

/// A declaration: its name and full ranges.
#[derive(Clone, Debug)]
pub struct DeclLoc {
    pub path: PathBuf,
    pub name: TextRange,
    pub full: TextRange,
}

impl DeclLoc {
    pub fn name_range(&self) -> FileRange {
        FileRange { path: self.path.clone(), range: self.name }
    }
}

/// The file id for a path, adding loose (or library mirror) files on demand.
pub fn file_of(db: &Db, path: &Path) -> Option<FileId> {
    db.file_id(path).or_else(|| path.extension().is_some_and(|e| e == "java").then(|| db.ensure_file(path)))
}

/// The symbol at a byte offset and the range of the identifier (or keyword) there.
pub fn symbol_at(db: &Db, path: &Path, offset: u32) -> Option<(Symbol, TextRange)> {
    let file = file_of(db, path)?;
    let pf = db.parse(file)?;
    let body = Body::new(Sema::new(db), &pf);
    let node = coffee_crab_syntax::node_at_offset(&pf.tree, offset)?;
    let sym = match node.kind() {
        "this" | "super" => keyword_symbol(&body, node)?,
        _ => body.symbol_of(node)?,
    };
    Some((canonical(db, sym), TextRange::of(node)))
}

/// `this(...)` / `super(...)`: the invoked constructor.
fn keyword_symbol<'a>(body: &Body<'a>, node: Node<'a>) -> Option<Symbol> {
    let p = node.parent()?;
    if p.kind() == "explicit_constructor_invocation" && p.child_by_field_name("constructor").is_some_and(|c| c.id() == node.id()) {
        return body.call(p)?.method.map(Symbol::Method);
    }
    None
}

/// Symbols declared in a library mirror file denote the library class (or member).
pub fn canonical(db: &Db, sym: Symbol) -> Symbol {
    let sema = Sema::new(db);
    let lib_of = |t: TypeId| -> Option<TypeId> {
        match t {
            TypeId::Source { file, .. } if db.is_detached(file) => sema.find_lib_type(&sema.header(t).binary, db.visibility(None)),
            _ => None,
        }
    };
    match &sym {
        Symbol::Type(t) => lib_of(*t).map(Symbol::Type).unwrap_or(sym),
        Symbol::Method(m) => {
            let Some(lt) = lib_of(m.owner) else { return sym };
            let members = sema.members(m.owner);
            let Some(mi) = members.methods.get(m.index as usize) else { return sym };
            let lm = sema.members(lt);
            lm.methods
                .iter()
                .position(|x| x.is_ctor == mi.is_ctor && x.name == mi.name && x.erased_params == mi.erased_params)
                .or_else(|| lm.methods.iter().position(|x| x.is_ctor == mi.is_ctor && x.name == mi.name && x.params.len() == mi.params.len()))
                .map(|i| Symbol::Method(MethodId { owner: lt, index: i as u32 }))
                .unwrap_or(sym)
        }
        Symbol::Field(f) => {
            let Some(lt) = lib_of(f.owner) else { return sym };
            let members = sema.members(f.owner);
            let Some(fi) = members.fields.get(f.index as usize) else { return sym };
            sema.members(lt).fields.iter().position(|x| x.name == fi.name).map(|i| Symbol::Field(FieldId { owner: lt, index: i as u32 })).unwrap_or(sym)
        }
        _ => sym,
    }
}

/// Where a symbol is declared (library declarations in their mirrored source).
pub fn declaration(db: &Db, sym: &Symbol) -> Option<DeclLoc> {
    let sema = Sema::new(db);
    let src = |d: DeclRef| -> Option<DeclLoc> {
        match d {
            DeclRef::Source { file, name_range, range } => Some(DeclLoc { path: db.file_path(file)?, name: name_range, full: range }),
            DeclRef::Lib { .. } => None,
        }
    };
    match sym {
        Symbol::Type(t) => match sema.header(*t).decl {
            DeclRef::Lib { archive, .. } => lib_decl(db, &sema, archive, *t, Member::Type),
            d => src(d),
        },
        Symbol::Method(m) => {
            let members = sema.members(m.owner);
            let mi = members.methods.get(m.index as usize)?;
            match (mi.decl, m.owner) {
                (DeclRef::Source { .. }, _) => src(mi.decl),
                (_, TypeId::Lib { archive, .. }) => lib_decl(db, &sema, archive, m.owner, Member::Method(mi)),
                _ => declaration(db, &Symbol::Type(m.owner)),
            }
        }
        Symbol::Field(f) => {
            let members = sema.members(f.owner);
            let fi = members.fields.get(f.index as usize)?;
            match (fi.decl, f.owner) {
                (DeclRef::Source { .. }, _) => src(fi.decl),
                (_, TypeId::Lib { archive, .. }) => lib_decl(db, &sema, archive, f.owner, Member::Field(&fi.name)),
                _ => declaration(db, &Symbol::Type(f.owner)),
            }
        }
        Symbol::Local { file, decl, .. } => Some(DeclLoc { path: db.file_path(*file)?, name: *decl, full: *decl }),
        Symbol::TypeParam { owner, index, .. } => {
            let d = match owner {
                TvOwner::Class(t) => sema.header(*t).type_params.get(*index as usize)?.decl,
                TvOwner::Method(m) => sema.members(m.owner).methods.get(m.index as usize)?.type_params.get(*index as usize)?.decl,
                _ => None,
            }?;
            src(d)
        }
        Symbol::Package(_) => None,
    }
}

fn lib_decl(db: &Db, sema: &Sema, archive: ArchiveId, t: TypeId, member: Member) -> Option<DeclLoc> {
    let binary = sema.header(t).binary.clone();
    let (path, _) = libsrc::mirror(db, archive, &binary)?;
    let file = file_of(db, &path)?;
    let summary = db.summary(file)?;
    let (name, full) = libsrc::locate(&summary, &binary, member)?;
    Some(DeclLoc { path, name, full })
}

/// The declaration node at a declaration's name range (for doc comments).
pub fn decl_node<'t>(tree: &'t coffee_crab_syntax::Tree, name: TextRange) -> Option<Node<'t>> {
    let mut n = tree.root_node().descendant_for_byte_range(name.start as usize, name.end as usize)?;
    loop {
        let k = n.kind();
        if is_type_decl(k)
            || matches!(
                k,
                "method_declaration"
                    | "constructor_declaration"
                    | "compact_constructor_declaration"
                    | "field_declaration"
                    | "constant_declaration"
                    | "enum_constant"
                    | "annotation_type_element_declaration"
            )
        {
            return Some(n);
        }
        n = n.parent()?;
    }
}

// ---------------------------------------------------------------------- symbol handles

fn type_to_json(t: TypeId) -> Value {
    match t {
        TypeId::Source { file, idx } => json!({ "f": file.0, "i": idx }),
        TypeId::Lib { archive, entry } => json!({ "a": archive.0, "e": entry }),
    }
}

fn type_from_json(v: &Value) -> Option<TypeId> {
    if let (Some(f), Some(i)) = (v["f"].as_u64(), v["i"].as_u64()) {
        return Some(TypeId::Source { file: FileId(f as u32), idx: i as u32 });
    }
    Some(TypeId::Lib { archive: ArchiveId(v["a"].as_u64()? as u32), entry: v["e"].as_u64()? as u32 })
}

/// A JSON handle for a type or member symbol (hierarchy item `data`).
pub fn symbol_to_json(sym: &Symbol) -> Option<Value> {
    Some(match sym {
        Symbol::Type(t) => json!({ "t": type_to_json(*t) }),
        Symbol::Method(m) => json!({ "m": type_to_json(m.owner), "n": m.index }),
        Symbol::Field(f) => json!({ "fd": type_to_json(f.owner), "n": f.index }),
        _ => return None,
    })
}

pub fn symbol_from_json(v: &Value) -> Option<Symbol> {
    if let Some(t) = v.get("t") {
        return Some(Symbol::Type(type_from_json(t)?));
    }
    let n = v["n"].as_u64()? as u32;
    if let Some(t) = v.get("m") {
        return Some(Symbol::Method(MethodId { owner: type_from_json(t)?, index: n }));
    }
    Some(Symbol::Field(FieldId { owner: type_from_json(v.get("fd")?)?, index: n }))
}
