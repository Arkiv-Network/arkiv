//! [`HostStateView`] — the reth host's `StateView`, on GolemDB.
//!
//! Every lane is GolemDB's: entities, the entity-minting nonces, and — since
//! the accounts cutover — balances and transaction nonces too. All of it goes
//! through [`GolemStateView`].
//!
//! # Why the `EvmState` diff is still here
//!
//! Account writes are *mirrored* into the [`EvmState`](crate::WriteOverlay)
//! diff reth's block executor commits. The diff is no longer where the values
//! live — reads never consult it — but reth executes a block's transactions
//! over a revm `State` that caches every account it loads. Without the diff,
//! the second transaction from a sender would see the first one's nonce and
//! balance unchanged, because nothing told reth's cache they moved.
//!
//! So the mirror is write-only, and it stays until reth stops running the
//! block loop over a cache of its own. The state root does not retire it.

use core::cell::RefCell;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use alloy_primitives::B256;
use arkiv_golemdb_state::{GolemStateView, ViewError};
use arkiv_interfaces::primitives::{
    EntityAddress, EntityCreationNonce, UserAddress, UserBalance, UserNonce,
};
use arkiv_interfaces::purge::{PurgeReport, expired_filter};
use arkiv_interfaces::statemanager::{
    AccountBalancesStore, AccountNoncesStore, BlockRef, Commitment, EntityCreationNoncesStore,
    EntityDeletion, EntityStore, EntityUpdates, ReadMode, StateCommit, StateView, StoredEntity,
};
use arkiv_interfaces::store::{
    BranchId, Budget, CommitId, Metered, SealedCommit, Store, StoreError, StoreExt,
};
use reth_ethereum::evm::primitives::Database;
use reth_ethereum::evm::revm::state::EvmState;
use std::sync::{Condvar, Mutex};

use crate::WriteOverlay;
use crate::branch::OwnedBranch;
use std::sync::Arc;

use crate::accounts::{BalanceAccess, NonceAccess};
use crate::segments::SegmentWrite;

/// The erased store handle the host carries. `StoreExt` is object-safe, a trait
/// object implements its supertrait `Store`, and `Arc<T: Store>` is a `Store` —
/// so nothing downstream of here has to be generic over the store type.
/// A node reaches its store from several threads, so the handle is `Send +
/// Sync`. The real store is both.
pub type HostStore = Arc<dyn StoreExt + Send + Sync>;

/// What can go wrong in a [`HostStateView`], over the account backend's error `E`.
#[derive(Debug)]
pub enum HostError<E> {
    /// The GolemDB side refused.
    Store(ViewError),
    /// The account backend refused.
    Backend(E),
}

impl<E> From<ViewError> for HostError<E> {
    fn from(error: ViewError) -> Self {
        Self::Store(error)
    }
}

/// One view over Arkiv's state for one block: GolemDB throughout, with the
/// two account lanes mirrored into reth's `EvmState` diff on the way past.
#[derive(Debug)]
pub struct HostStateView<B> {
    golem: GolemStateView<HostStore>,
    // RefCell because the spec's reads are `&self` while the reth account
    // seams read with `&mut` (caches). Borrows never overlap: one per method.
    base: RefCell<B>,
}

impl<B> HostStateView<B> {
    pub fn new(golem: GolemStateView<HostStore>, base: B) -> Self {
        Self {
            golem,
            base: RefCell::new(base),
        }
    }

    pub fn into_base(self) -> B {
        self.base.into_inner()
    }

    /// The GolemDB half, for a host that needs the branch or the digest.
    pub const fn golem(&self) -> &GolemStateView<HostStore> {
        &self.golem
    }

    pub const fn golem_mut(&mut self) -> &mut GolemStateView<HostStore> {
        &mut self.golem
    }
}

// ── Arkiv's own state: straight through to GolemDB ──────────────────────────

impl<B, E> EntityStore for HostStateView<B>
where
    B: BalanceAccess<Error = E> + NonceAccess<Error = E>,
    E: core::fmt::Debug,
{
    type Error = HostError<E>;

    fn get_entity_with_meta(
        &self,
        address: EntityAddress,
        read: ReadMode,
    ) -> Result<Metered<Option<StoredEntity>>, Self::Error> {
        Ok(self.golem.get_entity_with_meta(address, read)?)
    }

    fn get_entity_system_fields(
        &self,
        address: EntityAddress,
        read: ReadMode,
    ) -> Result<Metered<Option<StoredEntity>>, Self::Error> {
        Ok(self.golem.get_entity_system_fields(address, read)?)
    }

    fn update_entity(&mut self, updates: EntityUpdates) -> Result<Metered<()>, Self::Error> {
        Ok(self.golem.update_entity(updates)?)
    }

    fn delete_entity(
        &mut self,
        address: EntityAddress,
        budget: Budget,
    ) -> Result<EntityDeletion, Self::Error> {
        Ok(self.golem.delete_entity(address, budget)?)
    }

    fn get_uncommitted_deltas(&self) -> Result<Vec<EntityUpdates>, Self::Error> {
        Ok(self.golem.get_uncommitted_deltas()?)
    }

    fn commit_store(&mut self) -> Result<Commitment, Self::Error> {
        Ok(EntityStore::commit_store(&mut self.golem)?)
    }
}

/// Minting nonces were system-account storage slots on the MPT host; here they
/// are the account record's `mnt` cell, so they move with the entities.
impl<B, E> EntityCreationNoncesStore for HostStateView<B>
where
    B: BalanceAccess<Error = E> + NonceAccess<Error = E>,
    E: core::fmt::Debug,
{
    type Error = HostError<E>;

    fn get_entity_creation_nonce(
        &self,
        owner: UserAddress,
        read: ReadMode,
    ) -> Result<Metered<EntityCreationNonce>, Self::Error> {
        Ok(self.golem.get_entity_creation_nonce(owner, read)?)
    }

    fn fetch_increment_entity_creation_nonce(
        &mut self,
        owner: UserAddress,
    ) -> Result<Metered<EntityCreationNonce>, Self::Error> {
        Ok(self.golem.fetch_increment_entity_creation_nonce(owner)?)
    }

    fn commit_store(&mut self) -> Result<Commitment, Self::Error> {
        Ok(EntityCreationNoncesStore::commit_store(&mut self.golem)?)
    }
}

// ── The two lanes Ethereum also reads: GolemDB, mirrored into reth's diff ───

