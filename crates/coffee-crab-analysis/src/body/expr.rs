//! Expression typing and target types.

use super::scope::Qual;
use super::*;
use crate::summary::PrimKind;
use crate::typeops::promote;
use std::sync::Arc;

impl<'a> Body<'a> {
    /// The type of an expression (memoised).
    pub fn type_of(&self, n: Node<'a>) -> Type {
        if let Some(t) = self.memo_get(|m| m.types.get(&n.id()).cloned()) {
            return t;
        }
        let Some(_d) = self.deeper() else { return Type::Unknown };
        if !self.enter(n.id(), 30, true) {
            return Type::Unknown;
        }
        let t = self.compute_type(n);
        self.leave(n.id(), 30, true);
        self.memo_put(|m| {
            m.types.insert(n.id(), t.clone());
        });
        t
    }

    fn compute_type(&self, n: Node<'a>) -> Type {
        let prim = |p| Type::Prim(p);
        match n.kind() {
            "parenthesized_expression" => first_expr(n).map(|e| self.type_of(e)).unwrap_or(Type::Unknown),
            "decimal_integer_literal" | "hex_integer_literal" | "octal_integer_literal" | "binary_integer_literal" => {
                if self.text(n).ends_with(['l', 'L']) {
                    prim(PrimKind::Long)
                } else {
                    prim(PrimKind::Int)
                }
            }
            "decimal_floating_point_literal" | "hex_floating_point_literal" => {
                if self.text(n).ends_with(['f', 'F']) {
                    prim(PrimKind::Float)
                } else {
                    prim(PrimKind::Double)
                }
            }
            "character_literal" => prim(PrimKind::Char),
            "string_literal" | "template_expression" => self.sema.string(),
            "true" | "false" => prim(PrimKind::Boolean),
            "null_literal" => Type::Null,
            "identifier" | "field_access" => match self.resolve_name(n) {
                Some(NameRes::Local { ty, .. }) | Some(NameRes::Field { ty, .. }) => ty,
                Some(NameRes::ArrayLength) => prim(PrimKind::Int),
                Some(_) => Type::Unknown,
                None => {
                    // `Outer.this`
                    if n.kind() == "field_access" && n.child_by_field_name("field").is_some_and(|f| f.kind() == "this") {
                        if let Some(Qual::Type(t)) = n.child_by_field_name("object").and_then(|o| self.qualifier(o)) {
                            return self.sema.header(t).this_type();
                        }
                    }
                    Type::Unknown
                }
            },
            "this" => self.this_type(n),
            "method_invocation" | "object_creation_expression" => match self.call(n) {
                Some(c) => c.ret.clone(),
                None => {
                    if n.kind() == "object_creation_expression" {
                        n.child_by_field_name("type").map(|t| self.resolve_type_node(t)).unwrap_or(Type::Unknown)
                    } else {
                        Type::Unknown
                    }
                }
            },
            "lambda_expression" | "method_reference" => self.target_type(n).unwrap_or(Type::Unknown),
            "array_access" => {
                let a = n.child_by_field_name("array").map(|a| self.type_of(a)).unwrap_or(Type::Unknown);
                match self.sema.upper_bound(&a) {
                    Type::Array(e) => (*e).clone(),
                    _ => Type::Unknown,
                }
            }
            "array_creation_expression" => {
                let Some(t) = n.child_by_field_name("type") else { return Type::Unknown };
                let base = self.resolve_type_node(t);
                let mut dims = 0u8;
                for d in coffee_crab_syntax::children_by_field(n, "dimensions") {
                    dims += if d.kind() == "dimensions_expr" { 1 } else { crate::summary::count_dims(d, self.src) };
                }
                Type::array_of(base, dims.max(1))
            }
            "cast_expression" => {
                let ts = coffee_crab_syntax::children_by_field(n, "type");
                match ts.len() {
                    0 => Type::Unknown,
                    1 => self.resolve_type_node(ts[0]),
                    _ => Type::Intersection(ts.iter().map(|t| self.resolve_type_node(*t)).collect::<Vec<_>>().into()),
                }
            }
            "instanceof_expression" => prim(PrimKind::Boolean),
            "assignment_expression" => n.child_by_field_name("left").map(|l| self.type_of(l)).unwrap_or(Type::Unknown),
            "update_expression" => first_expr(n).map(|e| self.type_of(e)).unwrap_or(Type::Unknown),
            "unary_expression" => {
                let op = n.child_by_field_name("operator").map(|o| self.text(o)).unwrap_or("");
                if op == "!" {
                    return prim(PrimKind::Boolean);
                }
                let t = n.child_by_field_name("operand").map(|o| self.type_of(o)).unwrap_or(Type::Unknown);
                match self.unbox(&t) {
                    Some(p) => prim(promote(p, PrimKind::Int)),
                    None => t,
                }
            }
            "binary_expression" => self.binary_type(n),
            "ternary_expression" => {
                let (Some(x), Some(y)) = (n.child_by_field_name("consequence"), n.child_by_field_name("alternative")) else { return Type::Unknown };
                let (a, b) = (self.type_of(x), self.type_of(y));
                // `cond ? (byte) x : 0`: an int constant narrows to byte / short / char
                let narrow = |t: &Type, other: Node| {
                    matches!(t, Type::Prim(PrimKind::Byte | PrimKind::Short | PrimKind::Char)) && is_int_constant(other, self.src)
                };
                if narrow(&a, y) {
                    return a;
                }
                if narrow(&b, x) {
                    return b;
                }
                self.conditional_type(n, &[a, b])
            }
            "switch_expression" => {
                let ts: Vec<Type> = self.switch_results(n).into_iter().map(|r| self.type_of(r)).collect();
                self.conditional_type(n, &ts)
            }
            "class_literal" => {
                let Some(t) = coffee_crab_syntax::named_children(n).into_iter().find(|c| !coffee_crab_syntax::is_comment(*c)) else { return Type::Unknown };
                let ty = match self.resolve_type_node(t) {
                    Type::Prim(p) => self.sema.boxed(p),
                    Type::Void => self.sema.lang("Void"),
                    t => t,
                };
                match self.sema.lang_type("Class") {
                    Some(c) => Type::class(c, vec![ty]),
                    None => Type::Unknown,
                }
            }
            _ => Type::Unknown,
        }
    }

