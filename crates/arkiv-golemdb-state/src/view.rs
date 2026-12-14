//! [`GolemStateView`] — Arkiv's `StateView` over one GolemDB [`Store`].
//!
//! Every store the view presents is the *same* store: entities are records,
//! accounts are records in the reserved key namespace, and the indexes are the
//! store's own query engine. So the view holds one handle, one branch to stage
//! on, and one commit to read the base from. The per-store logic lives in the
//! sibling modules, which implement their traits directly against this type.
//!
//! The one piece of genuinely view-local state is [`staged`](GolemStateView) —
//! the net-against-base delta per touched entity, which the trait promises and
//! the store does not keep. Writes themselves go straight to the branch.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use arkiv_interfaces::primitives::EntityAddress;
use arkiv_interfaces::statemanager::{
    BlockRef, Commitment, EntityUpdates, ReadMode, StateCommit, StateView,
};
use arkiv_interfaces::store::{BranchId, CommitId, ReadTarget, Store, StoreError};

use crate::accounts::AccountError;
use crate::entities::EntityError;
use crate::indices::{IndexError, StoreIndices};

/// Why an operation on a [`GolemStateView`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewError {
    Entity(EntityError),
    Account(AccountError),
    Index(IndexError),
    Store(StoreError),
    /// A frame was merged or discarded without one being open.
    NoOpenFrame,
    /// A frame was begun while one was already open. Frames do not nest.
    FrameAlreadyOpen,
    /// The operation isn't available on this host.
    Unsupported(&'static str),
    /// The view cannot graduate — see [`StateView::graduate`].
    Graduate(&'static str),
}

impl From<EntityError> for ViewError {
    fn from(error: EntityError) -> Self {
        Self::Entity(error)
    }
}

impl From<AccountError> for ViewError {
    fn from(error: AccountError) -> Self {
        Self::Account(error)
    }
}

impl From<IndexError> for ViewError {
    fn from(error: IndexError) -> Self {
        Self::Index(error)
    }
}

impl From<StoreError> for ViewError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// One view over Arkiv's state, backed entirely by a GolemDB [`Store`].
#[derive(Debug)]
pub struct GolemStateView<S: Store> {
    pub(crate) store: S,
    /// Where this view's writes are staged.
    pub(crate) branch: BranchId,
    /// The commit `ViewOnBase` reads, and the one the indexes query.
    pub(crate) origin: CommitId,
    /// Net-against-base change per touched entity, ascending — the order
    /// [`EntityStore::get_uncommitted_deltas`] promises.
    pub(crate) staged: BTreeMap<EntityAddress, EntityUpdates>,
    /// The delta log as it stood when each open frame began, innermost last.
    /// The store keeps the record side; this is the half only the view has.
    frames: Vec<BTreeMap<EntityAddress, EntityUpdates>>,
    block: BlockRef,
    commitment: Option<Commitment>,
}

impl<S: Store> GolemStateView<S> {
    /// Stage on `branch` over the state committed at `origin`, as of `block`.
    pub const fn new(store: S, branch: BranchId, origin: CommitId, block: BlockRef) -> Self {
        Self {
            store,
            branch,
            origin,
            staged: BTreeMap::new(),
            frames: Vec::new(),
            block,
            commitment: None,
        }
    }

    pub(crate) const fn target(&self, read: ReadMode) -> ReadTarget {
        match read {
            ReadMode::ViewOnBase => ReadTarget::Commit(self.origin),
            ReadMode::ViewWithOverlay => ReadTarget::Branch(self.branch),
        }
    }

    /// Open a transaction frame: writes go to a child branch until the frame is
    /// merged or discarded.
    ///
    /// This is the store's [`checkpoint`](Store::checkpoint)/
    /// [`rollback`](Store::rollback) pair, with the view's own delta log
    /// stacked alongside: the store cannot know about that log, and a rolled
    /// back frame has to lose both halves.
    ///
    /// A reverted transaction keeps its fee accounting and loses its entity
    /// ops, which is a checkpoint between the two and a rollback that reaches
    /// only the ops. So account writes belong outside the frame: a host may
    /// mirror them into state a rollback does not reach.
    ///
    /// One frame per transaction, and frames do not nest: a second
    /// `begin_frame` is [`ViewError::FrameAlreadyOpen`]. The store's
    /// checkpoints stack, but a merge cannot remove one, so discarding an
    /// outer frame after merging an inner one would roll back only the inner
    /// writes. Arkiv never needs nesting, so it is refused, not half-supported.
    ///
    /// Costs are not rolled back. Receipts are return values, never view
    /// state, so what the calls inside a frame cost stays with the caller after
    /// [`discard_frame`](Self::discard_frame): GolemDB charges rolled-back work.
    pub fn begin_frame(&mut self) -> Result<(), ViewError> {
        if !self.frames.is_empty() {
            return Err(ViewError::FrameAlreadyOpen);
        }
        self.store.checkpoint(self.branch)?;
        self.frames.push(self.staged.clone());
        Ok(())
    }

    /// Keep the innermost frame: its writes stand.
    pub fn merge_frame(&mut self) -> Result<(), ViewError> {
        self.frames.pop().ok_or(ViewError::NoOpenFrame)?;
        Ok(())
    }

    /// Roll the innermost frame back. The view is left exactly as it was
    /// before the matching [`begin_frame`](Self::begin_frame) — no writes, no
    /// deltas.
    pub fn discard_frame(&mut self) -> Result<(), ViewError> {
        let staged = self.frames.pop().ok_or(ViewError::NoOpenFrame)?;
        self.store.rollback(self.branch)?;
        self.staged = staged;
        Ok(())
    }

    /// How many frames are open. Zero means writes land on the view's own branch.
    pub fn open_frames(&self) -> usize {
        self.frames.len()
    }

    /// The index lookups for this view, or a refusal if `read` asks for an
    /// overlay the store's query engine cannot give.
    pub(crate) fn indices(&self, read: ReadMode) -> Result<StoreIndices<'_, S>, ViewError> {
        if !crate::indices::supports(read) {
            return Err(ViewError::Unsupported(
                "index lookups answer from a commit, never from a branch",
            ));
        }
        Ok(StoreIndices::new(&self.store, self.origin))
    }

    /// The branch's content digest, read fresh.
    pub fn digest(&self) -> Result<Commitment, ViewError> {
        Ok(self.store.branch_hash(self.branch)?)
    }

    fn is_dirty(&self) -> bool {
        !self.staged.is_empty() || !self.frames.is_empty()
    }

    /// Every store commits to the same value: the branch's content digest.
    /// Computed once per view, because it is one number for all of them.
    pub(crate) fn shared_commitment(&mut self) -> Result<Commitment, ViewError> {
        match self.commitment {
            Some(commitment) => Ok(commitment),
            None => {
                let commitment = self.digest()?;
                self.commitment = Some(commitment);
                Ok(commitment)
            }
        }
    }
}

