//! Type-level semantics: class headers and members (from source or class files), type
//! name resolution following JLS scoping rules.

use crate::db::{ArchiveId, Db, FileId, ParsedFile, TypeId, Visibility};
use crate::summary::{flags, FileSummary, Name, TypeArgSyntax, TypeKind, TypeSyntax};
use crate::types::*;
use coffee_crab_classfile::signature::{self, ClassTypeSig, SigType, TypeArg};
use coffee_crab_classfile::{acc, ClassFile};
use coffee_crab_project::SourceSetId;
use coffee_crab_syntax::{Node, TextRange};
use rustc_hash::FxHashSet;
use smol_str::SmolStr;
use std::cell::RefCell;
use std::sync::Arc;

thread_local! {
    static IN_PROGRESS: RefCell<FxHashSet<(TypeId, u8)>> = RefCell::new(FxHashSet::default());
}

struct Guard(TypeId, u8);
impl Guard {
    fn enter(id: TypeId, phase: u8) -> Option<Guard> {
        IN_PROGRESS.with(|s| s.borrow_mut().insert((id, phase))).then(|| Guard(id, phase))
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        IN_PROGRESS.with(|s| s.borrow_mut().remove(&(self.0, self.1)));
    }
}

/// Resolution context inside a source file.
#[derive(Clone)]
pub struct Ctx {
    pub file: FileId,
    pub summary: Arc<FileSummary>,
    pub ss: Option<SourceSetId>,
    /// Innermost enclosing type declaration (index into `summary.types`).
    pub enclosing: Option<u32>,
    /// Method type parameters in scope, innermost first.
    pub method_tparams: Vec<Arc<TypeVar>>,
    /// Local classes in scope.
    pub local_types: Vec<(Name, TypeId)>,
}

/// Result of a type-name lookup.
#[derive(Clone, Debug)]
pub enum TypeName {
    Class(TypeId),
    Var(Arc<TypeVar>),
}

#[derive(Clone, Copy)]
pub struct Sema<'db> {
    pub db: &'db Db,
}

pub const OBJECT: &str = "java/lang/Object";

impl<'db> Sema<'db> {
    pub fn new(db: &'db Db) -> Self {
        Sema { db }
    }

    // ------------------------------------------------------------------ lookups

    /// Source type by dotted qualified name.
    pub fn find_source_type(&self, fqn: &str, vis: &Visibility) -> Option<TypeId> {
        let idx = self.db.index.read();
        let v = idx.types_by_fqn.get(fqn)?;
        let first_visible = v.iter().copied().find(|t| match t {
            TypeId::Source { file, .. } => idx.files[file.0 as usize].as_ref().is_some_and(|e| e.source_set.is_none_or(|s| vis.sees_set(s))),
            _ => false,
        });
        first_visible
    }

    /// Library type by binary name.
    pub fn find_lib_type(&self, binary: &str, vis: &Visibility) -> Option<TypeId> {
        let pkg = binary.rfind('/').map(|p| &binary[..p]).unwrap_or("");
        let libs = &self.db.libs;
        let archives = libs.packages.get(pkg)?;
        for a in archives {
            if !vis.sees_archive(*a) {
                continue;
            }
            if let Some(e) = libs.archive(*a).classes.get(binary) {
                return Some(TypeId::Lib { archive: *a, entry: *e });
            }
        }
        None
    }

    /// Library type referenced from another library class: same archive first, then JDK,
    /// then any archive.
    fn find_lib_type_from(&self, binary: &str, from: ArchiveId) -> Option<TypeId> {
        let libs = &self.db.libs;
        if let Some(e) = libs.archive(from).classes.get(binary) {
            return Some(TypeId::Lib { archive: from, entry: *e });
        }
        let pkg = binary.rfind('/').map(|p| &binary[..p]).unwrap_or("");
        for a in libs.packages.get(pkg)? {
            if let Some(e) = libs.archive(*a).classes.get(binary) {
                return Some(TypeId::Lib { archive: *a, entry: *e });
            }
        }
        None
    }

    pub fn find_type_in_package(&self, pkg: &str, name: &str, vis: &Visibility) -> Option<TypeId> {
        let dotted = if pkg.is_empty() { name.to_string() } else { format!("{pkg}.{name}") };
        if let Some(t) = self.find_source_type(&dotted, vis) {
            return Some(t);
        }
        let binary = if pkg.is_empty() { name.to_string() } else { format!("{}/{}", pkg.replace('.', "/"), name) };
        self.find_lib_type(&binary, vis)
    }

    pub fn package_exists(&self, pkg: &str, vis: &Visibility) -> bool {
        let idx = self.db.index.read();
        if idx.packages.get(pkg).is_some_and(|f| f.iter().any(|f| idx.files[f.0 as usize].as_ref().is_some_and(|e| e.source_set.is_none_or(|s| vis.sees_set(s))))) {
            return true;
        }
        drop(idx);
        let binary = pkg.replace('.', "/");
        self.db.libs.packages.get(binary.as_str()).is_some_and(|a| a.iter().any(|a| vis.sees_archive(*a)))
            || self.package_prefix_exists(pkg, vis)
    }

    /// True if some visible package starts with `pkg.` (e.g. `org` for `org.example.app`).
    fn package_prefix_exists(&self, pkg: &str, vis: &Visibility) -> bool {
        let prefix = format!("{pkg}.");
        let idx = self.db.index.read();
        if idx.packages.keys().any(|k| k.starts_with(&prefix)) {
            return true;
        }
        drop(idx);
        let bprefix = format!("{}/", pkg.replace('.', "/"));
        self.db.libs.packages.iter().any(|(k, a)| k.starts_with(&bprefix) && a.iter().any(|a| vis.sees_archive(*a)))
    }

