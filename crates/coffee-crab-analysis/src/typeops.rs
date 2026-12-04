//! Type relations: substitution, supertypes, subtyping, member lookup, functional
//! interfaces, display.

use smol_str::SmolStr;
use crate::db::TypeId;
use crate::sema::Sema;
use crate::summary::{flags, PrimKind, TypeKind};
use crate::types::*;
use rustc_hash::FxHashSet;
use std::sync::Arc;

/// Type-variable substitution.
#[derive(Clone, Debug, Default)]
pub struct Subst(pub Vec<((TvOwner, u32), Type)>);

impl Subst {
    pub fn get(&self, v: &TypeVar) -> Option<&Type> {
        self.0.iter().find(|(k, _)| k.0 == v.owner && k.1 == v.index).map(|(_, t)| t)
    }
    pub fn insert(&mut self, v: &TypeVar, t: Type) {
        if let Some(e) = self.0.iter_mut().find(|(k, _)| k.0 == v.owner && k.1 == v.index) {
            e.1 = t;
        } else {
            self.0.push(((v.owner, v.index), t));
        }
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn extend(&mut self, o: &Subst) {
        for (k, t) in &o.0 {
            if !self.0.iter().any(|(kk, _)| kk == k) {
                self.0.push((*k, t.clone()));
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct MethodCandidate {
    pub id: MethodId,
    pub info: MethodInfo,
    /// Substitution of the declaring class' type variables for the receiver.
    pub subst: Subst,
}

pub fn box_name(p: PrimKind) -> &'static str {
    match p {
        PrimKind::Boolean => "Boolean",
        PrimKind::Byte => "Byte",
        PrimKind::Short => "Short",
        PrimKind::Char => "Character",
        PrimKind::Int => "Integer",
        PrimKind::Long => "Long",
        PrimKind::Float => "Float",
        PrimKind::Double => "Double",
    }
}

fn prim_rank(p: PrimKind) -> u8 {
    match p {
        PrimKind::Byte => 1,
        PrimKind::Short => 2,
        PrimKind::Char => 2,
        PrimKind::Int => 3,
        PrimKind::Long => 4,
        PrimKind::Float => 5,
        PrimKind::Double => 6,
        PrimKind::Boolean => 0,
    }
}

pub fn prim_widens(from: PrimKind, to: PrimKind) -> bool {
    if from == to {
        return true;
    }
    match (from, to) {
        (PrimKind::Boolean, _) | (_, PrimKind::Boolean) => false,
        (PrimKind::Char, PrimKind::Short) | (PrimKind::Short, PrimKind::Char) | (PrimKind::Byte, PrimKind::Char) => false,
        (PrimKind::Char, _) => prim_rank(to) >= 3,
        _ => prim_rank(from) < prim_rank(to),
    }
}

/// Binary numeric promotion.
pub fn promote(a: PrimKind, b: PrimKind) -> PrimKind {
    use PrimKind::*;
    if a == Double || b == Double {
        Double
    } else if a == Float || b == Float {
        Float
    } else if a == Long || b == Long {
        Long
    } else {
        Int
    }
}

impl<'db> Sema<'db> {
    pub fn subst(&self, t: &Type, s: &Subst) -> Type {
        if s.is_empty() {
            return t.clone();
        }
        match t {
            Type::Var(v) => s.get(v).cloned().unwrap_or_else(|| t.clone()),
            Type::Class(c) => {
                if c.args.is_empty() && c.outer.is_none() {
                    return t.clone();
                }
                Type::Class(Arc::new(ClassType {
                    id: c.id,
                    args: c.args.iter().map(|a| self.subst(a, s)).collect(),
                    outer: c.outer.as_ref().map(|o| self.subst(o, s)),
                }))
            }
            Type::Array(e) => Type::Array(Arc::new(self.subst(e, s))),
            Type::Wildcard(Some((ext, b))) => Type::Wildcard(Some((*ext, Arc::new(self.subst(b, s))))),
            Type::Intersection(ts) => Type::Intersection(ts.iter().map(|x| self.subst(x, s)).collect()),
            _ => t.clone(),
        }
    }

    /// Substitution mapping a class' type parameters to the arguments of `ct`
    /// (raw types map to erasures).
    pub fn class_subst(&self, ct: &ClassType) -> Subst {
        let h = self.header(ct.id);
        let mut s = Subst::default();
        if !h.type_params.is_empty() {
            if ct.args.len() == h.type_params.len() {
                // capture conversion, simplified: `? extends X` -> X, `?` / `? super X`
                // -> the declared bound (with the other arguments substituted)
                let mut base = Subst::default();
                for (i, a) in ct.args.iter().enumerate() {
                    let v = if matches!(a, Type::Wildcard(_)) { Type::Wildcard(None) } else { a.clone() };
                    base.0.push(((TvOwner::Class(ct.id), i as u32), v));
                }
                for (i, a) in ct.args.iter().enumerate() {
                    let v = match a {
                        Type::Wildcard(Some((true, b))) => (**b).clone(),
                        Type::Wildcard(_) => match h.type_params[i].bounds.first() {
                            Some(b) => self.subst(b, &base),
                            None => self.object(),
                        },
                        _ => a.clone(),
                    };
                    s.0.push(((TvOwner::Class(ct.id), i as u32), v));
                }
            } else {
                for (i, tp) in h.type_params.iter().enumerate() {
                    let b = tp.bounds.first().map(|b| self.erasure(b)).unwrap_or_else(|| self.object());
                    s.0.push(((TvOwner::Class(ct.id), i as u32), b));
                }
            }
        }
        if let Some(Type::Class(o)) = &ct.outer {
            s.extend(&self.class_subst(o));
        }
        s
    }

    pub fn object(&self) -> Type {
        self.object_type().map(|o| Type::class(o, vec![])).unwrap_or(Type::Unknown)
    }

    pub fn lang(&self, name: &str) -> Type {
        self.lang_type(name).map(|o| Type::class(o, vec![])).unwrap_or(Type::Unresolved(name.into()))
    }

    pub fn string(&self) -> Type {
        self.lang("String")
    }

    pub fn boxed(&self, p: PrimKind) -> Type {
        self.lang(box_name(p))
    }

    pub fn unboxed(&self, t: &Type) -> Option<PrimKind> {
        let c = t.as_class()?;
        let h = self.header(c.id);
        if !h.qualified.starts_with("java.lang.") {
            return None;
        }
        Some(match h.name.as_str() {
            "Boolean" => PrimKind::Boolean,
            "Byte" => PrimKind::Byte,
            "Short" => PrimKind::Short,
            "Character" => PrimKind::Char,
            "Integer" => PrimKind::Int,
            "Long" => PrimKind::Long,
            "Float" => PrimKind::Float,
            "Double" => PrimKind::Double,
            _ => return None,
        })
    }

    pub fn erasure(&self, t: &Type) -> Type {
        match t {
            Type::Class(c) if c.args.is_empty() && c.outer.is_none() => t.clone(),
            Type::Class(c) => Type::class(c.id, vec![]),
            Type::Array(e) => Type::Array(Arc::new(self.erasure(e))),
            Type::Var(v) => match self.var_bounds(v).first() {
                Some(b) => self.erasure(b),
                None => self.object(),
            },
            Type::Wildcard(Some((true, b))) => self.erasure(b),
            Type::Wildcard(_) => self.object(),
            Type::Intersection(ts) => ts.first().map(|f| self.erasure(f)).unwrap_or_else(|| self.object()),
            _ => t.clone(),
        }
    }

    /// Upper bound used for member access (type variables, wildcards, captures).
    pub fn upper_bound(&self, t: &Type) -> Type {
        let mut cur = t.clone();
        for _ in 0..8 {
            match &cur {
                Type::Var(v) => {
                    let b = self.var_bounds(v);
                    cur = match b.len() {
                        0 => self.object(),
                        1 => b[0].clone(),
                        _ => Type::Intersection(b.into()),
                    };
                }
                Type::Wildcard(Some((true, b))) => cur = (**b).clone(),
                Type::Wildcard(_) => cur = self.object(),
                _ => return cur,
            }
        }
        cur
    }

    /// Direct supertypes of a type, with substitution applied.
    pub fn direct_supertypes(&self, t: &Type) -> Vec<Type> {
        match t {
            Type::Class(c) => {
                let h = self.header(c.id);
                let s = self.class_subst(c);
                let raw = !h.type_params.is_empty() && c.args.is_empty();
                let mut out: Vec<Type> = h
                    .supertypes()
                    .map(|st| if raw { self.erasure(st) } else { self.subst(st, &s) })
                    .collect();
                if h.is_interface() && out.is_empty() {
                    out.push(self.object());
                }
                out
            }
            Type::Var(_) | Type::Wildcard(_) => vec![self.upper_bound(t)],
            Type::Intersection(ts) => ts.to_vec(),
            Type::Array(_) => vec![self.object()],
            _ => vec![],
        }
    }

    /// The parameterization of `target` among the supertypes of `t`.
    pub fn as_super(&self, t: &Type, target: TypeId) -> Option<Type> {
        let mut seen = FxHashSet::default();
        let mut queue = vec![t.clone()];
        while let Some(cur) = queue.pop() {
            if let Type::Class(c) = &cur {
                if c.id == target {
                    return Some(cur);
                }
                if !seen.insert(c.id) {
                    continue;
                }
            }
            if seen.len() > 200 {
                break;
            }
            queue.extend(self.direct_supertypes(&cur));
        }
        None
    }

    pub fn is_subclass(&self, a: TypeId, b: TypeId) -> bool {
        self.as_super(&Type::class(a, vec![]), b).is_some()
    }

    /// Subtyping, lenient with unknown types and type arguments.
    pub fn is_subtype(&self, a: &Type, b: &Type) -> bool {
        if a.is_unknown() || b.is_unknown() || a == b {
            return true;
        }
        if let Type::Wildcard(_) = a {
            return self.is_subtype(&self.upper_bound(a), b);
        }
        match (a, b) {
            (Type::Prim(x), Type::Prim(y)) => prim_widens(*x, *y),
            (Type::Null, _) => b.is_reference() || matches!(b, Type::Wildcard(_)),
            (_, Type::Class(bc)) => {
                if self.object_type() == Some(bc.id) {
                    return a.is_reference();
                }
                match a {
                    Type::Class(_) | Type::Var(_) | Type::Intersection(_) | Type::Wildcard(_) => {
                        let ua = self.upper_bound(a);
                        match &ua {
                            Type::Intersection(ts) => ts.iter().any(|t| self.is_subtype(t, b)),
                            Type::Class(_) => self.as_super(&ua, bc.id).is_some_and(|sup| self.args_contained(&sup, b)),
                            _ => false,
                        }
                    }
                    Type::Array(_) => {
                        let n = &self.header(bc.id).qualified;
                        n == "java.lang.Cloneable" || n == "java.io.Serializable"
                    }
                    _ => false,
                }
            }
            (Type::Array(x), Type::Array(y)) => match (&**x, &**y) {
                (Type::Prim(p), Type::Prim(q)) => p == q,
                (Type::Prim(_), _) | (_, Type::Prim(_)) => false,
                _ => self.is_subtype(x, y),
            },
            (_, Type::Var(bv)) => match a {
                Type::Var(av) => av == bv || self.var_bounds(av).iter().any(|t| self.is_subtype(t, b)),
                _ => false,
            },
            (_, Type::Wildcard(w)) => match w {
                None => a.is_reference(),
                Some((true, ub)) => self.is_subtype(a, ub),
                Some((false, _)) => a.is_reference(),
            },
            (_, Type::Intersection(ts)) => ts.iter().all(|t| self.is_subtype(a, t)),
            _ => false,
        }
    }

    /// Type-argument containment (lenient: only checks invariant args when both are
    /// fully known classes).
    fn args_contained(&self, sup: &Type, b: &Type) -> bool {
        let (Some(s), Some(t)) = (sup.as_class(), b.as_class()) else { return true };
        if s.args.is_empty() || t.args.is_empty() || s.args.len() != t.args.len() {
            return true;
        }
        s.args.iter().zip(t.args.iter()).all(|(x, y)| match y {
            Type::Wildcard(None) => true,
            Type::Wildcard(Some((true, ub))) => match x {
                Type::Wildcard(Some((true, xb))) => self.is_subtype(xb, ub),
                Type::Wildcard(_) => ub.is_unknown() || (ub.class_id().is_some() && ub.class_id() == self.object_type()),
                _ => self.is_subtype(x, ub),
            },
            Type::Wildcard(Some((false, lb))) => match x {
                Type::Wildcard(Some((false, xb))) => self.is_subtype(lb, xb),
                Type::Wildcard(_) => lb.is_unknown(),
                _ => self.is_subtype(lb, x),
            },
            Type::Class(_) => match x {
                Type::Class(_) => x.class_id() == y.class_id() && self.args_contained(x, y),
                Type::Wildcard(_) => false,
                _ => true,
            },
            _ => true,
        })
    }

    /// Method-invocation conversion: subtyping, then boxing / unboxing (if `loose`).
    pub fn is_assignable(&self, a: &Type, b: &Type, loose: bool) -> bool {
        if self.is_subtype(a, b) {
            return true;
        }
        if !loose {
            return false;
        }
        match (a, b) {
            (Type::Prim(p), _) if b.is_reference() || matches!(b, Type::Wildcard(_)) => self.is_subtype(&self.boxed(*p), b),
            (_, Type::Prim(q)) => self.unboxed(a).is_some_and(|p| prim_widens(p, *q)),
            _ => false,
        }
    }

    // ------------------------------------------------------------------ members

    fn members_holder(&self, t: &Type) -> Type {
        match t {
            Type::Var(_) | Type::Wildcard(_) => self.upper_bound(t),
            Type::Array(_) => self.object(),
            _ => t.clone(),
        }
    }

    /// Field `name` visible in `t` (declared or inherited), with its type substituted.
    pub fn lookup_field(&self, t: &Type, name: &str) -> Option<(FieldId, Type)> {
        let holder = self.members_holder(t);
        let mut seen = FxHashSet::default();
        let mut queue = vec![holder];
        let mut i = 0;
        while i < queue.len() {
            let cur = queue[i].clone();
            i += 1;
            match &cur {
                Type::Class(c) => {
                    if !seen.insert(c.id) {
                        continue;
                    }
                    let m = self.members(c.id);
                    // private fields are not inherited
                    let first = i == 1;
                    if let Some(fi) = m.fields.iter().position(|f| f.name == name && (first || f.flags & flags::PRIVATE == 0)) {
                        let raw = c.args.is_empty() && !self.header(c.id).type_params.is_empty() && m.fields[fi].flags & flags::STATIC == 0;
                        let ty = if raw { self.erasure(&m.fields[fi].ty) } else { self.subst(&m.fields[fi].ty, &self.class_subst(c)) };
                        return Some((FieldId { owner: c.id, index: fi as u32 }, ty));
                    }
                    queue.extend(self.direct_supertypes(&cur));
                }
                Type::Intersection(ts) => queue.extend(ts.iter().cloned()),
                _ => {}
            }
            if i > 300 {
                break;
            }
        }
        None
    }

    /// All methods named `name` (or constructors when `name` is None) visible in `t`,
    /// most-derived first, overridden ones removed.
    pub fn lookup_methods(&self, t: &Type, name: &str) -> Vec<MethodCandidate> {
        let holder = self.members_holder(t);
        let mut out: Vec<MethodCandidate> = Vec::new();
        let mut seen = FxHashSet::default();
        // the superclass chain first (its methods implement interface methods), then
        // the interfaces breadth-first
        let mut queue = vec![holder.clone()];
        let mut cur = holder;
        for _ in 0..64 {
            let sup = match &cur {
                Type::Class(c) if !self.header(c.id).is_interface() => self.direct_supertypes(&cur).into_iter().next(),
                _ => None,
            };
            match sup {
                Some(s) if s.as_class().is_some_and(|c| !self.header(c.id).is_interface()) => {
                    queue.push(s.clone());
                    cur = s;
                }
                _ => break,
            }
        }
        let mut i = 0;
        let mut need_object = false;
        let mut replaceable: Vec<MethodId> = Vec::new();
        // erased signatures of concrete methods in the superclass chain: an interface
        // method they implement is not a member, even when a subclass re-abstracts it
        let mut concrete_in_chain: Vec<SmolStr> = Vec::new();
        while i < queue.len() {
            let cur = queue[i].clone();
            i += 1;
            match &cur {
                Type::Class(c) => {
                    if !seen.insert(c.id) {
                        continue;
                    }
                    let h = self.header(c.id);
                    if h.is_interface() {
                        need_object = true;
                    }
                    let m = self.members(c.id);
                    let raw_type = c.args.is_empty() && !h.type_params.is_empty();
                    let s = self.class_subst(c);
                    let first = i == 1;
                    for (mi, info) in m.methods.iter().enumerate() {
                        if info.is_ctor || info.name != name {
                            continue;
                        }
                        // private methods are not inherited, nor are static interface methods
                        if !first && (info.flags & flags::PRIVATE != 0 || (h.is_interface() && info.is_static())) {
                            continue;
                        }
                        if !h.is_interface() && !info.is_abstract() && !info.is_static() {
                            concrete_in_chain.push(info.erased_params.clone());
                        }
                        // an abstract class method and an unrelated interface's override-
                        // equivalent one are ambiguous; javac's mergeAbstracts reports the
                        // interface method when its return type is substitutable. An interface
                        // method implemented by a concrete superclass method is no member.
                        if h.is_interface() && info.is_abstract() && !concrete_in_chain.contains(&info.erased_params) {
                            let ret = self.subst(&info.ret, &s);
                            if let Some(pos) = out.iter().position(|o| {
                                o.info.erased_params == info.erased_params
                                    && replaceable.contains(&o.id)
                                    && !self.is_subclass(o.id.owner, c.id)
                                    && self.is_subtype(&ret, &self.subst(&o.info.ret, &o.subst))
                            }) {
                                replaceable.retain(|r| *r != out[pos].id);
                                let mut info = info.clone();
                                if raw_type && !info.is_static() {
                                    info.params = info.params.iter().map(|p| self.erasure(p)).collect();
                                    info.ret = self.erasure(&info.ret);
                                }
                                out[pos] = MethodCandidate { id: MethodId { owner: c.id, index: mi as u32 }, info, subst: s.clone() };
                                continue;
                            }
                        }
                        // members of raw types are erased, static ones are not (JLS 4.8)
                        let raw = raw_type && !info.is_static();
                        // skip if overridden by an already collected method
                        if out.iter().any(|o| o.info.erased_params == info.erased_params) {
                            continue;
                        }
                        let mut info = info.clone();
                        if raw {
                            info.params = info.params.iter().map(|p| self.erasure(p)).collect();
                            info.ret = self.erasure(&info.ret);
                        }
                        if !h.is_interface() && info.is_abstract() {
                            replaceable.push(MethodId { owner: c.id, index: mi as u32 });
                        }
                        out.push(MethodCandidate { id: MethodId { owner: c.id, index: mi as u32 }, info, subst: if raw { Subst::default() } else { s.clone() } });
                    }
                    queue.extend(self.direct_supertypes(&cur));
                }
                Type::Intersection(ts) => queue.extend(ts.iter().cloned()),
                _ => {}
            }
            if i > 300 {
                break;
            }
        }
        if need_object {
            let o = self.object();
            if let Some(oc) = o.as_class() {
                if !seen.contains(&oc.id) {
                    for c in self.lookup_methods(&o, name) {
                        if !out.iter().any(|x| x.info.erased_params == c.info.erased_params) {
                            out.push(c);
                        }
                    }
                }
            }
        }
        out
    }

    pub fn constructors(&self, t: &Type) -> Vec<MethodCandidate> {
        let Some(c) = t.as_class() else { return vec![] };
        let m = self.members(c.id);
        let s = self.class_subst(c);
        m.methods
            .iter()
            .enumerate()
            .filter(|(_, x)| x.is_ctor)
            .map(|(i, x)| MethodCandidate { id: MethodId { owner: c.id, index: i as u32 }, info: x.clone(), subst: s.clone() })
            .collect()
    }

    /// The single abstract method of a functional interface type: (method, substituted
    /// parameter types, substituted return type).
    pub fn sam(&self, t: &Type) -> Option<(MethodId, Vec<Type>, Type)> {
        let t = self.upper_bound(t);
        let c = t.as_class()?;
        let h = self.header(c.id);
        if !h.is_interface() {
            return None;
        }
        // collect abstract methods over the interface hierarchy (excluding Object's)
        let object_methods: FxHashSet<(String, String)> = self
            .object_type()
            .map(|o| self.members(o).methods.iter().map(|m| (m.name.to_string(), m.erased_params.to_string())).collect())
            .unwrap_or_default();
        let mut found: Option<(MethodId, Vec<Type>, Type)> = None;
        let mut sigs: FxHashSet<(String, String)> = FxHashSet::default();
        let mut defaults: FxHashSet<(String, String)> = FxHashSet::default();
        let mut queue = vec![t.clone()];
        let mut seen = FxHashSet::default();
        let mut i = 0;
        while i < queue.len() {
            let cur = queue[i].clone();
            i += 1;
            let Some(cc) = cur.as_class() else { continue };
            if !seen.insert(cc.id) {
                continue;
            }
            let hh = self.header(cc.id);
            if !hh.is_interface() {
                continue;
            }
            let m = self.members(cc.id);
            let raw = cc.args.is_empty() && !hh.type_params.is_empty();
            let s = self.class_subst(cc);
            for (mi, info) in m.methods.iter().enumerate() {
                let key = (info.name.to_string(), info.erased_params.to_string());
                if !info.is_abstract() || info.is_static() {
                    if info.flags & flags::DEFAULT != 0 {
                        defaults.insert(key);
                    }
                    continue;
                }
                if object_methods.contains(&key) || defaults.contains(&key) || !sigs.insert(key) {
                    continue;
                }
                let params: Vec<Type> = info.params.iter().map(|p| if raw { self.erasure(p) } else { self.subst(p, &s) }).collect();
                if let Some((fid, fps, _)) = &found {
                    // a second abstract method is fine if it is override-equivalent (a generic
                    // super-interface method implemented with substituted types)
                    let first_name = self.members(fid.owner).methods[fid.index as usize].name.clone();
                    if first_name == info.name && fps.len() == params.len() {
                        continue;
                    }
                    return None;
                }
                let ret = if raw { self.erasure(&info.ret) } else { self.subst(&info.ret, &s) };
                found = Some((MethodId { owner: cc.id, index: mi as u32 }, params, ret));
            }
            queue.extend(self.direct_supertypes(&cur));
        }
        found
    }

    pub fn is_functional_interface(&self, t: &Type) -> bool {
        self.sam(t).is_some()
    }

    // ------------------------------------------------------------------ display

    pub fn display(&self, t: &Type) -> String {
        let mut s = String::new();
        self.display_into(t, &mut s, false);
        s
    }

    pub fn display_qualified(&self, t: &Type) -> String {
        let mut s = String::new();
        self.display_into(t, &mut s, true);
        s
    }

    fn display_into(&self, t: &Type, out: &mut String, qualified: bool) {
        match t {
            Type::Prim(p) => out.push_str(p.name()),
            Type::Void => out.push_str("void"),
            Type::Null => out.push_str("null"),
            Type::Unknown => out.push('?'),
            Type::Unresolved(n) => out.push_str(n),
            Type::Var(v) => out.push_str(&v.name),
            Type::Array(e) => {
                self.display_into(e, out, qualified);
                out.push_str("[]");
            }
            Type::Wildcard(None) => out.push('?'),
            Type::Wildcard(Some((ext, b))) => {
                out.push_str(if *ext { "? extends " } else { "? super " });
                self.display_into(b, out, qualified);
            }
            Type::Intersection(ts) => {
                for (i, x) in ts.iter().enumerate() {
                    if i > 0 {
                        out.push_str(" & ");
                    }
                    self.display_into(x, out, qualified);
                }
            }
            Type::Class(c) => {
                let h = self.header(c.id);
                if qualified {
                    out.push_str(&h.qualified);
                } else if h.anonymous {
                    out.push_str("<anonymous>");
                } else {
                    // nested types display with their outer names (`Map.Entry`)
                    let mut names = vec![h.name.to_string()];
                    let mut o = h.outer;
                    while let Some(oid) = o {
                        let oh = self.header(oid);
                        if oh.local || oh.anonymous {
                            break;
                        }
                        names.push(oh.name.to_string());
                        o = oh.outer;
                    }
                    names.reverse();
                    out.push_str(&names.join("."));
                }
                if !c.args.is_empty() {
                    out.push('<');
                    for (i, a) in c.args.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        self.display_into(a, out, qualified);
                    }
                    out.push('>');
                }
            }
        }
    }

    pub fn kind_name(&self, id: TypeId) -> &'static str {
        match self.header(id).kind {
            TypeKind::Class => "class",
            TypeKind::Interface => "interface",
            TypeKind::Enum => "enum",
            TypeKind::Record => "record",
            TypeKind::Annotation => "@interface",
        }
    }
}

impl<'db> Sema<'db> {
    /// A top-level wildcard (from a substituted type argument) replaced by its bound.
    pub fn upper_bound_if_wildcard(&self, t: &Type) -> Type {
        match t {
            Type::Wildcard(_) => self.upper_bound(t),
            _ => t.clone(),
        }
    }
}
