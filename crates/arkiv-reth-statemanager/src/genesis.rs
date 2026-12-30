//! Putting the chain's genesis allocation into the store.
//!
//! Until the accounts cutover this was reth's job alone: the genesis alloc went
//! into reth's account trie, and `eth_getBalance` read it there. Now the store
//! is what answers for accounts, so the alloc has to be in the store as well —
//! otherwise every funded account starts at zero and the first transaction is
//! rejected for insufficient funds.
//!
//! Genesis is the first row in the headers segment, including on a prefilled
//! chain where several prefill commits precede it.

use std::collections::BTreeMap;

use alloy_consensus::Header;
use alloy_primitives::{Address, B256, U256};
use arkiv_golemdb_state::accounts::{CELL_BALANCE, CELL_NONCE, record_key};
use arkiv_interfaces::store::{
    BranchId, Cell, CellName, CommitId, ReadTarget, Store, StoreError, TypeId,
};

use crate::{HostStore, OwnedBranch, segments};
use arkiv_interfaces::store::{SegmentAddress, SegmentKey};

/// One account's genesis state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenesisAccount {
    /// The account's address.
    pub address: Address,
    /// Its starting balance.
    pub balance: U256,
    /// Its starting transaction nonce — almost always zero.
    pub nonce: u64,
}

impl GenesisAccount {
    /// The accounts of a genesis file's `alloc`, in address order.
    pub fn from_alloc(
        alloc: &BTreeMap<Address, alloy_genesis::GenesisAccount>,
    ) -> impl Iterator<Item = Self> + '_ {
        alloc.iter().map(|(address, account)| Self {
            address: *address,
            balance: account.balance,
            nonce: account.nonce.unwrap_or_default(),
        })
    }
}

/// Block zero as published in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenesisCommit {
    pub root: B256,
    pub block_zero: B256,
    pub commit: CommitId,
}

/// One canonical block per commit starting at block zero. Prefill commits
/// before block zero have no block ordinal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockCommits {
    genesis: CommitId,
}

impl Default for BlockCommits {
    fn default() -> Self {
        Self {
            genesis: CommitId(1),
        }
    }
}

impl BlockCommits {
    /// Allocation, one commit per archive, then block zero.
    pub fn after_prefill(archives: u64) -> eyre::Result<Self> {
        let genesis = archives
            .checked_add(2)
            .ok_or_else(|| eyre::eyre!("prefill commit overflow"))?;
        Ok(Self {
            genesis: CommitId(genesis),
        })
    }

    pub const fn genesis(self) -> CommitId {
        self.genesis
    }

    pub fn commit(self, height: u64) -> Option<CommitId> {
        self.genesis.0.checked_add(height).map(CommitId)
    }

    pub fn height(self, commit: CommitId) -> Option<u64> {
        commit.0.checked_sub(self.genesis.0)
    }

    /// Adoption verifies the header key and ordinal before publication.
    /// The key index therefore supplies the height without reading the RLP.
    /// A pending block has no entry and must never resolve to its parent.
    pub fn by_hash(
        self,
        store: &HostStore,
        hash: [u8; 32],
    ) -> Result<Option<CommitId>, StoreError> {
        let Some(height) = store.segment_ordinal_of(segments::HEADERS, SegmentKey(hash))? else {
            return Ok(None);
        };
        self.commit(height).map(Some).ok_or(StoreError::Internal)
    }

    /// Validate both indexes and the publishing commit, even if the genesis
    /// state itself has already been pruned.
    pub fn genesis_header(self, store: &HostStore) -> eyre::Result<Header> {
        let header = first_header(store)?.ok_or_else(|| eyre::eyre!("missing block 0"))?;
        let key = SegmentKey(header.hash_slow().0);
        let ordinal = store
            .segment_ordinal_of(segments::HEADERS, key)
            .map_err(|e| eyre::eyre!("look up genesis hash: {e:?}"))?;
        let range = store
            .segment_range_of(segments::HEADERS, self.genesis)
            .map_err(|e| eyre::eyre!("read genesis range: {e:?}"))?;
        eyre::ensure!(
            ordinal == Some(0) && range == (0..1),
            "incompatible Arkiv store: expected block 0 at ordinal 0 in commit {}",
            self.genesis.0
        );
        Ok(header)
    }

