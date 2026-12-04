//! How a chain removes expired entities: its genesis file's `config.arkiv.purge`.

use crate::primitives::Gas;

/// The purge every block runs, set in the chain's genesis file. Every node has
/// to run the same one, so it never changes while the chain runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurgeStrategy {
    /// Removes expired entities in the parent state's order: on GolemDB, oldest
    /// created first. Only for tests: it can read every expired entity stored.
    Basic {
        /// The most work per block, in [`purge_cost`](crate::gas::purge_cost)
        /// units, not block gas. An entity that costs more stops the purge
        /// there until something else removes it.
        work_limit: Gas,
    },
}
