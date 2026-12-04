//! Per-file declaration summaries ("stubs"): everything outside method bodies.

use coffee_crab_syntax::{text, Node, TextRange, Tree};
use smol_str::SmolStr;
use std::hash::{Hash, Hasher};

pub type Name = SmolStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrimKind {
    Boolean,
    Byte,
    Short,
    Char,
    Int,
    Long,
    Float,
    Double,
}

impl PrimKind {
    pub fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "boolean" => PrimKind::Boolean,
            "byte" => PrimKind::Byte,
            "short" => PrimKind::Short,
            "char" => PrimKind::Char,
            "int" => PrimKind::Int,
            "long" => PrimKind::Long,
            "float" => PrimKind::Float,
            "double" => PrimKind::Double,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            PrimKind::Boolean => "boolean",
            PrimKind::Byte => "byte",
            PrimKind::Short => "short",
            PrimKind::Char => "char",
            PrimKind::Int => "int",
            PrimKind::Long => "long",
            PrimKind::Float => "float",
            PrimKind::Double => "double",
        }
    }
    pub fn descriptor(self) -> u8 {
        match self {
            PrimKind::Boolean => b'Z',
            PrimKind::Byte => b'B',
            PrimKind::Short => b'S',
            PrimKind::Char => b'C',
            PrimKind::Int => b'I',
            PrimKind::Long => b'J',
            PrimKind::Float => b'F',
            PrimKind::Double => b'D',
        }
    }
    pub fn from_descriptor(c: u8) -> Option<Self> {
        Some(match c {
            b'Z' => PrimKind::Boolean,
            b'B' => PrimKind::Byte,
            b'S' => PrimKind::Short,
            b'C' => PrimKind::Char,
            b'I' => PrimKind::Int,
            b'J' => PrimKind::Long,
            b'F' => PrimKind::Float,
            b'D' => PrimKind::Double,
            _ => return None,
        })
    }
}

/// A type as written in source (unresolved). Hashing ignores source ranges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeSyntax {
    Prim(PrimKind),
    Void,
    /// `a.b.C<X>.D<Y>`; each segment carries its own type arguments.
    Named { segments: Vec<(Name, Vec<TypeArgSyntax>)>, range: TextRange },
    Array(Box<TypeSyntax>, u8),
    /// Unparseable / missing.
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TypeArgSyntax {
    Type(TypeSyntax),
    Wildcard,
    Extends(TypeSyntax),
    Super(TypeSyntax),
}

impl Hash for TypeSyntax {
    fn hash<H: Hasher>(&self, h: &mut H) {
        match self {
            TypeSyntax::Prim(p) => (0u8, p).hash(h),
            TypeSyntax::Void => 1u8.hash(h),
            TypeSyntax::Named { segments, .. } => (2u8, segments).hash(h),
            TypeSyntax::Array(e, d) => (3u8, e, d).hash(h),
            TypeSyntax::Error => 4u8.hash(h),
        }
    }
}

impl TypeSyntax {
    pub fn is_var(&self) -> bool {
        matches!(self, TypeSyntax::Named { segments, .. } if segments.len() == 1 && segments[0].0 == "var" && segments[0].1.is_empty())
    }
    /// Last segment name (simple name) of a named type.
    pub fn simple_name(&self) -> Option<&Name> {
        match self {
            TypeSyntax::Named { segments, .. } => segments.last().map(|s| &s.0),
            TypeSyntax::Array(e, _) => e.simple_name(),
            _ => None,
        }
    }
}