    pub(crate) fn unbox(&self, t: &Type) -> Option<PrimKind> {
        match t {
            Type::Prim(p) => Some(*p),
            _ => self.sema.unboxed(t),
        }
    }

    fn binary_type(&self, n: Node<'a>) -> Type {
        let op = n.child_by_field_name("operator").map(|o| self.text(o)).unwrap_or("");
        let boolean = Type::Prim(PrimKind::Boolean);
        match op {
            "&&" | "||" | "==" | "!=" | "<" | ">" | "<=" | ">=" => return boolean,
            _ => {}
        }
        // long `a + b + c + ...` chains: a string literal anywhere on the right spine
        if op == "+" {
            let mut cur = n;
            loop {
                if cur.child_by_field_name("right").is_some_and(|r| r.kind() == "string_literal") {
                    return self.sema.string();
                }
                match cur.child_by_field_name("left") {
                    Some(l) if l.kind() == "binary_expression" && l.child_by_field_name("operator").is_some_and(|o| self.text(o) == "+") => cur = l,
                    Some(l) if l.kind() == "string_literal" => return self.sema.string(),
                    _ => break,
                }
            }
        }
        let l = n.child_by_field_name("left").map(|x| self.type_of(x)).unwrap_or(Type::Unknown);
        let r = n.child_by_field_name("right").map(|x| self.type_of(x)).unwrap_or(Type::Unknown);
        if op == "+" && (self.is_string(&l) || self.is_string(&r)) {
            return self.sema.string();
        }
        let (lp, rp) = (self.unbox(&l), self.unbox(&r));
        match op {
            "<<" | ">>" | ">>>" => lp.map(|p| Type::Prim(promote(p, PrimKind::Int))).unwrap_or(Type::Unknown),
            "&" | "|" | "^" if lp == Some(PrimKind::Boolean) || rp == Some(PrimKind::Boolean) => boolean,
            _ => match (lp, rp) {
                (Some(a), Some(b)) => Type::Prim(promote(a, b)),
                _ => Type::Unknown,
            },
        }
    }

