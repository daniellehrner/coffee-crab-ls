//! Index and semantic analysis.

pub mod body;
pub mod cache;
pub mod check;
pub mod db;
pub mod sema;
pub mod summary;
pub mod symbol;
pub mod typeops;
pub mod types;

pub use db::{Db, FileId, TypeId};
