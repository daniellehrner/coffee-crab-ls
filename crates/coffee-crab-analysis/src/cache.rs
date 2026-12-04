//! Semantic caches, invalidated by API revision.

use crate::db::{ArchiveId, FileId, TypeId};
use crate::types::{ClassInfo, Members};
use dashmap::DashMap;
use coffee_crab_classfile::ClassFile;
use std::sync::Arc;

#[derive(Default)]
pub struct Caches {
    pub headers: DashMap<TypeId, Arc<ClassInfo>>,
    pub members: DashMap<TypeId, Arc<Members>>,
    pub classfiles: DashMap<(ArchiveId, u32), Arc<ClassFile>>,
}

impl Caches {
    /// Drops everything derived from source files (library entries never change).
    pub fn clear(&self) {
        self.headers.retain(|k, _| matches!(k, TypeId::Lib { .. }));
        self.members.retain(|k, _| matches!(k, TypeId::Lib { .. }));
    }

    pub fn invalidate_file(&self, file: FileId) {
        let f = |k: &TypeId| matches!(k, TypeId::Source { file: ff, .. } if *ff == file);
        self.headers.retain(|k, _| !f(k));
        self.members.retain(|k, _| !f(k));
    }
}