    fn is_string(&self, t: &Type) -> bool {
        t.as_class().is_some_and(|c| self.sema.lang_type("String") == Some(c.id))
    }

    /// Type of `?:` / switch expression results (JLS 15.25, simplified).
    fn conditional_type(&self, n: Node<'a>, ts: &[Type]) -> Type {
        let known: Vec<&Type> = ts.iter().filter(|t| !t.is_unknown()).collect();
        if known.is_empty() {
            return Type::Unknown;
        }
        if known.iter().all(|t| *t == known[0]) {
            return known[0].clone();
        }
        let non_null: Vec<&Type> = known.iter().copied().filter(|t| !matches!(t, Type::Null)).collect();
        if non_null.is_empty() {
            return Type::Null;
        }
        // numeric / boolean
        let prims: Vec<Option<PrimKind>> = non_null.iter().map(|t| self.unbox(t)).collect();
        if non_null.len() == known.len() && prims.iter().all(|p| p.is_some()) && non_null.iter().any(|t| t.is_primitive()) {
            let ps: Vec<PrimKind> = prims.into_iter().flatten().collect();
            if ps.iter().all(|p| *p == ps[0]) {
                return Type::Prim(ps[0]);
            }
            return Type::Prim(ps.iter().copied().reduce(promote).unwrap());
        }
        if let Some(t) = self.target_type(n).filter(|t| t.is_reference()) {
            return t;
        }
        let boxed: Vec<Type> = non_null
            .iter()
            .map(|t| match t {
                Type::Prim(p) => self.sema.boxed(*p),
                t => (*t).clone(),
            })
            .collect();
        self.lub(&boxed)
    }

