//! How a chain removes expired entities: its genesis file's `config.arkiv.purge`.

use crate::entity::annotations;
use crate::primitives::{EntityAddress, Gas};
use crate::store::{CompareOp, Filter, Predicate, Test, TypeId};

/// The purge every block runs, set in the chain's genesis file. Every node has
/// to run the same one, so it never changes while the chain runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurgeStrategy {
    /// Removes expired entities in creation order; the in-memory store goes by
    /// key. Only for tests: it can read every expired entity stored.
    CreationOrder {
        /// The most work per block, in [`purge_cost`](crate::gas::purge_cost)
        /// units, not block gas. An entity that costs more stops the purge
        /// there until something else removes it.
        work_limit: Gas,
    },
}

/// What one block's purge step did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PurgeReport {
    /// How many entities it removed.
    pub removed: u64,
    /// What removing them cost, in the unit of [`purge_cost`](crate::gas::purge_cost).
    pub work: Gas,
    /// The most work it was allowed.
    pub work_limit: Gas,
    /// The first entity that did not fit what was left of the work limit.
    /// `None` when the strategy's entities ran out first.
    pub stopped_at: Option<EntityAddress>,
}

/// The cell holding an entity's expiry block.
pub const EXPIRES_AT: &str = match core::str::from_utf8(annotations::EXPIRES_AT) {
    Ok(name) => name,
    Err(_) => panic!("annotation names are ASCII"),
};

/// Entities whose expiry block is at most `height`.
pub fn expired_filter(height: u64) -> Filter {
    Filter::Predicate(Predicate {
        cell: EXPIRES_AT.into(),
        // U64, as `entity_records` stores it: a predicate of another type
        // matches nothing.
        test: Test::Compare {
            op: CompareOp::Lte,
            type_id: TypeId::U64,
            value: height.to_be_bytes().to_vec(),
        },
    })
}
