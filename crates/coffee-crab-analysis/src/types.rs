//! Semantic types.

use crate::db::TypeId;
use crate::summary::{Name, PrimKind, TypeKind};
use smol_str::SmolStr;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    Prim(PrimKind),
    Void,
    Null,
    Class(Arc<ClassType>),
    Array(Arc<Type>),
    Var(Arc<TypeVar>),
    /// `?`, `? extends T` (true), `? super T` (false). Only valid as a type argument.
    Wildcard(Option<(bool, Arc<Type>)>),
    Intersection(Arc<[Type]>),
    /// A named type that could not be resolved (kept for display).
    Unresolved(SmolStr),
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ClassType {
    pub id: TypeId,
    /// Empty for non-generic or raw types.
    pub args: Vec<Type>,
    /// Enclosing instance type for inner classes of generic classes.
    pub outer: Option<Type>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypeVar {
    pub name: Name,
    pub owner: TvOwner,
    pub index: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TvOwner {
    Class(TypeId),
    Method(MethodId),
    /// Inference variable (never escapes inference).
    Infer(u32),
    /// Capture of a wildcard.
    Capture(u32),
}

/// Identifies a method or constructor: owner type + index in its `Members::methods`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MethodId {
    pub owner: TypeId,
    pub index: u32,
}

/// Identifies a field: owner type + index in `Members::fields`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FieldId {
    pub owner: TypeId,
    pub index: u32,
}

impl Type {
    pub fn class(id: TypeId, args: Vec<Type>) -> Type {
        Type::Class(Arc::new(ClassType { id, args, outer: None }))
    }
    pub fn as_class(&self) -> Option<&ClassType> {
        match self {
            Type::Class(c) => Some(c),
            _ => None,
        }
    }
    pub fn class_id(&self) -> Option<TypeId> {
        self.as_class().map(|c| c.id)
    }
    pub fn is_unknown(&self) -> bool {
        matches!(self, Type::Unknown | Type::Unresolved(_))
    }
    pub fn is_primitive(&self) -> bool {
        matches!(self, Type::Prim(_))
    }
    pub fn is_reference(&self) -> bool {
        matches!(self, Type::Class(_) | Type::Array(_) | Type::Var(_) | Type::Null | Type::Intersection(_))
    }
    pub fn elem(&self) -> Option<&Type> {
        match self {
            Type::Array(e) => Some(e),
            _ => None,
        }
    }
    pub fn array_of(t: Type, dims: u8) -> Type {
        let mut t = t;
        for _ in 0..dims {
            t = Type::Array(Arc::new(t));
        }
        t
    }
}

#[derive(Clone, Debug)]
pub struct TypeParamInfo {
    pub name: Name,
    pub bounds: Vec<Type>,
    pub decl: Option<DeclRef>,
}

/// Where a declaration lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeclRef {
    /// Range of the declared name in a source file.
    Source { file: crate::db::FileId, name_range: coffee_crab_syntax::TextRange, range: coffee_crab_syntax::TextRange },
    /// A library class (members are located later in its source / stub).
    Lib { archive: crate::db::ArchiveId, entry: u32 },
}

#[derive(Debug)]
pub struct ClassInfo {
    pub id: TypeId,
    pub name: Name,
    /// Dotted name for display (`java.util.Map.Entry`).
    pub qualified: SmolStr,
    /// Binary name (`java/util/Map$Entry`); synthetic for local source types.
    pub binary: SmolStr,
    pub kind: TypeKind,
    pub flags: u32,
    pub outer: Option<TypeId>,
    pub local: bool,
    pub anonymous: bool,
    pub type_params: Vec<TypeParamInfo>,
    pub superclass: Option<Type>,
    pub interfaces: Vec<Type>,
    pub member_types: Vec<(Name, TypeId)>,
    pub decl: DeclRef,
}

impl ClassInfo {
    pub fn is_interface(&self) -> bool {
        matches!(self.kind, TypeKind::Interface | TypeKind::Annotation)
    }
    pub fn is_static(&self) -> bool {
        self.flags & crate::summary::flags::STATIC != 0 || self.outer.is_none()
    }
    /// The class type with its own type variables as arguments.
    pub fn this_type(&self) -> Type {
        let args = self
            .type_params
            .iter()
            .enumerate()
            .map(|(i, tp)| Type::Var(Arc::new(TypeVar { name: tp.name.clone(), owner: TvOwner::Class(self.id), index: i as u32 })))
            .collect();
        Type::class(self.id, args)
    }
    pub fn supertypes(&self) -> impl Iterator<Item = &Type> {
        self.superclass.iter().chain(self.interfaces.iter())
    }
}

#[derive(Clone, Debug)]
pub struct FieldInfo {
    pub name: Name,
    pub ty: Type,
    pub flags: u32,
    pub decl: DeclRef,
    pub constant: Option<String>,
}

#[derive(Clone, Debug)]
pub struct MethodInfo {
    pub name: Name,
    pub type_params: Vec<TypeParamInfo>,
    pub params: Vec<Type>,
    pub param_names: Vec<Name>,
    /// `Void` for constructors.
    pub ret: Type,
    pub throws: Vec<Type>,
    pub flags: u32,
    pub is_ctor: bool,
    pub decl: DeclRef,
    /// Erased JVM descriptor of the parameters (e.g. `(Ljava/lang/String;I)`), used to
    /// match source and library members and as a stable key.
    pub erased_params: SmolStr,
}

impl MethodInfo {
    pub fn is_varargs(&self) -> bool {
        self.flags & crate::summary::flags::VARARGS != 0
    }
    pub fn is_static(&self) -> bool {
        self.flags & crate::summary::flags::STATIC != 0
    }
    pub fn is_abstract(&self) -> bool {
        self.flags & crate::summary::flags::ABSTRACT != 0
    }
}

#[derive(Debug, Default)]
pub struct Members {
    pub fields: Vec<FieldInfo>,
    pub methods: Vec<MethodInfo>,
}