impl<B, E> HostStateView<B>
where
    B: BalanceAccess<Error = E> + NonceAccess<Error = E>,
    E: core::fmt::Debug,
{
    /// Copy the account's current balance into reth's diff.
    ///
    /// Read back from GolemDB rather than recomputed here: the store decides
    /// what a write means — `fetch_sub_balance` saturates, `create` leaves an
    /// untouched cell absent — and a second opinion about that is how the two
    /// sides drift apart.
    fn mirror_balance(&mut self, account: UserAddress) -> Result<(), HostError<E>> {
        let balance = self.golem.get_balance(account, ReadMode::ViewWithOverlay)?;
        self.base
            .get_mut()
            .set_balance(
                account.into(),
                alloy_primitives::U256::from_be_bytes(balance.to_be_bytes()),
            )
            .map_err(HostError::Backend)
    }

    /// Copy the account's current nonce into reth's diff.
    fn mirror_nonce(&mut self, account: UserAddress) -> Result<(), HostError<E>> {
        let nonce = self
            .golem
            .get_acc_nonce(account, ReadMode::ViewWithOverlay)?;
        self.base
            .get_mut()
            .set_nonce(account.into(), nonce.get())
            .map_err(HostError::Backend)
    }
}

impl<B, E> AccountBalancesStore for HostStateView<B>
where
    B: BalanceAccess<Error = E> + NonceAccess<Error = E>,
    E: core::fmt::Debug,
{
    type Error = HostError<E>;

    fn get_balance(
        &self,
        account: UserAddress,
        read: ReadMode,
    ) -> Result<UserBalance, Self::Error> {
        Ok(self.golem.get_balance(account, read)?)
    }

    fn fetch_add_balance(
        &mut self,
        account: UserAddress,
        amount: UserBalance,
    ) -> Result<UserBalance, Self::Error> {
        let before = self.golem.fetch_add_balance(account, amount)?;
        self.mirror_balance(account)?;
        Ok(before)
    }

    fn fetch_sub_balance(
        &mut self,
        account: UserAddress,
        amount: UserBalance,
    ) -> Result<UserBalance, Self::Error> {
        let before = self.golem.fetch_sub_balance(account, amount)?;
        self.mirror_balance(account)?;
        Ok(before)
    }

    fn compare_set_balance(
        &mut self,
        account: UserAddress,
        current: UserBalance,
        new: UserBalance,
    ) -> Result<bool, Self::Error> {
        if !self.golem.compare_set_balance(account, current, new)? {
            return Ok(false);
        }
        self.mirror_balance(account)?;
        Ok(true)
    }

    fn set_balance(
        &mut self,
        account: UserAddress,
        balance: UserBalance,
    ) -> Result<(), Self::Error> {
        self.golem.set_balance(account, balance)?;
        self.mirror_balance(account)
    }

    fn commit_store(&mut self) -> Result<Commitment, Self::Error> {
        Ok(AccountBalancesStore::commit_store(&mut self.golem)?)
    }
}

impl<B, E> AccountNoncesStore for HostStateView<B>
where
    B: BalanceAccess<Error = E> + NonceAccess<Error = E>,
    E: core::fmt::Debug,
{
    type Error = HostError<E>;

    fn get_acc_nonce(
        &self,
        account: UserAddress,
        read: ReadMode,
    ) -> Result<UserNonce, Self::Error> {
        Ok(self.golem.get_acc_nonce(account, read)?)
    }

    fn fetch_increment_acc_nonce(
        &mut self,
        account: UserAddress,
    ) -> Result<UserNonce, Self::Error> {
        let before = self.golem.fetch_increment_acc_nonce(account)?;
        self.mirror_nonce(account)?;
        Ok(before)
    }

    fn commit_store(&mut self) -> Result<Commitment, Self::Error> {
        Ok(AccountNoncesStore::commit_store(&mut self.golem)?)
    }
}

impl<B, E> StateView for HostStateView<B>
where
    B: BalanceAccess<Error = E> + NonceAccess<Error = E>,
    E: core::fmt::Debug,
{
    type Error = HostError<E>;

    fn base(&self) -> BlockRef {
        self.golem.base()
    }

    /// The frame covers what GolemDB holds. The account mirror is not rolled
    /// back with it, which is why account writes stay outside the frame.
    fn begin_frame(&mut self) -> Result<(), <Self as StateView>::Error> {
        Ok(self.golem.begin_frame()?)
    }

    fn merge_frame(&mut self) -> Result<(), <Self as StateView>::Error> {
        Ok(self.golem.merge_frame()?)
    }

    fn discard_frame(&mut self) -> Result<(), <Self as StateView>::Error> {
        Ok(self.golem.discard_frame()?)
    }

    fn graduate(self, block: BlockRef) -> Result<StateCommit, <Self as StateView>::Error> {
        Ok(self.golem.graduate(block)?)
    }
}

/// Open a view over `branch` for one transaction, plus the revm overlay for
/// the two account lanes.
///
/// The branch belongs to the *block*, not the transaction: reth executes a
/// block's transactions in order and each must see the last one's writes, so
/// they share one branch and the frames inside it separate them.
///
/// The base is always head, whatever block `parent` names. A simulation
/// against an older block — `eth_call` with a block number — runs against head
/// too: writes only ever extend the tip, and a branch over an older commit
/// could never be adopted. Reading the past is a commit-targeted read, which
/// takes no branch at all.
pub fn host_manager<'a, DB: Database>(
    store: &HostStore,
    branch: BranchId,
    db: &'a mut DB,
    parent: BlockRef,
) -> Result<HostStateView<WriteOverlay<'a, DB>>, ViewError> {
    let origin = store.head();
    let golem = GolemStateView::new(store.clone(), branch, origin, parent);
    Ok(HostStateView::new(golem, WriteOverlay::new(db)))
}

impl<'a, DB: Database> HostStateView<WriteOverlay<'a, DB>> {
    /// End one transaction: hand back the account diff for reth, leaving the
    /// block's branch open for the next transaction.
    ///
    /// Nothing is committed here. A transaction is not a commit — the block
    /// is — and reth executes every block at least twice (once to build the
    /// payload, once to validate it). Committing mid-execution would make the
    /// second pass read state the first had already advanced, which is a
    /// receipt-root mismatch and a stalled chain.
    pub fn finish(self) -> Result<EvmState, ViewError> {
        Ok(self.into_base().into_state())
    }
}

/// Why [`BlockSeals::wait_for_commit`] has no commit to return.
#[derive(Debug)]
pub enum CommitWaitError {
    /// The store failed the lookup.
    Store(StoreError),
    /// The block is not in the store, and no adoption of it is on the way.
    NotComing([u8; 32]),
}

