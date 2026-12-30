//! Arkiv's persistence service: the engine's blocks, committed to the store.
//!
//! reth's engine keeps recent blocks in memory and hands them to a persistence
//! service once it considers them settled. The stock service writes them into
//! reth's own database. This one commits them to the Arkiv Store instead, and
//! reth's service does not run — see
//! `EngineProviderBuilder::engine_persistence`.
//!
//! # It acknowledges; it does not write
//!
//! Arkiv's commit *is* the durable write. State and the block's rows go into
//! the store together, in one commit, at canonicalisation -- which is also
//! when they have to happen, because the next block is built on the committed
//! state of this one.
//!
//! So this service writes nothing. It answers reth's question -- how far is
//! the chain durable? -- from the store's own head, which is the only record
//! there is. That is what makes it one record: reth keeps no second copy to
//! fall out of step with.
//!
//! The answer has to be honest. Telling reth a block is persisted is what
//! lets it drop that block from memory, so this reports the store's head
//! rather than the height it was asked about. A block the store has not
//! committed is simply not acknowledged, and reth holds on to it.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use alloy_eips::BlockNumHash;
use reth_engine_tree::persistence::{PersistenceAction, PersistenceHandle, PersistenceResult};
use reth_ethereum::EthPrimitives;
use tracing::{debug, error};

use crate::host::{BlockSeals, HostStore};

/// Start the service and return the handle the engine sends through.
///
/// The thread lives as long as the channel: when the engine drops its handle,
/// `recv` ends and the loop returns.
pub fn spawn(store: HostStore, seals: Arc<BlockSeals>) -> PersistenceHandle<EthPrimitives> {
    let commits = seals.commits();
    let (sender, receiver) = channel();
    std::thread::Builder::new()
        .name("arkiv-persistence".to_owned())
        .spawn(move || run(&store, commits, &receiver))
        .expect("spawn the arkiv persistence thread");
    PersistenceHandle::new(sender)
}

fn run(store: &HostStore, commits: crate::BlockCommits, receiver: &Receiver<PersistenceAction>) {
    while let Ok(action) = receiver.recv() {
        match action {
            PersistenceAction::SaveBlocks(input, reply) => {
                let asked = input.last_block();
                match durable(store, commits) {
                    Ok(durable) => {
                        // The reply is permission to forget, so it is capped
                        // at what reth asked about. The store commits a block
                        // as it is canonicalised and so runs ahead of the
                        // question; answering with the store's own head would
                        // release the blocks reth is still standing on --
                        // including the canonical head, whose parent the next
                        // payload needs.
                        let acked = if durable.number < asked.number {
                            // Behind what reth hoped for. Reporting the lower
                            // number is what keeps the uncommitted blocks in
                            // its memory rather than dropped as settled.
                            debug!(
                                target: "arkiv-reth",
                                asked = asked.number,
                                durable = durable.number,
                                "the store has not committed this far yet",
                            );
                            durable
                        } else {
                            asked
                        };
                        let _ = reply.send(PersistenceResult {
                            last_block: acked,
                            last_state_trie_block: acked,
                            commit_duration: None,
                        });
                    }
                    Err(error) => {
                        error!(
                            target: "arkiv-reth",
                            %error,
                            "cannot tell how far the arkiv store is committed",
                        );
                        let _ = reply.send(PersistenceResult {
                            last_block: BlockNumHash::default(),
                            last_state_trie_block: BlockNumHash::default(),
                            commit_duration: None,
                        });
                    }
                }
            }
            PersistenceAction::RemoveBlocksAbove(height, reply) => {
                // Arkiv commits only blocks that cannot be reorged, so nothing
                // should ever ask for one back, and the store cannot rewind.
                // Answered with where the store actually stands, which is the
                // truthful reply whether or not reth likes it.
                error!(
                    target: "arkiv-reth",
                    height,
                    "asked to remove committed blocks; the arkiv store cannot rewind",
                );
                if let Ok(durable) = durable(store, commits) {
                    let _ = reply.send(PersistenceResult {
                        last_block: durable,
                        last_state_trie_block: durable,
                        commit_duration: None,
                    });
                }
            }
            // Forkchoice markers, not block data. The store derives both from
            // its own head, so there is nothing to record.
            PersistenceAction::SaveFinalizedBlock(_) | PersistenceAction::SaveSafeBlock(_) => {}
        }
    }
    debug!(target: "arkiv-reth", "arkiv persistence service stopped");
}

/// How far the store is committed: the block its head commit holds.
///
fn durable(store: &HostStore, commits: crate::BlockCommits) -> eyre::Result<BlockNumHash> {
    let header = commits.head_header(store)?;
    Ok(BlockNumHash::new(header.number, header.hash_slow()))
}
