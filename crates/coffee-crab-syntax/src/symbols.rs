//! Hierarchical document symbols (structure view).

use crate::{child_of_kind, children_by_field, text, TextRange};
use tree_sitter::{Node, Tree};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolKind {
    Class,
    Interface,
    Enum,
    Record,
    Annotation,
    Method,
    Constructor,
    Field,
    Constant,
    EnumConstant,
    RecordComponent,
    Package,
    Initializer,
}

#[derive(Clone, Debug)]
pub struct DocSymbol {
    pub name: String,
    pub detail: Option<String>,
    pub kind: SymbolKind,
    pub deprecated: bool,
    /// Whole declaration.
    pub range: TextRange,
    /// The name identifier.
    pub selection: TextRange,
    pub children: Vec<DocSymbol>,
}

pub fn document_symbols(tree: &Tree, src: &str) -> Vec<DocSymbol> {
    let root = tree.root_node();
    let mut out = Vec::new();
    let mut c = root.walk();
    for n in root.named_children(&mut c) {
        if n.kind() == "package_declaration" {
            if let Some(name) = n.named_children(&mut n.walk()).find(|x| matches!(x.kind(), "identifier" | "scoped_identifier")) {
                out.push(DocSymbol {
                    name: text(name, src).to_string(),
                    detail: None,
                    kind: SymbolKind::Package,
                    deprecated: false,
                    range: TextRange::of(n),
                    selection: TextRange::of(name),
                    children: vec![],
                });
            }
        } else if let Some(s) = type_symbol(n, src) {
            out.push(s);
        }
    }
    out
}

pub fn compact(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            ws = true;
        } else {
            if ws && !out.is_empty() && !matches!(ch, '>' | ',' | ')' | ']' | '.') && !out.ends_with(['<', '(', '[', '.']) {
                out.push(' ');
            }
            ws = false;
            out.push(ch);
        }
    }
    out
}

