//! Traits for an **Arkiv-compatible state model**. no-std compatible

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod constants;
pub mod entity;
pub mod entity_records;
pub mod execution;
pub mod gas;
pub mod primitives;
pub mod purge;
pub mod query;
pub mod statemanager;
pub mod store;

pub use constants::*;
pub use entity::*;
pub use execution::*;
pub use gas::*;
pub use primitives::*;
pub use query::*;
pub use statemanager::*;

// `store` is deliberately NOT glob re-exported: it names a `Query` of its own,
// which is the store's wire shape and not the Arkiv query AST in `query`. Reach
// it as `arkiv_interfaces::store::*`.
