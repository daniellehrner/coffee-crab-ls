//! Resolved symbols and their stable keys.

use crate::db::{FileId, TypeId};
use crate::sema::Sema;
use crate::types::{FieldId, MethodId, TvOwner};
use coffee_crab_syntax::TextRange;
use smol_str::SmolStr;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Symbol {
    Type(TypeId),
    Method(MethodId),
    Field(FieldId),
    /// Local variable, parameter, pattern binding, lambda parameter.
    Local { file: FileId, name: SmolStr, decl: TextRange },
    TypeParam { owner: TvOwner, index: u32, name: SmolStr },
    Package(SmolStr),
}

impl Symbol {
    /// Key shared with the javac oracle (`CoffeeCrabWorker.key`).
    pub fn key(&self, sema: &Sema) -> String {
        match self {
            Symbol::Type(t) => format!("C:{}", sema.header(*t).binary),
            Symbol::Method(m) => {
                let members = sema.members(m.owner);
                let h = sema.header(m.owner);
                match members.methods.get(m.index as usize) {
                    Some(mi) => format!("M:{}#{}{}", h.binary, if mi.is_ctor { "<init>" } else { mi.name.as_str() }, mi.erased_params),
                    None => format!("M:{}#?", h.binary),
                }
            }
            Symbol::Field(f) => {
                let members = sema.members(f.owner);
                let h = sema.header(f.owner);
                format!("F:{}#{}", h.binary, members.fields.get(f.index as usize).map(|x| x.name.as_str()).unwrap_or("?"))
            }
            Symbol::Local { name, decl, .. } => format!("V:{name}@{}", decl.start),
            Symbol::TypeParam { name, .. } => format!("T:{name}"),
            Symbol::Package(p) => format!("P:{p}"),
        }
    }
}