    /// Resolves a dotted fully qualified name (possibly naming a nested type).
    pub fn resolve_fqn(&self, dotted: &str, vis: &Visibility) -> Option<TypeId> {
        if let Some(t) = self.find_source_type(dotted, vis) {
            return Some(t);
        }
        let segs: Vec<&str> = dotted.split('.').collect();
        for k in (0..segs.len()).rev() {
            let pkg = segs[..k].join("/");
            let cls = segs[k..].join("$");
            let binary = if pkg.is_empty() { cls } else { format!("{pkg}/{cls}") };
            if let Some(t) = self.find_lib_type(&binary, vis) {
                return Some(t);
            }
            // a source outer class with a nested type (`a.b.Outer` + `Inner`)
            if k + 1 < segs.len() {
                let outer = segs[..=k].join(".");
                if let Some(o) = self.find_source_type(&outer, vis) {
                    let mut cur = o;
                    let mut ok = true;
                    for s in &segs[k + 1..] {
                        match self.member_type(cur, s) {
                            Some(t) => cur = t,
                            None => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        return Some(cur);
                    }
                }
            }
        }
        None
    }

    // ------------------------------------------------------------------ class info

    pub fn classfile(&self, archive: ArchiveId, entry: u32) -> Option<Arc<ClassFile>> {
        if let Some(c) = self.db.caches.classfiles.get(&(archive, entry)) {
            return Some(c.clone());
        }
        let a = self.db.libs.archive(archive);
        let bytes = a.zip.read(entry as usize).ok()?;
        let cf = Arc::new(coffee_crab_classfile::classfile::parse(&bytes).ok()?);
        self.db.caches.classfiles.insert((archive, entry), cf.clone());
        Some(cf)
    }

    pub fn header(&self, id: TypeId) -> Arc<ClassInfo> {
        if let Some(h) = self.db.caches.headers.get(&id) {
            return h.clone();
        }
        let Some(_g) = Guard::enter(id, 0) else {
            return Arc::new(self.placeholder_header(id));
        };

        let h = Arc::new(match id {
            TypeId::Source { file, idx } => self.source_header(file, idx).unwrap_or_else(|| self.placeholder_header(id)),
            TypeId::Lib { archive, entry } => self.lib_header(archive, entry).unwrap_or_else(|| self.placeholder_header(id)),
        });
        self.db.caches.headers.insert(id, h.clone());
        h
    }

    fn placeholder_header(&self, id: TypeId) -> ClassInfo {
        // Used for cycles and unreadable classes: name info only, no supertypes.
        let (name, qualified, binary, kind, outer, member_types, decl, local, anonymous, flags) = match id {
            TypeId::Source { file, idx } => {
                let s = self.db.summary(file);
                match s.as_ref().and_then(|s| s.types.get(idx as usize).map(|t| (s.clone(), t.clone()))) {
                    Some((s, t)) => (
                        t.name.clone(),
                        t.qualified.clone(),
                        SmolStr::default(),
                        t.kind,
                        t.outer.map(|o| TypeId::Source { file, idx: o }),
                        t.member_types.iter().map(|m| (s.types[*m as usize].name.clone(), TypeId::Source { file, idx: *m })).collect(),
                        DeclRef::Source { file, name_range: t.name_range, range: t.range },
                        t.local,
                        t.anonymous,
                        t.flags,
                    ),
                    None => (Name::default(), SmolStr::default(), SmolStr::default(), TypeKind::Class, None, vec![], DeclRef::Source { file, name_range: TextRange::default(), range: TextRange::default() }, false, false, 0),
                }
            }
            TypeId::Lib { archive, entry } => {
                let b = self.db.libs.binary_name(archive, entry).to_string();
                let simple = b.rsplit(['/', '$']).next().unwrap_or(&b).to_string();
                (simple.into(), b.replace(['/', '$'], ".").into(), b.into(), TypeKind::Class, None, vec![], DeclRef::Lib { archive, entry }, false, false, flags::PUBLIC)
            }
        };
        ClassInfo { id, name, qualified, binary, kind, flags, outer, local, anonymous, type_params: vec![], superclass: None, interfaces: vec![], member_types, decl }
    }

    /// Dotted package of a type.
    pub fn package_of(&self, t: TypeId) -> SmolStr {
        match t {
            TypeId::Source { file, .. } => self.db.summary(file).map(|s| s.package.clone()).unwrap_or_default(),
            TypeId::Lib { .. } => {
                let h = self.header(t);
                h.binary.rfind('/').map(|i| SmolStr::from(h.binary[..i].replace('/', "."))).unwrap_or_default()
            }
        }
    }

    pub fn object_type(&self) -> Option<TypeId> {
        self.find_lib_type(OBJECT, self.db.visibility(None))
    }

    pub fn lang_type(&self, name: &str) -> Option<TypeId> {
        self.find_lib_type(&format!("java/lang/{name}"), self.db.visibility(None))
    }

    pub fn ctx_for_decl(&self, file: FileId, idx: Option<u32>) -> Option<Ctx> {
        let summary = self.db.summary(file)?;
        let mut method_tparams = Vec::new();
        // local / anonymous types see the type parameters of their enclosing methods
        let mut cur = idx;
        while let Some(i) = cur {
            let t = &summary.types[i as usize];
            if let (Some(m), Some(o)) = (t.enclosing_method, t.outer) {
                if let Some(md) = summary.types[o as usize].methods.get(m as usize) {
                    let mid = MethodId { owner: TypeId::Source { file, idx: o }, index: m };
                    for (k, tp) in md.type_params.iter().enumerate() {
                        method_tparams.push(Arc::new(TypeVar { name: tp.name.clone(), owner: TvOwner::Method(mid), index: k as u32 }));
                    }
                }
            }
            cur = t.outer;
        }
        Some(Ctx { file, ss: self.db.file_source_set(file), summary, enclosing: idx, method_tparams, local_types: vec![] })
    }

    fn source_header(&self, file: FileId, idx: u32) -> Option<ClassInfo> {
        let ctx = self.ctx_for_decl(file, Some(idx))?;
        let id = TypeId::Source { file, idx };
        let t = ctx.summary.types.get(idx as usize)?.clone();
        let type_params = t
            .type_params
            .iter()
            .map(|tp| TypeParamInfo {
                name: tp.name.clone(),
                bounds: tp.bounds.iter().map(|b| self.resolve_type(&ctx, b)).collect(),
                decl: Some(DeclRef::Source { file, name_range: tp.name_range, range: tp.name_range }),
            })
            .collect();
        let object = self.object_type();
        let is_object = t.qualified == "java.lang.Object";
        let mut superclass = t.superclass.as_ref().map(|s| self.resolve_type(&ctx, s));
        let mut interfaces: Vec<Type> = t.interfaces.iter().map(|s| self.resolve_type(&ctx, s)).collect();
        if t.anonymous {
            if let Some(sc) = superclass.clone() {
                if let Some(cid) = sc.class_id() {
                    if self.header(cid).is_interface() {
                        interfaces = vec![sc];
                        superclass = object.map(|o| Type::class(o, vec![]));
                    }
                }
            }
        }
        match t.kind {
            TypeKind::Enum => {
                let this = Type::class(id, vec![]);
                superclass = self.lang_type("Enum").map(|e| Type::class(e, vec![this]));
            }
            TypeKind::Record => superclass = self.lang_type("Record").map(|r| Type::class(r, vec![])),
            TypeKind::Interface => superclass = None,
            TypeKind::Annotation => {
                superclass = None;
                if let Some(a) = self.find_lib_type("java/lang/annotation/Annotation", self.db.visibility(None)) {
                    interfaces.push(Type::class(a, vec![]));
                }
            }
            TypeKind::Class => {
                if superclass.is_none() && !is_object {
                    superclass = object.map(|o| Type::class(o, vec![]));
                }
            }
        }
        let member_types = t.member_types.iter().map(|m| (ctx.summary.types[*m as usize].name.clone(), TypeId::Source { file, idx: *m })).collect();
        let binary: SmolStr = match t.outer {
            Some(o) if !t.local => format!("{}${}", self.header(TypeId::Source { file, idx: o }).binary, t.name).into(),
            Some(o) => {
                let ob = self.header(TypeId::Source { file, idx: o }).binary.clone();
                let suffix = t.qualified.rsplit('$').next().unwrap_or("");
                format!("{ob}${suffix}").into()
            }
            None if ctx.summary.package.is_empty() => t.name.clone(),
            None => format!("{}/{}", ctx.summary.package.replace('.', "/"), t.name).into(),
        };
        Some(ClassInfo {
            id,
            name: t.name.clone(),
            qualified: t.qualified.clone(),
            binary,
            kind: t.kind,
            flags: t.flags,
            outer: t.outer.map(|o| TypeId::Source { file, idx: o }),
            local: t.local,
            anonymous: t.anonymous,
            type_params,
            superclass,
            interfaces,
            member_types,
            decl: DeclRef::Source { file, name_range: t.name_range, range: t.range },
        })
    }

    fn lib_header(&self, archive: ArchiveId, entry: u32) -> Option<ClassInfo> {
        let cf = self.classfile(archive, entry)?;
        let id = TypeId::Lib { archive, entry };
        let own = cf.inner_classes.iter().find(|ic| ic.inner == cf.name);
        let outer = own.and_then(|ic| ic.outer.as_deref()).and_then(|o| self.find_lib_type_from(o, archive));
        let simple: Name = match own.and_then(|ic| ic.simple_name.as_deref()) {
            Some(s) => s.into(),
            None => cf.name.rsplit('/').next().unwrap_or(&cf.name).rsplit('$').next().unwrap_or("").into(),
        };
        let access = own.map(|ic| ic.access).unwrap_or(cf.access);
        let kind = if cf.access & acc::ANNOTATION != 0 {
            TypeKind::Annotation
        } else if cf.access & acc::INTERFACE != 0 {
            TypeKind::Interface
        } else if cf.access & acc::ENUM != 0 {
            TypeKind::Enum
        } else if cf.is_record {
            TypeKind::Record
        } else {
            TypeKind::Class
        };
        let mut fl = acc_flags(access);
        if cf.deprecated {
            fl |= flags::DEPRECATED;
        }
        let outer_info = outer.map(|o| self.header(o));
        let class_scope = |tparams: &[signature::TypeParamSig]| -> Vec<Arc<TypeVar>> {
            let mut v: Vec<Arc<TypeVar>> =
                tparams.iter().enumerate().map(|(i, tp)| Arc::new(TypeVar { name: tp.name.as_ref().into(), owner: TvOwner::Class(id), index: i as u32 })).collect();
            // non-static inner classes see their outer class' type parameters
            if fl & flags::STATIC == 0 {
                let mut o = outer_info.clone();
                while let Some(oi) = o {
                    for (i, tp) in oi.type_params.iter().enumerate() {
                        v.push(Arc::new(TypeVar { name: tp.name.clone(), owner: TvOwner::Class(oi.id), index: i as u32 }));
                    }
                    if oi.is_static() {
                        break;
                    }
                    o = oi.outer.map(|x| self.header(x));
                }
            }
            v
        };
        let (type_params, superclass, interfaces) = match cf.signature.as_deref().and_then(|s| signature::parse_class_sig(s).ok()) {
            Some(sig) => {
                let scope = class_scope(&sig.type_params);
                let tps = sig
                    .type_params
                    .iter()
                    .map(|tp| TypeParamInfo {
                        name: tp.name.as_ref().into(),
                        bounds: tp.bounds.iter().map(|b| self.sig_type(b, &scope, archive)).collect(),
                        decl: None,
                    })
                    .collect();
                let sc = if kind == TypeKind::Interface || kind == TypeKind::Annotation {
                    None
                } else {
                    sig.superclass.as_ref().map(|c| self.sig_class(c, &scope, archive))
                };
                let ifs = sig.interfaces.iter().map(|c| self.sig_class(c, &scope, archive)).collect();
                (tps, sc, ifs)
            }
            None => {
                let sc = if kind == TypeKind::Interface || kind == TypeKind::Annotation {
                    None
                } else {
                    cf.super_name.as_deref().map(|s| self.binary_type(s, archive))
                };
                let ifs = cf.interfaces.iter().map(|s| self.binary_type(s, archive)).collect();
                (vec![], sc, ifs)
            }
        };
        let member_types = cf
            .inner_classes
            .iter()
            .filter(|ic| ic.outer.as_deref() == Some(cf.name.as_str()) && ic.simple_name.is_some())
            .filter_map(|ic| Some((ic.simple_name.as_deref()?.into(), self.find_lib_type_from(&ic.inner, archive)?)))
            .collect();
        Some(ClassInfo {
            id,
            name: simple,
            qualified: cf.name.replace(['/', '$'], ".").into(),
            binary: cf.name.as_str().into(),
            kind,
            flags: fl,
            outer,
            local: false,
            anonymous: false,
            type_params,
            superclass,
            interfaces,
            member_types,
            decl: DeclRef::Lib { archive, entry },
        })
    }

    fn binary_type(&self, binary: &str, from: ArchiveId) -> Type {
        match self.find_lib_type_from(binary, from) {
            Some(t) => Type::class(t, vec![]),
            None => Type::Unresolved(binary.replace(['/', '$'], ".").into()),
        }
    }

    fn sig_class(&self, c: &ClassTypeSig, scope: &[Arc<TypeVar>], from: ArchiveId) -> Type {
        let Some(id) = self.find_lib_type_from(&c.name, from) else {
            return Type::Unresolved(c.name.replace(['/', '$'], ".").into());
        };
        let args = c.args.iter().map(|a| self.sig_arg(a, scope, from)).collect();
        let outer = c.outer.as_ref().filter(|o| !o.args.is_empty()).map(|o| self.sig_class(o, scope, from));
        Type::Class(Arc::new(ClassType { id, args, outer }))
    }

    fn sig_arg(&self, a: &TypeArg, scope: &[Arc<TypeVar>], from: ArchiveId) -> Type {
        match a {
            TypeArg::Any => Type::Wildcard(None),
            TypeArg::Exact(t) => self.sig_type(t, scope, from),
            TypeArg::Extends(t) => Type::Wildcard(Some((true, Arc::new(self.sig_type(t, scope, from))))),
            TypeArg::Super(t) => Type::Wildcard(Some((false, Arc::new(self.sig_type(t, scope, from))))),
        }
    }

    fn sig_type(&self, t: &SigType, scope: &[Arc<TypeVar>], from: ArchiveId) -> Type {
        match t {
            SigType::Prim(b'V') => Type::Void,
            SigType::Prim(c) => crate::summary::PrimKind::from_descriptor(*c).map(Type::Prim).unwrap_or(Type::Unknown),
            SigType::Class(c) => self.sig_class(c, scope, from),
            SigType::Array(e) => Type::Array(Arc::new(self.sig_type(e, scope, from))),
            SigType::TypeVar(n) => match scope.iter().find(|v| &*v.name == n.as_ref()) {
                Some(v) => Type::Var(v.clone()),
                None => Type::Unknown,
            },
        }
    }

    // ------------------------------------------------------------------ members

    pub fn members(&self, id: TypeId) -> Arc<Members> {
        if let Some(m) = self.db.caches.members.get(&id) {
            return m.clone();
        }
        let Some(_g) = Guard::enter(id, 1) else { return Arc::new(Members::default()) };
        let m = Arc::new(match id {
            TypeId::Source { file, idx } => self.source_members(file, idx).unwrap_or_default(),
            TypeId::Lib { archive, entry } => self.lib_members(archive, entry).unwrap_or_default(),
        });
        self.db.caches.members.insert(id, m.clone());
        m
    }

    fn source_members(&self, file: FileId, idx: u32) -> Option<Members> {
        let ctx = self.ctx_for_decl(file, Some(idx))?;
        let id = TypeId::Source { file, idx };
        let t = ctx.summary.types.get(idx as usize)?.clone();
        let mut out = Members::default();
        for f in &t.fields {
            out.fields.push(FieldInfo {
                name: f.name.clone(),
                ty: self.resolve_type(&ctx, &f.ty),
                flags: f.flags,
                decl: DeclRef::Source { file, name_range: f.name_range, range: f.range },
                constant: None,
            });
        }
        let this_type = self.header(id).this_type();
        for m in &t.methods {
            let mid = MethodId { owner: id, index: out.methods.len() as u32 };
            let mut mctx = ctx.clone();
            let tvars: Vec<Arc<TypeVar>> = m
                .type_params
                .iter()
                .enumerate()
                .map(|(i, tp)| Arc::new(TypeVar { name: tp.name.clone(), owner: TvOwner::Method(mid), index: i as u32 }))
                .collect();
            mctx.method_tparams = tvars.clone();
            let type_params: Vec<TypeParamInfo> = m
                .type_params
                .iter()
                .map(|tp| TypeParamInfo {
                    name: tp.name.clone(),
                    bounds: tp.bounds.iter().map(|b| self.resolve_type(&mctx, b)).collect(),
                    decl: Some(DeclRef::Source { file, name_range: tp.name_range, range: tp.name_range }),
                })
                .collect();
            let params: Vec<Type> = m.params.iter().map(|p| self.resolve_type(&mctx, &p.ty)).collect();
            let mut fl = m.flags;
            if t.kind == TypeKind::Enum && m.is_ctor {
                fl |= flags::PRIVATE;
            }
            out.methods.push(MethodInfo {
                name: m.name.clone(),
                erased_params: self.erased_params_with(&params, Some((mid, &type_params))),
                type_params,
                params,
                param_names: m.params.iter().map(|p| p.name.clone()).collect(),
                ret: m.ret.as_ref().map(|r| self.resolve_type(&mctx, r)).unwrap_or(Type::Void),
                throws: m.throws.iter().map(|x| self.resolve_type(&mctx, x)).collect(),
                flags: fl,
                is_ctor: m.is_ctor,
                decl: DeclRef::Source { file, name_range: m.name_range, range: m.range },
            });
        }
        let decl_of = |r: TextRange| DeclRef::Source { file, name_range: r, range: r };
        match t.kind {
            TypeKind::Record => {
                for c in &t.record_components {
                    let ty = self.resolve_type(&ctx, &c.ty);
                    if !out.fields.iter().any(|f| f.name == c.name) {
                        out.fields.push(FieldInfo { name: c.name.clone(), ty: ty.clone(), flags: flags::PRIVATE | flags::FINAL, decl: decl_of(c.name_range), constant: None });
                    }
                    if !out.methods.iter().any(|m| m.name == c.name && m.params.is_empty() && !m.is_ctor) {
                        out.methods.push(MethodInfo {
                            name: c.name.clone(),
                            type_params: vec![],
                            params: vec![],
                            param_names: vec![],
                            ret: ty,
                            throws: vec![],
                            flags: flags::PUBLIC | flags::SYNTHETIC,
                            is_ctor: false,
                            decl: decl_of(c.name_range),
                            erased_params: "()".into(),
                        });
                    }
                }
                // implicitly declared equals / hashCode / toString (JLS 8.10.3)
                let object = self.object_type().map(|o| Type::class(o, vec![])).unwrap_or(Type::Unknown);
                let string = self.lang_type("String").map(|s| Type::class(s, vec![])).unwrap_or(Type::Unknown);
                for (name, params, ret, desc) in [
                    ("equals", vec![object], Type::Prim(crate::summary::PrimKind::Boolean), "(Ljava/lang/Object;)"),
                    ("hashCode", vec![], Type::Prim(crate::summary::PrimKind::Int), "()"),
                    ("toString", vec![], string, "()"),
                ] {
                    if !out.methods.iter().any(|m| m.name == name && m.erased_params == desc) {
                        out.methods.push(MethodInfo {
                            name: name.into(),
                            type_params: vec![],
                            param_names: params.iter().map(|_| "o".into()).collect(),
                            params,
                            ret,
                            throws: vec![],
                            flags: flags::PUBLIC | flags::FINAL | flags::SYNTHETIC,
                            is_ctor: false,
                            decl: decl_of(t.name_range),
                            erased_params: desc.into(),
                        });
                    }
                }
                let params: Vec<Type> = t.record_components.iter().map(|c| self.resolve_type(&ctx, &c.ty)).collect();
                let canonical = self.erased_params(&params);
                if !out.methods.iter().any(|m| m.is_ctor && m.erased_params == canonical) {
                    out.methods.push(MethodInfo {
                        name: t.name.clone(),
                        type_params: vec![],
                        erased_params: self.erased_params(&params),
                        params,
                        param_names: t.record_components.iter().map(|c| c.name.clone()).collect(),
                        ret: Type::Void,
                        throws: vec![],
                        flags: (t.flags & (flags::PUBLIC | flags::PROTECTED | flags::PRIVATE))
                            | flags::SYNTHETIC
                            | if t.record_components.last().is_some_and(|c| c.varargs) { flags::VARARGS } else { 0 },
                        is_ctor: true,
                        decl: decl_of(t.name_range),
                    });
                }
            }
            TypeKind::Enum => {
                out.methods.push(MethodInfo {
                    name: "values".into(),
                    type_params: vec![],
                    params: vec![],
                    param_names: vec![],
                    ret: Type::Array(Arc::new(this_type.clone())),
                    throws: vec![],
                    flags: flags::PUBLIC | flags::STATIC | flags::SYNTHETIC,
                    is_ctor: false,
                    decl: decl_of(t.name_range),
                    erased_params: "()".into(),
                });
                let string = self.lang_type("String").map(|s| Type::class(s, vec![])).unwrap_or(Type::Unknown);
                out.methods.push(MethodInfo {
                    name: "valueOf".into(),
                    type_params: vec![],
                    params: vec![string],
                    param_names: vec!["name".into()],
                    ret: this_type.clone(),
                    throws: vec![],
                    flags: flags::PUBLIC | flags::STATIC | flags::SYNTHETIC,
                    is_ctor: false,
                    decl: decl_of(t.name_range),
                    erased_params: "(Ljava/lang/String;)".into(),
                });
            }
            _ => {}
        }
        if matches!(t.kind, TypeKind::Class | TypeKind::Enum) && !out.methods.iter().any(|m| m.is_ctor) {
            out.methods.push(MethodInfo {
                name: t.name.clone(),
                type_params: vec![],
                params: vec![],
                param_names: vec![],
                ret: Type::Void,
                throws: vec![],
                flags: if t.kind == TypeKind::Enum { flags::PRIVATE } else { t.flags & (flags::PUBLIC | flags::PROTECTED | flags::PRIVATE) } | flags::SYNTHETIC,
                is_ctor: true,
                decl: decl_of(t.name_range),
                erased_params: "()".into(),
            });
        }
        Some(out)
    }

    fn lib_members(&self, archive: ArchiveId, entry: u32) -> Option<Members> {
        let cf = self.classfile(archive, entry)?;
        let id = TypeId::Lib { archive, entry };
        let header = self.header(id);
        let mut class_scope: Vec<Arc<TypeVar>> = header
            .type_params
            .iter()
            .enumerate()
            .map(|(i, tp)| Arc::new(TypeVar { name: tp.name.clone(), owner: TvOwner::Class(id), index: i as u32 }))
            .collect();
        let inner_nonstatic = header.outer.is_some() && !header.is_static();
        if inner_nonstatic {
            let mut o = header.outer.map(|x| self.header(x));
            while let Some(oi) = o {
                for (i, tp) in oi.type_params.iter().enumerate() {
                    class_scope.push(Arc::new(TypeVar { name: tp.name.clone(), owner: TvOwner::Class(oi.id), index: i as u32 }));
                }
                if oi.is_static() {
                    break;
                }
                o = oi.outer.map(|x| self.header(x));
            }
        }
        let decl = DeclRef::Lib { archive, entry };
        let mut out = Members::default();
        for f in &cf.fields {
            if f.access & acc::SYNTHETIC != 0 {
                continue;
            }
            let sig = f.signature.as_deref().unwrap_or(&f.descriptor);
            let ty = signature::parse_field_type(sig).map(|t| self.sig_type(&t, &class_scope, archive)).unwrap_or(Type::Unknown);
            let mut fl = acc_flags(f.access);
            if f.deprecated {
                fl |= flags::DEPRECATED;
            }
            if f.access & acc::ENUM != 0 {
                fl |= flags::ENUM_CONSTANT;
            }
            out.fields.push(FieldInfo {
                name: f.name.as_str().into(),
                ty,
                flags: fl,
                decl,
                constant: f.constant.as_ref().map(|c| match c {
                    coffee_crab_classfile::classfile::Constant::Int(v) => v.to_string(),
                    coffee_crab_classfile::classfile::Constant::Long(v) => format!("{v}L"),
                    coffee_crab_classfile::classfile::Constant::Float(v) => format!("{v}f"),
                    coffee_crab_classfile::classfile::Constant::Double(v) => v.to_string(),
                    coffee_crab_classfile::classfile::Constant::String(s) => format!("{s:?}"),
                }),
            });
        }
        for m in &cf.methods {
            // javac bridges are synthetic; Kotlin emits non-synthetic bridges that javac sees
            if m.access & acc::SYNTHETIC != 0 || m.name == "<clinit>" {
                continue;
            }
            let is_ctor = m.name == "<init>";
            let mid = MethodId { owner: id, index: out.methods.len() as u32 };
            let Ok(desc) = signature::parse_method_sig(&m.descriptor) else { continue };
            let gsig = m.signature.as_deref().and_then(|s| signature::parse_method_sig(s).ok());
            let mut desc_params = desc.params.clone();
            if is_ctor && inner_nonstatic && !desc_params.is_empty() {
                desc_params.remove(0);
            }
            if is_ctor && header.kind == TypeKind::Enum && m.signature.is_none() && desc_params.len() >= 2 {
                desc_params.drain(..2);
            }
            let sig = match gsig {
                Some(g) if g.params.len() == desc_params.len() || !is_ctor => g,
                _ => signature::MethodSig { type_params: vec![], params: desc_params.clone(), ret: desc.ret.clone(), throws: vec![] },
            };
            let mut scope: Vec<Arc<TypeVar>> =
                sig.type_params.iter().enumerate().map(|(i, tp)| Arc::new(TypeVar { name: tp.name.as_ref().into(), owner: TvOwner::Method(mid), index: i as u32 })).collect();
            scope.extend(class_scope.iter().cloned());
            let type_params = sig
                .type_params
                .iter()
                .map(|tp| TypeParamInfo { name: tp.name.as_ref().into(), bounds: tp.bounds.iter().map(|b| self.sig_type(b, &scope, archive)).collect(), decl: None })
                .collect();
            let params: Vec<Type> = sig.params.iter().map(|p| self.sig_type(p, &scope, archive)).collect();
            let mut fl = acc_flags(m.access);
            if m.deprecated {
                fl |= flags::DEPRECATED;
            }
            if header.is_interface() && m.access & (acc::ABSTRACT | acc::STATIC | acc::PRIVATE) == 0 {
                fl |= flags::DEFAULT;
            }
            let erased = {
                let mut s = String::from("(");
                for p in &desc_params {
                    erased_sig(p, &mut s);
                }
                s.push(')');
                s
            };
            let throws = if sig.throws.is_empty() {
                m.exceptions.iter().map(|e| self.binary_type(e, archive)).collect()
            } else {
                sig.throws.iter().map(|t| self.sig_type(t, &scope, archive)).collect()
            };
            out.methods.push(MethodInfo {
                name: if is_ctor { header.name.clone() } else { m.name.as_str().into() },
                type_params,
                params,
                param_names: m.param_names.iter().map(|n| Name::from(n.as_str())).collect(),
                ret: if is_ctor { Type::Void } else { self.sig_type(&sig.ret, &scope, archive) },
                throws,
                flags: fl,
                is_ctor,
                decl,
                erased_params: erased.into(),
            });
        }
        Some(out)
    }

    /// `(Ljava/lang/String;I)` for the erased parameter types.
    pub fn erased_params(&self, params: &[Type]) -> SmolStr {
        self.erased_params_with(params, None)
    }

    /// Like `erased_params`, with the type parameters of the method being built (whose
    /// members are not available yet).
    pub fn erased_params_with(&self, params: &[Type], own: Option<(MethodId, &[TypeParamInfo])>) -> SmolStr {
        let mut s = String::from("(");
        for p in params {
            self.erased_descriptor_with(p, &mut s, own, 0);
        }
        s.push(')');
        s.into()
    }

    pub fn erased_descriptor(&self, t: &Type, out: &mut String) {
        self.erased_descriptor_with(t, out, None, 0)
    }

    fn erased_descriptor_with(&self, t: &Type, out: &mut String, own: Option<(MethodId, &[TypeParamInfo])>, depth: u8) {
        if depth > 8 {
            out.push_str("Ljava/lang/Object;");
            return;
        }
        if let (Type::Var(v), Some((mid, tps))) = (t, own) {
            if v.owner == TvOwner::Method(mid) {
                match tps.get(v.index as usize).and_then(|tp| tp.bounds.first()) {
                    Some(b) => self.erased_descriptor_with(b, out, own, depth + 1),
                    None => out.push_str("Ljava/lang/Object;"),
                }
                return;
            }
        }
        match t {
            Type::Prim(p) => out.push(p.descriptor() as char),
            Type::Void => out.push('V'),
            Type::Array(e) => {
                out.push('[');
                self.erased_descriptor_with(e, out, own, depth + 1);
            }
            Type::Class(c) => {
                out.push('L');
                out.push_str(&self.header(c.id).binary);
                out.push(';');
            }
            Type::Var(v) => {
                let b = self.var_bounds(v);
                match b.first() {
                    Some(first) => self.erased_descriptor_with(first, out, own, depth + 1),
                    None => out.push_str("Ljava/lang/Object;"),
                }
            }
            Type::Intersection(ts) => match ts.first() {
                Some(f) => self.erased_descriptor_with(f, out, own, depth + 1),
                None => out.push_str("Ljava/lang/Object;"),
            },
            Type::Unresolved(n) => {
                out.push('L');
                out.push_str(&n.replace('.', "/"));
                out.push(';');
            }
            _ => out.push_str("Ljava/lang/Object;"),
        }
    }

    /// Declared bounds of a type variable.
    pub fn var_bounds(&self, v: &TypeVar) -> Vec<Type> {
        match v.owner {
            TvOwner::Class(c) => self.header(c).type_params.get(v.index as usize).map(|t| t.bounds.clone()).unwrap_or_default(),
            TvOwner::Method(m) => self
                .members(m.owner)
                .methods
                .get(m.index as usize)
                .and_then(|mm| mm.type_params.get(v.index as usize))
                .map(|t| t.bounds.clone())
                .unwrap_or_default(),
            _ => vec![],
        }
    }

    /// Member type `name` of `id`, declared or inherited.
    pub fn member_type(&self, id: TypeId, name: &str) -> Option<TypeId> {
        let mut seen = FxHashSet::default();
        self.member_type_rec(id, name, &mut seen)
    }

    fn member_type_rec(&self, id: TypeId, name: &str, seen: &mut FxHashSet<TypeId>) -> Option<TypeId> {
        if !seen.insert(id) {
            return None;
        }
        let h = self.header(id);
        if let Some((_, t)) = h.member_types.iter().find(|(n, _)| n == name) {
            return Some(*t);
        }
        for s in h.supertypes() {
            if let Some(c) = s.class_id() {
                if let Some(t) = self.member_type_rec(c, name, seen) {
                    return Some(t);
                }
            }
        }
        None
    }

    // ------------------------------------------------------------------ name resolution

    /// Looks up a simple type name in a source context (JLS 6.4 / 6.5.5.1).
    pub fn lookup_type_name(&self, ctx: &Ctx, name: &str) -> Option<TypeName> {
        if let Some(v) = ctx.method_tparams.iter().find(|v| v.name == name) {
            return Some(TypeName::Var(v.clone()));
        }
        if let Some((_, t)) = ctx.local_types.iter().find(|(n, _)| n == name) {
            return Some(TypeName::Class(*t));
        }
        let s = &ctx.summary;
        let mut cur = ctx.enclosing;
        while let Some(i) = cur {
            let t = &s.types[i as usize];
            let tid = TypeId::Source { file: ctx.file, idx: i };
            if let Some(pos) = t.type_params.iter().position(|tp| tp.name == name) {
                return Some(TypeName::Var(Arc::new(TypeVar { name: name.into(), owner: TvOwner::Class(tid), index: pos as u32 })));
            }
            if !t.anonymous && t.name == name {
                return Some(TypeName::Class(tid));
            }
            if let Some(m) = self.member_type(tid, name) {
                return Some(TypeName::Class(m));
            }
            // local classes declared in the same enclosing class are visible in its bodies
            if let Some((li, _)) = s.types.iter().enumerate().find(|(_, lt)| lt.local && !lt.anonymous && lt.outer == Some(i) && lt.name == name) {
                return Some(TypeName::Class(TypeId::Source { file: ctx.file, idx: li as u32 }));
            }
            cur = t.outer;
        }
        let vis = self.db.visibility(ctx.ss);
        // top-level types of this file
        for (i, t) in s.top_level() {
            if t.name == name {
                return Some(TypeName::Class(TypeId::Source { file: ctx.file, idx: i }));
            }
        }
        // single-type imports
        for imp in &s.imports {
            if imp.wildcard || imp.is_module {
                continue;
            }
            let last = imp.path.rsplit('.').next().unwrap_or("");
            if last != name {
                continue;
            }
            if !imp.is_static {
                if let Some(t) = self.resolve_fqn(&imp.path, vis) {
                    return Some(TypeName::Class(t));
                }
            } else if let Some(owner) = imp.path.rfind('.').and_then(|p| self.resolve_fqn(&imp.path[..p], vis)) {
                if let Some(t) = self.member_type(owner, name) {
                    return Some(TypeName::Class(t));
                }
            }
        }
        // same package
        if let Some(t) = self.find_type_in_package(&s.package, name, vis) {
            return Some(TypeName::Class(t));
        }
        // on-demand imports
        for imp in &s.imports {
            if !imp.wildcard {
                continue;
            }
            if imp.is_static {
                if let Some(owner) = self.resolve_fqn(&imp.path, vis) {
                    if let Some(t) = self.member_type(owner, name) {
                        return Some(TypeName::Class(t));
                    }
                }
                continue;
            }
            if let Some(t) = self.find_type_in_package(&imp.path, name, vis) {
                return Some(TypeName::Class(t));
            }
            if let Some(owner) = self.find_source_type(&imp.path, vis) {
                if let Some(t) = self.member_type(owner, name) {
                    return Some(TypeName::Class(t));
                }
            }
        }
        if let Some(t) = self.find_type_in_package("java.lang", name, vis) {
            return Some(TypeName::Class(t));
        }
        // `import module m;` (Java 25): approximate with the JDK's exported packages
        if s.imports.iter().any(|i| i.is_module) {
            if let Some(a) = self.db.libs.jdk_archive {
                let arch = self.db.libs.archive(a);
                let suffix = format!("/{name}");
                if let Some((k, e)) = arch.classes.iter().find(|(k, _)| k.ends_with(&suffix) && !k[..k.len() - suffix.len()].contains('$')) {
                    let _ = k;
                    return Some(TypeName::Class(TypeId::Lib { archive: a, entry: *e }));
                }
            }
        }
        None
    }

    /// Resolves the type named by `segments[..=upto]` (member types after the first class).
    pub fn resolve_type_segments(&self, ctx: &Ctx, segs: &[&str]) -> Option<TypeName> {
        let vis = self.db.visibility(ctx.ss);
        if segs.is_empty() {
            return None;
        }
        if let Some(first) = self.lookup_type_name(ctx, segs[0]) {
            if segs.len() == 1 {
                return Some(first);
            }
            if let TypeName::Class(mut cur) = first {
                let mut ok = true;
                for s in &segs[1..] {
                    match self.member_type(cur, s) {
                        Some(t) => cur = t,
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    return Some(TypeName::Class(cur));
                }
            }
        }
        // package-qualified
        for k in 1..segs.len() {
            let pkg = segs[..k].join(".");
            if let Some(mut cur) = self.find_type_in_package(&pkg, segs[k], vis) {
                let mut ok = true;
                for s in &segs[k + 1..] {
                    match self.member_type(cur, s) {
                        Some(t) => cur = t,
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    return Some(TypeName::Class(cur));
                }
            }
        }
        None
    }

    pub fn resolve_type(&self, ctx: &Ctx, ts: &TypeSyntax) -> Type {
        match ts {
            TypeSyntax::Prim(p) => Type::Prim(*p),
            TypeSyntax::Void => Type::Void,
            TypeSyntax::Error => Type::Unknown,
            TypeSyntax::Array(e, d) => Type::array_of(self.resolve_type(ctx, e), *d),
            TypeSyntax::Named { segments, .. } => {
                let names: Vec<&str> = segments.iter().map(|s| s.0.as_str()).collect();
                match self.resolve_type_segments(ctx, &names) {
                    Some(TypeName::Var(v)) => Type::Var(v),
                    Some(TypeName::Class(id)) => {
                        let args: Vec<Type> = segments.last().map(|s| s.1.iter().map(|a| self.resolve_arg(ctx, a)).collect()).unwrap_or_default();
                        // generic outer type, e.g. `Outer<String>.Inner`
                        let outer = if segments.len() > 1 && !segments[segments.len() - 2].1.is_empty() {
                            let h = self.header(id);
                            h.outer.map(|o| {
                                let oargs = segments[segments.len() - 2].1.iter().map(|a| self.resolve_arg(ctx, a)).collect();
                                Type::Class(Arc::new(ClassType { id: o, args: oargs, outer: None }))
                            })
                        } else {
                            None
                        };
                        Type::Class(Arc::new(ClassType { id, args, outer }))
                    }
                    None => Type::Unresolved(names.join(".").into()),
                }
            }
        }
    }

    fn resolve_arg(&self, ctx: &Ctx, a: &TypeArgSyntax) -> Type {
        match a {
            TypeArgSyntax::Type(t) => self.resolve_type(ctx, t),
            TypeArgSyntax::Wildcard => Type::Wildcard(None),
            TypeArgSyntax::Extends(t) => Type::Wildcard(Some((true, Arc::new(self.resolve_type(ctx, t))))),
            TypeArgSyntax::Super(t) => Type::Wildcard(Some((false, Arc::new(self.resolve_type(ctx, t))))),
        }
    }

    /// Context at an offset in a parsed file: enclosing type, method type parameters and
    /// local classes.
    pub fn ctx_at(&self, pf: &ParsedFile, offset: u32) -> Ctx {
        let summary = pf.summary.clone();
        let enclosing = summary.type_at(offset);
        let mut ctx = Ctx { file: pf.file, ss: self.db.file_source_set(pf.file), summary, enclosing, method_tparams: vec![], local_types: vec![] };
        let root = pf.tree.root_node();
        let Some(mut n) = root.named_descendant_for_byte_range(offset as usize, offset as usize) else { return ctx };
        // walk up to collect method type parameters of all enclosing methods (including
        // methods enclosing local and anonymous classes)
        loop {
            if matches!(n.kind(), "method_declaration" | "constructor_declaration") {
                if let Some(tp) = n.child_by_field_name("type_parameters") {
                    if let Some(owner_idx) = ctx.summary.type_at(n.start_byte() as u32) {
                        let owner = TypeId::Source { file: pf.file, idx: owner_idx };
                        let range = TextRange::of(n);
                        if let Some(mi) = ctx.summary.types[owner_idx as usize].methods.iter().position(|m| m.range == range) {
                            let mid = MethodId { owner, index: mi as u32 };
                            for (i, p) in crate::summary::type_params(Some(tp), &pf.text).into_iter().enumerate() {
                                ctx.method_tparams.push(Arc::new(TypeVar { name: p.name, owner: TvOwner::Method(mid), index: i as u32 }));
                            }
                        }
                    }
                }
            }
            match n.parent() {
                Some(p) => n = p,
                None => break,
            }
        }
        ctx
    }
}

fn acc_flags(a: u16) -> u32 {
    let mut f = 0;
    if a & acc::PUBLIC != 0 {
        f |= flags::PUBLIC;
    }
    if a & acc::PRIVATE != 0 {
        f |= flags::PRIVATE;
    }
    if a & acc::PROTECTED != 0 {
        f |= flags::PROTECTED;
    }
    if a & acc::STATIC != 0 {
        f |= flags::STATIC;
    }
    if a & acc::FINAL != 0 {
        f |= flags::FINAL;
    }
    if a & acc::ABSTRACT != 0 {
        f |= flags::ABSTRACT;
    }
    if a & acc::VARARGS != 0 {
        f |= flags::VARARGS;
    }
    if a & acc::SYNTHETIC != 0 {
        f |= flags::SYNTHETIC;
    }
    f
}

fn erased_sig(t: &SigType, out: &mut String) {
    match t {
        SigType::Prim(c) => out.push(*c as char),
        SigType::Array(e) => {
            out.push('[');
            erased_sig(e, out);
        }
        SigType::Class(c) => {
            out.push('L');
            out.push_str(&c.name);
            out.push(';');
        }
        SigType::TypeVar(_) => out.push_str("Ljava/lang/Object;"),
    }
}

/// The type syntax denoted by a `type_identifier` node: walks up scoped type identifiers
/// while the node is their last segment. Returns the node whose text is the type.
pub fn type_node_for_identifier(n: Node) -> Node {
    let mut cur = n;
    while let Some(p) = cur.parent() {
        match p.kind() {
            "scoped_type_identifier" => {
                let mut c = p.walk();
                let last = p.named_children(&mut c).filter(|x| !matches!(x.kind(), "annotation" | "marker_annotation")).last();
                if last.is_some_and(|l| l.id() == cur.id()) {
                    cur = p;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    cur
}