    /// The durable head always has a retained row, even with a zero window.
    pub fn head_header(self, store: &HostStore) -> eyre::Result<Header> {
        let head = store.head();
        let height = self
            .height(head)
            .ok_or_else(|| eyre::eyre!("head {head:?} precedes genesis"))?;
        let row = store
            .segment_get(segments::HEADERS, SegmentAddress::Ordinal(height))
            .map_err(|e| eyre::eyre!("read head block {height}: {e:?}"))?
            .ok_or_else(|| eyre::eyre!("missing block {height} at durable head {head:?}"))?;
        let header =
            segments::decode_header(&row).map_err(|e| eyre::eyre!("invalid head block: {e}"))?;
        eyre::ensure!(
            header.number == height,
            "expected head block {height}, got {}",
            header.number
        );
        Ok(header)
    }

    /// Build the header from the sealed root before atomically publishing
    /// the allocation or final prefill commit together with block zero.
    pub fn commit_genesis(
        self,
        branch: OwnedBranch,
        build: impl FnOnce(B256) -> eyre::Result<Header>,
    ) -> eyre::Result<GenesisCommit> {
        let sealed = branch
            .seal()
            .map_err(|e| eyre::eyre!("seal block 0: {e:?}"))?;
        eyre::ensure!(
            sealed.commit_nr == self.genesis,
            "unexpected genesis commit {:?}",
            sealed.commit_nr
        );
        let root = B256::from(sealed.state_root);
        let header = build(root)?;
        eyre::ensure!(header.number == 0, "Arkiv requires genesis at block 0");
        eyre::ensure!(
            root == header.state_root,
            "genesis allocation does not match block 0's state root"
        );
        let hash = header.hash_slow();
        let ordinal = branch
            .store()
            .segment_append(
                branch.id(),
                segments::HEADERS,
                Some(SegmentKey(hash.0)),
                segments::encode_header(&header),
            )
            .map_err(|e| eyre::eyre!("append block 0: {e:?}"))?;
        eyre::ensure!(ordinal == 0, "expected genesis at ordinal 0, got {ordinal}");
        let commit = branch
            .commit()
            .map_err(|e| eyre::eyre!("commit block 0: {e:?}"))?;
        Ok(GenesisCommit {
            commit,
            root,
            block_zero: hash,
        })
    }
}

#[cfg(test)]
fn seed_genesis(store: &HostStore, alloc: impl IntoIterator<Item = GenesisAccount>) -> Header {
    let branch = OwnedBranch::begin(store).unwrap();
    write_alloc(store, branch.id(), alloc).unwrap();
    let genesis = BlockCommits::default()
        .commit_genesis(branch, |state_root| {
            Ok(Header {
                state_root,
                ..Default::default()
            })
        })
        .unwrap();
    Header {
        state_root: genesis.root,
        ..Default::default()
    }
}

/// Write `alloc`'s accounts on `branch`, without committing: what
/// the node commits as block 0, and what a prefill commits as its alloc
/// commit, before its archives.
///
/// Both cells are written for every account, including a zero nonce, so even
/// an account funded with zero exists.
pub fn write_alloc(
    store: &HostStore,
    branch: BranchId,
    alloc: impl IntoIterator<Item = GenesisAccount>,
) -> Result<(), StoreError> {
    for account in alloc {
        let cells = vec![
            (
                CellName::from(CELL_BALANCE),
                Cell::field(TypeId::U256, account.balance.to_be_bytes::<32>().to_vec()),
            ),
            (
                CellName::from(CELL_NONCE),
                Cell::field(TypeId::U64, account.nonce.to_be_bytes().to_vec()),
            ),
        ];
        // Genesis is not a metered transaction; it is the state every metered
        // transaction starts from.
        store.create(
            branch,
            record_key(account.address.into_array()),
            cells,
            None,
        )?;
    }
    Ok(())
}

