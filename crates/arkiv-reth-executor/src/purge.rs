//! The purge step's engine: it removes the expired entities a [`PurgeStrategy`]
//! lists, in order, within its budget. It is the same for every strategy.

use std::collections::VecDeque;

use arkiv_interfaces::primitives::{EntityAddress, Gas};
use arkiv_interfaces::purge::{EXPIRES_AT, PurgeReport, PurgeStrategy, expired_filter};
use arkiv_interfaces::statemanager::{EntityDeletion, EntityStore, ReadMode, StateView};
use arkiv_interfaces::store::{
    BranchId, Budget, CommitId, Page, Query, Sort, SortDirection, Store, TypeId,
};
use arkiv_reth_statemanager::{HostStore, host_manager};
use reth_ethereum::evm::primitives::Database;

/// Run `strategy` on the branch of the block at `height` with `gas_limit`, over
/// the parent's commit `base`. An account change, which a deletion never makes,
/// fails the block.
pub(crate) fn step<DB: Database>(
    store: &HostStore,
    branch: BranchId,
    base: CommitId,
    db: &mut DB,
    height: u64,
    gas_limit: Gas,
    strategy: PurgeStrategy,
) -> Result<PurgeReport, String> {
    let PurgeStrategy::ExpiryOrder {
        max_block_gas_percent,
    } = strategy;
    let mut view = host_manager(store, branch, db, crate::parent_ref(height))
        .map_err(|e| format!("open the purge's view: {e:?}"))?;
    let candidates = expired(store, base, height);
    let purge_budget = purge_budget(gas_limit, max_block_gas_percent);
    let report = remove_expired(&mut view, height, candidates, purge_budget)?;
    StateView::commit(&mut view).map_err(|e| format!("commit the purge: {e:?}"))?;
    let accounts = view
        .finish()
        .map_err(|e| format!("close the purge's view: {e:?}"))?;
    if !accounts.is_empty() {
        return Err(format!(
            "the purge changed {} accounts, which a block cannot take after its transactions",
            accounts.len()
        ));
    }
    Ok(report)
}

/// The most gas a block's purge may use: `percent` of its `gas_limit`, rounded
/// down.
fn purge_budget(gas_limit: Gas, percent: u8) -> Gas {
    let budget = u128::from(gas_limit) * u128::from(percent) / 100;
    Gas::try_from(budget).unwrap_or(gas_limit)
}

/// Remove `candidates` in order, each for at most what is left of
/// `purge_budget`, until one costs more. One that this block's transactions
/// already removed is skipped at no cost, even if they created a new entity
/// under its key.
pub(crate) fn remove_expired<V: EntityStore>(
    view: &mut V,
    height: u64,
    candidates: impl IntoIterator<Item = Result<EntityAddress, String>>,
    purge_budget: Gas,
) -> Result<PurgeReport, String> {
    let mut report = PurgeReport {
        budget: purge_budget,
        ..PurgeReport::default()
    };
    for key in candidates {
        let key = key?;
        let still_expired = view
            .get_entity_system_fields(key, ReadMode::ViewWithOverlay)
            .map_err(|e| format!("read a purge candidate: {e:?}"))?
            .into_value()
            .is_some_and(|stored| stored.entity.expires_at <= height);
        if !still_expired {
            continue;
        }
        let left = Budget(purge_budget.saturating_sub(report.work));
        match view
            .delete_entity(key, left)
            .map_err(|e| format!("delete an expired entity: {e:?}"))?
        {
            EntityDeletion::Deleted { cost } => {
                report.work += cost.0;
                report.removed += 1;
            }
            EntityDeletion::OverBudget { spent } => {
                report.work += spent.0;
                report.stopped_at = Some(key);
                break;
            }
        }
    }
    Ok(report)
}

/// The most records GolemDB returns for one query, its `MAX_QUERY_LIMIT`: a
/// larger page fails.
const PAGE: u64 = 100;