impl core::fmt::Display for CommitWaitError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Store(error) => write!(f, "read block by hash: {error:?}"),
            Self::NotComing(hash) => write!(
                f,
                "block {} is not in the Arkiv store and no adoption of it is on the way",
                alloy_primitives::B256::from(*hash)
            ),
        }
    }
}

impl std::error::Error for CommitWaitError {}

/// Which execution a seal belongs to.
///
/// Height alone does not identify one. reth builds a block and validates it,
/// and `BasicPayloadJob::resolve_kind` races a second build against an
/// unfinished one, so several executions at one height can be in flight at
/// once — on different threads. Their *contents* are what tell them apart.
///
/// A transaction is named by `(signer, nonce)`, not by hash: an `Evm` is handed
/// a `TxEnv`, which carries both of those but not the hash of the envelope they
/// came from. It is no weaker an identity, since a block cannot hold two
/// transactions with the same signer and nonce.
///
/// No parent hash. `BlockEnv` does not carry one, and it would add nothing:
/// a branch is always opened over head, and Arkiv never reorgs, so one height
/// has one parent.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExecutionKey {
    /// The block being executed.
    pub height: u64,
    /// `(signer, nonce)` of each transaction executed, in order.
    pub transactions: Vec<(UserAddress, u64)>,
}

impl ExecutionKey {
    /// The key for a block at `height` that executed `transactions`.
    pub const fn new(height: u64, transactions: Vec<(UserAddress, u64)>) -> Self {
        Self {
            height,
            transactions,
        }
    }
}

/// The sealed candidates for each block height.
///
/// reth executes a block to build it and again to validate it, and may build
/// several candidates at one height. Each execution seals its branch — roots
/// computed, nothing written — and parks it here. When a block becomes
/// canonical its seal commits and the rest are discarded, which is exactly the
/// spec's "whichever is adopted commits and the rest leave no trace".
///
/// Seals are also indexed by [`ExecutionKey`], so the payload builder can ask
/// for the root of *its own* execution rather than the newest one at its
/// height. That index is what makes the built header's state root answerable
/// while two builds race.
#[derive(Debug, Default)]
pub struct BlockSeals {
    commits: crate::BlockCommits,
    pending: Mutex<BTreeMap<u64, Vec<Candidate>>>,
    by_execution: Mutex<BTreeMap<ExecutionKey, SealedCommit>>,
    /// The last canonical block adoption finished with, committed or not.
    finished: Mutex<Option<[u8; 32]>>,
    /// Signalled each time `finished` moves.
    finished_signal: Condvar,
    /// Held for a whole [`adopt`](Self::adopt). Two callers save blocks: the
    /// adoption task, and the engine validator saving a parent before its
    /// child executes.
    adopting: Mutex<()>,
}

/// A sealed branch waiting for its block to be saved, with what its purge step
/// did.
#[derive(Debug)]
struct Candidate {
    branch: OwnedBranch,
    sealed: SealedCommit,
    purged: Option<PurgeReport>,
}

/// One log line per saved block with a purge strategy on, and the same numbers
/// as metrics: what the step removed, and the expired entities still stored.
fn log_purge(store: &HostStore, height: u64, commit: CommitId, report: PurgeReport) {
    // Only for the log and metrics, so a failed count does not fail the block.
    let expired_left = store
        .count(Some(commit), &expired_filter(height), None)
        .map(|count| count.into_value())
        .inspect_err(|error| {
            tracing::warn!(target: "arkiv::purge", height, ?error, "could not count expired entities");
        })
        .ok();
    metrics::counter!("arkiv_purge_removed_total").increment(report.removed);
    metrics::counter!("arkiv_purge_work_total").increment(report.work);
    if let Some(left) = expired_left {
        metrics::gauge!("arkiv_purge_expired_left").set(left as f64);
    }
    tracing::info!(
        target: "arkiv::purge",
        height,
        removed = report.removed,
        work = report.work,
        budget = report.budget,
        stopped_at = report.stopped_at.map(|key| tracing::field::display(B256::from(key))),
        expired_left,
        "block saved with its purge",
    );
}

impl BlockSeals {
    pub fn new(commits: crate::BlockCommits) -> Self {
        Self {
            commits,
            ..Self::default()
        }
    }

    pub const fn commits(&self) -> crate::BlockCommits {
        self.commits
    }

    /// Seal `branch` as a candidate for the execution `key` describes, with
    /// what its purge step did (`None` with no purge strategy). A branch that
    /// fails to seal is discarded, as [`failed`](Self::failed) describes.
    pub fn seal(
        &self,
        key: ExecutionKey,
        branch: OwnedBranch,
        purged: Option<PurgeReport>,
    ) -> Result<SealedCommit, ViewError> {
        let started = Instant::now();
        let height = key.height;
        let branch_id = branch.id().0;
        let result: Result<SealedCommit, ViewError> = (|| {
            let sealed = branch.seal().inspect_err(|_| self.failed(&key))?;
            self.pending
                .lock()
                .expect("the seal registry's lock is never poisoned")
                .entry(key.height)
                .or_default()
                .push(Candidate {
                    branch,
                    sealed,
                    purged,
                });
            // Last writer wins. Two executions can share a key and still differ,
            // by a replaced transaction, another fee recipient, another gas limit
            // or another list in the purge transaction, and then a lookup can
            // return the other's root. That takes two different blocks at one
            // height, such as two builds of one block.
            self.by_execution
                .lock()
                .expect("the seal registry's lock is never poisoned")
                .insert(key, sealed);
            Ok(sealed)
        })();
        tracing::debug!(
            target: "arkiv::timing", height, branch_id,
            state_root = result.as_ref().ok().map(|sealed| tracing::field::display(B256::from(sealed.state_root))),
            total_ms = started.elapsed().as_secs_f64() * 1000.0,
            outcome = if result.is_ok() { "sealed" } else { "error" },
            error = ?result.as_ref().err(),
            "Arkiv state seal finished",
        );
        result
    }

    /// The execution `key` describes ended without a seal. A root an earlier
    /// execution sealed under the same key is forgotten, so a lookup for this
    /// one finds none rather than a root of other contents. That earlier
    /// candidate can still be saved, by its root.
    pub fn failed(&self, key: &ExecutionKey) {
        self.by_execution
            .lock()
            .expect("the seal registry's lock is never poisoned")
            .remove(key);
    }