fn is_deprecated(decl: Node, src: &str) -> bool {
    if let Some(m) = child_of_kind(decl, "modifiers") {
        let mut c = m.walk();
        for a in m.named_children(&mut c) {
            if matches!(a.kind(), "marker_annotation" | "annotation") {
                if let Some(n) = a.child_by_field_name("name") {
                    let t = text(n, src);
                    if t == "Deprecated" || t == "java.lang.Deprecated" {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn type_symbol(n: Node, src: &str) -> Option<DocSymbol> {
    let kind = match n.kind() {
        "class_declaration" => SymbolKind::Class,
        "interface_declaration" => SymbolKind::Interface,
        "enum_declaration" => SymbolKind::Enum,
        "record_declaration" => SymbolKind::Record,
        "annotation_type_declaration" => SymbolKind::Annotation,
        _ => return None,
    };
    let name = n.child_by_field_name("name")?;
    let mut children = Vec::new();
    let mut detail = None;
    if kind == SymbolKind::Record {
        if let Some(params) = n.child_by_field_name("parameters") {
            let mut comps = Vec::new();
            let mut c = params.walk();
            for p in params.named_children(&mut c) {
                if let (Some(t), Some(pn)) = (p.child_by_field_name("type"), p.child_by_field_name("name")) {
                    comps.push(compact(text(t, src)));
                    children.push(DocSymbol {
                        name: text(pn, src).to_string(),
                        detail: Some(compact(text(t, src))),
                        kind: SymbolKind::RecordComponent,
                        deprecated: false,
                        range: TextRange::of(p),
                        selection: TextRange::of(pn),
                        children: vec![],
                    });
                }
            }
            detail = Some(format!("({})", comps.join(", ")));
        }
    }
    if let Some(tp) = n.child_by_field_name("type_parameters") {
        let tp = compact(text(tp, src));
        detail = Some(match detail {
            Some(d) => format!("{tp}{d}"),
            None => tp,
        });
    }
    if let Some(body) = n.child_by_field_name("body") {
        body_members(body, src, &mut children);
    }
    Some(DocSymbol {
        name: text(name, src).to_string(),
        detail,
        kind,
        deprecated: is_deprecated(n, src),
        range: TextRange::of(n),
        selection: TextRange::of(name),
        children,
    })
}

fn param_types(params: Node, src: &str) -> String {
    let mut out = Vec::new();
    let mut c = params.walk();
    for p in params.named_children(&mut c) {
        match p.kind() {
            "formal_parameter" => {
                if let Some(t) = p.child_by_field_name("type") {
                    let mut s = compact(text(t, src));
                    if let Some(d) = p.child_by_field_name("dimensions") {
                        s.push_str(&compact(text(d, src)));
                    }
                    out.push(s);
                }
            }
            "spread_parameter" => {
                if let Some(t) = p.child_by_field_name("type") {
                    out.push(format!("{}...", compact(text(t, src))));
                }
            }
            _ => {}
        }
    }
    out.join(", ")
}

fn body_members(body: Node, src: &str, out: &mut Vec<DocSymbol>) {
    let mut c = body.walk();
    for m in body.named_children(&mut c) {
        match m.kind() {
            "enum_body_declarations" => body_members(m, src, out),
            "enum_constant" => {
                if let Some(name) = m.child_by_field_name("name") {
                    let mut children = Vec::new();
                    if let Some(b) = m.child_by_field_name("body") {
                        body_members(b, src, &mut children);
                    }
                    out.push(DocSymbol {
                        name: text(name, src).to_string(),
                        detail: None,
                        kind: SymbolKind::EnumConstant,
                        deprecated: is_deprecated(m, src),
                        range: TextRange::of(m),
                        selection: TextRange::of(name),
                        children,
                    });
                }
            }
            "field_declaration" | "constant_declaration" => {
                let ty = m.child_by_field_name("type").map(|t| compact(text(t, src)));
                let is_const = m.kind() == "constant_declaration" || {
                    child_of_kind(m, "modifiers").is_some_and(|md| {
                        let t = text(md, src);
                        t.contains("static") && t.contains("final")
                    })
                };
                for d in children_by_field(m, "declarator") {
                    if let Some(name) = d.child_by_field_name("name") {
                        out.push(DocSymbol {
                            name: text(name, src).to_string(),
                            detail: ty.clone(),
                            kind: if is_const { SymbolKind::Constant } else { SymbolKind::Field },
                            deprecated: is_deprecated(m, src),
                            range: TextRange::of(m),
                            selection: TextRange::of(name),
                            children: vec![],
                        });
                    }
                }
            }
            "method_declaration" | "annotation_type_element_declaration" => {
                if let Some(name) = m.child_by_field_name("name") {
                    let params = m.child_by_field_name("parameters").map(|p| param_types(p, src)).unwrap_or_default();
                    let ret = m.child_by_field_name("type").map(|t| compact(text(t, src)));
                    out.push(DocSymbol {
                        name: format!("{}({})", text(name, src), params),
                        detail: ret.map(|r| format!(": {r}")),
                        kind: SymbolKind::Method,
                        deprecated: is_deprecated(m, src),
                        range: TextRange::of(m),
                        selection: TextRange::of(name),
                        children: local_types(m, src),
                    });
                }
            }
            "constructor_declaration" | "compact_constructor_declaration" => {
                if let Some(name) = m.child_by_field_name("name") {
                    let params = m.child_by_field_name("parameters").map(|p| param_types(p, src));
                    out.push(DocSymbol {
                        name: match params {
                            Some(p) => format!("{}({})", text(name, src), p),
                            None => text(name, src).to_string(),
                        },
                        detail: None,
                        kind: SymbolKind::Constructor,
                        deprecated: is_deprecated(m, src),
                        range: TextRange::of(m),
                        selection: TextRange::of(name),
                        children: local_types(m, src),
                    });
                }
            }
            "static_initializer" | "block" => {
                let children = local_types(m, src);
                if !children.is_empty() {
                    let start = m.start_byte() as u32;
                    out.push(DocSymbol {
                        name: if m.kind() == "block" { "{...}".into() } else { "static {...}".into() },
                        detail: None,
                        kind: SymbolKind::Initializer,
                        deprecated: false,
                        range: TextRange::of(m),
                        selection: TextRange::new(start, start + 1),
                        children,
                    });
                }
            }
            _ => {
                if let Some(s) = type_symbol(m, src) {
                    out.push(s);
                }
            }
        }
    }
}

/// Local and anonymous classes inside a method body.
fn local_types(m: Node, src: &str) -> Vec<DocSymbol> {
    let mut out = Vec::new();
    let Some(body) = m.child_by_field_name("body").or_else(|| if m.kind() == "block" { Some(m) } else { child_of_kind(m, "block") }) else {
        return out;
    };
    let mut stack = vec![body];
    while let Some(n) = stack.pop() {
        let mut c = n.walk();
        let kids: Vec<_> = n.named_children(&mut c).collect();
        for k in kids.into_iter().rev() {
            if let Some(s) = type_symbol(k, src) {
                out.push(s);
            } else if k.kind() == "object_creation_expression" {
                if let Some(cb) = child_of_kind(k, "class_body") {
                    let mut children = Vec::new();
                    body_members(cb, src, &mut children);
                    let ty = k.child_by_field_name("type").map(|t| compact(text(t, src))).unwrap_or_default();
                    out.push(DocSymbol {
                        name: format!("new {ty}() {{...}}"),
                        detail: None,
                        kind: SymbolKind::Class,
                        deprecated: false,
                        range: TextRange::of(k),
                        selection: k.child_by_field_name("type").map(TextRange::of).unwrap_or(TextRange::of(k)),
                        children,
                    });
                }
                // arguments may contain further anonymous classes
                if let Some(a) = k.child_by_field_name("arguments") {
                    stack.push(a);
                }
            } else if !matches!(k.kind(), "class_body") {
                stack.push(k);
            }
        }
    }
    out
}