    /// Result expressions of a switch expression (rule bodies and `yield`s).
    pub(crate) fn switch_results(&self, sw: Node<'a>) -> Vec<Node<'a>> {
        let mut out = Vec::new();
        let Some(block) = sw.child_by_field_name("body") else { return out };
        for item in coffee_crab_syntax::named_children(block) {
            match item.kind() {
                "switch_rule" => {
                    for c in coffee_crab_syntax::named_children(item) {
                        match c.kind() {
                            "expression_statement" => out.extend(first_expr(c)),
                            "block" => collect_yields(c, &mut out),
                            _ => {}
                        }
                    }
                }
                "switch_block_statement_group" => collect_yields(item, &mut out),
                _ => {}
            }
        }
        out
    }

    /// Least upper bound (simplified: a member that all others are subtypes of, else the
    /// first common class/interface of the first type, else `Object`).
    pub(crate) fn lub(&self, ts: &[Type]) -> Type {
        let ts: Vec<&Type> = ts.iter().filter(|t| !t.is_unknown() && !matches!(t, Type::Null)).collect();
        match ts.len() {
            0 => return Type::Unknown,
            1 => return ts[0].clone(),
            _ => {}
        }
        if let Some(t) = ts.iter().find(|t| ts.iter().all(|u| self.sema.is_subtype(u, t))) {
            return (*t).clone();
        }
        let first = self.sema.upper_bound(ts[0]);
        let object = self.sema.object_type();
        let mut seen = FxHashSet::default();
        let mut queue = std::collections::VecDeque::from([first]);
        while let Some(cur) = queue.pop_front() {
            if let Some(c) = cur.as_class() {
                if !seen.insert(c.id) || seen.len() > 100 {
                    continue;
                }
                if Some(c.id) != object && ts[1..].iter().all(|u| self.sema.as_super(&self.sema.upper_bound(u), c.id).is_some()) {
                    return cur;
                }
            }
            queue.extend(self.sema.direct_supertypes(&cur));
        }
        self.sema.object()
    }

    // ------------------------------------------------------------------ target types

    /// The target type an expression gets from its context (assignment, invocation,
    /// return, cast, lambda body, conditional / switch arm).
    pub fn target_type(&self, n: Node<'a>) -> Option<Type> {
        if let Some(t) = self.memo_get(|m| m.targets.get(&n.id()).cloned()) {
            return Some(t);
        }
        let _d = self.deeper()?;
        let p = n.parent()?;
        let is = |f: &str| p.child_by_field_name(f).is_some_and(|x| x.id() == n.id());
        let t = match p.kind() {
            "parenthesized_expression" => self.target_type(p),
            "argument_list" => {
                let call = p.parent()?;
                self.call(call)?;
                return self.memo_get(|m| m.targets.get(&n.id()).cloned());
            }
            "variable_declarator" if is("value") => {
                let holder = p.parent()?;
                let ty = holder.child_by_field_name("type")?;
                if ty.kind() == "type_identifier" && self.text(ty) == "var" {
                    return None;
                }
                let dims = p.child_by_field_name("dimensions").map(|d| crate::summary::count_dims(d, self.src)).unwrap_or(0);
                Some(Type::array_of(self.resolve_type_node(ty), dims))
            }
            "assignment_expression" if is("right") => p.child_by_field_name("left").map(|l| self.type_of(l)),
            "return_statement" => self.return_target(p),
            "lambda_expression" if is("body") => {
                let (_, ret) = self.fn_type(&self.target_type(p)?)?;
                (ret != Type::Void).then_some(ret)
            }
            "cast_expression" if is("value") => {
                let ts = coffee_crab_syntax::children_by_field(p, "type");
                let ts: Vec<Type> = ts.iter().map(|t| self.resolve_type_node(*t)).collect();
                ts.iter().find(|t| self.sema.sam(t).is_some()).or(ts.first()).cloned()
            }
            "ternary_expression" if !is("condition") => self.target_type(p),
            "array_initializer" => {
                let gp = p.parent()?;
                let at = if gp.kind() == "array_creation_expression" { Some(self.type_of(gp)) } else { self.target_type(p) };
                at.and_then(|t| t.elem().cloned())
            }
            "expression_statement" => {
                let rule = p.parent().filter(|r| r.kind() == "switch_rule")?;
                let sw = rule.parent()?.parent().filter(|s| s.kind() == "switch_expression")?;
                self.target_type(sw)
            }
            "yield_statement" => {
                let mut cur = p.parent();
                while let Some(c) = cur {
                    match c.kind() {
                        "switch_expression" => break,
                        "lambda_expression" | "class_body" | "method_declaration" => return None,
                        _ => cur = c.parent(),
                    }
                }
                self.target_type(cur?)
            }
            "element_value_pair" if is("value") => {
                let key = p.child_by_field_name("key")?;
                let ann = p.parent()?.parent()?;
                self.annotation_element_type(ann, self.text(key))
            }
            "annotation_argument_list" => self.annotation_element_type(p.parent()?, "value"),
            _ => None,
        };
        if let Some(t) = &t {
            self.memo_put(|m| {
                m.targets.insert(n.id(), t.clone());
            });
        }
        t
    }

    fn annotation_element_type(&self, ann: Node<'a>, name: &str) -> Option<Type> {
        let name_node = ann.child_by_field_name("name")?;
        let segs: Vec<&str> = self.text(name_node).split('.').map(str::trim).collect();
        let TypeName::Class(t) = self.sema.resolve_type_segments(&self.ctx(ann), &segs)? else { return None };
        let m = self.sema.members(t);
        m.methods.iter().find(|x| x.name == name).map(|x| x.ret.clone())
    }

    /// Target of `return e;`: the method's return type or the enclosing lambda's.
    fn return_target(&self, ret: Node<'a>) -> Option<Type> {
        let mut cur = ret.parent();
        while let Some(c) = cur {
            match c.kind() {
                "lambda_expression" => {
                    let (_, r) = self.fn_type(&self.target_type(c)?)?;
                    return (r != Type::Void).then_some(r);
                }
                "method_declaration" => {
                    let t = self.resolve_type_node(c.child_by_field_name("type")?);
                    let dims = c.child_by_field_name("dimensions").map(|d| crate::summary::count_dims(d, self.src)).unwrap_or(0);
                    return Some(Type::array_of(t, dims));
                }
                "constructor_declaration" | "class_body" | "static_initializer" => return None,
                _ => cur = c.parent(),
            }
        }
        None
    }

    /// Parameter and return types of the function type of a functional interface type
    /// (JLS 9.9: wildcards replaced first).
    pub(crate) fn fn_type(&self, t: &Type) -> Option<(Vec<Type>, Type)> {
        let nw = self.non_wildcard(t);
        let (_, ps, r) = self.sema.sam(&nw)?;
        Some((ps, r))
    }

    /// Non-wildcard parameterization of a functional interface type (JLS 9.9).
    pub(crate) fn non_wildcard(&self, t: &Type) -> Type {
        let Some(c) = t.as_class() else { return t.clone() };
        if !c.args.iter().any(|a| matches!(a, Type::Wildcard(_))) {
            return t.clone();
        }
        let h = self.sema.header(c.id);
        let args = c
            .args
            .iter()
            .enumerate()
            .map(|(i, a)| match a {
                Type::Wildcard(Some((_, b))) => (**b).clone(),
                Type::Wildcard(None) => h
                    .type_params
                    .get(i)
                    .and_then(|tp| tp.bounds.first())
                    .map(|b| self.sema.erasure(b))
                    .unwrap_or_else(|| self.sema.object()),
                a => a.clone(),
            })
            .collect();
        Type::Class(Arc::new(ClassType { id: c.id, args, outer: c.outer.clone() }))
    }

    /// Type of lambda parameter `idx`: declared, or from the target's function type.
    pub fn lambda_param_type(&self, lambda: Node<'a>, idx: usize) -> Type {
        if let Some(params) = lambda.child_by_field_name("parameters") {
            if params.kind() == "formal_parameters" {
                if let Some(fp) = coffee_crab_syntax::children_of_kind(params, "formal_parameter").get(idx) {
                    if let Some(ty) = fp.child_by_field_name("type").filter(|t| !(t.kind() == "type_identifier" && self.text(*t) == "var")) {
                        return self.resolve_type_node(ty);
                    }
                }
            }
        }
        let Some(fi) = self.target_type(lambda) else { return Type::Unknown };
        match self.fn_type(&fi) {
            Some((ps, _)) => ps.get(idx).map(|p| self.sema.upper_bound_if_wildcard(p)).unwrap_or(Type::Unknown),
            None => Type::Unknown,
        }
    }
}

/// First expression child (skipping comments).
pub(crate) fn first_expr(n: Node) -> Option<Node> {
    coffee_crab_syntax::named_children(n).into_iter().find(|c| !coffee_crab_syntax::is_comment(*c))
}

fn collect_yields<'t>(n: Node<'t>, out: &mut Vec<Node<'t>>) {
    let mut c = n.walk();
    for ch in n.named_children(&mut c) {
        match ch.kind() {
            "yield_statement" => out.extend(first_expr(ch)),
            "switch_expression" | "lambda_expression" | "class_body" => {}
            _ => collect_yields(ch, out),
        }
    }
}

/// An `int` literal (possibly negated / parenthesized).
fn is_int_constant(n: Node, src: &str) -> bool {
    match n.kind() {
        "decimal_integer_literal" | "hex_integer_literal" | "octal_integer_literal" | "binary_integer_literal" => {
            !src[n.start_byte()..n.end_byte()].ends_with(['l', 'L'])
        }
        "character_literal" => true,
        "parenthesized_expression" => first_expr(n).is_some_and(|e| is_int_constant(e, src)),
        "unary_expression" => n.child_by_field_name("operand").is_some_and(|e| is_int_constant(e, src)),
        _ => false,
    }
}