    /// The state root sealed for `key`, if that execution has sealed.
    ///
    /// `None` means no execution with these contents has sealed at this height,
    /// or the last one failed. Every block built or validated seals, empty ones
    /// included, so for a finished block `None` means its seal failed, and the
    /// payload builder and the engine validator refuse it. `eth_call`-shaped
    /// executions never seal.
    pub fn root_of(&self, key: &ExecutionKey) -> Option<[u8; 32]> {
        self.by_execution
            .lock()
            .expect("the seal registry's lock is never poisoned")
            .get(key)
            .map(|sealed| sealed.state_root)
    }

    /// Forget the execution index at or below `height`, once a block there is
    /// canonical and no further build can target it.
    fn forget_executions_through(&self, height: u64) {
        let mut index = self
            .by_execution
            .lock()
            .expect("the seal registry's lock is never poisoned");
        index.retain(|key, _| key.height > height);
    }

    /// Save block `block_hash` at `height`: commit its candidate and drop
    /// every other candidate at or below that height. A block saved already
    /// is left as it is.
    ///
    /// Which candidate? One whose root is the block's `state_root`, the root
    /// its header carries. A height can hold several candidates (a payload
    /// builder re-builds as transactions arrive), and the root names the one
    /// whose state this block has.
    ///
    /// # The block's own rows
    ///
    /// `writes` are the header, transactions and receipts of the block going
    /// canonical, appended to the winning branch before it commits. That is
    /// the only point at which they can be: appends need a **sealed** branch,
    /// and they must land in the same commit as the state they describe, or a
    /// reader could see a block whose state has not arrived.
    ///
    /// Appending to the loser branches would be wasted work, so only the
    /// winner's rows are written. Nothing is written at all if no candidate
    /// sealed at this height.
    pub fn adopt(
        &self,
        store: &HostStore,
        height: u64,
        block_hash: [u8; 32],
        state_root: [u8; 32],
        writes: &[SegmentWrite],
    ) -> Result<Option<CommitId>, ViewError> {
        let started = Instant::now();
        let mut lock_wait = Duration::ZERO;
        let mut candidate = Duration::ZERO;
        let mut append = Duration::ZERO;
        let mut commit = Duration::ZERO;
        let mut outcome = "error";
        tracing::debug!(target: "arkiv::timing", height, block_hash = %B256::from(block_hash), "Arkiv adoption started");
        let result: Result<Option<CommitId>, ViewError> = (|| {
            let phase = Instant::now();
            let _adopting = self
                .adopting
                .lock()
                .expect("the seal registry's lock is never poisoned");
            lock_wait = phase.elapsed();
            let phase = Instant::now();
            let stale: BTreeMap<u64, Vec<Candidate>> = {
                let mut pending = self
                    .pending
                    .lock()
                    .expect("the seal registry's lock is never poisoned");
                let future = height
                    .checked_add(1)
                    .map(|next| pending.split_off(&next))
                    .unwrap_or_default();
                core::mem::replace(&mut *pending, future)
            };

            // The last match wins. Every other candidate is dropped with the
            // iterator, and with it discarded: a height reth passed over, or
            // another candidate at this one.
            let winner = stale
                .into_iter()
                .filter(|(h, _)| *h == height)
                .flat_map(|(_, candidates)| candidates)
                .rfind(|candidate| candidate.sealed.state_root == state_root);
            self.forget_executions_through(height);
            let saved = self.commits.by_hash(store, block_hash);
            candidate = phase.elapsed();
            let expected = self
                .commits
                .commit(height)
                .ok_or(ViewError::Graduate("block commit overflow"))?;
            if let Some(saved) = saved? {
                if saved != expected {
                    return Err(ViewError::Graduate(
                        "adopted hash belongs to another height",
                    ));
                }
                outcome = "already_committed";
                return Ok(Some(saved));
            }
            let Some(Candidate {
                branch,
                purged: winner_purged,
                sealed,
            }) = winner
            else {
                outcome = "no_candidate";
                return Ok(None);
            };
            if sealed.commit_nr != expected {
                return Err(ViewError::Graduate(
                    "sealed commit does not follow the canonical chain",
                ));
            }
            let Some((block, rest)) = writes.split_first() else {
                return Err(ViewError::Graduate("missing block row"));
            };
            let (transactions, receipts) = rest.split_at(rest.len() / 2);
            if block.segment != crate::HEADERS
                || transactions.len() != receipts.len()
                || transactions.iter().zip(receipts).any(|(tx, receipt)| {
                    tx.segment != crate::TRANSACTIONS
                        || receipt.segment != crate::RECEIPTS
                        || tx.key.is_none()
                        || tx.key != receipt.key
                })
            {
                return Err(ViewError::Graduate(
                    "expected a header and matching transactions and receipts",
                ));
            }
            let header = crate::segments::decode_header(&block.row)
                .map_err(|_| ViewError::Graduate("malformed block header"))?;
            if block.key != Some(arkiv_interfaces::store::SegmentKey(block_hash))
                || header.number != height
                || header.state_root.0 != state_root
                || header.hash_slow().0 != block_hash
            {
                return Err(ViewError::Graduate(
                    "block row disagrees with adopted block",
                ));
            }
            // One call, not one per row. A block is a row per transaction and a
            // row per receipt, and against an out-of-process store doing those
            // individually takes long enough that the chain moves on without us --
            // the payload builder asks for this block's commit before it exists
            // and cannot build on it.
            //
            // A failed append drops the branch, and its half-written rows with it.
            let phase = Instant::now();
            let batch: Vec<_> = writes
                .iter()
                .map(|write| (write.segment, write.key, write.row.clone()))
                .collect();
            let appended = store.segment_append_many(branch.id(), &batch);
            append = phase.elapsed();
            let ordinals = appended?;
            if ordinals.len() != writes.len() || ordinals[0] != height {
                return Err(ViewError::Graduate("block ordinal does not equal height"));
            }
            let (tx_ids, receipt_ids) = ordinals[1..].split_at(transactions.len());
            if tx_ids != receipt_ids {
                return Err(ViewError::Graduate(
                    "transaction and receipt ordinals differ",
                ));
            }
            let phase = Instant::now();
            let committed = branch.commit();
            commit = phase.elapsed();
            let committed = committed?;
            outcome = "committed";
            // Before the lock is released: the count reads this commit, which
            // GolemDB can read only while it is the head.
            if let Some(report) = winner_purged {
                log_purge(store, height, committed, report);
            }
            Ok(Some(committed))
        })();
        tracing::info!(
            target: "arkiv::timing", height, block_hash = %B256::from(block_hash), outcome,
            rows = writes.len(), commit_id = result.as_ref().ok().and_then(|id| id.map(|id| id.0)),
            total_ms = started.elapsed().as_secs_f64() * 1000.0,
            lock_wait_ms = lock_wait.as_secs_f64() * 1000.0,
            candidate_ms = candidate.as_secs_f64() * 1000.0,
            append_ms = append.as_secs_f64() * 1000.0,
            commit_ms = commit.as_secs_f64() * 1000.0,
            error = ?result.as_ref().err(),
            "Arkiv adoption finished",
        );
        result
    }