/// Get `store` ready to run the chain with genesis `header`,
/// or refuse it with what to do instead.
///
/// `prefill` is `None` for a chain whose genesis file has no
/// `config.arkiv.prefilledBlockZeroStateRoot`. For a prefilled chain it is the
/// genesis file's [prefill hash] (see `ArkivChainSpec::prefill_genesis_hash`),
/// which must match the one the prefill recorded: otherwise the file was
/// edited after the prefill. Such an edit, to `alloc` say, is invisible
/// everywhere else, because a prefilled block 0 takes its root from the file
/// rather than from `alloc`, so block 0's hash does not change.
///
/// Only a fresh store of a chain that is not prefilled is written to, with
/// its allocation and header. Reopening checks the original genesis row
/// before exposing the block-to-commit mapping.
///
/// [prefill hash]: arkiv_golemdb_state::prefill::CELL_GENESIS_HASH
pub fn prepare_genesis(
    store: &HostStore,
    header: &Header,
    prefill: Option<[u8; 32]>,
    alloc: impl IntoIterator<Item = GenesisAccount>,
) -> eyre::Result<BlockCommits> {
    eyre::ensure!(header.number == 0, "Arkiv requires genesis at block 0");
    let block_zero = header.hash_slow();
    let genesis_hash = block_zero.0;
    let commits = match classify(store, genesis_hash)? {
        StoreState::GolemDbInitialized => match prefill {
            None => {
                let commits = BlockCommits::default();
                let seed =
                    |e| eyre::eyre!("seed the Arkiv store with the genesis allocation: {e:?}");
                let branch = OwnedBranch::begin(store).map_err(seed)?;
                write_alloc(store, branch.id(), alloc).map_err(seed)?;
                commits.commit_genesis(branch, |_| Ok(header.clone()))?;
                return Ok(commits);
            }
            Some(_) => eyre::bail!(
                "the genesis file sets config.arkiv.prefilledBlockZeroStateRoot, so this chain's \
                 block 0 comes from a prefill, but the Arkiv store is empty. Run `arkiv-reth \
                 prefill` into this store first"
            ),
        },
        StoreState::ArkivPrefilling { done, total } => eyre::bail!(
            "the Arkiv store holds an unfinished prefill: {done} of {total} archives are in. Run \
             `arkiv-reth prefill` again to resume it"
        ),
        StoreState::ArkivPrefillDone => eyre::bail!(
            "the Arkiv store holds a finished prefill whose block 0 is not finalized yet. Run \
             `arkiv-reth prefill --finalize`"
        ),
        StoreState::ArkivInitialized => {
            let recorded =
                arkiv_golemdb_state::prefill::read(&**store, ReadTarget::Commit(store.head()))
                    .map_err(|e| eyre::eyre!("read the Arkiv store's prefill record: {e:?}"))?;
            match (prefill, recorded) {
                (None, None) => BlockCommits::default(),
                (None, Some(_)) => eyre::bail!(
                    "the Arkiv store was prefilled, but the genesis file has no config.arkiv.prefilledBlockZeroStateRoot"
                ),
                (Some(file), Some(counters)) if counters.genesis_hash == file => {
                    eyre::ensure!(counters.total == counters.commits, "unfinished prefill");
                    BlockCommits::after_prefill(counters.total)?
                }
                (Some(file), Some(counters)) => eyre::bail!(
                    "the genesis file changed after the prefill: its contents hash to {}, but \
                     the prefill ran with a file hashing to {}. An edit to alloc or any other \
                     field does not reach a prefilled chain, whose block 0 is fixed. Use the \
                     genesis file the prefill finalized",
                    B256::from(file),
                    B256::from(counters.genesis_hash)
                ),
                (Some(_), None) => eyre::bail!(
                    "the genesis file sets config.arkiv.prefilledBlockZeroStateRoot, but the Arkiv \
                     store holds no prefill. Use the store the prefill finalized"
                ),
            }
        }
        StoreState::ArkivPrefilledOtherBlockZero => match prefill {
            None => eyre::bail!(
                "the Arkiv store was prefilled, but the genesis file has no \
                 config.arkiv.prefilledBlockZeroStateRoot, so none of the store's commits is this \
                 file's block 0 {block_zero}. Use the genesis file the prefill finalized"
            ),
            Some(_) => eyre::bail!(
                "the Arkiv store's prefill was finalized as another block 0 than this genesis \
                 file's {block_zero}: the file's prefilledBlockZeroStateRoot is not the store's \
                 root. Use the genesis file the prefill finalized, or a new store if this one \
                 belongs to another chain"
            ),
        },
        StoreState::ArkivPrefillInconsistent { done, total, head } => eyre::bail!(
            "the Arkiv store's prefill record does not fit its commits: it counts {done} of \
             {total} archives, but the head is commit {head}. The store is damaged; prefill again \
             into a new store"
        ),
        StoreState::ForeignChain => eyre::bail!(
            "the Arkiv store holds another chain: none of its commits is this chain's genesis \
             block {block_zero}. Use a new store, such as a new GolemDB directory"
        ),
    };
    eyre::ensure!(
        commits.genesis_header(store)? == *header,
        "the stored genesis header differs from the chain spec"
    );
    Ok(commits)
}