impl<S: Store> StateView for GolemStateView<S> {
    type Error = ViewError;

    fn base(&self) -> BlockRef {
        self.block
    }

    fn begin_frame(&mut self) -> Result<(), ViewError> {
        GolemStateView::begin_frame(self)
    }

    fn merge_frame(&mut self) -> Result<(), ViewError> {
        GolemStateView::merge_frame(self)
    }

    fn discard_frame(&mut self) -> Result<(), ViewError> {
        GolemStateView::discard_frame(self)
    }

    fn graduate(self, block: BlockRef) -> Result<StateCommit, <Self as StateView>::Error> {
        if self.is_dirty() {
            return Err(ViewError::Graduate("staged writes remain uncommitted"));
        }
        let Some(commitment) = self.commitment else {
            return Err(ViewError::Graduate("the view was never committed"));
        };
        if block.height != self.block.height + 1 {
            return Err(ViewError::Graduate("the block does not extend the base"));
        }
        Ok(StateCommit {
            block,
            parent: self.block,
            entities: commitment,
            balances: commitment,
            account_nonces: commitment,
            entity_creation_nonces: commitment,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use arkiv_golemdb::{
        CellLimits, Genesis, GolemDbConfig, GolemDbStore, HashAlgorithm, PricingConfig,
        RecordLimits,
    };
    use arkiv_interfaces::constants::{
        MAX_ATTRIBUTE_NAME_BYTES, MAX_BYTES_VALUE_LEN, MAX_STR_BYTES,
    };
    use arkiv_interfaces::entity::Entity;
    use arkiv_interfaces::entity_records::{MAX_RECORD_CELLS, MAX_RECORD_INDEXED_CELLS};
    use arkiv_interfaces::primitives::UserBalance;
    use arkiv_interfaces::statemanager::{AccountBalancesStore, EntityStore};

    /// A fresh GolemDB in memory, with Arkiv's limits and no prices.
    pub(crate) fn store() -> GolemDbStore {
        let limit = |bytes: usize| u32::try_from(bytes).unwrap();
        let genesis = Genesis::new(
            HashAlgorithm::Keccak256,
            CellLimits {
                max_cell_name_len: limit(MAX_ATTRIBUTE_NAME_BYTES),
                max_str_len: limit(MAX_STR_BYTES),
                max_bytes_len: limit(MAX_BYTES_VALUE_LEN),
            },
            RecordLimits {
                max_cells: MAX_RECORD_CELLS as u64,
                max_indexed_cells: MAX_RECORD_INDEXED_CELLS as u64,
            },
            None,
            PricingConfig::zero(),
        );
        GolemDbStore::open_memory(&GolemDbConfig {
            genesis,
            segments: Vec::new(),
            host_schemas: Vec::new(),
        })
        .expect("open golemdb")
    }

    pub(crate) fn view() -> GolemStateView<GolemDbStore> {
        view_on(&store())
    }

    /// A view on a new branch of `store`'s head.
    fn view_on(store: &GolemDbStore) -> GolemStateView<GolemDbStore> {
        let origin = store.head();
        let branch = store.begin(Some(origin)).unwrap();
        GolemStateView::new(store.clone(), branch, origin, BlockRef::new(10, [0xBB; 32]))
    }

    /// The state and index roots `view`'s branch seals to.
    fn sealed_roots(view: &GolemStateView<GolemDbStore>) -> ([u8; 32], [u8; 32]) {
        let sealed = view.store.seal(view.branch).unwrap();
        (sealed.state_root, sealed.index_root)
    }

    fn entity_of(key: u8) -> Entity {
        Entity {
            key: [key; 32],
            ..Entity::default()
        }
    }

    /// Two views over one store stage on their own branches, so each reads its
    /// own writes and never the other's. Candidate blocks at one height rely
    /// on it.
    #[test]
    fn two_views_over_one_store_are_independent() {
        let store = store();
        let (mut a, mut b) = (view_on(&store), view_on(&store));

        a.update_entity(EntityUpdates::create(entity_of(1)))
            .unwrap();
        b.update_entity(EntityUpdates::create(entity_of(2)))
            .unwrap();

        let read = |view: &GolemStateView<_>, key: u8| {
            view.get_entity([key; 32], ReadMode::ViewWithOverlay)
                .unwrap()
                .value
        };
        assert_eq!(read(&a, 1), Some(entity_of(1)));
        assert_eq!(read(&b, 2), Some(entity_of(2)));
        assert_eq!(read(&a, 2), None, "a must not see b's staged write");
        assert_eq!(read(&b, 1), None, "b must not see a's staged write");
    }

    /// The property that makes speculative execution safe: `eth_call` and
    /// friends run through the same entry point as a real transaction, so a
    /// discarded frame has to be indistinguishable from never having run.
    #[test]
    fn a_discarded_frame_leaves_no_trace() {
        let store = store();
        let mut view = view_on(&store);
        view.update_entity(EntityUpdates::create(entity_of(1)))
            .unwrap();

        view.begin_frame().unwrap();
        view.update_entity(EntityUpdates::create(entity_of(2)))
            .unwrap();
        view.set_balance([0xaa; 20], UserBalance::from_u64(999))
            .unwrap();
        assert!(
            view.get_entity([2; 32], ReadMode::ViewWithOverlay)
                .unwrap()
                .value
                .is_some(),
            "the frame sees its own writes"
        );
        view.discard_frame().unwrap();

        assert_eq!(
            view.get_entity([2; 32], ReadMode::ViewWithOverlay)
                .unwrap()
                .value,
            None,
            "the frame's entity is gone"
        );
        assert_eq!(
            view.get_balance([0xaa; 20], ReadMode::ViewWithOverlay)
                .unwrap(),
            UserBalance::from_u64(0),
            "and so is its account write"
        );
        assert_eq!(
            view.get_uncommitted_deltas().unwrap().len(),
            1,
            "the delta log is back to the one write outside the frame"
        );

        // A view that made the same write and never opened a frame.
        let mut without_frame = view_on(&store);
        without_frame
            .update_entity(EntityUpdates::create(entity_of(1)))
            .unwrap();
        assert_eq!(
            sealed_roots(&view),
            sealed_roots(&without_frame),
            "the store holds what it would without the frame"
        );
    }

    #[test]
    fn a_merged_frame_keeps_its_writes() {
        let mut view = view();
        view.begin_frame().unwrap();
        view.update_entity(EntityUpdates::create(entity_of(2)))
            .unwrap();
        view.merge_frame().unwrap();

        assert_eq!(view.open_frames(), 0);
        assert_eq!(
            view.get_entity([2; 32], ReadMode::ViewWithOverlay)
                .unwrap()
                .value,
            Some(entity_of(2)),
        );
        assert_eq!(view.get_uncommitted_deltas().unwrap().len(), 1);
    }

    /// A refused `begin_frame` must not checkpoint the store either, or the
    /// discard that follows would roll back only what came after it.
    #[test]
    fn frames_do_not_nest() {
        let mut view = view();
        view.begin_frame().unwrap();
        view.update_entity(EntityUpdates::create(entity_of(1)))
            .unwrap();

        assert!(matches!(
            view.begin_frame(),
            Err(ViewError::FrameAlreadyOpen)
        ));
        assert_eq!(view.open_frames(), 1, "the open frame is untouched");
        view.discard_frame().unwrap();

        assert_eq!(
            view.get_entity([1; 32], ReadMode::ViewWithOverlay)
                .unwrap()
                .value,
            None,
            "the discard reaches back to the one real begin"
        );
        assert!(view.get_uncommitted_deltas().unwrap().is_empty());
        assert_eq!(view.open_frames(), 0);
    }

    /// What a block does: one frame per transaction, one after another, each
    /// kept or discarded on its own.
    #[test]
    fn frames_follow_one_another() {
        let mut view = view();
        view.begin_frame().unwrap();
        view.update_entity(EntityUpdates::create(entity_of(1)))
            .unwrap();
        view.merge_frame().unwrap();

        view.begin_frame().unwrap();
        view.update_entity(EntityUpdates::create(entity_of(2)))
            .unwrap();
        view.discard_frame().unwrap();

        assert_eq!(
            view.get_entity([1; 32], ReadMode::ViewWithOverlay)
                .unwrap()
                .value,
            Some(entity_of(1)),
            "the kept transaction's write survives the next one's discard"
        );
        assert_eq!(
            view.get_entity([2; 32], ReadMode::ViewWithOverlay)
                .unwrap()
                .value,
            None,
        );
        assert_eq!(view.get_uncommitted_deltas().unwrap().len(), 1);
    }

    #[test]
    fn a_view_with_an_open_frame_does_not_graduate() {
        let mut view = view();
        StateView::commit(&mut view).unwrap();
        view.begin_frame().unwrap();
        assert!(matches!(
            view.graduate(BlockRef::new(11, [0x11; 32])),
            Err(ViewError::Graduate(_)),
        ));
    }

    #[test]
    fn closing_a_frame_that_was_never_opened_is_an_error() {
        let mut view = view();
        assert!(matches!(view.merge_frame(), Err(ViewError::NoOpenFrame)));
        assert!(matches!(view.discard_frame(), Err(ViewError::NoOpenFrame)));
    }

    #[test]
    fn graduate_needs_a_committed_view_extending_the_base() {
        let mut dirty = view();
        dirty
            .update_entity(EntityUpdates::create(entity_of(1)))
            .unwrap();
        assert!(matches!(
            dirty.graduate(BlockRef::new(11, [0x11; 32])),
            Err(ViewError::Graduate(_))
        ));

        let uncommitted = view();
        assert!(matches!(
            uncommitted.graduate(BlockRef::new(11, [0x11; 32])),
            Err(ViewError::Graduate(_))
        ));

        let mut committed = view();
        committed
            .update_entity(EntityUpdates::create(entity_of(1)))
            .unwrap();
        StateView::commit(&mut committed).unwrap();
        assert!(matches!(
            committed.graduate(BlockRef::new(13, [0x13; 32])),
            Err(ViewError::Graduate(_))
        ));

        let mut ok = view();
        StateView::commit(&mut ok).unwrap();
        let commit = ok.graduate(BlockRef::new(11, [0x11; 32])).unwrap();
        assert_eq!(commit.parent, BlockRef::new(10, [0xBB; 32]));
        assert_eq!(commit.entities, commit.balances);
    }
}