    /// Adoption is done with canonical block `block_hash`, whether or not it
    /// committed. Wakes every [`wait_for_commit`](Self::wait_for_commit).
    pub fn finish_adoption(&self, block_hash: [u8; 32]) {
        *self
            .finished
            .lock()
            .expect("the seal registry's lock is never poisoned") = Some(block_hash);
        self.finished_signal.notify_all();
    }

    /// The commit holding block `hash`, waiting for it while it is reth's
    /// canonical head (`is_head`).
    ///
    /// Adoption commits a block a moment after reth makes it canonical, so the
    /// next block can start executing before its parent is in the store, and
    /// the store's head is then the grandparent's state. While the parent is
    /// reth's head its adoption is on the way, so this waits for adoption to
    /// finish with it, not for a time.
    ///
    /// [`CommitWaitError::NotComing`] when the block will not be committed:
    /// adoption finished with it without committing, or it is not reth's head,
    /// so no adoption of it is on the way.
    pub fn wait_for_commit(
        &self,
        store: &HostStore,
        hash: [u8; 32],
        is_head: impl Fn() -> bool,
    ) -> Result<CommitId, CommitWaitError> {
        let started = Instant::now();
        let mut waited = false;
        let result = (|| {
            let committed = || {
                self.commits
                    .by_hash(store, hash)
                    .map_err(CommitWaitError::Store)
            };
            // The usual case, without the lock.
            if let Some(commit) = committed()? {
                return Ok(commit);
            }
            tracing::debug!(target: "arkiv::timing", parent = %B256::from(hash), "Arkiv parent commit not ready");
            let mut finished = self
                .finished
                .lock()
                .expect("the seal registry's lock is never poisoned");
            loop {
                if let Some(commit) = committed()? {
                    return Ok(commit);
                }
                if *finished == Some(hash) || !is_head() {
                    return Err(CommitWaitError::NotComing(hash));
                }
                waited = true;
                finished = self
                    .finished_signal
                    .wait(finished)
                    .expect("the seal registry's lock is never poisoned");
            }
        })();
        tracing::debug!(
            target: "arkiv::timing", parent = %B256::from(hash), waited,
            total_ms = started.elapsed().as_secs_f64() * 1000.0,
            outcome = if result.is_ok() { "committed" } else { "error" },
            error = ?result.as_ref().err(),
            "Arkiv parent commit wait finished",
        );
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::U256;
    use arkiv_interfaces::entity::Entity;
    use arkiv_interfaces::store::Store;
    use core::convert::Infallible;
    use std::collections::HashMap;

    /// The account half's backend: the two fields reth still owns.
    #[derive(Debug, Default)]
    struct MemAccounts {
        balances: HashMap<alloy_primitives::Address, U256>,
        nonces: HashMap<alloy_primitives::Address, u64>,
    }

    impl BalanceAccess for MemAccounts {
        type Error = Infallible;
        fn get_balance(&mut self, addr: alloy_primitives::Address) -> Result<U256, Infallible> {
            Ok(self.balances.get(&addr).copied().unwrap_or_default())
        }
        fn set_balance(
            &mut self,
            addr: alloy_primitives::Address,
            balance: U256,
        ) -> Result<(), Infallible> {
            self.balances.insert(addr, balance);
            Ok(())
        }
    }

    impl NonceAccess for MemAccounts {
        type Error = Infallible;
        fn get_nonce(&mut self, addr: alloy_primitives::Address) -> Result<u64, Infallible> {
            Ok(self.nonces.get(&addr).copied().unwrap_or_default())
        }
        fn set_nonce(
            &mut self,
            addr: alloy_primitives::Address,
            nonce: u64,
        ) -> Result<(), Infallible> {
            self.nonces.insert(addr, nonce);
            Ok(())
        }
    }

    const GENESIS: BlockRef = BlockRef {
        height: 0,
        hash: [0; 32],
    };

    fn view() -> HostStateView<MemAccounts> {
        let store = crate::testkit::memory_golemdb();
        let branch = store.begin(None).expect("begin");
        let head = store.head();
        let golem = GolemStateView::new(store, branch, head, GENESIS);
        HostStateView::new(golem, MemAccounts::default())
    }

    /// The same suite `GolemStateView` passes. A host that
    /// splits state across two backends has to be indistinguishable from one
    /// that does not, or the split is observable and therefore consensus.
    #[test]
    fn conformance() {
        arkiv_interfaces::statemanager::conformance::run_all(&view);
    }

    /// A balance lands in GolemDB, and the same value reaches reth's diff.
    ///
    /// Both halves matter. GolemDB is where the value lives and where every
    /// read comes from; the diff is what keeps reth's per-block account cache
    /// from serving the second transaction a stale sender.
    #[test]
    fn a_balance_lands_in_golemdb_and_is_mirrored_into_reths_diff() {
        let mut view = view();
        view.set_balance([0xaa; 20], UserBalance::from_u64(500))
            .expect("balance");

        assert_eq!(
            view.golem()
                .get_balance([0xaa; 20], ReadMode::ViewWithOverlay)
                .expect("golem read"),
            UserBalance::from_u64(500),
            "the balance is in the store, where every read now goes",
        );
        assert_eq!(
            view.base
                .borrow_mut()
                .get_balance([0xaa; 20].into())
                .unwrap(),
            U256::from(500),
            "and the same value is in reth's diff, for its own block cache",
        );
    }

    /// The mirror follows the store's arithmetic rather than repeating it.
    /// Debiting more than an account holds saturates at zero in GolemDB, and
    /// reth's diff has to say zero too — a mirror that recomputed the
    /// subtraction itself would be the place the two sides drift apart.
    #[test]
    fn an_oversized_debit_saturates_on_both_sides() {
        let mut view = view();
        view.set_balance([0xbb; 20], UserBalance::from_u64(10))
            .expect("fund");
        view.fetch_sub_balance([0xbb; 20], UserBalance::from_u64(999))
            .expect("debit");

        assert_eq!(
            view.get_balance([0xbb; 20], ReadMode::ViewWithOverlay)
                .expect("read"),
            UserBalance::from_u64(0),
        );
        assert_eq!(
            view.base
                .borrow_mut()
                .get_balance([0xbb; 20].into())
                .unwrap(),
            U256::ZERO,
        );
    }

    /// Entities still reach the store; the accounts cutover did not disturb them.
    #[test]
    fn an_entity_still_reaches_the_store() {
        let mut view = view();
        view.update_entity(EntityUpdates::create(Entity {
            key: [1; 32],
            ..Entity::default()
        }))
        .expect("create");
        EntityStore::commit_store(&mut view).expect("entities");

        let read = view
            .get_entity([1; 32], ReadMode::ViewWithOverlay)
            .expect("read");
        assert!(read.value.is_some());
    }

    // ── the append-only tier, written at adoption ──────────────────────────

    /// A store with genesis committed, and the seal registry over it.
    fn adoptable() -> (HostStore, BlockSeals) {
        let store = crate::testkit::memory_golemdb();
        let branch = OwnedBranch::begin(&store).unwrap();
        crate::BlockCommits::default()
            .commit_genesis(branch, |state_root| {
                Ok(alloy_consensus::Header {
                    state_root,
                    ..Default::default()
                })
            })
            .unwrap();
        (store, BlockSeals::default())
    }

    fn empty_block(number: u64, root: [u8; 32]) -> ([u8; 32], Vec<SegmentWrite>) {
        let header = alloy_consensus::Header {
            number,
            state_root: root.into(),
            ..Default::default()
        };
        let hash = header.hash_slow();
        (
            hash.0,
            crate::segments::rows_for_block(&header, &[], &[], &[], hash).unwrap(),
        )
    }

    /// A row of `segment` with `body` in each of its columns.
    fn a_row(segment: &'static str, name: u8, body: &[u8]) -> SegmentWrite {
        let (_, columns) = crate::segments::ALL
            .into_iter()
            .find(|&(known, _)| known == segment)
            .expect("one of Arkiv's segments");
        SegmentWrite {
            segment,
            key: Some(arkiv_interfaces::store::SegmentKey([name; 32])),
            row: vec![body.to_vec(); columns],
        }
    }

    /// The adopted block's rows land in the same commit as its state, and are
    /// addressable by the names they were given.
    #[test]
    fn an_adopted_blocks_rows_land_with_its_state() {
        use arkiv_interfaces::store::SegmentAddress;

        let (store, seals) = adoptable();
        let branch = OwnedBranch::begin(&store).expect("begin");
        let sealed = seals
            .seal(ExecutionKey::new(1, vec![]), branch, None)
            .expect("seal");

        let (hash, mut block) = empty_block(1, sealed.state_root);
        let writes = [
            block.pop().unwrap(),
            a_row(crate::segments::TRANSACTIONS, 0x7a, b"tx"),
            a_row(crate::segments::RECEIPTS, 0x7a, b"receipt"),
        ];
        let [header, _, receipt] = &writes;
        let commit = seals
            .adopt(&store, 1, hash, sealed.state_root, &writes)
            .expect("adopt")
            .expect("a candidate was sealed at this height");

        assert_eq!(
            store
                .segment_get(
                    crate::segments::HEADERS,
                    SegmentAddress::Key(arkiv_interfaces::store::SegmentKey(hash))
                )
                .expect("read"),
            Some(header.row.clone()),
            "the header is reachable by the block hash",
        );
        assert_eq!(
            store
                .segment_rows_of(crate::segments::RECEIPTS, commit)
                .expect("rows"),
            vec![receipt.row.clone()],
            "and the commit knows which receipts it appended",
        );
    }

    /// A height with no sealed candidate writes nothing at all — rows must not
    /// outlive the state they describe.
    #[test]
    fn rows_are_not_written_when_no_candidate_sealed() {
        let (store, seals) = adoptable();
        let before = store.head();

        let adopted = seals
            .adopt(
                &store,
                1,
                [0xb1; 32],
                [0; 32],
                &[a_row(crate::segments::HEADERS, 0xb1, b"header")],
            )
            .expect("adopt");

        assert_eq!(adopted, None);
        assert_eq!(store.head(), before, "nothing was committed");
        assert_eq!(
            store
                .segment_get(
                    crate::segments::HEADERS,
                    arkiv_interfaces::store::SegmentAddress::Ordinal(1)
                )
                .expect("read"),
            None,
            "and nothing was appended",
        );
    }

    /// A losing candidate's rows go with it. Only the winner's are written, so
    /// a discarded branch cannot leave a block behind.
    #[test]
    fn only_the_winning_candidates_rows_are_written() {
        use arkiv_interfaces::store::SegmentAddress;

        let (store, seals) = adoptable();
        let mut root = [0; 32];
        for _ in 0..2 {
            let branch = OwnedBranch::begin(&store).expect("begin");
            root = seals
                .seal(ExecutionKey::new(1, vec![]), branch, None)
                .expect("seal")
                .state_root;
        }

        let (hash, rows) = empty_block(1, root);
        let commit = seals
            .adopt(&store, 1, hash, root, &rows)
            .expect("adopt")
            .expect("adopted");

        assert_eq!(
            store
                .segment_rows_of(crate::segments::HEADERS, commit)
                .expect("rows")
                .len(),
            1,
            "one header, not one per candidate",
        );
        assert_eq!(
            store
                .segment_get(crate::segments::HEADERS, SegmentAddress::Ordinal(2))
                .expect("read"),
            None,
            "the loser appended nothing",
        );
    }

    /// Among candidates with different roots, the one with the block's root is
    /// committed.
    #[test]
    fn the_candidate_with_the_blocks_root_is_adopted() {
        use arkiv_interfaces::store::{Cell, ReadTarget, RecordKey, TypeId};

        let (store, seals) = adoptable();
        let winner = OwnedBranch::begin(&store).expect("begin");
        let root = seals
            .seal(ExecutionKey::new(1, vec![]), winner, None)
            .expect("seal")
            .state_root;
        // A write, so the loser's root differs from the winner's.
        let loser = OwnedBranch::begin(&store).expect("begin");
        store
            .create(
                loser.id(),
                RecordKey([1; 32]),
                vec![("tag".into(), Cell::field(TypeId::STR, b"x".to_vec()))],
                None,
            )
            .expect("write");
        seals
            .seal(ExecutionKey::new(1, vec![([0xaa; 20], 0)]), loser, None)
            .expect("seal");

        let (hash, rows) = empty_block(1, root);
        let commit = seals
            .adopt(&store, 1, hash, root, &rows)
            .expect("adopt")
            .expect("the winner is adopted");

        assert_eq!(store.head(), commit);
        assert_eq!(
            store
                .get(ReadTarget::Commit(commit), RecordKey([1; 32]), None, None)
                .expect("read")
                .value,
            None,
            "the loser's write is not in the commit",
        );
    }

    /// A candidate is saved only for the block whose root it has. One that
    /// adoption passes over is discarded, not left open in the store.
    #[test]
    fn a_candidate_with_another_root_is_not_saved() {
        use arkiv_interfaces::store::StoreError;

        let (store, seals) = adoptable();
        let before = store.head();
        let branch = OwnedBranch::begin(&store).expect("begin");
        let candidate = branch.id();
        let sealed = seals
            .seal(ExecutionKey::new(1, vec![]), branch, None)
            .expect("seal");
        let mut other = sealed.state_root;
        other[0] ^= 1;

        let adopted = seals
            .adopt(&store, 1, [0xb1; 32], other, &[])
            .expect("adopt");

        assert_eq!(adopted, None);
        assert_eq!(store.head(), before, "nothing was committed");
        // Checked where nothing commits: after a commit, GolemDB refuses every
        // stale branch, discarded or not.
        assert_eq!(
            store.discard(candidate),
            Err(StoreError::HandleInvalid),
            "the candidate was discarded",
        );
    }

    /// Saving a block that is saved already returns its commit and writes
    /// nothing. The adoption task and the engine validator can both reach it.
    #[test]
    fn a_saved_block_is_not_saved_again() {
        let (store, seals) = adoptable();
        let branch = OwnedBranch::begin(&store).unwrap();
        let sealed = seals
            .seal(ExecutionKey::new(1, vec![]), branch, None)
            .unwrap();
        let (hash, rows) = empty_block(1, sealed.state_root);
        for _ in 0..2 {
            assert_eq!(
                seals
                    .adopt(&store, 1, hash, sealed.state_root, &rows)
                    .unwrap(),
                Some(sealed.commit_nr)
            );
            assert_eq!(store.head(), sealed.commit_nr);
        }
    }

    #[test]
    fn adoption_rejects_gaps_and_mismatched_rows_before_publication() {
        let (store, seals) = adoptable();
        let head = store.head();
        for case in 0..9 {
            let height = if case == 0 { 2 } else { 1 };
            let branch = OwnedBranch::begin(&store).unwrap();
            let sealed = seals
                .seal(ExecutionKey::new(height, vec![]), branch, None)
                .unwrap();
            let root = sealed.state_root;
            let (mut hash, mut rows) = empty_block(height, root);
            match case {
                1 => rows.clear(),
                2 => rows.push(rows[0].clone()),
                3 => rows[0].key = None,
                4 => (hash, rows) = empty_block(height + 1, root),
                5 => (hash, rows) = empty_block(height, [0xaa; 32]),
                6 => {
                    hash[0] ^= 1;
                    rows[0].key = Some(arkiv_interfaces::store::SegmentKey(hash));
                }
                7 => rows.push(a_row(crate::TRANSACTIONS, 1, b"tx")),
                8 => {
                    rows.push(a_row(crate::TRANSACTIONS, 1, b"tx"));
                    rows.push(a_row(crate::RECEIPTS, 2, b"receipt"));
                }
                _ => {}
            }
            assert!(seals.adopt(&store, height, hash, root, &rows).is_err());
            assert_eq!(store.head(), head);
            assert!(seals.commits().by_hash(&store, hash).unwrap().is_none());
        }
        let branch = OwnedBranch::begin(&store).unwrap();
        let sealed = seals
            .seal(ExecutionKey::new(1, vec![]), branch, None)
            .unwrap();
        let (hash, rows) = empty_block(1, sealed.state_root);
        assert_eq!(
            seals
                .adopt(&store, 1, hash, sealed.state_root, &rows)
                .unwrap(),
            Some(sealed.commit_nr)
        );
    }

    #[test]
    fn unexpected_append_ordinal_discards_the_branch() {
        let store = crate::testkit::memory_golemdb();
        store.commit(store.begin(None).unwrap()).unwrap();
        let seals = BlockSeals::default();
        let branch = OwnedBranch::begin(&store).unwrap();
        let sealed = seals
            .seal(ExecutionKey::new(1, vec![]), branch, None)
            .unwrap();
        let (hash, rows) = empty_block(1, sealed.state_root);
        assert!(
            seals
                .adopt(&store, 1, hash, sealed.state_root, &rows)
                .is_err()
        );
        assert_eq!(store.head(), CommitId(1));
        assert!(
            store
                .segment_get(
                    crate::HEADERS,
                    arkiv_interfaces::store::SegmentAddress::Ordinal(0)
                )
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn mismatched_transaction_and_receipt_ordinals_discard_the_branch() {
        let (store, seals) = adoptable();
        let branch = OwnedBranch::begin(&store).unwrap();
        let id = branch.id();
        let sealed = seals
            .seal(ExecutionKey::new(1, vec![]), branch, None)
            .unwrap();
        // Simulate an extra transaction already staged without its receipt.
        let extra = a_row(crate::TRANSACTIONS, 1, b"extra");
        store
            .segment_append(id, extra.segment, extra.key, extra.row)
            .unwrap();
        let (hash, mut rows) = empty_block(1, sealed.state_root);
        rows.push(a_row(crate::TRANSACTIONS, 2, b"tx"));
        rows.push(a_row(crate::RECEIPTS, 2, b"receipt"));
        assert!(matches!(
            seals.adopt(&store, 1, hash, sealed.state_root, &rows),
            Err(ViewError::Graduate(
                "transaction and receipt ordinals differ"
            ))
        ));
        assert_eq!(store.head(), CommitId(1));
        assert_eq!(seals.commits().by_hash(&store, hash), Ok(None));
    }

    /// Across several blocks, the `transactions` and `receipts` ordinals stay
    /// in step with each other and with the order the transactions were
    /// mined — and a transaction's hash resolves to exactly its ordinal.
    ///
    /// This is the invariant the provider's transaction *numbering* rests on:
    /// reth numbers every transaction in the chain from zero in block order,
    /// so a row's ordinal is its `TxNumber`, and ordinal N in `receipts` is
    /// the receipt of ordinal N in `transactions`. If those ever drifted, a
    /// transaction looked up by number would be a different transaction and a
    /// receipt would belong to the wrong one — neither detectable afterwards.
    #[test]
    fn transaction_and_receipt_ordinals_stay_in_step_across_blocks() {
        use crate::segments::{RECEIPTS, TRANSACTIONS, rows_for_block};
        use alloy_consensus::Header;
        use alloy_consensus::TxType;
        use alloy_primitives::{Address, B256, Signature, U256};
        use arkiv_interfaces::store::{SegmentAddress, SegmentKey};
        use reth_ethereum::{Receipt, TransactionSigned};

        // Distinct transactions, so their hashes and therefore their row names
        // differ -- a block of identical transactions would hide a mix-up.
        fn transaction(nonce: u64) -> TransactionSigned {
            use alloy_consensus::{SignableTransaction, TxLegacy};
            let tx = TxLegacy {
                chain_id: Some(1),
                nonce,
                gas_price: 1,
                gas_limit: 21_000,
                to: alloy_primitives::TxKind::Call(Address::repeat_byte(9)),
                value: U256::ZERO,
                input: Default::default(),
            };
            TransactionSigned::from(tx.into_signed(Signature::new(
                U256::from(1),
                U256::from(1),
                false,
            )))
        }
        fn receipt(gas: u64) -> Receipt {
            Receipt {
                tx_type: TxType::Legacy,
                success: true,
                cumulative_gas_used: gas,
                logs: vec![],
            }
        }

        let (store, seals) = adoptable();
        // Two blocks of two, with an empty block between them: an empty block
        // appends no transaction rows at all, so the numbering must carry
        // straight across it rather than leaving a hole.
        let blocks: [&[u64]; 3] = [&[0, 1], &[], &[2, 3]];
        let mut mined: Vec<B256> = Vec::new();

        for (index, nonces) in blocks.iter().enumerate() {
            let height = index as u64 + 1;
            let transactions: Vec<_> = nonces.iter().map(|n| transaction(*n)).collect();
            let senders = vec![Address::repeat_byte(3); transactions.len()];
            let receipts: Vec<_> = nonces.iter().map(|n| receipt(n + 1)).collect();
            let branch = OwnedBranch::begin(&store).expect("begin");
            let sealed = seals
                .seal(ExecutionKey::new(height, vec![]), branch, None)
                .expect("seal");
            let header = Header {
                number: height,
                state_root: sealed.state_root.into(),
                ..Default::default()
            };
            let block_hash = header.hash_slow();
            let writes = rows_for_block(&header, &transactions, &senders, &receipts, block_hash)
                .expect("the block's parts agree");

            seals
                .adopt(&store, height, block_hash.0, sealed.state_root, &writes)
                .expect("adopt")
                .expect("a candidate was sealed at this height");
            assert_eq!(seals.commits().head_header(&store).unwrap(), header);
            let start = mined.len() as u64;
            for segment in [TRANSACTIONS, RECEIPTS] {
                assert_eq!(
                    store.segment_range_of(segment, sealed.commit_nr),
                    Ok(start..start + transactions.len() as u64)
                );
            }
            mined.extend(transactions.iter().map(|tx| *tx.hash()));
        }

        assert_eq!(mined.len(), 4, "four transactions over the three blocks");
        for (ordinal, hash) in mined.iter().enumerate() {
            let ordinal = ordinal as u64;
            for segment in [TRANSACTIONS, RECEIPTS] {
                assert_eq!(
                    store.segment_ordinal_of(segment, SegmentKey(hash.0)),
                    Ok(Some(ordinal))
                );
                let by_ordinal = store
                    .segment_get(segment, SegmentAddress::Ordinal(ordinal))
                    .expect("read by ordinal");
                assert!(by_ordinal.is_some(), "{segment} has a row at {ordinal}");
                assert_eq!(
                    by_ordinal,
                    store
                        .segment_get(segment, SegmentAddress::Key(SegmentKey(hash.0)))
                        .expect("read by name"),
                    "the {segment} row at {ordinal} is the one named by transaction {hash}",
                );
            }
        }
        assert_eq!(
            store
                .segment_get(TRANSACTIONS, SegmentAddress::Ordinal(4))
                .expect("read"),
            None,
            "and the numbering stops at the last transaction mined",
        );
    }

    // ── waiting for the parent's commit ────────────────────────────────────

    #[test]
    fn a_committed_block_is_returned_at_once() {
        let (store, seals) = adoptable();
        assert_eq!(
            seals
                .wait_for_commit(
                    &store,
                    seals.commits().head_header(&store).unwrap().hash_slow().0,
                    || false
                )
                .expect("committed"),
            store.head(),
        );
    }

    #[test]
    fn a_missing_block_that_is_not_the_head_is_not_coming() {
        let (store, seals) = adoptable();
        assert!(matches!(
            seals.wait_for_commit(&store, [1u8; 32], || false),
            Err(CommitWaitError::NotComing(_))
        ));
    }

    /// Start adoption only after the wait has seen that block one is absent.
    fn wait_with_adoption(save: bool) -> (Result<CommitId, CommitWaitError>, CommitId) {
        let (store, seals) = adoptable();
        let seals = Arc::new(seals);
        let branch = OwnedBranch::begin(&store).unwrap();
        let sealed = seals
            .seal(ExecutionKey::new(1, vec![]), branch, None)
            .unwrap();
        let (hash, rows) = empty_block(1, sealed.state_root);
        let started = std::sync::OnceLock::new();
        let waited = seals.wait_for_commit(&store, hash, || {
            started.get_or_init(|| {
                let (store, seals, rows) = (store.clone(), seals.clone(), rows.clone());
                std::thread::spawn(move || {
                    if save {
                        seals
                            .adopt(&store, 1, hash, sealed.state_root, &rows)
                            .unwrap()
                            .unwrap();
                    }
                    seals.finish_adoption(hash);
                })
            });
            true
        });
        started
            .into_inner()
            .expect("waited before adoption")
            .join()
            .unwrap();
        (waited, store.head())
    }

    #[test]
    fn the_head_is_returned_once_adoption_commits_it() {
        let (waited, commit) = wait_with_adoption(true);
        assert_eq!(waited.expect("committed"), commit);
    }

    #[test]
    fn the_head_is_not_coming_once_adoption_finishes_without_committing_it() {
        let (waited, _) = wait_with_adoption(false);
        assert!(matches!(waited, Err(CommitWaitError::NotComing(_))));
    }
}
