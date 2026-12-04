//! Method-body analysis: local scopes, expression types, overload resolution and type
//! inference, and symbol resolution at identifiers.
//!
//! A [`Body`] analyses one parsed file lazily: every query computes only what it needs
//! and memoises it. Poly expressions (lambdas, method references, generic calls) take
//! their type from the enclosing context; arguments are first typed *provisionally*
//! (without a target) for overload resolution, in a memo layer that is discarded.

mod call;
mod expr;
mod scope;

use crate::db::{FileId, ParsedFile, TypeId};
use crate::sema::{Ctx, Sema, TypeName};
use crate::summary::type_syntax;
use crate::symbol::Symbol;
use crate::types::*;
use coffee_crab_syntax::{Node, TextRange};
use rustc_hash::{FxHashMap, FxHashSet};
use smol_str::SmolStr;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub use call::CallRes;

/// What a name (or qualified name) in expression position denotes.
#[derive(Clone, Debug)]
pub enum NameRes {
    Local { decl: TextRange, ty: Type },
    Field { id: FieldId, ty: Type },
    /// `array.length`
    ArrayLength,
    Type(TypeId),
    Package(SmolStr),
}

#[derive(Default)]
struct Memo {
    types: FxHashMap<usize, Type>,
    calls: FxHashMap<usize, Option<Rc<CallRes>>>,
    /// Target types of poly expressions given by their context (lambda, method ref,
    /// generic call arguments).
    targets: FxHashMap<usize, Type>,
    mrefs: FxHashMap<usize, Option<(MethodId, Type)>>,
    names: FxHashMap<usize, Option<NameRes>>,
}

pub struct Body<'a> {
    pub sema: Sema<'a>,
    pub pf: &'a ParsedFile,
    pub src: &'a str,
    fin: RefCell<Memo>,
    tmp: RefCell<Vec<Memo>>,
    in_progress: RefCell<FxHashSet<(usize, u8, u32)>>,
    ctxs: RefCell<FxHashMap<usize, Rc<Ctx>>>,
    next_infer: Cell<u32>,
    depth: Cell<u32>,
}

const MAX_DEPTH: u32 = 160;

pub(crate) struct DepthGuard<'b>(&'b Cell<u32>);
impl Drop for DepthGuard<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

impl<'a> Body<'a> {
    pub fn new(sema: Sema<'a>, pf: &'a ParsedFile) -> Self {
        Body {
            sema,
            pf,
            src: &pf.text,
            fin: RefCell::default(),
            tmp: RefCell::default(),
            in_progress: RefCell::default(),
            ctxs: RefCell::default(),
            next_infer: Cell::new(1),
            depth: Cell::new(0),
        }
    }

    pub fn file(&self) -> FileId {
        self.pf.file
    }

