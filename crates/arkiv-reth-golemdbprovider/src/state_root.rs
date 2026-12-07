//! The state root the header carries is GolemDB's, not an MPT root.
//!
//! GolemDB computes its own commitment when a branch seals, so Arkiv has a root
//! already and has no account trie to walk for a second one. This is the
//! validation half of putting that root in the header; the build half is the
//! resolver in `arkiv-reth-payload-builder`.
//!
//! # Why it is a strategy and not a provider method
//!
//! `StateRootProvider::state_root` is handed a `HashedPostState` and asked to
//! compute — the wrong shape, because our root does not come from the post
//! state. `StateRootStrategy` is the seam that runs *after* execution, which is
//! when a seal exists. It is installed once per node through
//! `BasicEngineValidator::with_state_root_strategy`.
//!
//! # What it depends on
//!
//! That GolemDB's root is **stable across re-execution of the same block**. The
//! builder seals one branch and validation re-executes the same block on
//! another; the header only survives if both branches seal to the same root.
//! Nothing here can check that, and it is the one property in the whole
//! migration that Arkiv has not been able to verify locally — see #145.

use std::sync::Arc;

use alloy_consensus::{BlockHeader, Transaction};
use alloy_primitives::B256;
use arkiv_reth_statemanager::{BlockSeals, ExecutionKey};
use reth_engine_tree::tree::state_root_strategy::{
    LazyHashedPostState, PreparedStateRootJob, StateRootJob, StateRootJobContext,
    StateRootJobOutcome, StateRootStrategy,
};
use reth_evm::ConfigureEvm;
use reth_primitives_traits::{NodePrimitives, RecoveredBlock};
use reth_provider::{BlockExecutionOutput, ProviderResult};
use reth_storage_errors::provider::ProviderError;
use reth_trie::updates::TrieUpdates;

/// Answers engine validation with the root GolemDB sealed.
#[derive(Debug)]
pub struct ArkivStateRootStrategy {
    seals: Arc<BlockSeals>,
}

impl ArkivStateRootStrategy {
    /// Read roots out of `seals`, which the executor writes as it seals.
    pub const fn new(seals: Arc<BlockSeals>) -> Self {
        Self { seals }
    }
}

impl<N, P, Evm> StateRootStrategy<N, P, Evm> for ArkivStateRootStrategy
where
    N: NodePrimitives,
    Evm: ConfigureEvm<Primitives = N>,
{
    fn prepare(
        &self,
        _ctx: StateRootJobContext<'_, N, P, Evm>,
    ) -> ProviderResult<PreparedStateRootJob<N>> {
        // No streaming capabilities attached: nothing here watches execution.
        // The root exists once the branch seals, which is after execution, so
        // `finish` is the only hook this needs.
        Ok(PreparedStateRootJob::new(
            Box::new(ArkivStateRootJob {
                seals: self.seals.clone(),
            }),
            None,
        ))
    }
}

#[derive(Debug)]
struct ArkivStateRootJob {
    seals: Arc<BlockSeals>,
}

impl<N: NodePrimitives> StateRootJob<N> for ArkivStateRootJob {
    fn name(&self) -> &'static str {
        "arkiv-golemdb"
    }

    fn finish(
        &mut self,
        block: &RecoveredBlock<N::Block>,
        _output: Arc<BlockExecutionOutput<N::Receipt>>,
        _hashed_state: &LazyHashedPostState,
    ) -> ProviderResult<StateRootJobOutcome> {
        let key = ExecutionKey::new(
            block.header().number(),
            block
                .transactions_recovered()
                .map(|tx| (tx.signer().into_array(), tx.nonce()))
                .collect(),
        );

        // Every block this node validates seals, empty ones included, so a
        // missing seal is a fault on this node, not in the block: an error,
        // which leaves the block unjudged, never the header's own root, which
        // would accept any root. A seal that disagrees with the header fails
        // reth's own root check a moment later.
        let state_root = self.seals.root_of(&key).map(B256::from).ok_or_else(|| {
            ProviderError::other(std::io::Error::other(format!(
                "block {} ({}) has no Arkiv seal, so its state root cannot be checked",
                block.header().number(),
                block.hash(),
            )))
        })?;

        // No trie updates, ever: Arkiv maintains no account trie, which is the
        // deliberate trade recorded in #145 -- `eth_getProof` cannot be served
        // from stored trie nodes that do not exist.
        Ok(StateRootJobOutcome::new(
            state_root,
            Arc::new(TrieUpdates::default()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_ethereum_primitives::{Block, EthPrimitives, Receipt};
    use reth_trie::HashedPostState;

    /// A block whose execution left no seal is an error, never accepted with
    /// whatever root its header carries.
    #[test]
    fn a_block_without_a_seal_is_not_given_its_headers_root() {
        let mut block = Block::default();
        block.header.number = 1;
        block.header.state_root = B256::repeat_byte(0x11);
        let block = RecoveredBlock::new_unhashed(block, vec![]);
        let output = Arc::new(BlockExecutionOutput::<Receipt> {
            result: Default::default(),
            state: Default::default(),
        });
        let hashed = LazyHashedPostState::ready(Arc::new(HashedPostState::default()));
        let mut job = ArkivStateRootJob {
            seals: Arc::new(BlockSeals::default()),
        };

        let outcome = StateRootJob::<EthPrimitives>::finish(&mut job, &block, output, &hashed);

        assert!(outcome.is_err(), "accepted without a seal");
    }
}