fn first_header(store: &HostStore) -> eyre::Result<Option<Header>> {
    let Some(row) = store
        .segment_get(segments::HEADERS, SegmentAddress::Ordinal(0))
        .map_err(|e| eyre::eyre!("read genesis header: {e:?}"))?
    else {
        return Ok(None);
    };
    let header = segments::decode_header(&row)?;
    eyre::ensure!(header.number == 0, "expected genesis at header ordinal 0");
    Ok(Some(header))
}

/// What a store holds, as far as starting this chain on it goes.
///
/// A prefill writes its archives as commits before block 0, so a store can be
/// partway through one. These states tell that apart from a finished chain and
/// from stores the chain cannot run on; [`classify`] decides which one a store
/// is in.
///
/// A prefilled store has a fixed layout: commit 1 is the alloc, commits
/// `2 ..= 1 + total` are the archives, and commit `2 + total` is block 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreState {
    /// Only commit 0, GolemDB's own settings: nothing of Arkiv's yet.
    GolemDbInitialized,
    /// A prefill has committed `done` of its `total` archives and has more to
    /// do.
    ArkivPrefilling { done: u64, total: u64 },
    /// A prefill has committed every archive, but block 0 is not finalized.
    ArkivPrefillDone,
    /// Header 0 matches this chain's genesis.
    ArkivInitialized,
    /// A finished prefill whose block 0 has another hash
    /// than this chain's. Either the node was started with a genesis file other
    /// than the one the prefill finalized, or the store belongs to another
    /// prefilled chain.
    ArkivPrefilledOtherBlockZero,
    /// A prefill record that does not fit the store's commits: more archives
    /// counted than the total, or a head the count does not explain. The store
    /// is damaged.
    ArkivPrefillInconsistent { done: u64, total: u64, head: u64 },
    /// Commits beyond commit 0, none of them this chain's block 0, and no
    /// prefill record: another chain's store.
    ForeignChain,
}