    pub(crate) fn text(&self, n: Node) -> &'a str {
        &self.src[n.start_byte()..n.end_byte()]
    }

    // ------------------------------------------------------------------ memo plumbing

    fn memo_get<R>(&self, f: impl Fn(&Memo) -> Option<R>) -> Option<R> {
        {
            let tmp = self.tmp.borrow();
            for m in tmp.iter().rev() {
                if let Some(r) = f(m) {
                    return Some(r);
                }
            }
        }
        f(&self.fin.borrow())
    }

    fn memo_put(&self, f: impl FnOnce(&mut Memo)) {
        let mut tmp = self.tmp.borrow_mut();
        if let Some(m) = tmp.last_mut() {
            f(m)
        } else {
            drop(tmp);
            f(&mut self.fin.borrow_mut())
        }
    }

    /// Runs `f` in a throw-away memo layer.
    pub(crate) fn provisional<R>(&self, f: impl FnOnce() -> R) -> R {
        self.tmp.borrow_mut().push(Memo::default());
        let r = f();
        self.tmp.borrow_mut().pop();
        r
    }

    /// Cycle guard. With `layered`, the same node may be evaluated again in a deeper
    /// provisional layer (lambda bodies are re-typed while their call is resolved).
    fn enter(&self, id: usize, tag: u8, layered: bool) -> bool {
        let layer = if layered { self.tmp.borrow().len() as u32 } else { 0 };
        self.in_progress.borrow_mut().insert((id, tag, layer))
    }

    fn leave(&self, id: usize, tag: u8, layered: bool) {
        let layer = if layered { self.tmp.borrow().len() as u32 } else { 0 };
        self.in_progress.borrow_mut().remove(&(id, tag, layer));
    }

    pub(crate) fn deeper(&self) -> Option<DepthGuard<'_>> {
        let d = self.depth.get();
        if d >= MAX_DEPTH {
            return None;
        }
        self.depth.set(d + 1);
        Some(DepthGuard(&self.depth))
    }

    pub(crate) fn fresh_infer(&self) -> u32 {
        let k = self.next_infer.get();
        self.next_infer.set(k + 1);
        k
    }

    // ------------------------------------------------------------------ contexts

    /// Type-resolution context at `n` (enclosing type, method type parameters).
    pub(crate) fn ctx(&self, n: Node) -> Rc<Ctx> {
        // the innermost node that determines the context: a method (type parameters) or
        // a type declaration (anonymous classes are identified by their body)
        let mut key = n;
        while let Some(p) = key.parent() {
            let k = key.kind();
            if matches!(
                k,
                "method_declaration"
                    | "constructor_declaration"
                    | "compact_constructor_declaration"
                    | "class_declaration"
                    | "interface_declaration"
                    | "enum_declaration"
                    | "record_declaration"
                    | "annotation_type_declaration"
            ) || (k == "class_body" && matches!(p.kind(), "object_creation_expression" | "enum_constant"))
            {
                break;
            }
            key = p;
        }
        if let Some(c) = self.ctxs.borrow().get(&key.id()) {
            return c.clone();
        }
        let c = Rc::new(self.sema.ctx_at(self.pf, n.start_byte() as u32));
        self.ctxs.borrow_mut().insert(key.id(), c.clone());
        c
    }

    /// Resolves a type node (`type_identifier`, `generic_type`, `array_type`, …).
    pub(crate) fn resolve_type_node(&self, n: Node) -> Type {
        let ts = type_syntax(n, self.src);
        let ctx = self.ctx(n);
        self.sema.resolve_type(&ctx, &ts)
    }

    /// The type declared by a class body (`class_body`, `enum_body`, …), including
    /// anonymous classes and enum constant bodies.
    pub(crate) fn type_for_body(&self, body: Node) -> Option<TypeId> {
        let p = body.parent()?;
        let s = &self.pf.summary;
        let idx = match p.kind() {
            "class_declaration" | "interface_declaration" | "enum_declaration" | "record_declaration" | "annotation_type_declaration" => {
                s.type_by_range(TextRange::of(p))
            }
            _ => s.type_by_range(TextRange::of(body)),
        }?;
        Some(TypeId::Source { file: self.pf.file, idx })
    }

    /// The innermost class enclosing `n` and its body node.
    pub(crate) fn enclosing_class(&self, n: Node<'a>) -> Option<(TypeId, Node<'a>)> {
        let mut cur = n.parent();
        while let Some(p) = cur {
            if is_class_body(p.kind()) {
                if let Some(t) = self.type_for_body(p) {
                    return Some((t, p));
                }
            }
            cur = p.parent();
        }
        None
    }

    pub(crate) fn this_type(&self, n: Node<'a>) -> Type {
        match self.enclosing_class(n) {
            Some((t, _)) => self.sema.header(t).this_type(),
            None => Type::Unknown,
        }
    }

    // ------------------------------------------------------------------ symbols

    /// The symbol at a byte offset (identifier or type identifier under the cursor).
    pub fn symbol_at(&self, offset: u32) -> Option<Symbol> {
        let n = coffee_crab_syntax::node_at_offset(&self.pf.tree, offset)?;
        self.symbol_of(n)
    }

    /// The symbol denoted (or declared) by an identifier node.
    pub fn symbol_of(&self, id: Node<'a>) -> Option<Symbol> {
        let p = id.parent()?;
        let is_field = |f: &str| p.child_by_field_name(f).is_some_and(|x| x.id() == id.id());
        match id.kind() {
            "identifier" => {}
            "type_identifier" => return self.type_ident_symbol(id),
            _ => return None,
        }
        match p.kind() {
            "method_invocation" if is_field("name") => self.call(p).and_then(|c| c.method).map(Symbol::Method),
            "field_access" if is_field("field") => self.name_symbol(p),
            "method_reference" => {
                let last = p.named_child(p.named_child_count().saturating_sub(1) as u32);
                if last.is_some_and(|l| l.id() == id.id()) && p.named_child_count() > 1 {
                    self.mref(p).map(|(m, _)| Symbol::Method(m))
                } else {
                    self.name_symbol(id)
                }
            }
            "method_declaration" | "constructor_declaration" | "compact_constructor_declaration" | "annotation_type_element_declaration"
                if is_field("name") =>
            {
                self.method_decl_symbol(p, id)
            }
            "class_declaration" | "interface_declaration" | "enum_declaration" | "record_declaration" | "annotation_type_declaration"
                if is_field("name") =>
            {
                self.pf.summary.type_by_range(TextRange::of(p)).map(|idx| Symbol::Type(TypeId::Source { file: self.pf.file, idx }))
            }
            "variable_declarator" if is_field("name") => {
                let decl = p.parent()?;
                let record = (decl.kind() == "spread_parameter").then(|| decl.parent().and_then(|f| f.parent())).flatten().filter(|r| r.kind() == "record_declaration");
                if let Some(r) = record {
                    let idx = self.pf.summary.type_by_range(TextRange::of(r))?;
                    self.field_in(TypeId::Source { file: self.pf.file, idx }, id)
                } else if matches!(decl.kind(), "field_declaration" | "constant_declaration") {
                    self.field_decl_symbol(id)
                } else {
                    Some(self.local_symbol(id))
                }
            }
            "enum_constant" if is_field("name") => self.field_decl_symbol(id),
            "formal_parameter" if is_field("name") => {
                // record components declare fields
                let record = p.parent().and_then(|f| f.parent()).filter(|r| r.kind() == "record_declaration");
                if let Some(r) = record {
                    let idx = self.pf.summary.type_by_range(TextRange::of(r))?;
                    self.field_in(TypeId::Source { file: self.pf.file, idx }, id)
                } else {
                    Some(self.local_symbol(id))
                }
            }
            "catch_formal_parameter" | "resource" | "enhanced_for_statement" if is_field("name") => Some(self.local_symbol(id)),
            "inferred_parameters" | "type_pattern" | "record_pattern_component" => Some(self.local_symbol(id)),
            "instanceof_expression" if is_field("name") => Some(self.local_symbol(id)),
            "lambda_expression" if is_field("parameters") => Some(self.local_symbol(id)),
            "element_value_pair" if is_field("key") => self.annotation_element(p, id),
            "marker_annotation" | "annotation" => self.annotation_type(p).map(Symbol::Type),
            "scoped_identifier" => self.scoped_identifier_symbol(id),
            "labeled_statement" | "break_statement" | "continue_statement" => None,
            "switch_label" => self.name_symbol(id),
            _ => self.name_symbol(id),
        }
    }

    fn local_symbol(&self, id: Node) -> Symbol {
        Symbol::Local { file: self.pf.file, name: self.text(id).into(), decl: TextRange::of(id) }
    }

    fn name_symbol(&self, n: Node<'a>) -> Option<Symbol> {
        Some(match self.resolve_name(n)? {
            NameRes::Local { decl, .. } => Symbol::Local { file: self.pf.file, name: self.text(n).rsplit('.').next().unwrap_or("").trim().into(), decl },
            NameRes::Field { id, .. } => Symbol::Field(id),
            NameRes::ArrayLength => return None,
            NameRes::Type(t) => Symbol::Type(t),
            NameRes::Package(p) => Symbol::Package(p),
        })
    }

    fn method_decl_symbol(&self, decl: Node<'a>, id: Node) -> Option<Symbol> {
        let (owner, _) = self.enclosing_class(decl)?;
        let m = self.sema.members(owner);
        let r = TextRange::of(id);
        let idx = m.methods.iter().position(|x| matches!(x.decl, DeclRef::Source { name_range, .. } if name_range == r))?;
        Some(Symbol::Method(MethodId { owner, index: idx as u32 }))
    }

    fn field_decl_symbol(&self, id: Node<'a>) -> Option<Symbol> {
        let (owner, _) = self.enclosing_class(id)?;
        self.field_in(owner, id)
    }

    fn field_in(&self, owner: TypeId, id: Node<'a>) -> Option<Symbol> {
        let m = self.sema.members(owner);
        let r = TextRange::of(id);
        let idx = m.fields.iter().position(|x| matches!(x.decl, DeclRef::Source { name_range, .. } if name_range == r))?;
        Some(Symbol::Field(FieldId { owner, index: idx as u32 }))
    }

    fn annotation_type(&self, ann: Node<'a>) -> Option<TypeId> {
        let name = ann.child_by_field_name("name")?;
        let segs: Vec<&str> = self.text(name).split('.').map(str::trim).collect();
        match self.sema.resolve_type_segments(&self.ctx(ann), &segs)? {
            TypeName::Class(t) => Some(t),
            TypeName::Var(_) => None,
        }
    }

    fn annotation_element(&self, pair: Node<'a>, key: Node) -> Option<Symbol> {
        let ann = pair.parent()?.parent()?;
        let t = self.annotation_type(ann)?;
        let name = self.text(key);
        let m = self.sema.members(t);
        let idx = m.methods.iter().position(|x| x.name == name)?;
        Some(Symbol::Method(MethodId { owner: t, index: idx as u32 }))
    }

    /// Identifiers inside `scoped_identifier`s: package/import declarations and
    /// annotation names.
    fn scoped_identifier_symbol(&self, id: Node<'a>) -> Option<Symbol> {
        // the full chain up to (and including) this identifier
        let mut top = id;
        while let Some(p) = top.parent() {
            if p.kind() == "scoped_identifier" {
                top = p;
            } else {
                break;
            }
        }
        let holder = top.parent()?;
        let prefix = &self.src[top.start_byte()..id.end_byte()];
        let dotted: String = prefix.chars().filter(|c| !c.is_whitespace()).collect();
        let vis = self.sema.db.visibility(self.sema.db.file_source_set(self.pf.file));
        match holder.kind() {
            "package_declaration" => Some(Symbol::Package(dotted.into())),
            "import_declaration" => {
                if let Some(t) = self.sema.resolve_fqn(&dotted, vis) {
                    return Some(Symbol::Type(t));
                }
                let is_static = self.text(holder).trim_start_matches("import").trim_start().starts_with("static");
                if is_static {
                    if let Some(owner) = dotted.rfind('.').and_then(|p| self.sema.resolve_fqn(&dotted[..p], vis)) {
                        let name = self.text(id);
                        let m = self.sema.members(owner);
                        if let Some(i) = m.fields.iter().position(|f| f.name == name) {
                            return Some(Symbol::Field(FieldId { owner, index: i as u32 }));
                        }
                        if let Some(i) = m.methods.iter().position(|f| f.name == name) {
                            return Some(Symbol::Method(MethodId { owner, index: i as u32 }));
                        }
                    }
                }
                Some(Symbol::Package(dotted.into()))
            }
            "marker_annotation" | "annotation" => {
                let segs: Vec<&str> = dotted.split('.').collect();
                match self.sema.resolve_type_segments(&self.ctx(id), &segs) {
                    Some(TypeName::Class(t)) => Some(Symbol::Type(t)),
                    _ => Some(Symbol::Package(dotted.into())),
                }
            }
            _ => None,
        }
    }

    /// `type_identifier`: a type reference (or the constructor in `new T(...)`), a
    /// type parameter declaration, or a package/outer-class prefix of a qualified type.
    fn type_ident_symbol(&self, id: Node<'a>) -> Option<Symbol> {
        let p = id.parent()?;
        if p.kind() == "type_parameter" {
            return self.type_param_decl(p, id);
        }
        let name = self.text(id);
        if name == "var" && p.kind() != "scoped_type_identifier" {
            return None;
        }
        // segments of the (possibly qualified) type up to this identifier
        // the whole qualified type this identifier is a segment of
        let mut tn = id;
        while let Some(p) = tn.parent() {
            match p.kind() {
                "scoped_type_identifier" => tn = p,
                "generic_type" if p.parent().is_some_and(|g| g.kind() == "scoped_type_identifier") => tn = p,
                _ => break,
            }
        }
        let mut segs: Vec<Node> = Vec::new();
        collect_type_segments(tn, &mut segs);
        let pos = segs.iter().position(|s| s.id() == id.id())?;
        let names: Vec<&str> = segs[..=pos].iter().map(|s| self.text(*s)).collect();
        let ctx = self.ctx(id);
        let r = self.sema.resolve_type_segments(&ctx, &names);
        let sym = match r {
            Some(TypeName::Class(t)) => Symbol::Type(t),
            Some(TypeName::Var(v)) => Symbol::TypeParam { owner: v.owner, index: v.index, name: v.name.clone() },
            None => {
                let vis = self.sema.db.visibility(ctx.ss);
                let dotted = names.join(".");
                if pos + 1 < segs.len() && self.sema.package_exists(&dotted, vis) {
                    return Some(Symbol::Package(dotted.into()));
                }
                return None;
            }
        };
        // `new T(...)`: the constructor
        if pos + 1 == segs.len() {
            let mut outer = tn;
            if outer.parent().is_some_and(|g| g.kind() == "generic_type") {
                outer = outer.parent().unwrap();
            }
            if let Some(oc) = outer.parent() {
                if oc.kind() == "object_creation_expression"
                    && oc.child_by_field_name("type").is_some_and(|t| t.id() == outer.id())
                    && coffee_crab_syntax::child_of_kind(oc, "class_body").is_none()
                {
                    if let Some(m) = self.call(oc).and_then(|c| c.method) {
                        return Some(Symbol::Method(m));
                    }
                }
            }
        }
        Some(sym)
    }

    fn type_param_decl(&self, tp: Node<'a>, id: Node) -> Option<Symbol> {
        let list = tp.parent()?;
        let decl = list.parent()?;
        let index = coffee_crab_syntax::named_children(list).iter().filter(|c| c.kind() == "type_parameter").position(|c| c.id() == tp.id())? as u32;
        let name: SmolStr = self.text(id).into();
        let owner = match decl.kind() {
            "method_declaration" | "constructor_declaration" => {
                let Some(Symbol::Method(m)) = decl.child_by_field_name("name").and_then(|n| self.method_decl_symbol(decl, n)) else { return None };
                TvOwner::Method(m)
            }
            _ => TvOwner::Class(TypeId::Source { file: self.pf.file, idx: self.pf.summary.type_by_range(TextRange::of(decl))? }),
        };
        Some(Symbol::TypeParam { owner, index, name })
    }
}

pub(crate) fn is_class_body(kind: &str) -> bool {
    matches!(kind, "class_body" | "interface_body" | "enum_body" | "annotation_type_body")
}

/// The `type_identifier` segments of a (scoped / generic) type node, outermost first.
pub(crate) fn collect_type_segments<'t>(n: Node<'t>, out: &mut Vec<Node<'t>>) {
    match n.kind() {
        "type_identifier" => out.push(n),
        "scoped_type_identifier" | "generic_type" => {
            for c in coffee_crab_syntax::named_children(n) {
                if matches!(c.kind(), "type_identifier" | "scoped_type_identifier" | "generic_type") {
                    collect_type_segments(c, out);
                }
            }
        }
        _ => {}
    }
}
