//! Local scopes and name resolution (JLS 6.4, 6.5.2, 6.5.6).

use super::*;

enum Found<'t> {
    Local(Node<'t>),
    /// Reached a class body: fields of that class come next.
    Boundary(Node<'t>),
    None,
}

/// Qualifier of a member access.
#[derive(Clone, Debug)]
pub(crate) enum Qual {
    Expr(Type),
    Type(TypeId),
    Package(SmolStr),
}

impl<'a> Body<'a> {
    /// Resolves an expression name: `identifier` or `field_access` (memoised).
    pub fn resolve_name(&self, n: Node<'a>) -> Option<NameRes> {
        if let Some(r) = self.memo_get(|m| m.names.get(&n.id()).cloned()) {
            return r;
        }
        let _d = self.deeper()?;
        if !self.enter(n.id(), 10, true) {
            return None;
        }
        let r = match n.kind() {
            "identifier" => self.resolve_simple_name(n),
            "field_access" => self.resolve_field_access(n),
            "type_identifier" | "scoped_type_identifier" | "generic_type" => self.resolve_type_node(n).class_id().map(NameRes::Type),
            _ => None,
        };
        self.leave(n.id(), 10, true);
        self.memo_put(|m| {
            m.names.insert(n.id(), r.clone());
        });
        r
    }

    fn resolve_simple_name(&self, n: Node<'a>) -> Option<NameRes> {
        let name = self.text(n);
        // `case CONSTANT` of a switch over an enum
        if let Some(p) = n.parent() {
            if p.kind() == "switch_label" {
                if let Some(sel) = self.switch_selector_type(p) {
                    if let Some((id, ty)) = self.sema.lookup_field(&sel, name) {
                        return Some(NameRes::Field { id, ty });
                    }
                }
            }
        }
        let mut from = n;
        loop {
            match self.find_local(from, name) {
                Found::Local(decl) => return Some(NameRes::Local { decl: TextRange::of(decl), ty: self.decl_type(decl) }),
                Found::Boundary(body) => {
                    if let Some(t) = self.type_for_body(body) {
                        let this = self.sema.header(t).this_type();
                        if let Some((id, ty)) = self.sema.lookup_field(&this, name) {
                            return Some(NameRes::Field { id, ty });
                        }
                    }
                    from = body;
                }
                Found::None => break,
            }
        }
        let s = self.pf.summary.clone();
        let ctx = self.ctx(n);
        let vis = self.sema.db.visibility(ctx.ss);
        for wildcard in [false, true] {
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
                    if let Some((id, ty)) = self.sema.lookup_field(&Type::class(owner, vec![]), name) {
                        return Some(NameRes::Field { id, ty });
                    }
                }
            }
        }
        if let Some(TypeName::Class(t)) = self.sema.lookup_type_name(&ctx, name) {
            return Some(NameRes::Type(t));
        }
        if self.sema.package_exists(name, vis) {
            return Some(NameRes::Package(name.into()));
        }
        None
    }

    fn resolve_field_access(&self, n: Node<'a>) -> Option<NameRes> {
        let field = n.child_by_field_name("field")?;
        if field.kind() != "identifier" {
            return None;
        }
        let name = self.text(field);
        let obj = n.child_by_field_name("object")?;
        let q = if obj.kind() == "super" || coffee_crab_syntax::child_of_kind(n, "super").is_some_and(|s| s.id() != obj.id()) {
            Qual::Expr(self.super_type(n, Some(obj).filter(|o| o.kind() != "super")))
        } else {
            self.qualifier(obj)?
        };
        match q {
            Qual::Expr(t) => {
                if matches!(t, Type::Array(_)) && name == "length" {
                    return Some(NameRes::ArrayLength);
                }
                let (id, ty) = self.sema.lookup_field(&t, name)?;
                Some(NameRes::Field { id, ty })
            }
            Qual::Type(tid) => {
                if let Some((id, ty)) = self.sema.lookup_field(&Type::class(tid, vec![]), name) {
                    return Some(NameRes::Field { id, ty });
                }
                self.sema.member_type(tid, name).map(NameRes::Type)
            }
            Qual::Package(p) => {
                let vis = self.sema.db.visibility(self.sema.db.file_source_set(self.pf.file));
                if let Some(t) = self.sema.find_type_in_package(&p, name, vis) {
                    return Some(NameRes::Type(t));
                }
                let sub: SmolStr = format!("{p}.{name}").into();
                self.sema.package_exists(&sub, vis).then_some(NameRes::Package(sub))
            }
        }
    }

    /// Classifies the qualifier of a member access or method invocation.
    pub(crate) fn qualifier(&self, obj: Node<'a>) -> Option<Qual> {
        match obj.kind() {
            "identifier" | "field_access" => match self.resolve_name(obj) {
                Some(NameRes::Local { ty, .. }) | Some(NameRes::Field { ty, .. }) => Some(Qual::Expr(ty)),
                Some(NameRes::ArrayLength) => Some(Qual::Expr(Type::Prim(crate::summary::PrimKind::Int))),
                Some(NameRes::Type(t)) => Some(Qual::Type(t)),
                Some(NameRes::Package(p)) => Some(Qual::Package(p)),
                None if obj.kind() == "field_access" => Some(Qual::Expr(self.type_of(obj))),
                None => None,
            },
            "type_identifier" | "scoped_type_identifier" | "generic_type" => self.resolve_type_node(obj).class_id().map(Qual::Type),
            "super" => Some(Qual::Expr(self.super_type(obj, None))),
            _ => Some(Qual::Expr(self.type_of(obj))),
        }
    }

    /// Type of `super` at `n` (or `X.super` with `qual = X`): the superclass, or the
    /// named interface.
    pub(crate) fn super_type(&self, n: Node<'a>, qual: Option<Node<'a>>) -> Type {
        let this = match qual.and_then(|q| self.qualifier(q)) {
            Some(Qual::Type(t)) => {
                let h = self.sema.header(t);
                if h.is_interface() {
                    return h.this_type();
                }
                h.this_type()
            }
            _ => self.this_type(n),
        };
        let Some(c) = this.as_class() else { return Type::Unknown };
        let h = self.sema.header(c.id);
        match &h.superclass {
            Some(s) if !h.is_interface() => s.clone(),
            _ => self.sema.object(),
        }
    }

    fn switch_selector_type(&self, label: Node<'a>) -> Option<Type> {
        let mut cur = label.parent();
        while let Some(p) = cur {
            if matches!(p.kind(), "switch_expression") {
                let cond = p.child_by_field_name("condition")?;
                let inner = coffee_crab_syntax::named_children(cond).into_iter().find(|c| !coffee_crab_syntax::is_comment(*c))?;
                let t = self.type_of(inner);
                return t.as_class().filter(|c| self.sema.header(c.id).kind == crate::summary::TypeKind::Enum).map(|_| t.clone());
            }
            cur = p.parent();
        }
        None
    }

    // ------------------------------------------------------------------ locals

    fn find_local(&self, from: Node<'a>, name: &str) -> Found<'a> {
        let mut child = from;
        let mut cur = from.parent();
        while let Some(p) = cur {
            if is_class_body(p.kind()) {
                return Found::Boundary(p);
            }
            if let Some(d) = self.decl_in(p, child, name) {
                return Found::Local(d);
            }
            child = p;
            cur = p.parent();
        }
        Found::None
    }

    /// A declaration of `name` that `p` puts in scope for its child `child`.
    fn decl_in(&self, p: Node<'a>, child: Node<'a>, name: &str) -> Option<Node<'a>> {
        let is = |f: &str| p.child_by_field_name(f).is_some_and(|x| x.id() == child.id());
        match p.kind() {
            "block" | "constructor_body" | "switch_block_statement_group" | "program" => {
                let kids = coffee_crab_syntax::named_children(p);
                let pos = kids.iter().position(|k| k.id() == child.id())?;
                for s in kids[..pos].iter().rev() {
                    match s.kind() {
                        "local_variable_declaration" => {
                            if let Some(d) = self.declarator_named(*s, name) {
                                return Some(d);
                            }
                        }
                        "switch_label" => {
                            if let Some(b) = self.find_binding(*s, name, false) {
                                return Some(b);
                            }
                        }
                        // flow scoping: `if (!(x instanceof T t)) return;` introduces `t`
                        "if_statement" | "while_statement" => {
                            if let Some(c) = s.child_by_field_name("condition") {
                                if let Some(b) = self.find_binding(c, name, true) {
                                    return Some(b);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                None
            }
            "switch_rule" => coffee_crab_syntax::children_of_kind(p, "switch_label").into_iter().find_map(|l| self.find_binding(l, name, false)),
            "switch_label" => self.find_binding(p, name, false),
            "for_statement" => {
                for i in coffee_crab_syntax::children_by_field(p, "init") {
                    if i.id() == child.id() {
                        break;
                    }
                    if i.kind() == "local_variable_declaration" {
                        if let Some(d) = self.declarator_named(i, name) {
                            return Some(d);
                        }
                    }
                }
                if is("body") {
                    if let Some(c) = p.child_by_field_name("condition") {
                        return self.find_binding(c, name, false);
                    }
                }
                None
            }
            "enhanced_for_statement" => {
                if !is("body") {
                    return None;
                }
                p.child_by_field_name("name").filter(|n| self.text(*n) == name)
            }
            "catch_clause" => {
                let param = coffee_crab_syntax::child_of_kind(p, "catch_formal_parameter")?;
                param.child_by_field_name("name").filter(|n| self.text(*n) == name)
            }
            "try_with_resources_statement" => {
                if is("resources") {
                    return None;
                }
                let spec = p.child_by_field_name("resources")?;
                coffee_crab_syntax::children_of_kind(spec, "resource").into_iter().find_map(|r| r.child_by_field_name("name").filter(|n| self.text(*n) == name))
            }
            "resource_specification" => {
                for r in coffee_crab_syntax::children_of_kind(p, "resource") {
                    if r.id() == child.id() {
                        break;
                    }
                    if let Some(n) = r.child_by_field_name("name").filter(|n| self.text(*n) == name) {
                        return Some(n);
                    }
                }
                None
            }
            "lambda_expression" => {
                if !is("body") {
                    return None;
                }
                let params = p.child_by_field_name("parameters")?;
                match params.kind() {
                    "identifier" => (self.text(params) == name).then_some(params),
                    "inferred_parameters" => coffee_crab_syntax::children_of_kind(params, "identifier").into_iter().find(|n| self.text(*n) == name),
                    _ => self.formal_param_named(params, name),
                }
            }
            "method_declaration" | "constructor_declaration" => {
                if !is("body") {
                    return None;
                }
                self.formal_param_named(p.child_by_field_name("parameters")?, name)
            }
            "compact_constructor_declaration" => {
                if !is("body") {
                    return None;
                }
                let record = p.parent()?.parent()?;
                self.formal_param_named(record.child_by_field_name("parameters")?, name)
            }
            "binary_expression" => {
                if !is("right") {
                    return None;
                }
                let op = p.child_by_field_name("operator").map(|o| self.text(o)).unwrap_or("");
                if op == "&&" || op == "||" {
                    return self.find_binding(p.child_by_field_name("left")?, name, false);
                }
                None
            }
            "if_statement" | "while_statement" => {
                if is("condition") {
                    return None;
                }
                self.find_binding(p.child_by_field_name("condition")?, name, false)
            }
            "ternary_expression" => {
                if is("condition") {
                    return None;
                }
                self.find_binding(p.child_by_field_name("condition")?, name, false)
            }
            _ => None,
        }
    }

    fn declarator_named(&self, decl: Node<'a>, name: &str) -> Option<Node<'a>> {
        coffee_crab_syntax::children_by_field(decl, "declarator")
            .into_iter()
            .find_map(|d| d.child_by_field_name("name").filter(|n| self.text(*n) == name))
    }

    fn formal_param_named(&self, params: Node<'a>, name: &str) -> Option<Node<'a>> {
        for fp in coffee_crab_syntax::named_children(params) {
            match fp.kind() {
                "formal_parameter" => {
                    if let Some(n) = fp.child_by_field_name("name").filter(|n| self.text(*n) == name) {
                        return Some(n);
                    }
                }
                "spread_parameter" => {
                    if let Some(n) = coffee_crab_syntax::child_of_kind(fp, "variable_declarator")
                        .and_then(|d| d.child_by_field_name("name"))
                        .filter(|n| self.text(*n) == name)
                    {
                        return Some(n);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// A pattern binding of `name` inside `n` (not inside lambdas or class bodies). With
    /// `negated_only`, only bindings under a `!` count (flow scoping after an `if`).
    fn find_binding(&self, n: Node<'a>, name: &str, negated_only: bool) -> Option<Node<'a>> {
        let mut stack = vec![(n, false)];
        while let Some((cur, neg)) = stack.pop() {
            let hit = match cur.kind() {
                "instanceof_expression" => cur.child_by_field_name("name").filter(|x| self.text(*x) == name),
                "type_pattern" | "record_pattern_component" => {
                    coffee_crab_syntax::named_children(cur).into_iter().filter(|c| c.kind() == "identifier").last().filter(|x| self.text(*x) == name)
                }
                "lambda_expression" | "class_body" | "switch_block" => continue,
                _ => None,
            };
            if let Some(h) = hit {
                if !negated_only || neg {
                    return Some(h);
                }
            }
            let neg_here = neg || (cur.kind() == "unary_expression" && cur.child_by_field_name("operator").is_some_and(|o| self.text(o) == "!"));
            let mut c = cur.walk();
            for ch in cur.named_children(&mut c) {
                stack.push((ch, neg_here));
            }
        }
        None
    }

    /// Declared (or inferred) type of the local declared by identifier `name`.
    pub fn decl_type(&self, name: Node<'a>) -> Type {
        if let Some(t) = self.memo_get(|m| m.types.get(&name.id()).cloned()) {
            return t;
        }
        let Some(_d) = self.deeper() else { return Type::Unknown };
        if !self.enter(name.id(), 20, true) {
            return Type::Unknown;
        }
        let t = self.compute_decl_type(name);
        self.leave(name.id(), 20, true);
        self.memo_put(|m| {
            m.types.insert(name.id(), t.clone());
        });
        t
    }

    fn is_var(&self, ty: Node) -> bool {
        ty.kind() == "type_identifier" && self.text(ty) == "var"
    }

    fn dims_of(&self, n: Node) -> u8 {
        n.child_by_field_name("dimensions").map(|d| crate::summary::count_dims(d, self.src)).unwrap_or(0)
    }

    fn compute_decl_type(&self, name: Node<'a>) -> Type {
        let Some(p) = name.parent() else { return Type::Unknown };
        match p.kind() {
            "variable_declarator" => {
                let Some(holder) = p.parent() else { return Type::Unknown };
                let Some(ty) = holder.child_by_field_name("type") else { return Type::Unknown };
                if holder.kind() == "spread_parameter" {
                    return Type::array_of(self.resolve_type_node(ty), 1 + self.dims_of(p));
                }
                if self.is_var(ty) {
                    return match p.child_by_field_name("value") {
                        Some(v) => self.local_var_init_type(v),
                        None => Type::Unknown,
                    };
                }
                Type::array_of(self.resolve_type_node(ty), self.dims_of(p))
            }
            "formal_parameter" => {
                let Some(ty) = p.child_by_field_name("type") else { return Type::Unknown };
                let lambda = p.parent().and_then(|fp| fp.parent()).filter(|l| l.kind() == "lambda_expression");
                if self.is_var(ty) {
                    if let Some(l) = lambda {
                        let idx = coffee_crab_syntax::children_of_kind(p.parent().unwrap(), "formal_parameter").iter().position(|x| x.id() == p.id()).unwrap_or(0);
                        return self.lambda_param_type(l, idx);
                    }
                }
                Type::array_of(self.resolve_type_node(ty), self.dims_of(p))
            }
            "catch_formal_parameter" => {
                let Some(ct) = coffee_crab_syntax::child_of_kind(p, "catch_type") else { return Type::Unknown };
                let ts: Vec<Type> = coffee_crab_syntax::named_children(ct).into_iter().filter(|c| !coffee_crab_syntax::is_comment(*c)).map(|c| self.resolve_type_node(c)).collect();
                match ts.len() {
                    0 => Type::Unknown,
                    1 => ts.into_iter().next().unwrap(),
                    _ => self.lub(&ts),
                }
            }
            "resource" => match p.child_by_field_name("type") {
                Some(ty) if !self.is_var(ty) => self.resolve_type_node(ty),
                _ => p.child_by_field_name("value").map(|v| self.type_of(v)).unwrap_or(Type::Unknown),
            },
            "enhanced_for_statement" => {
                let Some(ty) = p.child_by_field_name("type") else { return Type::Unknown };
                if self.is_var(ty) {
                    return p.child_by_field_name("value").map(|v| self.iter_elem(&self.type_of(v))).unwrap_or(Type::Unknown);
                }
                Type::array_of(self.resolve_type_node(ty), self.dims_of(p))
            }
            "inferred_parameters" => {
                let Some(l) = p.parent() else { return Type::Unknown };
                let idx = coffee_crab_syntax::children_of_kind(p, "identifier").iter().position(|x| x.id() == name.id()).unwrap_or(0);
                self.lambda_param_type(l, idx)
            }
            "lambda_expression" => self.lambda_param_type(p, 0),
            "instanceof_expression" => p.child_by_field_name("right").map(|t| self.resolve_type_node(t)).unwrap_or(Type::Unknown),
            "type_pattern" | "record_pattern_component" => {
                let ty = coffee_crab_syntax::named_children(p).into_iter().find(|c| !matches!(c.kind(), "identifier" | "modifiers") && !coffee_crab_syntax::is_comment(*c));
                match ty {
                    Some(t) if !self.is_var(t) => self.resolve_type_node(t),
                    _ => self.record_component_type(p),
                }
            }
            "enum_constant" => {
                // the enum type
                self.enclosing_class(p).map(|(t, _)| Type::class(t, vec![])).unwrap_or(Type::Unknown)
            }
            _ => Type::Unknown,
        }
    }

    /// `var x = init`: the type of the initializer, with null and captures widened.
    fn local_var_init_type(&self, v: Node<'a>) -> Type {
        let t = self.type_of(v);
        match t {
            Type::Null => self.sema.object(),
            Type::Wildcard(_) => self.sema.upper_bound(&t),
            _ => t,
        }
    }

    /// Element type of an `Iterable` or array.
    pub(crate) fn iter_elem(&self, t: &Type) -> Type {
        if let Type::Array(e) = t {
            return (**e).clone();
        }
        let Some(it) = self.sema.lang_type("Iterable") else { return Type::Unknown };
        let ub = self.sema.upper_bound(t);
        match self.sema.as_super(&ub, it) {
            Some(Type::Class(c)) => match c.args.first() {
                Some(a) => self.sema.upper_bound(a),
                None => self.sema.object(),
            },
            _ => Type::Unknown,
        }
    }

    /// Type of a `var` component in a record pattern: the record component's type.
    fn record_component_type(&self, comp: Node<'a>) -> Type {
        // comp: record_pattern_component | type_pattern inside record_pattern_body
        let Some(body) = comp.parent().filter(|b| b.kind() == "record_pattern_body") else { return Type::Unknown };
        let Some(rp) = body.parent() else { return Type::Unknown };
        let idx = coffee_crab_syntax::named_children(body).iter().filter(|c| !coffee_crab_syntax::is_comment(**c)).position(|c| c.id() == comp.id()).unwrap_or(0);
        let Some(tn) = coffee_crab_syntax::named_children(rp).into_iter().find(|c| matches!(c.kind(), "type_identifier" | "scoped_type_identifier" | "generic_type"))
        else {
            return Type::Unknown;
        };
        let rt = self.resolve_type_node(tn);
        let Some(c) = rt.as_class() else { return Type::Unknown };
        let names = self.record_component_names(c.id);
        let Some(cname) = names.get(idx) else { return Type::Unknown };
        let cands = self.sema.lookup_methods(&rt, cname);
        match cands.into_iter().find(|m| m.info.params.is_empty()) {
            Some(m) => self.sema.subst(&m.info.ret, &m.subst),
            None => Type::Unknown,
        }
    }

    pub(crate) fn record_component_names(&self, id: TypeId) -> Vec<SmolStr> {
        match id {
            TypeId::Source { file, idx } => self
                .sema
                .db
                .summary(file)
                .and_then(|s| s.types.get(idx as usize).map(|t| t.record_components.iter().map(|c| c.name.clone()).collect()))
                .unwrap_or_default(),
            TypeId::Lib { archive, entry } => self
                .sema
                .classfile(archive, entry)
                .map(|cf| cf.record_components.iter().map(|c| SmolStr::from(c.name.as_str())).collect())
                .unwrap_or_default(),
        }
    }
}