/// Which [`StoreState`] `store` is in, for the chain whose block 0 hashes to
/// `genesis_hash`.
///
/// Checked top to bottom:
///
/// 1. header 0 hashes to `genesis_hash` → [`StoreState::ArkivInitialized`];
/// 2. only commit 0 → [`StoreState::GolemDbInitialized`];
/// 3. no prefill record → [`StoreState::ForeignChain`];
/// 4. the head at commit `1 + done`, with `done` at most the total →
///    [`StoreState::ArkivPrefilling`], or [`StoreState::ArkivPrefillDone`] once
///    every archive is in;
/// 5. every archive in and a different header 0 at commit `2 + total` →
///    [`StoreState::ArkivPrefilledOtherBlockZero`];
/// 6. anything else → [`StoreState::ArkivPrefillInconsistent`].
///
/// The genesis header is looked up first, so a store that already runs this
/// chain is never held up by its prefill record, which no longer matters once
/// block 0 exists.
pub fn classify(store: &HostStore, genesis_hash: [u8; 32]) -> eyre::Result<StoreState> {
    let read =
        |what: &str, e: &dyn core::fmt::Debug| eyre::eyre!("read the Arkiv store's {what}: {e:?}");
    let first = first_header(store)?;
    if first
        .as_ref()
        .is_some_and(|header| header.hash_slow().0 == genesis_hash)
    {
        return Ok(StoreState::ArkivInitialized);
    }
    let head = store.head();
    if head == CommitId::GENESIS {
        return Ok(StoreState::GolemDbInitialized);
    }
    let Some(counters) = arkiv_golemdb_state::prefill::read(&**store, ReadTarget::Commit(head))
        .map_err(|e| read("prefill record", &e))?
    else {
        return Ok(StoreState::ForeignChain);
    };
    let (done, total) = (counters.commits, counters.total);
    if first.is_none() && done <= total && Some(head.0) == done.checked_add(1) {
        return Ok(if done < total {
            StoreState::ArkivPrefilling { done, total }
        } else {
            StoreState::ArkivPrefillDone
        });
    }
    let block_zero = total.checked_add(2).map(CommitId);
    if done == total
        && let Some(block_zero) = block_zero
        && head >= block_zero
        && first.is_some()
    {
        return Ok(StoreState::ArkivPrefilledOtherBlockZero);
    }
    Ok(StoreState::ArkivPrefillInconsistent {
        done,
        total,
        head: head.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GolemAccounts;

    const ALICE: Address = Address::repeat_byte(0xaa);

    fn store() -> HostStore {
        crate::testkit::memory_golemdb()
    }

    fn alice(balance: u64) -> Vec<GenesisAccount> {
        vec![GenesisAccount {
            address: ALICE,
            balance: U256::from(balance),
            nonce: 0,
        }]
    }

    #[test]
    fn genesis_accounts_come_from_alloc_in_address_order() {
        let funded = alloy_genesis::GenesisAccount {
            balance: U256::from(2),
            ..Default::default()
        };
        let used = alloy_genesis::GenesisAccount {
            nonce: Some(3),
            ..Default::default()
        };
        let alloc = BTreeMap::from([
            (Address::repeat_byte(2), funded),
            (Address::repeat_byte(1), used),
        ]);
        let account = |byte, balance: u64, nonce| GenesisAccount {
            address: Address::repeat_byte(byte),
            balance: U256::from(balance),
            nonce,
        };
        assert_eq!(
            GenesisAccount::from_alloc(&alloc).collect::<Vec<_>>(),
            vec![account(1, 0, 3), account(2, 2, 0)]
        );
    }

    #[test]
    fn genesis_must_be_in_the_expected_commit() {
        let store = store();
        let header = seed_genesis(&store, alice(5));
        assert_eq!(
            BlockCommits::default().genesis_header(&store).unwrap(),
            header
        );
        store.commit(store.begin(None).unwrap()).unwrap();
        assert!(
            BlockCommits::after_prefill(0)
                .unwrap()
                .genesis_header(&store)
                .is_err()
        );
    }

    #[test]
    fn a_funded_account_is_readable_at_the_genesis_commit() {
        let store = store();
        seed_genesis(&store, alice(1_000));
        let commit = store.head();

        let accounts = GolemAccounts::new(store.clone(), commit);
        let account = accounts.account(ALICE).expect("read").expect("funded");
        assert_eq!(account.balance, U256::from(1_000));
        assert_eq!(account.nonce, 0);
    }

    #[test]
    fn the_genesis_commit_is_reachable_by_the_block_hash() {
        let store = store();
        let hash = seed_genesis(&store, alice(1)).hash_slow().0;
        assert_eq!(
            BlockCommits::default().by_hash(&store, hash).unwrap(),
            Some(store.head())
        );
    }

    /// A restart must not re-apply genesis over live state.
    #[test]
    fn a_store_that_already_has_a_commit_is_left_alone() {
        let store = store();
        let header = seed_genesis(&store, alice(1_000));
        prepare_genesis(&store, &header, None, alice(9_999)).unwrap();
        assert_eq!(store.head(), CommitId(1));
        let head = store.head();
        let accounts = GolemAccounts::new(store.clone(), head);
        assert_eq!(
            accounts
                .account(ALICE)
                .expect("read")
                .expect("funded")
                .balance,
            U256::from(1_000),
            "and the original balance stands",
        );
    }

    /// An account allocated zero still exists, because the cells are written.
    /// Nothing else distinguishes it from an address nobody has heard of.
    #[test]
    fn an_account_allocated_zero_still_exists() {
        let store = store();
        seed_genesis(&store, alice(0));
        let commit = store.head();

        let accounts = GolemAccounts::new(store, commit);
        assert!(accounts.account(ALICE).expect("read").is_some());
        assert!(
            accounts
                .account(Address::repeat_byte(0xbb))
                .expect("read")
                .is_none(),
            "an address with no allocation is not an account",
        );
    }
}

#[cfg(test)]
mod root_tests {
    use super::*;
    use arkiv_interfaces::primitives::UserBalance;
    use arkiv_interfaces::statemanager::{AccountBalancesStore, ReadMode};

    /// The header is going to carry `SealedCommit.state_root`, so moving a
    /// balance has to move that root. If it does not, every block advertises
    /// the same root and the field says nothing about the state behind it.
    #[test]
    fn a_balance_change_moves_the_sealed_state_root() {
        let store = crate::testkit::memory_golemdb();
        let header = seed_genesis(
            &store,
            vec![GenesisAccount {
                address: Address::repeat_byte(0xaa),
                balance: U256::from(1_000),
                nonce: 0,
            }],
        );

        // A block that writes nothing.
        let idle = store.begin(Some(store.head())).expect("begin");
        let idle_root = store.seal(idle).expect("seal").state_root;
        store.discard(idle).expect("discard");

        // A block that moves a balance.
        let spent = store.begin(Some(store.head())).expect("begin");
        let mut view = arkiv_golemdb_state::GolemStateView::new(
            store.clone(),
            spent,
            store.head(),
            arkiv_interfaces::statemanager::BlockRef::new(1, header.hash_slow().0),
        );
        view.fetch_sub_balance([0xaa; 20], UserBalance::from_u64(1))
            .expect("debit");
        assert_eq!(
            view.get_balance([0xaa; 20], ReadMode::ViewWithOverlay)
                .expect("read"),
            UserBalance::from_u64(999),
            "the write landed",
        );
        drop(view);
        let spent_root = store.seal(spent).expect("seal").state_root;

        assert_ne!(
            idle_root, spent_root,
            "a moved balance has to move the sealed state root",
        );
    }
}

#[cfg(test)]
mod classify_tests {
    use super::*;
    use arkiv_golemdb_state::prefill;

    fn header(marker: u64) -> Header {
        Header {
            timestamp: marker,
            ..Default::default()
        }
    }

    fn append_header(store: &HostStore, branch: BranchId, header: &Header) {
        store.seal(branch).unwrap();
        store
            .segment_append(
                branch,
                segments::HEADERS,
                Some(SegmentKey(header.hash_slow().0)),
                segments::encode_header(header),
            )
            .unwrap();
    }

    /// One commit that writes a fresh account record: what any block does.
    fn commit_something(store: &HostStore, header: Option<Header>) {
        let branch = store.begin(None).unwrap();
        let account = [store.head().0 as u8; 20];
        store
            .create(
                branch,
                record_key(account),
                vec![(
                    CellName::from(CELL_NONCE),
                    Cell::field(TypeId::U64, 1u64.to_be_bytes().to_vec()),
                )],
                None,
            )
            .unwrap();
        if let Some(header) = header {
            append_header(store, branch, &header);
        }
        store.commit(branch).unwrap();
    }

    /// A prefill of `total` archives with `done` of them committed: the alloc
    /// commit, then one commit per archive.
    fn prefill(store: &HostStore, total: u64, done: u64) {
        let alloc = store.begin(None).unwrap();
        prefill::start(&**store, alloc, total, [0x4f; 32]).unwrap();
        store.commit(alloc).unwrap();
        for _ in 0..done {
            let archive = store.begin(None).unwrap();
            prefill::bump(&**store, archive).unwrap();
            store.commit(archive).unwrap();
        }
    }

    /// A named example store: how to build it, and the state it is in.
    type Case<'a> = (&'a str, &'a dyn Fn(&HostStore), StoreState);

    /// Every example store from #319.
    #[test]
    fn every_state_is_classified() {
        let state = |build: &dyn Fn(&HostStore)| {
            let store = crate::testkit::memory_golemdb();
            build(&store);
            classify(&store, header(7).hash_slow().0).unwrap()
        };
        let cases: [Case; 11] = [
            ("fresh", &|_| {}, StoreState::GolemDbInitialized),
            (
                "alloc only",
                &|s| prefill(s, 3, 0),
                StoreState::ArkivPrefilling { done: 0, total: 3 },
            ),
            (
                "crashed after A1",
                &|s| prefill(s, 3, 2),
                StoreState::ArkivPrefilling { done: 2, total: 3 },
            ),
            (
                "every archive in",
                &|s| prefill(s, 3, 3),
                StoreState::ArkivPrefillDone,
            ),
            (
                "prefilled, finalized and running",
                &|s| {
                    prefill(s, 3, 3);
                    commit_something(s, Some(header(7)));
                    commit_something(
                        s,
                        Some(Header {
                            number: 1,
                            ..Default::default()
                        }),
                    );
                },
                StoreState::ArkivInitialized,
            ),
            (
                "not prefilled, running",
                &|s| {
                    commit_something(s, Some(header(7)));
                    commit_something(
                        s,
                        Some(Header {
                            number: 1,
                            ..Default::default()
                        }),
                    );
                },
                StoreState::ArkivInitialized,
            ),
            (
                "another chain",
                &|s| {
                    commit_something(s, Some(self::header(8)));
                    commit_something(
                        s,
                        Some(Header {
                            number: 1,
                            ..Default::default()
                        }),
                    );
                },
                StoreState::ForeignChain,
            ),
            (
                // Block 0 with a hash other than the one asked for: the
                // same store, whether it is another prefilled chain's or this
                // chain's under a genesis file without its prefilled root.
                "another prefilled chain, running",
                &|s| {
                    prefill(s, 2, 2);
                    commit_something(s, Some(self::header(8)));
                    commit_something(
                        s,
                        Some(Header {
                            number: 1,
                            ..Default::default()
                        }),
                    );
                },
                StoreState::ArkivPrefilledOtherBlockZero,
            ),
            (
                "a record that counts past its total",
                &|s| {
                    let branch = s.begin(None).unwrap();
                    let count = |n: u64| Cell::field(TypeId::U64, n.to_be_bytes().to_vec());
                    s.create(
                        branch,
                        prefill::RECORD_KEY,
                        vec![
                            (CellName::from(prefill::CELL_TOTAL), count(3)),
                            (CellName::from(prefill::CELL_COMMITS), count(4)),
                            (
                                CellName::from(prefill::CELL_GENESIS_HASH),
                                Cell::field(TypeId::BYTES32, vec![0x4f; 32]),
                            ),
                        ],
                        None,
                    )
                    .unwrap();
                    s.commit(branch).unwrap();
                    for _ in 0..4 {
                        commit_something(s, None);
                    }
                },
                StoreState::ArkivPrefillInconsistent {
                    done: 4,
                    total: 3,
                    head: 5,
                },
            ),
            (
                "commits the count does not explain",
                &|s| {
                    prefill(s, 3, 1);
                    commit_something(s, None);
                    commit_something(s, None);
                },
                StoreState::ArkivPrefillInconsistent {
                    done: 1,
                    total: 3,
                    head: 4,
                },
            ),
            (
                // Once block 0 exists the record no longer matters, so even a
                // damaged one cannot stop the node.
                "running, with a damaged prefill record",
                &|s| {
                    let branch = s.begin(None).unwrap();
                    s.create(
                        branch,
                        prefill::RECORD_KEY,
                        vec![(
                            CellName::from(prefill::CELL_TOTAL),
                            Cell::field(TypeId::BYTES, vec![1]),
                        )],
                        None,
                    )
                    .unwrap();
                    append_header(s, branch, &header(7));
                    s.commit(branch).unwrap();
                },
                StoreState::ArkivInitialized,
            ),
        ];
        for (name, build, expected) in cases {
            assert_eq!(state(build), expected, "{name}");
        }
    }

    /// What starting the node on each kind of store does. `PREFILLED` is a
    /// genesis file with `prefilledBlockZeroStateRoot`, whose prefill hash is
    /// the one [`prefill`] records; `PLAIN` is one without the field.
    #[test]
    fn the_node_starts_only_on_a_store_that_runs_this_chain() {
        const PREFILLED: Option<[u8; 32]> = Some([0x4f; 32]);
        const PLAIN: Option<[u8; 32]> = None;
        let alice = || {
            [GenesisAccount {
                address: alloy_primitives::Address::repeat_byte(0xaa),
                balance: alloy_primitives::U256::from(1),
                nonce: 0,
            }]
        };
        let temporary = crate::testkit::memory_golemdb();
        let branch = OwnedBranch::begin(&temporary).unwrap();
        write_alloc(&temporary, branch.id(), alice()).unwrap();
        let header = Header {
            state_root: branch.seal().unwrap().state_root.into(),
            ..Default::default()
        };
        let ours = header.hash_slow().0;
        let refused = |build: &dyn Fn(&HostStore), prefill, expected: &str| {
            let store = crate::testkit::memory_golemdb();
            build(&store);
            let head = store.head();
            let error = prepare_genesis(&store, &header, prefill, alice())
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{expected}: {error}");
            assert_eq!(store.head(), head, "a refusal writes nothing");
        };
        refused(
            &|_| {},
            PREFILLED,
            "Run `arkiv-reth prefill` into this store first",
        );
        refused(&|s| prefill(s, 3, 2), PLAIN, "2 of 3 archives are in");
        refused(&|s| prefill(s, 3, 2), PREFILLED, "2 of 3 archives are in");
        refused(
            &|s| prefill(s, 3, 3),
            PREFILLED,
            "Run `arkiv-reth prefill --finalize`",
        );

        // A store prefilled and finalized as block 0 `OTHER`. Started with a
        // file without the field, whose block 0 is `OURS`; or with one whose
        // prefilled root is another.
        let finalized_elsewhere = |s: &HostStore| {
            prefill(s, 3, 3);
            commit_something(s, Some(self::header(8)));
        };
        refused(
            &finalized_elsewhere,
            PLAIN,
            "the Arkiv store was prefilled, but the genesis file has no \
             config.arkiv.prefilledBlockZeroStateRoot",
        );
        refused(
            &finalized_elsewhere,
            PREFILLED,
            "the Arkiv store's prefill was finalized as another block 0",
        );

        // A finalized prefill, started with a genesis file edited since: say an
        // account added to alloc. Block 0's hash is the same, so only the
        // recorded prefill hash tells.
        let finalized = |s: &HostStore| {
            prefill(s, 3, 3);
            commit_something(s, Some(header.clone()));
        };
        refused(
            &finalized,
            Some([0x99; 32]),
            "the genesis file changed after the prefill",
        );

        let damaged = |s: &HostStore| {
            prefill(s, 3, 1);
            commit_something(s, None);
        };
        refused(
            &damaged,
            PREFILLED,
            "it counts 1 of 3 archives, but the head is commit 3",
        );
        refused(
            &|s| commit_something(s, Some(self::header(8))),
            PLAIN,
            "the Arkiv store holds another chain",
        );

        // A fresh store of a chain without prefill gets its genesis commit, as
        // before; a restart then leaves it alone.
        let store = crate::testkit::memory_golemdb();
        let commits = prepare_genesis(&store, &header, PLAIN, alice()).unwrap();
        assert_eq!(commits.by_hash(&store, ours).unwrap(), Some(CommitId(1)));
        assert_eq!(commits.head_header(&store).unwrap(), header);
        assert_eq!(
            prepare_genesis(&store, &header, PLAIN, alice()).unwrap(),
            commits
        );
        assert_eq!(store.head(), CommitId(1), "the restart wrote nothing");

        // A legacy store has the right root but no header row.
        refused(
            &|s| {
                let branch = OwnedBranch::begin(s).unwrap();
                write_alloc(s, branch.id(), alice()).unwrap();
                branch.commit().unwrap();
            },
            PLAIN,
            "the Arkiv store holds another chain",
        );
    }

    #[test]
    fn invalid_genesis_is_never_published() {
        let store = crate::testkit::memory_golemdb();
        for number in [1, 0] {
            let header = Header {
                number,
                state_root: B256::repeat_byte(7),
                ..Default::default()
            };
            assert!(prepare_genesis(&store, &header, None, []).is_err());
            assert_eq!(store.head(), CommitId::GENESIS);
            assert_eq!(
                store
                    .segment_get(segments::HEADERS, SegmentAddress::Ordinal(0))
                    .unwrap(),
                None
            );
        }
    }

    #[test]
    fn only_commits_from_genesis_have_heights() {
        for (commits, first) in [
            (BlockCommits::default(), 1),
            (BlockCommits::after_prefill(2).unwrap(), 4),
        ] {
            assert_eq!(commits.height(CommitId(first - 1)), None);
            assert_eq!(commits.commit(0), Some(CommitId(first)));
            assert_eq!(commits.height(commits.commit(42).unwrap()), Some(42));
            assert_eq!(commits.commit(u64::MAX), None);
        }
        assert!(BlockCommits::after_prefill(u64::MAX).is_err());
    }
}