/// The `expiry_order` strategy's candidates: entities whose expiry block is at
/// most `height` in commit `at`, the oldest expiry first and ties in creation
/// order. Read a page at a time, only as far as the engine takes them; each
/// page reads every expired entity stored.
pub(crate) fn expired(
    store: &HostStore,
    at: CommitId,
    height: u64,
) -> impl Iterator<Item = Result<EntityAddress, String>> + '_ {
    let mut query = Query {
        filter: expired_filter(height),
        sort: Some(Sort {
            cell: EXPIRES_AT.into(),
            type_id: TypeId::U64,
            direction: SortDirection::Ascending,
        }),
        page: Page {
            offset: 0,
            limit: PAGE,
        },
        // Only the record's key is used, which every record carries; one small
        // cell keeps the page small.
        projection: Some(vec![EXPIRES_AT.into()]),
        total_matched: false,
    };
    let mut page = VecDeque::new();
    let mut last_page = false;
    std::iter::from_fn(move || {
        if page.is_empty() && !last_page {
            match store.query(Some(at), &query, None) {
                Ok(result) => {
                    let records = result.into_value().records;
                    last_page = (records.len() as u64) < PAGE;
                    query.page.offset += records.len() as u64;
                    page.extend(records.into_iter().map(|record| record.key.0));
                }
                Err(error) => {
                    last_page = true;
                    return Some(Err(format!("find expired entities: {error:?}")));
                }
            }
        }
        page.pop_front().map(Ok)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkiv_golemdb_state::GolemStateView;
    use arkiv_interfaces::entity::{Attribute, AttributeValue, CreationFlags, Entity};
    use arkiv_interfaces::primitives::Hash;
    use arkiv_interfaces::statemanager::{BlockRef, EntityUpdates};
    use arkiv_interfaces::store::{RecordKey, StoreError};

    /// The height the tests purge at.
    const HEIGHT: u64 = 10;

    /// An entity expiring at `expires_at`, with `indexed` indexed attributes.
    fn entity(key: u8, expires_at: u64, indexed: usize) -> Entity {
        Entity {
            key: [key; 32],
            creator: [1; 20],
            owner: [1; 20],
            created_at: 1,
            updated_at: 1,
            expires_at,
            creation_flags: CreationFlags::NONE,
            attributes: (0..indexed)
                .map(|n| Attribute::new(format!("a{n}").into_bytes(), AttributeValue::U64(1)))
                .collect(),
        }
    }

    /// A view on `branch`, over `store`'s head.
    fn view_on(store: &HostStore, branch: BranchId) -> GolemStateView<HostStore> {
        GolemStateView::new(
            store.clone(),
            branch,
            store.head(),
            BlockRef::new(HEIGHT - 1, Hash::default()),
        )
    }

    /// A view on a new branch over `store`'s head.
    fn view(store: &HostStore) -> GolemStateView<HostStore> {
        view_on(store, store.begin(None).expect("begin"))
    }

    /// A GolemDB store holding `entities`, committed.
    fn store_with(entities: impl IntoIterator<Item = Entity>) -> HostStore {
        with_entities(crate::tests::empty_host_store(1), entities)
    }

    /// `store` with `entities` added, committed.
    fn with_entities(store: HostStore, entities: impl IntoIterator<Item = Entity>) -> HostStore {
        let branch = arkiv_reth_statemanager::OwnedBranch::begin(&store).unwrap();
        let mut view = view_on(&store, branch.id());
        for entity in entities {
            view.update_entity(EntityUpdates::create(entity))
                .expect("create");
        }
        StateView::commit(&mut view).expect("stage");
        arkiv_reth_statemanager::BlockCommits::default()
            .commit_genesis(branch, |state_root| {
                Ok(alloy_consensus::Header {
                    state_root,
                    ..Default::default()
                })
            })
            .unwrap();
        store
    }

    fn stored(view: &GolemStateView<HostStore>, key: u8) -> bool {
        view.get_entity([key; 32], ReadMode::ViewWithOverlay)
            .expect("read")
            .into_value()
            .is_some()
    }

    /// What GolemDB charges to delete entity `key`, read from the receipt of a
    /// deletion on a branch of its own.
    fn deletion_cost(store: &HostStore, key: u8) -> Gas {
        let branch = store.begin(None).expect("begin");
        let deleted = store
            .delete(branch, RecordKey([key; 32]), None, None)
            .expect("delete");
        store.discard(branch).expect("discard");
        deleted.receipt.cost.0
    }

    fn keys(keys: &[u8]) -> Vec<Result<EntityAddress, String>> {
        keys.iter().map(|key| Ok([*key; 32])).collect()
    }

    /// What counts against the budget is what GolemDB charges. A deletion that
    /// exactly fills it is made. The next one is not, and ends the purge even
    /// if a later one would fit.
    #[test]
    fn deletions_stop_at_the_first_that_does_not_fit_the_budget() {
        let store = store_with([
            entity(1, HEIGHT, 0),
            entity(2, HEIGHT, 2),
            entity(3, HEIGHT, 0),
        ]);
        let first = deletion_cost(&store, 3);
        let both = first + deletion_cost(&store, 2);
        assert!(deletion_cost(&store, 1) < both - first, "1 is the cheaper");

        let mut view = view(&store);
        let report = remove_expired(&mut view, HEIGHT, keys(&[3, 2, 1]), both).unwrap();
        assert_eq!(
            report,
            PurgeReport {
                removed: 2,
                work: both,
                budget: both,
                stopped_at: Some([1; 32]),
            }
        );
        assert!(!stored(&view, 3) && !stored(&view, 2));
        assert!(stored(&view, 1), "removed past the budget");

        let mut view = self::view(&store);
        let report = remove_expired(&mut view, HEIGHT, keys(&[3, 2, 1]), both - 1).unwrap();
        assert_eq!((report.removed, report.stopped_at), (1, Some([2; 32])));
        assert!(stored(&view, 2), "removed past the budget");
        assert!(stored(&view, 1), "skipped ahead to one that fits");
        // What GolemDB charged for the one that did not fit counts too.
        let left = Budget(both - 1 - first);
        let branch = store.begin(None).expect("begin");
        let spent = match store.delete(branch, RecordKey([2; 32]), None, Some(left)) {
            Err(StoreError::OutOfBudget { spent }) => spent.0,
            other => panic!("{other:?}"),
        };
        assert!(spent > 0, "the refusal was free");
        assert_eq!(report.work, first + spent);
    }

    /// The old purge transaction runs first and may have removed a candidate,
    /// and a prefilled entity's key can then be created again. Neither uses the
    /// budget, stops the purge or loses the new entity.
    #[test]
    fn a_candidate_the_block_already_removed_is_skipped() {
        let store = store_with([1, 2, 3].map(|key| entity(key, HEIGHT, 0)));
        let cost = deletion_cost(&store, 3);
        let mut view = view(&store);
        for change in [
            EntityUpdates::deletion([1; 32]),
            EntityUpdates::deletion([2; 32]),
            EntityUpdates::create(entity(2, HEIGHT + 1, 0)),
        ] {
            view.update_entity(change).expect("the block's change");
        }

        // The new entity comes while the budget could still pay for deleting it,
        // the one that is gone when nothing is left.
        let report = remove_expired(&mut view, HEIGHT, keys(&[2, 3, 1]), cost).unwrap();

        assert_eq!(
            report,
            PurgeReport {
                removed: 1,
                work: cost,
                budget: cost,
                stopped_at: None,
            }
        );
        assert!(stored(&view, 2), "removed an entity that has not expired");
        assert!(!stored(&view, 3));
    }

    #[test]
    fn no_candidates_remove_nothing() {
        let store = store_with([entity(1, HEIGHT, 0)]);
        let mut view = view(&store);

        let report = remove_expired(&mut view, HEIGHT, keys(&[]), Gas::MAX).unwrap();

        assert_eq!(
            report,
            PurgeReport {
                budget: Gas::MAX,
                ..PurgeReport::default()
            }
        );
        assert!(stored(&view, 1));
    }

    /// Build block `height` over `store` with `purge`, and save it.
    fn save_block(store: &HostStore, height: u64, gas_limit: Gas, purge: Option<PurgeStrategy>) {
        use alloy_evm::Evm;
        use arkiv_reth_statemanager::{BlockSeals, ExecutionKey};

        let seals = std::sync::Arc::new(BlockSeals::default());
        let mut evm = crate::tests::sealing_evm_with(store, &seals, purge);
        let block = &mut evm.inner.ctx_mut().block;
        block.number = alloy_primitives::U256::from(height);
        block.gas_limit = gas_limit;
        evm.finish();
        let root = seals
            .root_of(&ExecutionKey::new(height, vec![]))
            .expect("the block is sealed");
        let header = alloy_consensus::Header {
            number: height,
            state_root: root.into(),
            ..Default::default()
        };
        let hash = header.hash_slow();
        let rows = arkiv_reth_statemanager::segments::rows_for_block(&header, &[], &[], &[], hash)
            .unwrap();
        seals
            .adopt(store, height, hash.0, root, &rows)
            .expect("adopt")
            .expect("the block is saved");
    }

    /// With no strategy in the genesis file, the step removes nothing.
    #[test]
    fn without_a_strategy_the_step_removes_nothing() {
        let store = store_with([entity(1, 1, 0)]);
        save_block(&store, 1, Gas::MAX, None);
        assert!(stored(&view(&store), 1));
    }

    /// A saved block's purge goes into the node's metrics: what it removed,
    /// the work it used, and the expired entities left after it.
    #[test]
    fn a_saved_block_records_its_purge_in_metrics() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        // Two expired entities and a budget for one, so one is left.
        let store = store_with([entity(1, 1, 0), entity(2, 1, 0)]);
        let one = deletion_cost(&store, 1);
        let expiry_order = PurgeStrategy::ExpiryOrder {
            max_block_gas_percent: 100,
        };
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            save_block(&store, 1, one, Some(expiry_order));
        });

        let recorded: std::collections::HashMap<String, DebugValue> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .map(|(key, _, _, value)| (key.key().name().to_owned(), value))
            .collect();
        assert_eq!(
            recorded,
            [
                ("arkiv_purge_removed_total", DebugValue::Counter(1)),
                ("arkiv_purge_work_total", DebugValue::Counter(one)),
                ("arkiv_purge_expired_left", DebugValue::Gauge(1.0.into())),
            ]
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
        );
    }

    /// `expiry_order` lists each entity expired at the height once, the oldest
    /// expiry first and ties in the order created, not key order, across pages,
    /// and none that expires later.
    #[test]
    fn expiry_order_lists_every_expired_entity_across_pages() {
        let expired_count = u8::try_from(PAGE).unwrap() + 20;
        let expires_at = |key: u8| HEIGHT - u64::from(key % 3);
        // Odd keys, then even ones: neither ascending nor descending.
        let (odd, even): (Vec<u8>, Vec<u8>) = (1..=expired_count).partition(|key| key % 2 == 1);
        let created = [odd, even].concat();
        let store = store_with(
            created
                .iter()
                .map(|key| entity(*key, expires_at(*key), 0))
                .chain([entity(expired_count + 1, HEIGHT + 1, 0)]),
        );

        let listed: Vec<EntityAddress> = expired(&store, store.head(), HEIGHT)
            .collect::<Result<_, _>>()
            .unwrap();

        let mut expected = created;
        // A stable sort: ties keep the order created.
        expected.sort_by_key(|key| expires_at(*key));
        let expected: Vec<EntityAddress> = expected.iter().map(|key| [*key; 32]).collect();
        assert_eq!(listed, expected);
    }

    /// The budget is a share of the block's own gas limit, and a block starts
    /// where the one before it stopped.
    #[test]
    fn each_block_spends_its_budget_on_the_backlog() {
        // Created in key order, expiring in the reverse order.
        let store = store_with([entity(1, 3, 0), entity(2, 2, 0), entity(3, 1, 0)]);
        let half = Some(PurgeStrategy::ExpiryOrder {
            max_block_gas_percent: 50,
        });
        let one = 2 * deletion_cost(&store, 1);
        let left = || [1, 2, 3].map(|key| stored(&view(&store), key));

        save_block(&store, 1, one - 2, half);
        assert_eq!(left(), [true, true, true], "the budget is short by 1");
        save_block(&store, 2, one, half);
        assert_eq!(left(), [true, true, false]);
        save_block(&store, 3, 2 * one, half);
        assert_eq!(left(), [false, false, false]);
    }

    /// At the prices and gas limit of every genesis file in the repository, the
    /// smallest budget covers the largest entity, so none blocks the purge, and
    /// no deletion is free, so the budget does limit it.
    #[test]
    fn the_smallest_budget_covers_the_largest_entity() {
        use arkiv_golemdb::{GolemDbConfig, GolemDbStore};
        use arkiv_interfaces::constants::ENTITY_MAX_ATTRIBUTES;
        use arkiv_reth_chainspec::{ArkivChainSpec, host_metering_schema};

        for genesis in [
            include_str!("../../../genesis/dev.json"),
            include_str!("../../../genesis/example.json"),
        ] {
            let spec = ArkivChainSpec::from_genesis(serde_json::from_str(genesis).unwrap())
                .expect("a valid genesis file");
            let config = GolemDbConfig {
                genesis: spec.golemdb().expect("GolemDB settings").clone(),
                segments: arkiv_reth_statemanager::segments::ALL
                    .iter()
                    .map(|&(name, columns)| arkiv_golemdb::SegmentSpec {
                        name: name.to_owned(),
                        columns,
                    })
                    .collect(),
                host_schemas: vec![host_metering_schema()],
            };
            let store = GolemDbStore::open_memory(&config).expect("open GolemDB");
            let largest = entity(1, HEIGHT, ENTITY_MAX_ATTRIBUTES);
            let smallest = entity(2, HEIGHT, 0);
            let store = with_entities(std::sync::Arc::new(store), [largest, smallest]);

            let cost = deletion_cost(&store, 1);
            let budget = purge_budget(spec.inner().genesis().gas_limit, 1);
            assert!(cost <= budget, "{cost} is more than {budget}");
            assert!(deletion_cost(&store, 2) > 0, "a free deletion");
        }
    }

    #[test]
    fn the_purge_budget_is_rounded_down_and_never_overflows() {
        assert_eq!(purge_budget(60_000_000, 40), 24_000_000);
        assert_eq!(purge_budget(199, 1), 1);
        assert_eq!(purge_budget(Gas::MAX, 100), Gas::MAX);
    }
}
