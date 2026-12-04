//! Method and constructor invocations: candidates (JLS 15.12.1), applicability by
//! strict / loose / varargs invocation (15.12.2.2-4), most specific method (15.12.2.5),
//! and a simplified inference (18) that handles lambdas, method references and nested
//! generic calls.

use super::expr::first_expr;
use super::scope::Qual;
use super::*;
use crate::summary::flags;
use crate::typeops::MethodCandidate;
use std::sync::Arc;

#[derive(Debug)]
pub struct CallRes {
    pub method: Option<MethodId>,
    pub ret: Type,
    /// Instantiated parameter type per argument.
    pub params: Vec<Type>,
    /// A generic invocation whose type depends on inference (a poly expression): its
    /// return type over inference variables and their bounds from the arguments, to
    /// check compatibility with the parameters of enclosing invocations.
    pub poly: Option<Rc<PolyState>>,
}

#[derive(Debug)]
pub struct PolyState {
    ret: Type,
    inf: Infer,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum BodyKind {
    Void,
    Value,
    Both,
}

#[derive(Clone)]
pub(crate) enum Shape<'t> {
    Expr(Type),
    /// A generic invocation whose type depends on its target: the standalone type and
    /// the inference state.
    Poly(Node<'t>, Type, Rc<PolyState>),
    Lambda(Node<'t>, usize, BodyKind, Option<Vec<Type>>),
    MRef(Node<'t>),
}

#[derive(Clone)]
pub(crate) enum Target {
    /// Typing an argument for overload resolution: unconstrained variables stay unknown.
    Standalone,
    /// Take the target from the syntactic context.
    Context,
    Given(Type),
    /// No target: unconstrained variables take their bounds.
    Free,
}

struct Site {
    cands: Vec<MethodCandidate>,
    ctor_type: Option<Type>,
    diamond: bool,
    explicit_targs: Option<Vec<Type>>,
    receiver: Option<Type>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rel {
    Sub,
    Super,
    Eq,
}

#[derive(Clone, Debug)]
struct Infer {
    k: u32,
    names: Vec<SmolStr>,
    declared: Vec<Vec<Type>>,
    eq: Vec<Vec<Type>>,
    lower: Vec<Vec<Type>>,
    upper: Vec<Vec<Type>>,
    resolved: Vec<Option<Type>>,
}

impl Infer {
    fn new(k: u32) -> Self {
        Infer { k, names: vec![], declared: vec![], eq: vec![], lower: vec![], upper: vec![], resolved: vec![] }
    }
    fn add(&mut self, name: SmolStr) -> Type {
        let i = self.names.len() as u32;
        self.names.push(name.clone());
        self.declared.push(vec![]);
        self.eq.push(vec![]);
        self.lower.push(vec![]);
        self.upper.push(vec![]);
        self.resolved.push(None);
        Type::Var(Arc::new(TypeVar { name, owner: TvOwner::Infer(self.k), index: i }))
    }
    fn n(&self) -> usize {
        self.names.len()
    }
    fn var_of(&self, t: &Type) -> Option<usize> {
        match t {
            Type::Var(v) if v.owner == TvOwner::Infer(self.k) => Some(v.index as usize),
            _ => None,
        }
    }
    fn is_foreign(&self, t: &Type) -> bool {
        matches!(t, Type::Var(v) if matches!(v.owner, TvOwner::Infer(k) if k != self.k))
    }
    fn mentions_unresolved(&self, t: &Type) -> bool {
        match t {
            Type::Var(v) if v.owner == TvOwner::Infer(self.k) => self.resolved[v.index as usize].is_none(),
            Type::Class(c) => c.args.iter().any(|a| self.mentions_unresolved(a)) || c.outer.as_ref().is_some_and(|o| self.mentions_unresolved(o)),
            Type::Array(e) => self.mentions_unresolved(e),
            Type::Wildcard(Some((_, b))) => self.mentions_unresolved(b),
            Type::Intersection(ts) => ts.iter().any(|x| self.mentions_unresolved(x)),
            _ => false,
        }
    }
    fn unresolved_in(&self, t: &Type, out: &mut Vec<usize>) {
        match t {
            Type::Var(v) if v.owner == TvOwner::Infer(self.k) => {
                let i = v.index as usize;
                if self.resolved[i].is_none() && !out.contains(&i) {
                    out.push(i);
                }
            }
            Type::Class(c) => c.args.iter().for_each(|a| self.unresolved_in(a, out)),
            Type::Array(e) => self.unresolved_in(e, out),
            Type::Wildcard(Some((_, b))) => self.unresolved_in(b, out),
            Type::Intersection(ts) => ts.iter().for_each(|x| self.unresolved_in(x, out)),
            _ => {}
        }
    }
    fn subst(&self) -> crate::typeops::Subst {
        let mut s = crate::typeops::Subst::default();
        for (i, r) in self.resolved.iter().enumerate() {
            if let Some(t) = r {
                s.0.push(((TvOwner::Infer(self.k), i as u32), t.clone()));
            }
        }
        s
    }
    fn has_bounds(&self, i: usize) -> bool {
        !self.eq[i].is_empty() || !self.lower[i].is_empty() || !self.upper[i].is_empty()
    }
    fn var(&self, i: usize) -> Type {
        Type::Var(Arc::new(TypeVar { name: self.names[i].clone(), owner: TvOwner::Infer(self.k), index: i as u32 }))
    }
    /// A bound that is just another unresolved variable of this inference: it does not
    /// block resolution (the two are resolved together, JLS 18.4).
    fn is_soft(&self, t: &Type) -> bool {
        self.var_of(t).is_some_and(|j| self.resolved[j].is_none())
    }
    /// Takes over the unresolved variables of a nested inference (a generic method
    /// reference's own type parameters) with their bounds; returns the mapping.
    fn adopt(&mut self, sema: &Sema, other: &Infer) -> crate::typeops::Subst {
        let mut s = crate::typeops::Subst::default();
        let mut map = vec![];
        for i in 0..other.n() {
            match &other.resolved[i] {
                Some(r) => s.0.push(((TvOwner::Infer(other.k), i as u32), r.clone())),
                None => {
                    let v = self.add(other.names[i].clone());
                    s.0.push(((TvOwner::Infer(other.k), i as u32), v));
                    map.push((i, self.n() - 1));
                }
            }
        }
        for (i, j) in map {
            let f = |ts: &[Type]| ts.iter().map(|t| sema.subst(t, &s)).collect::<Vec<_>>();
            self.declared[j] = f(&other.declared[i]);
            self.eq[j] = f(&other.eq[i]);
            self.lower[j] = f(&other.lower[i]);
            self.upper[j] = f(&other.upper[i]);
        }
        s
    }
}

/// Replaces type variables via `f`.
fn map_vars(t: &Type, f: &dyn Fn(&TypeVar, bool) -> Option<Type>, top: bool) -> Type {
    match t {
        Type::Var(v) => f(v, top).unwrap_or_else(|| t.clone()),
        Type::Class(c) if !c.args.is_empty() => Type::Class(Arc::new(ClassType {
            id: c.id,
            args: c.args.iter().map(|a| map_vars(a, f, false)).collect(),
            outer: c.outer.clone(),
        })),
        Type::Array(e) => Type::Array(Arc::new(map_vars(e, f, false))),
        Type::Wildcard(Some((k, b))) => Type::Wildcard(Some((*k, Arc::new(map_vars(b, f, false))))),
        _ => t.clone(),
    }
}

fn param_at(c: &MethodCandidate, i: usize, n: usize, varargs: bool) -> Type {
    let ps = &c.info.params;
    let _ = n;
    if varargs && !ps.is_empty() && i + 1 >= ps.len() {
        match ps.last().unwrap() {
            Type::Array(e) => (**e).clone(),
            t => t.clone(),
        }
    } else {
        ps.get(i).cloned().unwrap_or(Type::Unknown)
    }
}

pub(crate) fn unparen(mut n: Node) -> Node {
    while n.kind() == "parenthesized_expression" {
        match first_expr(n) {
            Some(e) => n = e,
            None => break,
        }
    }
    n
}

pub(crate) fn arg_nodes(n: Node) -> Vec<Node> {
    match n.child_by_field_name("arguments") {
        Some(al) => coffee_crab_syntax::named_children(al).into_iter().filter(|c| !coffee_crab_syntax::is_comment(*c)).collect(),
        None => vec![],
    }
}

impl<'a> Body<'a> {
    /// Resolution of an invocation (`method_invocation`, `object_creation_expression`,
    /// `explicit_constructor_invocation`, `enum_constant`) in its context (memoised).
    pub fn call(&self, n: Node<'a>) -> Option<Rc<CallRes>> {
        if let Some(r) = self.memo_get(|m| m.calls.get(&n.id()).cloned()) {
            return r;
        }
        let _d = self.deeper()?;
        if !self.enter(n.id(), 40, false) {
            return None;
        }
        let r = self.resolve_call(n, Target::Context).map(Rc::new);
        self.leave(n.id(), 40, false);
        self.memo_put(|m| {
            m.calls.insert(n.id(), r.clone());
        });
        r
    }

    pub(crate) fn resolve_call(&self, n: Node<'a>, target: Target) -> Option<CallRes> {
        let mut site = self.call_site(n)?;
        let ctor_new = n.kind() == "object_creation_expression" && coffee_crab_syntax::child_of_kind(n, "class_body").is_none();
        site.cands = self.accessible_only(n, std::mem::take(&mut site.cands), ctor_new);
        if let Some(ex) = &site.explicit_targs {
            for c in site.cands.iter_mut() {
                if c.info.type_params.len() == ex.len() {
                    for (i, t) in ex.iter().enumerate() {
                        let v = TypeVar { name: c.info.type_params[i].name.clone(), owner: TvOwner::Method(c.id), index: i as u32 };
                        c.subst.insert(&v, t.clone());
                    }
                }
            }
        }
        let args = arg_nodes(n);
        let shapes: Vec<Shape<'a>> = args.iter().map(|a| self.shape(*a)).collect();
        let Some((ci, varargs)) = self.select(&site.cands, &shapes, true) else {
            return Some(CallRes {
                method: None,
                ret: site.ctor_type.clone().unwrap_or(Type::Unknown),
                params: vec![Type::Unknown; args.len()],
                poly: None,
            });
        };
        Some(self.instantiate(n, &site, &site.cands[ci], &shapes, &args, varargs, target))
    }

    fn call_site(&self, n: Node<'a>) -> Option<Site> {
        let mut site = Site { cands: vec![], ctor_type: None, diamond: false, explicit_targs: None, receiver: None };
        match n.kind() {
            "method_invocation" => {
                let name = self.text(n.child_by_field_name("name")?);
                if let Some(ta) = n.child_by_field_name("type_arguments") {
                    site.explicit_targs = Some(
                        coffee_crab_syntax::named_children(ta).into_iter().filter(|c| !coffee_crab_syntax::is_comment(*c)).map(|c| self.resolve_type_node(c)).collect(),
                    );
                }
                match n.child_by_field_name("object") {
                    Some(obj) => {
                        let super_child = coffee_crab_syntax::child_of_kind(n, "super").is_some_and(|s| s.id() != obj.id());
                        let recv = if obj.kind() == "super" {
                            self.super_type(n, None)
                        } else if super_child {
                            self.super_type(n, Some(obj))
                        } else {
                            match self.qualifier(obj) {
                                Some(Qual::Expr(t)) => t,
                                Some(Qual::Type(t)) => {
                                    let all = self.sema.lookup_methods(&Type::class(t, vec![]), name);
                                    let statics: Vec<MethodCandidate> = all.iter().filter(|c| c.info.is_static()).cloned().collect();
                                    site.cands = if statics.is_empty() { all } else { statics };
                                    return Some(site);
                                }
                                _ => return Some(site),
                            }
                        };
                        site.cands = self.sema.lookup_methods(&recv, name);
                        site.receiver = Some(recv);
                    }
                    None => site.cands = self.unqualified_methods(n, name),
                }
            }
            "object_creation_expression" => {
                let tn = n.child_by_field_name("type")?;
                site.diamond = tn.kind() == "generic_type"
                    && coffee_crab_syntax::child_of_kind(tn, "type_arguments").is_some_and(|ta| coffee_crab_syntax::named_children(ta).iter().all(|c| coffee_crab_syntax::is_comment(*c)));
                let outer = coffee_crab_syntax::named_children(n).into_iter().find(|c| {
                    c.end_byte() <= tn.start_byte() && !matches!(c.kind(), "type_arguments" | "annotation" | "marker_annotation") && !coffee_crab_syntax::is_comment(*c)
                });
                let t = match outer {
                    Some(o) => {
                        let ot = self.sema.upper_bound(&self.type_of(o));
                        let mut segs = Vec::new();
                        super::collect_type_segments(tn, &mut segs);
                        match (ot.class_id(), segs.last()) {
                            (Some(oid), Some(last)) => match self.sema.member_type(oid, self.text(*last)) {
                                Some(m) => Type::class(m, vec![]),
                                None => Type::Unresolved(self.text(*last).into()),
                            },
                            _ => Type::Unknown,
                        }
                    }
                    None => self.resolve_type_node(tn),
                };
                let t = match (&t, site.diamond) {
                    (Type::Class(c), true) => Type::class(c.id, vec![]),
                    _ => t,
                };
                site.ctor_type = Some(t.clone());
                let anon = coffee_crab_syntax::child_of_kind(n, "class_body").is_some();
                if let Some(c) = t.as_class() {
                    let h = self.sema.header(c.id);
                    if !(anon && h.is_interface()) {
                        // diamond: keep the class type variables free for inference
                        site.cands = self.sema.constructors(&if site.diamond { h.this_type() } else { t.clone() });
                    }
                }
            }
            "explicit_constructor_invocation" => {
                let ctor = n.child_by_field_name("constructor")?;
                let t = if ctor.kind() == "super" { self.super_type(n, None) } else { self.this_type(n) };
                site.cands = self.sema.constructors(&t);
                site.ctor_type = Some(Type::Void);
            }
            "enum_constant" => {
                let (t, _) = self.enclosing_class(n)?;
                let ty = Type::class(t, vec![]);
                site.cands = self.sema.constructors(&ty);
                site.ctor_type = Some(ty);
            }
            _ => return None,
        }
        Some(site)
    }

    /// Drops the candidates not accessible from `n` (JLS 6.6), unless none is.
    fn accessible_only(&self, n: Node<'a>, cands: Vec<MethodCandidate>, ctor_new: bool) -> Vec<MethodCandidate> {
        if cands.iter().all(|c| c.info.flags & flags::PUBLIC != 0) {
            return cands;
        }
        let keep: Vec<bool> = cands.iter().map(|c| self.is_accessible(n, c, ctor_new)).collect();
        if !keep.iter().any(|k| *k) {
            return cands;
        }
        cands.into_iter().zip(keep).filter_map(|(c, k)| k.then_some(c)).collect()
    }

    fn is_accessible(&self, n: Node<'a>, c: &MethodCandidate, ctor_new: bool) -> bool {
        let f = c.info.flags;
        if f & flags::PUBLIC != 0 {
            return true;
        }
        let owner = c.id.owner;
        if f & flags::PRIVATE != 0 {
            return matches!(owner, TypeId::Source { file, .. } if file == self.pf.file);
        }
        if self.sema.package_of(owner) == self.pf.summary.package {
            return true;
        }
        if f & flags::PROTECTED != 0 {
            // a protected constructor only through super(...) or an anonymous class
            if c.info.is_ctor {
                return !ctor_new;
            }
            let mut cur = n;
            while let Some((t, body)) = self.enclosing_class(cur) {
                if self.sema.is_subclass(t, owner) {
                    return true;
                }
                cur = body;
            }
        }
        false
    }

    fn unqualified_methods(&self, n: Node<'a>, name: &str) -> Vec<MethodCandidate> {
        let mut cur = n;
        while let Some((t, body)) = self.enclosing_class(cur) {
            let this = self.sema.header(t).this_type();
            let ms = self.sema.lookup_methods(&this, name);
            if !ms.is_empty() {
                return ms;
            }
            cur = body;
        }
        let s = self.pf.summary.clone();
        let vis = self.sema.db.visibility(self.sema.db.file_source_set(self.pf.file));
        for wildcard in [false, true] {
            let mut out: Vec<MethodCandidate> = Vec::new();
            for imp in s.imports.iter().filter(|i| i.is_static && i.wildcard == wildcard) {
                let owner_path = if wildcard {
                    imp.path.as_str()
                } else {
                    match imp.path.rsplit_once('.') {
                        Some((o, last)) if last == name => o,
                        _ => continue,
                    }
                };
                if let Some(owner) = self.sema.resolve_fqn(owner_path, vis) {
                    for c in self.sema.lookup_methods(&Type::class(owner, vec![]), name) {
                        if c.info.is_static() && !out.iter().any(|o| o.id == c.id) {
                            out.push(c);
                        }
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
        vec![]
    }

    pub(crate) fn shape(&self, a: Node<'a>) -> Shape<'a> {
        let a = unparen(a);
        match a.kind() {
            "lambda_expression" => {
                let (arity, explicit) = match a.child_by_field_name("parameters") {
                    Some(p) if p.kind() == "identifier" => (1, None),
                    Some(p) if p.kind() == "inferred_parameters" => (coffee_crab_syntax::children_of_kind(p, "identifier").len(), None),
                    Some(p) => {
                        let fps = coffee_crab_syntax::children_of_kind(p, "formal_parameter");
                        let tys: Vec<Node> = fps.iter().filter_map(|f| f.child_by_field_name("type")).filter(|t| !(t.kind() == "type_identifier" && self.text(*t) == "var")).collect();
                        let explicit = (!fps.is_empty() && tys.len() == fps.len()).then(|| tys.iter().map(|t| self.resolve_type_node(*t)).collect());
                        (fps.len(), explicit)
                    }
                    None => (0, None),
                };
                Shape::Lambda(a, arity, self.body_kind(a), explicit)
            }
            "method_reference" => Shape::MRef(a),
            "method_invocation" | "object_creation_expression" => {
                if let Some(Some(r)) = self.memo_get(|m| m.calls.get(&a.id()).cloned()) {
                    return Shape::Expr(r.ret.clone());
                }
                match self.provisional(|| self.resolve_call(a, Target::Standalone)) {
                    Some(CallRes { ret, poly: Some(p), .. }) => Shape::Poly(a, ret, p),
                    Some(r) => Shape::Expr(r.ret),
                    None => Shape::Expr(Type::Unknown),
                }
            }
            // a conditional of lambdas / method references is only compatible with what
            // they are (JLS 15.12.2.1): it takes the shape of its first operand
            "ternary_expression"
                if [a.child_by_field_name("consequence"), a.child_by_field_name("alternative")]
                    .iter()
                    .all(|b| b.is_some_and(|b| matches!(unparen(b).kind(), "lambda_expression" | "method_reference"))) =>
            {
                self.shape(a.child_by_field_name("consequence").unwrap())
            }
            "ternary_expression" | "switch_expression" => Shape::Expr(self.provisional(|| self.type_of(a))),
            _ => Shape::Expr(self.type_of(a)),
        }
    }

    pub(crate) fn body_kind(&self, lambda: Node<'a>) -> BodyKind {
        let Some(body) = lambda.child_by_field_name("body") else { return BodyKind::Both };
        if body.kind() != "block" {
            let b = unparen(body);
            return match b.kind() {
                "method_invocation" => {
                    // a call of a void method is not value-compatible
                    let void = self.provisional(|| self.resolve_call(b, Target::Standalone)).is_some_and(|r| r.method.is_some() && r.ret == Type::Void);
                    if void { BodyKind::Void } else { BodyKind::Both }
                }
                "assignment_expression" | "update_expression" | "object_creation_expression" => BodyKind::Both,
                _ => BodyKind::Value,
            };
        }
        if !self.lambda_returns(lambda).is_empty() {
            return BodyKind::Value;
        }
        let last = coffee_crab_syntax::named_children(body).into_iter().filter(|c| !coffee_crab_syntax::is_comment(*c)).last();
        if last.is_some_and(|l| l.kind() == "throw_statement") {
            BodyKind::Both
        } else {
            BodyKind::Void
        }
    }

    /// Result expressions of a lambda: the expression body or `return e;` statements.
    pub fn lambda_returns(&self, lambda: Node<'a>) -> Vec<Node<'a>> {
        let Some(body) = lambda.child_by_field_name("body") else { return vec![] };
        if body.kind() != "block" {
            return vec![body];
        }
        let mut out = Vec::new();
        let mut stack = vec![body];
        while let Some(n) = stack.pop() {
            let mut c = n.walk();
            for ch in n.named_children(&mut c) {
                match ch.kind() {
                    "return_statement" => out.extend(first_expr(ch)),
                    "lambda_expression" | "class_body" => {}
                    _ => stack.push(ch),
                }
            }
        }
        out
    }

    // ------------------------------------------------------------------ applicability

    /// Own method type variables loosened for applicability / specificity checks: a
    /// top-level variable becomes the erasure of its bound, nested ones unknown.
    fn loosen(&self, t: &Type, c: &MethodCandidate) -> Type {
        let own = c.id;
        map_vars(
            t,
            &|v, top| {
                if v.owner != TvOwner::Method(own) && !(c.info.is_ctor && v.owner == TvOwner::Class(own.owner)) {
                    return None;
                }
                if top {
                    let b = self.sema.var_bounds(v);
                    return Some(match b.first() {
                        Some(b) if self.sema.object_type() != b.class_id() => self.sema.erasure(b),
                        _ => Type::Unknown,
                    });
                }
                Some(Type::Unknown)
            },
            true,
        )
    }

    fn select(&self, cands: &[MethodCandidate], shapes: &[Shape<'a>], lenient: bool) -> Option<(usize, bool)> {
        if cands.is_empty() {
            return None;
        }
        let debug = std::env::var_os("COFFEE_CRAB_DEBUG_CALLS").is_some();
        for phase in 1..=3u8 {
            let apps: Vec<usize> = (0..cands.len()).filter(|&i| self.applicable(&cands[i], shapes, phase)).collect();
            if debug {
                for &i in &apps {
                    let ps: Vec<String> = cands[i].info.params.iter().map(|p| self.sema.display(&self.sema.subst(p, &cands[i].subst))).collect();
                    eprintln!("phase {phase} applicable: {}({})", cands[i].info.name, ps.join(", "));
                }
            }
            if !apps.is_empty() {
                return Some((self.most_specific(cands, &apps, shapes, phase == 3), phase == 3));
            }
        }
        if !lenient {
            return None;
        }
        let n = shapes.len();
        if let Some(i) = cands.iter().position(|c| c.info.params.len() == n) {
            return Some((i, false));
        }
        if let Some(i) = cands.iter().position(|c| c.info.is_varargs() && n + 1 >= c.info.params.len()) {
            return Some((i, true));
        }
        None
    }

    fn applicable(&self, c: &MethodCandidate, shapes: &[Shape<'a>], phase: u8) -> bool {
        let n = shapes.len();
        let np = c.info.params.len();
        if phase < 3 {
            if np != n {
                return false;
            }
        } else if !c.info.is_varargs() || n + 1 < np {
            return false;
        }
        shapes.iter().enumerate().all(|(i, sh)| {
            let p = self.loosen(&self.sema.subst(&param_at(c, i, n, phase == 3), &c.subst), c);
            self.shape_ok(sh, &p, phase)
        })
    }

    fn shape_ok(&self, sh: &Shape<'a>, p: &Type, phase: u8) -> bool {
        if p.is_unknown() {
            return true;
        }
        match sh {
            Shape::Expr(t) => {
                if t.is_unknown() {
                    return true;
                }
                if phase == 1 {
                    self.sema.is_subtype(t, p)
                } else {
                    self.sema.is_assignable(t, p, true)
                }
            }
            Shape::Poly(_, _, st) => self.poly_compatible(st, p, phase),
            Shape::Lambda(_, arity, kind, _) => match self.fn_type(p) {
                Some((ps, r)) => {
                    ps.len() == *arity
                        && match kind {
                            BodyKind::Both => true,
                            BodyKind::Void => r == Type::Void,
                            BodyKind::Value => r != Type::Void,
                        }
                }
                None => matches!(p, Type::Var(_)),
            },
            Shape::MRef(node) => match self.fn_type(p) {
                Some((ps, r)) => self.mref_arity_ok(*node, ps.len(), r != Type::Void),
                None => matches!(p, Type::Var(_)),
            },
        }
    }

    fn mref_arity_ok(&self, n: Node<'a>, arity: usize, needs_value: bool) -> bool {
        let kids: Vec<Node> = coffee_crab_syntax::named_children(n).into_iter().filter(|c| !coffee_crab_syntax::is_comment(*c)).collect();
        let Some(name) = kids.last().filter(|l| l.kind() == "identifier" && kids.len() > 1) else { return true };
        let name = self.text(*name);
        let q = kids[0];
        let fits = |c: &MethodCandidate, k: usize| {
            (c.info.params.len() == k || (c.info.is_varargs() && k + 1 >= c.info.params.len())) && (!needs_value || c.info.ret != Type::Void)
        };
        match self.mref_qualifier(n, q) {
            Some(MrefQual::Expr(t)) => {
                let cs = self.sema.lookup_methods(&t, name);
                cs.is_empty() || cs.iter().any(|c| fits(c, arity))
            }
            Some(MrefQual::Type(t)) => {
                let cs = self.sema.lookup_methods(&t, name);
                cs.is_empty() || cs.iter().any(|c| (c.info.is_static() && fits(c, arity)) || (!c.info.is_static() && arity > 0 && fits(c, arity - 1)))
            }
            None => true,
        }
    }

    fn most_specific(&self, cands: &[MethodCandidate], apps: &[usize], shapes: &[Shape<'a>], varargs: bool) -> usize {
        if apps.len() == 1 {
            return apps[0];
        }
        let more = |i: usize, j: usize| self.more_specific(&cands[i], &cands[j], shapes, varargs);

        if let Some(&best) = apps.iter().find(|&&i| apps.iter().all(|&j| i == j || more(i, j))) {
            return best;
        }
        // no single most specific method: the one beating most others (stable)
        *apps.iter().max_by_key(|&&i| (apps.iter().filter(|&&j| i != j && more(i, j)).count(), usize::MAX - i)).unwrap()
    }

    fn more_specific(&self, m1: &MethodCandidate, m2: &MethodCandidate, shapes: &[Shape<'a>], varargs: bool) -> bool {
        let n = shapes.len();
        (0..n).all(|i| {
            let p1 = self.sema.subst(&param_at(m1, i, n, varargs), &m1.subst);
            let p2 = self.loosen(&self.sema.subst(&param_at(m2, i, n, varargs), &m2.subst), m2);
            // functional interface rule (JLS 15.12.2.5): only for unrelated interfaces
            let related = match (p1.class_id(), p2.class_id()) {
                (Some(a), Some(b)) => self.sema.is_subclass(a, b) || self.sema.is_subclass(b, a),
                _ => true,
            };
            if matches!(shapes[i], Shape::Lambda(..) | Shape::MRef(_)) && !related && !self.sema.is_subtype(&p1, &p2) {
                return match (self.fn_type(&p1), self.fn_type(&p2)) {
                    (Some((_, r1)), Some((_, r2))) => {
                        r2 == Type::Void || (r1 != Type::Void && (self.sema.is_subtype(&r1, &r2) || (r1.is_primitive() && !r2.is_primitive())))
                    }
                    _ => false,
                };
            }
            self.sema.is_subtype(&p1, &p2)
        })
    }

    // ------------------------------------------------------------------ instantiation

    #[allow(clippy::too_many_arguments)]
    fn instantiate(
        &self,
        n: Node<'a>,
        site: &Site,
        c: &MethodCandidate,
        shapes: &[Shape<'a>],
        args: &[Node<'a>],
        varargs: bool,
        target: Target,
    ) -> CallRes {
        let np = shapes.len();
        let mut inf = Infer::new(self.fresh_infer());
        let mut s = c.subst.clone();
        let tps = &c.info.type_params;
        let mvar = |i: usize| TypeVar { name: tps[i].name.clone(), owner: TvOwner::Method(c.id), index: i as u32 };
        match &site.explicit_targs {
            Some(ex) if ex.len() == tps.len() && !ex.is_empty() => {
                for (i, t) in ex.iter().enumerate() {
                    s.insert(&mvar(i), t.clone());
                }
            }
            _ => {
                for (i, tp) in tps.iter().enumerate() {
                    let v = inf.add(tp.name.clone());
                    s.insert(&mvar(i), v);
                }
            }
        }
        let mut ret = if c.info.is_ctor { site.ctor_type.clone().unwrap_or(Type::Unknown) } else { Type::Unknown };
        let mut class_tps: Vec<TypeParamInfo> = vec![];
        if site.diamond {
            if let Some(cid) = site.ctor_type.as_ref().and_then(|t| t.class_id()) {
                let h = self.sema.header(cid);
                let mut cargs = vec![];
                for (i, tp) in h.type_params.iter().enumerate() {
                    let v = inf.add(tp.name.clone());
                    s.insert(&TypeVar { name: tp.name.clone(), owner: TvOwner::Class(cid), index: i as u32 }, v.clone());
                    cargs.push(v);
                }
                class_tps = h.type_params.clone();
                ret = Type::class(cid, cargs);
            }
        }
        if inf.n() > 0 {
            let decl: Vec<&TypeParamInfo> = if site.explicit_targs.as_ref().is_some_and(|e| e.len() == tps.len() && !e.is_empty()) {
                class_tps.iter().collect()
            } else {
                tps.iter().chain(class_tps.iter()).collect()
            };
            for (i, tp) in decl.iter().enumerate().take(inf.n()) {
                inf.declared[i] = tp.bounds.iter().map(|b| self.sema.subst(b, &s)).collect();
            }
        }
        let params: Vec<Type> = (0..np).map(|i| self.sema.subst(&param_at(c, i, np, varargs), &s)).collect();
        if !c.info.is_ctor {
            ret = self.sema.subst(&c.info.ret, &s);
            // the clone method of an array type T[] returns T[] (JLS 10.7)
            if c.info.name == "clone" && np == 0 && matches!(site.receiver, Some(Type::Array(_))) {
                ret = site.receiver.clone().unwrap();
            }
            if c.info.name == "getClass" && np == 0 {
                if let (Some(r), Some(cls)) = (&site.receiver, self.sema.lang_type("Class")) {
                    ret = Type::class(cls, vec![Type::Wildcard(Some((true, Arc::new(self.sema.erasure(r)))))]);
                }
            }
        }
        if inf.n() == 0 {
            self.record_targets(args, shapes, &params);
            return CallRes { method: Some(c.id), ret: self.capture_top(ret), params, poly: None };
        }
        // 0. declared bounds relating inference variables (`<U, S extends U>`)
        for i in 0..inf.n() {
            let v = inf.var(i);
            for b in inf.declared[i].clone() {
                if inf.mentions_unresolved(&b) {
                    self.reduce(&mut inf, &v, &b, Rel::Sub, 0);
                }
            }
        }
        // 1. arguments pertinent to applicability (including exact method references)
        for (i, sh) in shapes.iter().enumerate() {
            match sh {
                Shape::Expr(t) => self.reduce(&mut inf, &capture_super(t), &params[i], Rel::Sub, 0),
                Shape::MRef(node) => {
                    if let (Some((mps, recv)), Some((sps, _))) = (self.exact_mref(*node), self.fn_type(&params[i])) {
                        let targets: Vec<Type> = recv.into_iter().chain(mps).collect();
                        if targets.len() == sps.len() {
                            for (sp, t) in sps.iter().zip(targets.iter()) {
                                self.reduce(&mut inf, sp, t, Rel::Sub, 0);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        // 2. the target type
        let final_mode = !matches!(target, Target::Standalone);
        if ret != Type::Void && inf.mentions_unresolved(&ret) {
            let tt = match &target {
                Target::Given(t) => Some(t.clone()),
                Target::Context => self.target_type(n),
                _ => None,
            };
            if let Some(tt) = tt.filter(|t| !t.is_unknown()) {
                let tt = match tt {
                    Type::Prim(p) if inf.var_of(&ret).is_some() => self.sema.boxed(p),
                    t => t,
                };
                self.reduce(&mut inf, &ret, &tt, Rel::Sub, 0);
            }
        }
        // 3. lambdas, method references and generic calls, inputs first
        let mut pending: Vec<usize> = (0..np).filter(|&i| !matches!(shapes[i], Shape::Expr(_))).collect();
        while !pending.is_empty() {
            // constraints without input variables first (JLS 18.5.2.2), then those whose
            // inputs have bounds
            let pick = pending
                .iter()
                .position(|&i| matches!(shapes[i], Shape::Lambda(..) | Shape::MRef(_)) && self.no_inputs(&inf, &params[i]))
                .or_else(|| pending.iter().position(|&i| self.inputs_ready(&inf, &params[i], &shapes[i])))
                .unwrap_or(0);
            let i = pending.remove(pick);
            match &shapes[i] {
                Shape::Lambda(node, _, _, explicit) => {
                    let fi = self.fix_inputs(&mut inf, &params[i], final_mode);
                    self.memo_put(|m| {
                        m.targets.insert(node.id(), fi.clone());
                    });
                    if let Some((sps, sret)) = self.fn_type(&fi) {
                        if let Some(ex) = explicit {
                            for (e, p) in ex.iter().zip(sps.iter()) {
                                self.reduce(&mut inf, e, p, Rel::Eq, 0);
                            }
                        }
                        if sret != Type::Void && inf.mentions_unresolved(&sret) {
                            for r in self.lambda_returns(*node) {
                                let rt = match self.shape(r) {
                                    Shape::Expr(t) | Shape::Poly(_, t, _) => t,
                                    _ => continue,
                                };
                                if rt != Type::Void {
                                    self.reduce(&mut inf, &rt, &sret, Rel::Sub, 0);
                                }
                            }
                        }
                    }
                }
                Shape::MRef(node) => {
                    let fi = self.fix_inputs(&mut inf, &params[i], final_mode);
                    self.memo_put(|m| {
                        m.targets.insert(node.id(), fi.clone());
                    });
                    if let Some((_, sret)) = self.fn_type(&fi) {
                        if sret != Type::Void && inf.mentions_unresolved(&sret) {
                            if let Some((_, rt, poly)) = self.provisional(|| self.resolve_mref_t(*node, &fi, Target::Standalone)) {
                                // a generic method / constructor reference: its own inference
                                // variables join this inference
                                let rt = match poly {
                                    Some(p) => {
                                        let s = inf.adopt(&self.sema, &p.inf);
                                        self.sema.subst(&p.ret, &s)
                                    }
                                    None => rt,
                                };
                                if rt != Type::Void {
                                    self.reduce(&mut inf, &rt, &sret, Rel::Sub, 0);
                                }
                            }
                        }
                    }
                }
                Shape::Poly(node, _, _) => {
                    let tgt = self.sema.subst(&params[i], &inf.subst());
                    if let Some(r) = self.provisional(|| self.resolve_call(*node, Target::Given(tgt))) {
                        self.reduce(&mut inf, &r.ret, &params[i], Rel::Sub, 0);
                    }
                }
                Shape::Expr(_) => {}
            }
        }
        let poly = (!final_mode && inf.mentions_unresolved(&ret)).then(|| Rc::new(PolyState { ret: ret.clone(), inf: inf.clone() }));
        self.solve(&mut inf, final_mode);
        if std::env::var_os("COFFEE_CRAB_DEBUG_CALLS").is_some() {
            let d = |ts: &[Type]| ts.iter().map(|t| self.sema.display(t)).collect::<Vec<_>>().join(", ");
            eprintln!("instantiate {} final={final_mode}", c.info.name);
            for i in 0..inf.n() {
                eprintln!("  {}: eq[{}] lower[{}] upper[{}] => {}", inf.names[i], d(&inf.eq[i]), d(&inf.lower[i]), d(&inf.upper[i]), inf.resolved[i].as_ref().map(|t| self.sema.display(t)).unwrap_or_default());
            }
        }
        let sol = inf.subst();
        let params: Vec<Type> = params.iter().map(|p| self.sema.subst(p, &sol)).collect();
        let ret = self.sema.subst(&ret, &sol);
        self.record_targets(args, shapes, &params);
        CallRes { method: Some(c.id), ret: self.capture_top(ret), params, poly }
    }

    fn record_targets(&self, args: &[Node<'a>], shapes: &[Shape<'a>], params: &[Type]) {
        if args.is_empty() {
            return;
        }
        self.memo_put(|m| {
            for (i, a) in args.iter().enumerate() {
                if let Some(p) = params.get(i) {
                    m.targets.insert(a.id(), p.clone());
                    match &shapes[i] {
                        Shape::Lambda(n, ..) | Shape::MRef(n) | Shape::Poly(n, ..) => {
                            m.targets.insert(n.id(), p.clone());
                        }
                        Shape::Expr(_) => {}
                    }
                }
            }
        });
    }

    fn capture_top(&self, t: Type) -> Type {
        match t {
            Type::Wildcard(_) => self.sema.upper_bound(&t),
            t => t,
        }
    }

    /// Whether a poly invocation can be compatible with `p`: its type with inference
    /// variables unknown must fit, and the bounds `ret <: p` adds must be consistent
    /// with the ones from its arguments.
    fn poly_compatible(&self, st: &PolyState, p: &Type, phase: u8) -> bool {
        let loose = strip_infer(&st.ret, st.inf.k);
        // strict invocation allows no unboxing of the (reference) result
        if phase == 1 && p.is_primitive() && !loose.is_primitive() {
            return false;
        }
        let fits = if phase == 1 { self.sema.is_subtype(&loose, p) } else { self.sema.is_assignable(&loose, p, true) };
        if !fits {
            return false;
        }
        let mut inf = st.inf.clone();
        self.reduce(&mut inf, &st.ret, p, Rel::Sub, 0);
        let known = |ts: &[Type]| -> Vec<Type> { ts.iter().filter(|t| !t.is_unknown() && !inf.mentions_unresolved(t)).cloned().collect() };
        // lower bounds may come from nested generic calls inferred in isolation (e.g.
        // `List<Sub>` where joint inference gives `List<Super>`): compare their erasures
        let erased_sub = |a: &Type, b: &Type| self.sema.is_subtype(&self.sema.erasure(a), &self.sema.erasure(b));
        for i in 0..inf.n() {
            let (eqs, lowers, uppers) = (known(&inf.eq[i]), known(&inf.lower[i]), known(&inf.upper[i]));
            let same = |a: &Type, b: &Type| self.sema.is_subtype(a, b) && self.sema.is_subtype(b, a);
            if eqs.iter().any(|e| !same(e, &eqs[0])) {
                return false;
            }
            for l in &lowers {
                if eqs.iter().any(|e| !erased_sub(l, e)) || uppers.iter().any(|u| !erased_sub(l, u)) {
                    return false;
                }
            }
            if eqs.iter().any(|e| uppers.iter().any(|u| !self.sema.is_subtype(e, u))) {
                return false;
            }
        }
        true
    }

    fn no_inputs(&self, inf: &Infer, p: &Type) -> bool {
        let fi = self.sema.subst(p, &inf.subst());
        let Some((sps, _)) = self.fn_type(&fi) else { return false };
        !sps.iter().any(|t| inf.mentions_unresolved(t))
    }

    fn inputs_ready(&self, inf: &Infer, p: &Type, sh: &Shape<'a>) -> bool {
        if !matches!(sh, Shape::Lambda(..) | Shape::MRef(_)) {
            return true;
        }
        let fi = self.sema.subst(p, &inf.subst());
        let Some((sps, _)) = self.fn_type(&fi) else { return true };
        let mut vars = vec![];
        sps.iter().for_each(|t| inf.unresolved_in(t, &mut vars));
        vars.iter().all(|&i| inf.has_bounds(i))
    }

    /// Resolves the inference variables in the function type's parameter types of `p`
    /// (a lambda / method ref's input variables) and returns `p` with them substituted.
    fn fix_inputs(&self, inf: &mut Infer, p: &Type, final_mode: bool) -> Type {
        let fi = self.sema.subst(p, &inf.subst());
        let Some((sps, _)) = self.fn_type(&fi) else { return fi };
        let mut vars = vec![];
        sps.iter().for_each(|t| inf.unresolved_in(t, &mut vars));
        if vars.is_empty() {
            return fi;
        }
        // resolve the input variables and the variables they depend on, then default
        let mut set = vars.clone();
        let mut k = 0;
        while k < set.len() {
            let i = set[k];
            k += 1;
            let mut deps = vec![];
            for t in inf.eq[i].iter().chain(inf.lower[i].iter()).chain(inf.upper[i].iter()) {
                inf.unresolved_in(t, &mut deps);
            }
            for d in deps {
                if !set.contains(&d) {
                    set.push(d);
                }
            }
        }
        self.solve_round_in(inf, &set);
        for i in vars {
            if inf.resolved[i].is_none() {
                inf.resolved[i] = Some(self.default_var(inf, i, final_mode));
            }
        }
        self.sema.subst(p, &inf.subst())
    }

    fn solve_round(&self, inf: &mut Infer) -> bool {
        let all: Vec<usize> = (0..inf.n()).collect();
        self.solve_round_in(inf, &all)
    }

    fn solve_round_in(&self, inf: &mut Infer, set: &[usize]) -> bool {
        let mut any = false;
        for _ in 0..=set.len() {
            let mut progress = false;
            for &i in set {
                if inf.resolved[i].is_none() {
                    if let Some(t) = self.resolve_var(inf, i) {
                        inf.resolved[i] = Some(t);
                        progress = true;
                    }
                }
            }
            any |= progress;
            if !progress {
                break;
            }
        }
        any
    }

    fn solve(&self, inf: &mut Infer, final_mode: bool) {
        self.solve_round(inf);
        for i in 0..inf.n() {
            if inf.resolved[i].is_none() {
                inf.resolved[i] = Some(self.default_var(inf, i, final_mode));
            }
        }
    }

    fn default_var(&self, inf: &Infer, i: usize, final_mode: bool) -> Type {
        if !final_mode {
            return Type::Unknown;
        }
        let s = inf.subst();
        match inf.declared[i].first() {
            Some(b) => {
                let b = self.sema.subst(b, &s);
                if inf.mentions_unresolved(&b) { self.sema.erasure(&strip_infer(&b, inf.k)) } else { b }
            }
            None => self.sema.object(),
        }
    }

    /// Resolution of one variable from its proper bounds (JLS 18.4, simplified).
    fn resolve_var(&self, inf: &Infer, i: usize) -> Option<Type> {
        let s = inf.subst();
        let proper = |t: &Type| {
            let t = self.sema.subst(t, &s);
            (!inf.mentions_unresolved(&t)).then_some(t)
        };
        let hard = |ts: &[Type]| ts.iter().filter(|t| !inf.is_soft(t)).cloned().collect::<Vec<_>>();
        let (heq, hlower, hupper) = (hard(&inf.eq[i]), hard(&inf.lower[i]), hard(&inf.upper[i]));
        let eqs: Vec<Type> = heq.iter().filter_map(proper).collect();
        if let Some(t) = eqs.iter().find(|t| !t.is_unknown()) {
            return Some(t.clone());
        }
        if eqs.len() < heq.len() {
            return None; // an equality bound still depends on other variables
        }
        let lowers: Vec<Type> = hlower.iter().filter_map(proper).collect();
        let known: Vec<Type> = lowers.iter().filter(|t| !t.is_unknown()).cloned().collect();
        if !known.is_empty() {
            return Some(self.lub(&known));
        }
        if lowers.len() < hlower.len() {
            return None;
        }
        let uppers: Vec<Type> = hupper.iter().filter_map(proper).collect();
        if uppers.len() < hupper.len() {
            return None; // an upper bound still depends on other variables
        }
        let uppers: Vec<Type> = uppers.into_iter().filter(|t| !t.is_unknown()).collect();
        if !uppers.is_empty() {
            let obj = self.sema.object_type();
            let specific: Vec<&Type> = uppers.iter().filter(|t| t.class_id().is_none() || t.class_id() != obj).collect();
            if let Some(t) = specific.iter().find(|t| specific.iter().all(|u| self.sema.is_subtype(t, u))) {
                return Some((*t).clone());
            }
            return Some(specific.first().map(|t| (*t).clone()).unwrap_or_else(|| uppers[0].clone()));
        }
        if !eqs.is_empty() || !lowers.is_empty() || !hupper.is_empty() {
            return Some(Type::Unknown);
        }
        None
    }

    fn inf_norm(&self, t: &Type) -> Type {
        match t {
            Type::Prim(p) => self.sema.boxed(*p),
            Type::Wildcard(_) => self.sema.upper_bound(t),
            _ => t.clone(),
        }
    }

    /// Reduces `a REL p` to bounds on inference variables (JLS 18.2, simplified).
    fn reduce(&self, inf: &mut Infer, a: &Type, p: &Type, rel: Rel, depth: u8) {
        if depth > 12 || inf.is_foreign(a) || inf.is_foreign(p) {
            return;
        }
        if let Some(i) = inf.var_of(p) {
            if inf.var_of(a) == Some(i) {
                return;
            }
            let a = self.inf_norm(a);
            if a == Type::Null && rel == Rel::Sub {
                return;
            }
            let flipped = match rel {
                Rel::Sub => Rel::Super,
                Rel::Super => Rel::Sub,
                Rel::Eq => Rel::Eq,
            };
            self.add_bound(inf, i, a.clone(), flipped, depth);
            if let Some(j) = inf.var_of(&a) {
                self.add_bound(inf, j, p.clone(), rel, depth);
            }
            return;
        }
        if let Some(i) = inf.var_of(a) {
            let p = self.inf_norm(p);
            self.add_bound(inf, i, p, rel, depth);
            return;
        }
        if a.is_unknown() || p.is_unknown() {
            return;
        }
        if rel == Rel::Super {
            return self.reduce(inf, p, a, Rel::Sub, depth + 1);
        }
        match p {
            Type::Class(pc) => {
                if pc.args.is_empty() {
                    return;
                }
                let a2 = match a {
                    Type::Prim(k) => self.sema.boxed(*k),
                    Type::Class(_) | Type::Intersection(_) => a.clone(),
                    _ => self.sema.upper_bound(a),
                };
                if rel == Rel::Eq {
                    if let Type::Class(ac) = &a2 {
                        if ac.id == pc.id && ac.args.len() == pc.args.len() {
                            for (x, y) in ac.args.iter().zip(pc.args.iter()) {
                                self.reduce_arg_eq(inf, x, y, depth + 1);
                            }
                        }
                    }
                    return;
                }
                let sups: Vec<Type> = match &a2 {
                    Type::Intersection(ts) => ts.iter().filter_map(|t| self.sema.as_super(t, pc.id)).collect(),
                    _ => self.sema.as_super(&a2, pc.id).into_iter().collect(),
                };
                for sup in sups {
                    if let Type::Class(sc) = &sup {
                        if sc.args.len() == pc.args.len() {
                            for (x, y) in sc.args.iter().zip(pc.args.iter()) {
                                self.reduce_arg(inf, x, y, depth + 1);
                            }
                        }
                    }
                }
            }
            Type::Array(pe) => {
                if let Type::Array(ae) = a {
                    if !ae.is_primitive() && !pe.is_primitive() {
                        self.reduce(inf, ae, pe, rel, depth + 1);
                    }
                }
            }
            Type::Intersection(ts) => {
                for t in ts.iter() {
                    self.reduce(inf, a, t, rel, depth + 1);
                }
            }
            _ => {}
        }
    }

    /// Adds the bound `var(i) REL t` (`Sub`: t is an upper bound) and incorporates it
    /// against the existing bounds of `i` when that can tell something about other
    /// variables (JLS 18.3, the lower <: upper and eq cases).
    fn add_bound(&self, inf: &mut Infer, i: usize, t: Type, rel: Rel, depth: u8) {
        let list = match rel {
            Rel::Sub => &mut inf.upper[i],
            Rel::Super => &mut inf.lower[i],
            Rel::Eq => &mut inf.eq[i],
        };
        if list.contains(&t) {
            return;
        }
        list.push(t.clone());
        if depth > 8 || inf.var_of(&t).is_some() || !matches!(t, Type::Class(_)) {
            return;
        }
        let others = |ts: &[Type]| ts.iter().filter(|o| inf.var_of(o).is_none() && matches!(o, Type::Class(_))).cloned().collect::<Vec<_>>();
        let (eqs, lowers, uppers) = (others(&inf.eq[i]), others(&inf.lower[i]), others(&inf.upper[i]));
        let interesting = |x: &Type, inf: &Infer| inf.mentions_unresolved(x) || inf.mentions_unresolved(&t);
        match rel {
            Rel::Sub => {
                for l in lowers.iter().chain(eqs.iter()) {
                    if interesting(l, inf) {
                        self.reduce(inf, l, &t, Rel::Sub, depth + 1);
                    }
                }
            }
            Rel::Super => {
                for u in uppers.iter().chain(eqs.iter()) {
                    if *u != t && interesting(u, inf) {
                        self.reduce(inf, &t, u, Rel::Sub, depth + 1);
                    }
                }
            }
            Rel::Eq => {
                for e in &eqs {
                    if *e != t && interesting(e, inf) {
                        self.reduce(inf, &t, e, Rel::Eq, depth + 1);
                    }
                }
                for l in &lowers {
                    if interesting(l, inf) {
                        self.reduce(inf, l, &t, Rel::Sub, depth + 1);
                    }
                }
                for u in &uppers {
                    if interesting(u, inf) {
                        self.reduce(inf, &t, u, Rel::Sub, depth + 1);
                    }
                }
            }
        }
    }

    /// Type argument containment `aa <= pa`.
    fn reduce_arg(&self, inf: &mut Infer, aa: &Type, pa: &Type, depth: u8) {
        match pa {
            Type::Wildcard(None) => {}
            Type::Wildcard(Some((true, pb))) => match aa {
                Type::Wildcard(Some((true, ab))) => self.reduce(inf, ab, pb, Rel::Sub, depth),
                Type::Wildcard(_) => {}
                _ => self.reduce(inf, aa, pb, Rel::Sub, depth),
            },
            Type::Wildcard(Some((false, pb))) => match aa {
                Type::Wildcard(Some((false, ab))) => self.reduce(inf, ab, pb, Rel::Super, depth),
                Type::Wildcard(_) => {}
                _ => self.reduce(inf, aa, pb, Rel::Super, depth),
            },
            _ => self.reduce_arg_eq(inf, aa, pa, depth),
        }
    }

    fn reduce_arg_eq(&self, inf: &mut Infer, aa: &Type, pa: &Type, depth: u8) {
        match (aa, pa) {
            (Type::Wildcard(Some((ak, ab))), Type::Wildcard(Some((pk, pb)))) if ak == pk => self.reduce(inf, ab, pb, Rel::Eq, depth),
            // capture of `? extends X` against a variable: approximate the capture by X
            (Type::Wildcard(Some((true, ab))), _) if inf.var_of(pa).is_some() => self.reduce(inf, ab, pa, Rel::Eq, depth),
            (_, Type::Wildcard(Some((true, pb)))) if inf.var_of(aa).is_some() => self.reduce(inf, aa, pb, Rel::Eq, depth),
            (Type::Wildcard(_), _) | (_, Type::Wildcard(_)) => {}
            _ => self.reduce(inf, aa, pa, Rel::Eq, depth),
        }
    }

    // ------------------------------------------------------------------ method references

    /// Resolution of a method reference in its context (memoised): the referenced
    /// method and its (instantiated) return type.
    pub fn mref(&self, n: Node<'a>) -> Option<(MethodId, Type)> {
        if let Some(r) = self.memo_get(|m| m.mrefs.get(&n.id()).cloned()) {
            return r;
        }
        let _d = self.deeper()?;
        if !self.enter(n.id(), 50, false) {
            return None;
        }
        let r = self.target_type(n).and_then(|fi| self.resolve_mref(n, &fi));
        self.leave(n.id(), 50, false);
        self.memo_put(|m| {
            m.mrefs.insert(n.id(), r.clone());
        });
        r
    }

    /// An exact method reference (JLS 15.13.1): the referenced method's parameter types
    /// and, for an unbound receiver, the receiver type.
    fn exact_mref(&self, n: Node<'a>) -> Option<(Vec<Type>, Option<Type>)> {
        let kids: Vec<Node> = coffee_crab_syntax::named_children(n).into_iter().filter(|c| !coffee_crab_syntax::is_comment(*c) && c.kind() != "type_arguments").collect();
        let name = kids.last().copied().filter(|l| l.kind() == "identifier" && kids.len() > 1)?;
        let (t, type_qual) = match self.mref_qualifier(n, kids[0])? {
            MrefQual::Type(t) => (t, true),
            MrefQual::Expr(t) => (t, false),
        };
        let cands = self.sema.lookup_methods(&t, self.text(name));
        let [c] = cands.as_slice() else { return None };
        if c.info.is_varargs() || !c.info.type_params.is_empty() {
            return None;
        }
        let ps: Vec<Type> = c.info.params.iter().map(|p| self.sema.subst(p, &c.subst)).collect();
        let recv = (type_qual && !c.info.is_static()).then(|| t.clone());
        Some((ps, recv))
    }

    fn mref_qualifier(&self, n: Node<'a>, q: Node<'a>) -> Option<MrefQual> {
        Some(match q.kind() {
            "type_identifier" | "scoped_type_identifier" | "generic_type" | "array_type" | "integral_type" | "floating_point_type" | "boolean_type" => {
                MrefQual::Type(self.resolve_type_node(q))
            }
            "super" => MrefQual::Expr(self.super_type(n, None)),
            "this" => MrefQual::Expr(self.this_type(n)),
            "identifier" | "field_access" => match self.qualifier(q)? {
                Qual::Type(t) => MrefQual::Type(Type::class(t, vec![])),
                Qual::Expr(t) => MrefQual::Expr(t),
                Qual::Package(_) => return None,
            },
            _ => MrefQual::Expr(self.type_of(q)),
        })
    }

    pub(crate) fn resolve_mref(&self, n: Node<'a>, fi: &Type) -> Option<(MethodId, Type)> {
        self.resolve_mref_t(n, fi, Target::Free).map(|(m, t, _)| (m, t))
    }

    /// `resolve_mref`; with `Target::Standalone` a generic method's unresolved inference
    /// state is returned for the caller to adopt.
    pub(crate) fn resolve_mref_t(&self, n: Node<'a>, fi: &Type, target: Target) -> Option<(MethodId, Type, Option<Rc<PolyState>>)> {
        let (ps, _) = self.fn_type(fi)?;
        let kids: Vec<Node> = coffee_crab_syntax::named_children(n).into_iter().filter(|c| !coffee_crab_syntax::is_comment(*c) && c.kind() != "type_arguments").collect();
        let q = *kids.first()?;
        let name_node = kids.last().copied().filter(|l| l.kind() == "identifier" && kids.len() > 1);
        let qual = self.mref_qualifier(n, q)?;
        let shapes: Vec<Shape<'a>> = ps.iter().map(|p| Shape::Expr(self.sema.upper_bound_if_wildcard(p))).collect();
        let Some(name_node) = name_node else {
            // `T::new`
            let MrefQual::Type(t) = qual else { return None };
            let cid = t.class_id()?;
            let raw_generic = t.as_class().is_some_and(|c| c.args.is_empty()) && !self.sema.header(cid).type_params.is_empty();
            let ctor_owner = if raw_generic { self.sema.header(cid).this_type() } else { t.clone() };
            let cands = self.accessible_only(n, self.sema.constructors(&ctor_owner), true);
            let site = Site { cands, ctor_type: Some(t.clone()), diamond: raw_generic, explicit_targs: None, receiver: None };
            let (ci, va) = self.select(&site.cands, &shapes, true)?;
            let r = self.instantiate(n, &site, &site.cands[ci], &shapes, &[], va, target);
            return Some((r.method?, r.ret, r.poly));
        };
        let name = self.text(name_node);
        let run = |mut site: Site, shapes: &[Shape<'a>], lenient: bool| -> Option<(MethodId, Type, Option<Rc<PolyState>>)> {
            site.cands = self.accessible_only(n, std::mem::take(&mut site.cands), false);
            let (ci, va) = self.select(&site.cands, shapes, lenient)?;
            let r = self.instantiate(n, &site, &site.cands[ci], shapes, &[], va, target.clone());
            Some((r.method?, r.ret, r.poly))
        };
        match qual {
            MrefQual::Expr(t) => {
                let cands = self.sema.lookup_methods(&t, name);
                run(Site { cands, ctor_type: None, diamond: false, explicit_targs: None, receiver: Some(t) }, &shapes, true)
            }
            MrefQual::Type(t) => {
                let all = self.sema.lookup_methods(&t, name);
                let statics: Vec<MethodCandidate> = all.iter().filter(|c| c.info.is_static()).cloned().collect();
                if let Some(r) = run(Site { cands: statics, ctor_type: None, diamond: false, explicit_targs: None, receiver: None }, &shapes, false) {
                    return Some(r);
                }
                if !shapes.is_empty() {
                    let recv = self.sema.upper_bound_if_wildcard(&ps[0]);
                    let recv_t = match t.class_id() {
                        Some(id) if t.as_class().is_some_and(|c| c.args.is_empty()) => self.sema.as_super(&self.sema.upper_bound(&recv), id).unwrap_or(t.clone()),
                        _ => t.clone(),
                    };
                    let inst: Vec<MethodCandidate> = self.sema.lookup_methods(&recv_t, name).into_iter().filter(|c| !c.info.is_static()).collect();
                    if let Some(r) = run(Site { cands: inst, ctor_type: None, diamond: false, explicit_targs: None, receiver: Some(recv_t) }, &shapes[1..], false) {
                        return Some(r);
                    }
                }
                // lenient: first candidate with a plausible arity
                let k = shapes.len();
                let c = all.iter().find(|c| c.info.params.len() == k || c.info.params.len() + 1 == k).or(all.first())?;
                let ret = if c.info.type_params.is_empty() { self.sema.subst(&c.info.ret, &c.subst) } else { self.sema.erasure(&self.sema.subst(&c.info.ret, &c.subst)) };
                Some((c.id, ret, None))
            }
        }
    }
}

enum MrefQual {
    Expr(Type),
    Type(Type),
}

/// Capture of an argument's type, as far as inference can tell: a `? super X` type
/// argument becomes a fresh variable whose only known upper bound is Object, which
/// constrains nothing (`E <: CAP` gives E no usable bound).
fn capture_super(t: &Type) -> Type {
    match t {
        Type::Class(c) if c.args.iter().any(|a| matches!(a, Type::Wildcard(Some((false, _))))) => {
            let mut c2 = (**c).clone();
            c2.args = c.args.iter().map(|a| if matches!(a, Type::Wildcard(Some((false, _)))) { Type::Wildcard(None) } else { a.clone() }).collect();
            Type::Class(Arc::new(c2))
        }
        _ => t.clone(),
    }
}

/// Replaces the inference variables of `k` by unknown.
fn strip_infer(t: &Type, k: u32) -> Type {
    map_vars(t, &|v, _| (v.owner == TvOwner::Infer(k)).then_some(Type::Unknown), true)
}