pub mod flags {
    pub const PUBLIC: u32 = 1 << 0;
    pub const PRIVATE: u32 = 1 << 1;
    pub const PROTECTED: u32 = 1 << 2;
    pub const STATIC: u32 = 1 << 3;
    pub const FINAL: u32 = 1 << 4;
    pub const ABSTRACT: u32 = 1 << 5;
    pub const DEFAULT: u32 = 1 << 6;
    pub const SEALED: u32 = 1 << 7;
    pub const NON_SEALED: u32 = 1 << 8;
    pub const SYNCHRONIZED: u32 = 1 << 9;
    pub const NATIVE: u32 = 1 << 10;
    pub const TRANSIENT: u32 = 1 << 11;
    pub const VOLATILE: u32 = 1 << 12;
    pub const DEPRECATED: u32 = 1 << 13;
    pub const VARARGS: u32 = 1 << 14;
    pub const SYNTHETIC: u32 = 1 << 15;
    pub const ENUM_CONSTANT: u32 = 1 << 16;
    pub const STRICTFP: u32 = 1 << 17;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TypeKind {
    Class,
    Interface,
    Enum,
    Record,
    Annotation,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypeParamDecl {
    pub name: Name,
    pub bounds: Vec<TypeSyntax>,
    pub name_range: TextRange,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FieldDecl {
    pub name: Name,
    pub ty: TypeSyntax,
    pub flags: u32,
    pub range: TextRange,
    pub name_range: TextRange,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ParamDecl {
    pub name: Name,
    pub ty: TypeSyntax,
    pub varargs: bool,
    pub name_range: TextRange,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MethodDecl {
    pub name: Name,
    pub type_params: Vec<TypeParamDecl>,
    pub params: Vec<ParamDecl>,
    /// `None` for constructors.
    pub ret: Option<TypeSyntax>,
    pub throws: Vec<TypeSyntax>,
    pub flags: u32,
    pub is_ctor: bool,
    /// Compact canonical record constructor.
    pub is_compact_ctor: bool,
    pub has_body: bool,
    pub range: TextRange,
    pub name_range: TextRange,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypeDecl {
    pub name: Name,
    pub kind: TypeKind,
    pub flags: u32,
    /// Index of the enclosing type in `FileSummary::types` (member, local or anonymous).
    pub outer: Option<u32>,
    /// Declared inside a method body / initializer (local class) or anonymous.
    pub local: bool,
    pub anonymous: bool,
    /// Dotted qualified name for top-level and member types (`a.b.Outer.Inner`); for local and
    /// anonymous types a synthetic, file-unique name.
    pub qualified: SmolStr,
    pub type_params: Vec<TypeParamDecl>,
    pub superclass: Option<TypeSyntax>,
    pub interfaces: Vec<TypeSyntax>,
    pub permits: Vec<TypeSyntax>,
    pub fields: Vec<FieldDecl>,
    pub methods: Vec<MethodDecl>,
    pub record_components: Vec<ParamDecl>,
    /// Indices of directly nested member types.
    pub member_types: Vec<u32>,
    pub range: TextRange,
    pub name_range: TextRange,
    /// Range of the class body (for scoping).
    pub body_range: TextRange,
    /// For local / anonymous types: index of the enclosing method in the outer type's
    /// `methods` (its type parameters are in scope).
    pub enclosing_method: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Import {
    /// Dotted path without `.*`.
    pub path: SmolStr,
    pub is_static: bool,
    pub wildcard: bool,
    pub is_module: bool,
    pub range: TextRange,
}

#[derive(Clone, Debug, Default)]
pub struct FileSummary {
    pub package: SmolStr,
    pub package_range: Option<TextRange>,
    pub imports: Vec<Import>,
    pub types: Vec<TypeDecl>,
    /// Hash of the API (ranges excluded): changes only when declarations change.
    pub api_hash: u64,
}

impl FileSummary {
    pub fn top_level(&self) -> impl Iterator<Item = (u32, &TypeDecl)> {
        self.types.iter().enumerate().filter(|(_, t)| t.outer.is_none() && !t.local).map(|(i, t)| (i as u32, t))
    }

    /// Innermost type declaration whose range contains `offset`.
    pub fn type_at(&self, offset: u32) -> Option<u32> {
        let mut best: Option<(u32, u32)> = None;
        for (i, t) in self.types.iter().enumerate() {
            if t.range.contains_inclusive(offset) && best.is_none_or(|(_, len)| t.range.len() < len) {
                best = Some((i as u32, t.range.len()));
            }
        }
        best.map(|b| b.0)
    }

    /// Type declaration starting at the given node range.
    pub fn type_by_range(&self, range: TextRange) -> Option<u32> {
        self.types.iter().position(|t| t.range == range).map(|i| i as u32)
    }
}

// ---------------------------------------------------------------------------------------
// Building

pub fn type_syntax(node: Node, src: &str) -> TypeSyntax {
    match node.kind() {
        "integral_type" | "floating_point_type" | "boolean_type" => {
            PrimKind::from_str(text(node, src).trim()).map(TypeSyntax::Prim).unwrap_or(TypeSyntax::Error)
        }
        "void_type" => TypeSyntax::Void,
        "type_identifier" | "identifier" => {
            TypeSyntax::Named { segments: vec![(text(node, src).into(), vec![])], range: TextRange::of(node) }
        }
        "scoped_type_identifier" | "scoped_identifier" => {
            let mut segments = Vec::new();
            collect_segments(node, src, &mut segments);
            TypeSyntax::Named { segments, range: TextRange::of(node) }
        }
        "generic_type" => {
            let mut segments = Vec::new();
            collect_segments(node, src, &mut segments);
            TypeSyntax::Named { segments, range: TextRange::of(node) }
        }
        "array_type" => {
            let elem = node.child_by_field_name("element").map(|e| type_syntax(e, src)).unwrap_or(TypeSyntax::Error);
            let dims = node.child_by_field_name("dimensions").map(|d| count_dims(d, src)).unwrap_or(1);
            add_dims(elem, dims)
        }
        "annotated_type" => {
            let mut c = node.walk();
            let inner = node
                .named_children(&mut c)
                .find(|n| !matches!(n.kind(), "annotation" | "marker_annotation"));
            inner.map(|n| type_syntax(n, src)).unwrap_or(TypeSyntax::Error)
        }
        _ => TypeSyntax::Error,
    }
}

pub fn add_dims(t: TypeSyntax, dims: u8) -> TypeSyntax {
    if dims == 0 {
        return t;
    }
    match t {
        TypeSyntax::Array(e, d) => TypeSyntax::Array(e, d + dims),
        other => TypeSyntax::Array(Box::new(other), dims),
    }
}

pub fn count_dims(dims: Node, src: &str) -> u8 {
    text(dims, src).matches('[').count() as u8
}

fn collect_segments(node: Node, src: &str, out: &mut Vec<(Name, Vec<TypeArgSyntax>)>) {
    match node.kind() {
        "type_identifier" | "identifier" => out.push((text(node, src).into(), vec![])),
        "generic_type" => {
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                match ch.kind() {
                    "type_arguments" => {
                        let args = type_args(ch, src);
                        if let Some(last) = out.last_mut() {
                            last.1 = args;
                        }
                    }
                    _ => collect_segments(ch, src, out),
                }
            }
        }
        "scoped_type_identifier" => {
            let mut c = node.walk();
            for ch in node.named_children(&mut c) {
                if !matches!(ch.kind(), "annotation" | "marker_annotation") {
                    collect_segments(ch, src, out);
                }
            }
        }
        "scoped_identifier" => {
            if let Some(s) = node.child_by_field_name("scope") {
                collect_segments(s, src, out);
            }
            if let Some(n) = node.child_by_field_name("name") {
                out.push((text(n, src).into(), vec![]));
            }
        }
        _ => {}
    }
}

pub fn type_args(node: Node, src: &str) -> Vec<TypeArgSyntax> {
    let mut out = Vec::new();
    let mut c = node.walk();
    for ch in node.named_children(&mut c) {
        if ch.kind() == "wildcard" {
            let mut wc = ch.walk();
            let mut is_super = false;
            let mut bound = None;
            for w in ch.children(&mut wc) {
                match w.kind() {
                    "super" => is_super = true,
                    "extends" | "?" | "annotation" | "marker_annotation" => {}
                    _ if w.is_named() => bound = Some(type_syntax(w, src)),
                    _ => {}
                }
            }
            out.push(match bound {
                None => TypeArgSyntax::Wildcard,
                Some(b) if is_super => TypeArgSyntax::Super(b),
                Some(b) => TypeArgSyntax::Extends(b),
            });
        } else if !matches!(ch.kind(), "annotation" | "marker_annotation") {
            out.push(TypeArgSyntax::Type(type_syntax(ch, src)));
        }
    }
    out
}

pub fn modifier_flags(decl: Node, src: &str) -> u32 {
    let mut f = 0;
    let Some(m) = coffee_crab_syntax::child_of_kind(decl, "modifiers") else { return 0 };
    let mut c = m.walk();
    for ch in m.children(&mut c) {
        match ch.kind() {
            "annotation" | "marker_annotation" => {
                if let Some(n) = ch.child_by_field_name("name") {
                    let t = text(n, src);
                    if t == "Deprecated" || t == "java.lang.Deprecated" {
                        f |= flags::DEPRECATED;
                    }
                }
            }
            _ => {
                f |= match text(ch, src).trim() {
                    "public" => flags::PUBLIC,
                    "private" => flags::PRIVATE,
                    "protected" => flags::PROTECTED,
                    "static" => flags::STATIC,
                    "final" => flags::FINAL,
                    "abstract" => flags::ABSTRACT,
                    "default" => flags::DEFAULT,
                    "sealed" => flags::SEALED,
                    "non-sealed" => flags::NON_SEALED,
                    "synchronized" => flags::SYNCHRONIZED,
                    "native" => flags::NATIVE,
                    "transient" => flags::TRANSIENT,
                    "volatile" => flags::VOLATILE,
                    "strictfp" => flags::STRICTFP,
                    _ => 0,
                }
            }
        }
    }
    f
}

pub fn type_params(node: Option<Node>, src: &str) -> Vec<TypeParamDecl> {
    let Some(node) = node else { return vec![] };
    let mut out = Vec::new();
    let mut c = node.walk();
    for tp in node.named_children(&mut c) {
        if tp.kind() != "type_parameter" {
            continue;
        }
        let mut name = None;
        let mut bounds = Vec::new();
        let mut c2 = tp.walk();
        for ch in tp.named_children(&mut c2) {
            match ch.kind() {
                "type_identifier" | "identifier" => name = Some(ch),
                "type_bound" => {
                    let mut c3 = ch.walk();
                    for b in ch.named_children(&mut c3) {
                        bounds.push(type_syntax(b, src));
                    }
                }
                _ => {}
            }
        }
        if let Some(n) = name {
            out.push(TypeParamDecl { name: text(n, src).into(), bounds, name_range: TextRange::of(n) });
        }
    }
    out
}

pub fn params(node: Option<Node>, src: &str) -> Vec<ParamDecl> {
    let Some(node) = node else { return vec![] };
    let mut out = Vec::new();
    let mut c = node.walk();
    for p in node.named_children(&mut c) {
        match p.kind() {
            "formal_parameter" => {
                let ty = p.child_by_field_name("type").map(|t| type_syntax(t, src)).unwrap_or(TypeSyntax::Error);
                let ty = match p.child_by_field_name("dimensions") {
                    Some(d) => add_dims(ty, count_dims(d, src)),
                    None => ty,
                };
                if let Some(n) = p.child_by_field_name("name") {
                    out.push(ParamDecl { name: text(n, src).into(), ty, varargs: false, name_range: TextRange::of(n) });
                }
            }
            "spread_parameter" => {
                let ty = p.child_by_field_name("type").map(|t| type_syntax(t, src)).unwrap_or(TypeSyntax::Error);
                if let Some(d) = coffee_crab_syntax::child_of_kind(p, "variable_declarator") {
                    if let Some(n) = d.child_by_field_name("name") {
                        let ty = match d.child_by_field_name("dimensions") {
                            Some(dm) => add_dims(ty, count_dims(dm, src)),
                            None => ty,
                        };
                        out.push(ParamDecl { name: text(n, src).into(), ty: add_dims(ty, 1), varargs: true, name_range: TextRange::of(n) });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn type_kind(kind: &str) -> Option<TypeKind> {
    Some(match kind {
        "class_declaration" => TypeKind::Class,
        "interface_declaration" => TypeKind::Interface,
        "enum_declaration" => TypeKind::Enum,
        "record_declaration" => TypeKind::Record,
        "annotation_type_declaration" => TypeKind::Annotation,
        _ => return None,
    })
}

pub fn is_type_decl(kind: &str) -> bool {
    type_kind(kind).is_some()
}

struct Builder<'a> {
    src: &'a str,
    package: SmolStr,
    types: Vec<TypeDecl>,
    local_counter: u32,
    /// Method currently being scanned for local types (index into the owner's methods).
    cur_method: Option<u32>,
}

pub fn summarize(tree: &Tree, src: &str) -> FileSummary {
    let root = tree.root_node();
    let mut s = FileSummary::default();
    let mut b = Builder { src, package: SmolStr::default(), types: Vec::new(), local_counter: 0, cur_method: None };
    let mut c = root.walk();
    let tops: Vec<Node> = root.named_children(&mut c).collect();
    for n in &tops {
        match n.kind() {
            "package_declaration" => {
                let mut c2 = n.walk();
                if let Some(name) = n.named_children(&mut c2).find(|x| matches!(x.kind(), "identifier" | "scoped_identifier")) {
                    s.package = dotted(name, src).into();
                    s.package_range = Some(TextRange::of(name));
                    b.package = s.package.clone();
                }
            }
            "import_declaration" => {
                let t = text(*n, src);
                let is_static = t.trim_start().starts_with("import") && t.split_whitespace().nth(1) == Some("static");
                let is_module = t.split_whitespace().nth(1) == Some("module");
                let mut c2 = n.walk();
                let mut path = SmolStr::default();
                let mut wildcard = false;
                for ch in n.named_children(&mut c2) {
                    match ch.kind() {
                        "identifier" | "scoped_identifier" => path = dotted(ch, src).into(),
                        "asterisk" => wildcard = true,
                        _ => {}
                    }
                }
                if !path.is_empty() {
                    s.imports.push(Import { path, is_static, wildcard, is_module, range: TextRange::of(*n) });
                }
            }
            _ => {}
        }
    }
    for n in tops {
        if type_kind(n.kind()).is_some() {
            b.type_decl(n, None, false);
        }
    }
    s.types = b.types;
    s.api_hash = api_hash(&s);
    s
}

/// `a.b.c` from an identifier / scoped_identifier node, without whitespace or comments.
pub fn dotted(node: Node, src: &str) -> String {
    match node.kind() {
        "scoped_identifier" => {
            let scope = node.child_by_field_name("scope").map(|s| dotted(s, src)).unwrap_or_default();
            let name = node.child_by_field_name("name").map(|n| text(n, src)).unwrap_or("");
            format!("{scope}.{name}")
        }
        _ => text(node, src).to_string(),
    }
}

impl Builder<'_> {
    fn qualify(&self, outer: Option<u32>, name: &str, local: bool) -> SmolStr {
        match outer {
            Some(o) if !local => format!("{}.{}", self.types[o as usize].qualified, name).into(),
            Some(o) => format!("{}${}", self.types[o as usize].qualified, name).into(),
            None if self.package.is_empty() => name.into(),
            None => format!("{}.{}", self.package, name).into(),
        }
    }

    fn type_decl(&mut self, n: Node, outer: Option<u32>, local: bool) -> u32 {
        let src = self.src;
        let kind = type_kind(n.kind()).unwrap();
        let name_node = n.child_by_field_name("name");
        let name: Name = name_node.map(|x| text(x, src).into()).unwrap_or_default();
        let mut fl = modifier_flags(n, src);
        if let Some(o) = outer {
            let ok = self.types[o as usize].kind;
            if matches!(ok, TypeKind::Interface | TypeKind::Annotation) && !local {
                fl |= flags::PUBLIC | flags::STATIC;
            }
        }
        if matches!(kind, TypeKind::Enum | TypeKind::Record | TypeKind::Interface | TypeKind::Annotation) && outer.is_some() && !local {
            fl |= flags::STATIC;
        }
        if matches!(kind, TypeKind::Interface | TypeKind::Annotation) {
            fl |= flags::ABSTRACT;
        }
        if kind == TypeKind::Record || kind == TypeKind::Enum {
            fl |= flags::FINAL;
        }
        let local_name = if local {
            self.local_counter += 1;
            format!("{}{}", self.local_counter, name)
        } else {
            name.to_string()
        };
        let qualified = self.qualify(outer, &local_name, local);
        let mut superclass = None;
        let mut interfaces = Vec::new();
        let mut permits = Vec::new();
        if let Some(sc) = n.child_by_field_name("superclass") {
            let mut c = sc.walk();
            superclass = sc.named_children(&mut c).next().map(|t| type_syntax(t, src));
        }
        let iface_node = n.child_by_field_name("interfaces").or_else(|| coffee_crab_syntax::child_of_kind(n, "extends_interfaces"));
        if let Some(si) = iface_node {
            if let Some(tl) = coffee_crab_syntax::child_of_kind(si, "type_list") {
                let mut c = tl.walk();
                interfaces = tl.named_children(&mut c).map(|t| type_syntax(t, src)).collect();
            }
        }
        if let Some(p) = n.child_by_field_name("permits") {
            if let Some(tl) = coffee_crab_syntax::child_of_kind(p, "type_list") {
                let mut c = tl.walk();
                permits = tl.named_children(&mut c).map(|t| type_syntax(t, src)).collect();
            }
        }
        let record_components = if kind == TypeKind::Record { params(n.child_by_field_name("parameters"), src) } else { vec![] };
        let body = n.child_by_field_name("body");
        let idx = self.types.len() as u32;
        self.types.push(TypeDecl {
            name,
            kind,
            flags: fl,
            outer,
            local,
            anonymous: false,
            qualified,
            type_params: type_params(n.child_by_field_name("type_parameters"), src),
            superclass,
            interfaces,
            permits,
            fields: vec![],
            methods: vec![],
            record_components,
            member_types: vec![],
            range: TextRange::of(n),
            name_range: name_node.map(TextRange::of).unwrap_or(TextRange::of(n)),
            body_range: body.map(TextRange::of).unwrap_or_default(),
            enclosing_method: if local { self.cur_method } else { None },
        });
        if let Some(o) = outer {
            if !local {
                self.types[o as usize].member_types.push(idx);
            }
        }
        if let Some(body) = body {
            let saved = self.cur_method.take();
            self.body(body, idx);
            self.cur_method = saved;
        }
        idx
    }

    fn anonymous(&mut self, creation: Node, body: Node, outer: u32) {
        let src = self.src;
        self.local_counter += 1;
        let qualified: SmolStr = format!("{}${}", self.types[outer as usize].qualified, self.local_counter).into();
        let ty = creation.child_by_field_name("type").map(|t| type_syntax(t, src));
        let idx = self.types.len() as u32;
        self.types.push(TypeDecl {
            name: SmolStr::default(),
            kind: TypeKind::Class,
            flags: flags::FINAL,
            outer: Some(outer),
            local: true,
            anonymous: true,
            qualified,
            type_params: vec![],
            // the resolver decides whether this is a class or an interface
            superclass: ty,
            interfaces: vec![],
            permits: vec![],
            fields: vec![],
            methods: vec![],
            record_components: vec![],
            member_types: vec![],
            range: TextRange::of(body),
            name_range: creation.child_by_field_name("type").map(TextRange::of).unwrap_or(TextRange::of(creation)),
            body_range: TextRange::of(body),
            enclosing_method: self.cur_method,
        });
        let saved = self.cur_method.take();
        self.body(body, idx);
        self.cur_method = saved;
    }

    fn enum_constant_body(&mut self, constant: Node, body: Node, outer: u32) {
        self.local_counter += 1;
        let qualified: SmolStr = format!("{}${}", self.types[outer as usize].qualified, self.local_counter).into();
        let name_node = constant.child_by_field_name("name").unwrap_or(constant);
        let idx = self.types.len() as u32;
        let enum_name = self.types[outer as usize].name.clone();
        self.types.push(TypeDecl {
            name: SmolStr::default(),
            kind: TypeKind::Class,
            flags: flags::FINAL,
            outer: Some(outer),
            local: true,
            anonymous: true,
            qualified,
            type_params: vec![],
            superclass: Some(TypeSyntax::Named { segments: vec![(enum_name, vec![])], range: TextRange::of(name_node) }),
            interfaces: vec![],
            permits: vec![],
            fields: vec![],
            methods: vec![],
            record_components: vec![],
            member_types: vec![],
            range: TextRange::of(body),
            name_range: TextRange::of(name_node),
            body_range: TextRange::of(body),
            enclosing_method: None,
        });
        let saved = self.cur_method.take();
        self.body(body, idx);
        self.cur_method = saved;
    }

    fn body(&mut self, body: Node, owner: u32) {
        let src = self.src;
        let owner_kind = self.types[owner as usize].kind;
        let in_interface = matches!(owner_kind, TypeKind::Interface | TypeKind::Annotation);
        let mut c = body.walk();
        let members: Vec<Node> = body.named_children(&mut c).collect();
        for m in members {
            match m.kind() {
                "enum_body_declarations" => self.body(m, owner),
                "enum_constant" => {
                    if let Some(name) = m.child_by_field_name("name") {
                        let enum_name = self.types[owner as usize].name.clone();
                        self.types[owner as usize].fields.push(FieldDecl {
                            name: text(name, src).into(),
                            ty: TypeSyntax::Named { segments: vec![(enum_name, vec![])], range: TextRange::of(name) },
                            flags: flags::PUBLIC | flags::STATIC | flags::FINAL | flags::ENUM_CONSTANT | (modifier_flags(m, src) & flags::DEPRECATED),
                            range: TextRange::of(m),
                            name_range: TextRange::of(name),
                        });
                    }
                    if let Some(args) = m.child_by_field_name("arguments") {
                        self.scan_locals(args, owner);
                    }
                    if let Some(b) = m.child_by_field_name("body") {
                        self.enum_constant_body(m, b, owner);
                    }
                }
                "field_declaration" | "constant_declaration" => {
                    let mut fl = modifier_flags(m, src);
                    if in_interface {
                        fl |= flags::PUBLIC | flags::STATIC | flags::FINAL;
                    }
                    let ty = m.child_by_field_name("type").map(|t| type_syntax(t, src)).unwrap_or(TypeSyntax::Error);
                    let mut cc = m.walk();
                    let decls: Vec<Node> = m.children_by_field_name("declarator", &mut cc).collect();
                    for d in decls {
                        if let Some(name) = d.child_by_field_name("name") {
                            let fty = match d.child_by_field_name("dimensions") {
                                Some(dm) => add_dims(ty.clone(), count_dims(dm, src)),
                                None => ty.clone(),
                            };
                            self.types[owner as usize].fields.push(FieldDecl {
                                name: text(name, src).into(),
                                ty: fty,
                                flags: fl,
                                range: TextRange::of(m),
                                name_range: TextRange::of(name),
                            });
                        }
                        if let Some(v) = d.child_by_field_name("value") {
                            self.scan_locals(v, owner);
                        }
                    }
                }
                "method_declaration" | "annotation_type_element_declaration" => {
                    let Some(name) = m.child_by_field_name("name") else { continue };
                    let mut fl = modifier_flags(m, src);
                    let body = m.child_by_field_name("body");
                    if in_interface {
                        if fl & flags::PRIVATE == 0 {
                            fl |= flags::PUBLIC;
                        }
                        if body.is_none() && fl & (flags::STATIC | flags::DEFAULT | flags::PRIVATE) == 0 {
                            fl |= flags::ABSTRACT;
                        }
                    }
                    let mut ps = params(m.child_by_field_name("parameters"), src);
                    if ps.last().is_some_and(|p| p.varargs) {
                        fl |= flags::VARARGS;
                    }
                    let ret = m.child_by_field_name("type").map(|t| {
                        let t = type_syntax(t, src);
                        match m.child_by_field_name("dimensions") {
                            Some(d) => add_dims(t, count_dims(d, src)),
                            None => t,
                        }
                    });
                    let throws = throws(m, src);
                    ps.shrink_to_fit();
                    self.types[owner as usize].methods.push(MethodDecl {
                        name: text(name, src).into(),
                        type_params: type_params(m.child_by_field_name("type_parameters"), src),
                        params: ps,
                        ret,
                        throws,
                        flags: fl,
                        is_ctor: false,
                        is_compact_ctor: false,
                        has_body: body.is_some(),
                        range: TextRange::of(m),
                        name_range: TextRange::of(name),
                    });
                    if let Some(b) = body {
                        self.cur_method = Some(self.types[owner as usize].methods.len() as u32 - 1);
                        self.scan_locals(b, owner);
                        self.cur_method = None;
                    }
                }
                "constructor_declaration" | "compact_constructor_declaration" => {
                    let Some(name) = m.child_by_field_name("name") else { continue };
                    let compact = m.kind() == "compact_constructor_declaration";
                    let mut fl = modifier_flags(m, src);
                    let ps = if compact {
                        self.types[owner as usize].record_components.clone()
                    } else {
                        params(m.child_by_field_name("parameters"), src)
                    };
                    if ps.last().is_some_and(|p| p.varargs) {
                        fl |= flags::VARARGS;
                    }
                    self.types[owner as usize].methods.push(MethodDecl {
                        name: text(name, src).into(),
                        type_params: type_params(m.child_by_field_name("type_parameters"), src),
                        params: ps,
                        ret: None,
                        throws: throws(m, src),
                        flags: fl,
                        is_ctor: true,
                        is_compact_ctor: compact,
                        has_body: true,
                        range: TextRange::of(m),
                        name_range: TextRange::of(name),
                    });
                    if let Some(b) = m.child_by_field_name("body") {
                        self.cur_method = Some(self.types[owner as usize].methods.len() as u32 - 1);
                        self.scan_locals(b, owner);
                        self.cur_method = None;
                    }
                }
                "static_initializer" | "block" => self.scan_locals(m, owner),
                k if type_kind(k).is_some() => {
                    self.type_decl(m, Some(owner), false);
                }
                _ => {}
            }
        }
    }

    /// Finds local / anonymous classes inside code.
    fn scan_locals(&mut self, node: Node, owner: u32) {
        let mut stack = vec![node];
        while let Some(n) = stack.pop() {
            if type_kind(n.kind()).is_some() {
                self.type_decl(n, Some(owner), true);
                continue;
            }
            if n.kind() == "object_creation_expression" {
                if let Some(b) = coffee_crab_syntax::child_of_kind(n, "class_body") {
                    // arguments are evaluated in the enclosing context
                    if let Some(a) = n.child_by_field_name("arguments") {
                        stack.push(a);
                    }
                    self.anonymous(n, b, owner);
                    continue;
                }
            }
            if n.child_count() == 0 {
                continue;
            }
            let mut c = n.walk();
            let kids: Vec<Node> = n.named_children(&mut c).collect();
            for k in kids.into_iter().rev() {
                stack.push(k);
            }
        }
    }
}

fn throws(m: Node, src: &str) -> Vec<TypeSyntax> {
    match coffee_crab_syntax::child_of_kind(m, "throws") {
        Some(t) => {
            let mut c = t.walk();
            t.named_children(&mut c).map(|x| type_syntax(x, src)).collect()
        }
        None => vec![],
    }
}

fn api_hash(s: &FileSummary) -> u64 {
    struct H(xxhash_rust::xxh3::Xxh3);
    impl Hasher for H {
        fn finish(&self) -> u64 {
            self.0.digest()
        }
        fn write(&mut self, bytes: &[u8]) {
            self.0.update(bytes)
        }
    }
    let mut h = H(xxhash_rust::xxh3::Xxh3::new());
    s.package.hash(&mut h);
    for i in &s.imports {
        (&i.path, i.is_static, i.wildcard, i.is_module).hash(&mut h);
    }
    for t in &s.types {
        (&t.name, t.kind, t.flags, t.outer, t.local, &t.qualified, &t.member_types, t.enclosing_method).hash(&mut h);
        for tp in &t.type_params {
            (&tp.name, &tp.bounds).hash(&mut h);
        }
        (&t.superclass, &t.interfaces, &t.permits).hash(&mut h);
        for f in &t.fields {
            (&f.name, &f.ty, f.flags).hash(&mut h);
        }
        for m in &t.methods {
            (&m.name, &m.ret, &m.throws, m.flags, m.is_ctor).hash(&mut h);
            for p in &m.params {
                (&p.name, &p.ty, p.varargs).hash(&mut h);
            }
            for tp in &m.type_params {
                (&tp.name, &tp.bounds).hash(&mut h);
            }
        }
        for p in &t.record_components {
            (&p.name, &p.ty).hash(&mut h);
        }
    }
    h.finish()
}

/// Collects the set of distinct identifiers in a file (for the word index).
pub fn identifiers(tree: &Tree, src: &str) -> Vec<Name> {
    let mut set: rustc_hash::FxHashSet<&str> = rustc_hash::FxHashSet::default();
    let mut cursor = tree.walk();
    'outer: loop {
        let n = cursor.node();
        if matches!(n.kind(), "identifier" | "type_identifier") {
            set.insert(&src[n.start_byte()..n.end_byte()]);
        }
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                continue 'outer;
            }
            if !cursor.goto_parent() {
                break 'outer;
            }
        }
    }
    let mut v: Vec<Name> = set.into_iter().map(Name::from).collect();
    v.sort();
    v
}
