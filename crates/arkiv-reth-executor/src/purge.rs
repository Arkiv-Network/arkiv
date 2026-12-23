//! The purge step's engine: it removes the expired entities a [`PurgeStrategy`]
//! lists, in order, within its work limit. It is the same for every strategy.

use std::collections::VecDeque;

use arkiv_interfaces::gas::purge_cost;
use arkiv_interfaces::primitives::{EntityAddress, Gas};
use arkiv_interfaces::purge::{EXPIRES_AT, PurgeReport, PurgeStrategy, expired_filter};
use arkiv_interfaces::statemanager::{EntityStore, EntityUpdates, ReadMode, StateView};
use arkiv_interfaces::store::{
    BranchId, CommitId, Page, Query, Sort, SortDirection, Store, TypeId,
};
use arkiv_reth_statemanager::{HostStore, host_manager};
use reth_ethereum::evm::primitives::Database;

/// Run `strategy` on the block's branch at `height`, over the parent's commit
/// `base`. An account change, which a deletion never makes, fails the block.
pub(crate) fn step<DB: Database>(
    store: &HostStore,
    branch: BranchId,
    base: CommitId,
    db: &mut DB,
    height: u64,
    strategy: PurgeStrategy,
) -> Result<PurgeReport, String> {
    let PurgeStrategy::ExpiryOrder { work_limit } = strategy;
    let mut view = host_manager(store, branch, db, crate::parent_ref(height))
        .map_err(|e| format!("open the purge's view: {e:?}"))?;
    let candidates = expired(store, base, height);
    let report = remove_expired(&mut view, height, candidates, work_limit)?;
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

/// Remove `candidates` in order, until one would go past `work_limit`. One that
/// this block's transactions deleted or extended is skipped at no cost.
pub(crate) fn remove_expired<V: EntityStore>(
    view: &mut V,
    height: u64,
    candidates: impl IntoIterator<Item = Result<EntityAddress, String>>,
    work_limit: Gas,
) -> Result<PurgeReport, String> {
    let mut report = PurgeReport {
        work_limit,
        ..PurgeReport::default()
    };
    for key in candidates {
        let key = key?;
        let Some(entity) = view
            .get_entity(key, ReadMode::ViewWithOverlay)
            .map_err(|e| format!("read a purge candidate: {e:?}"))?
            .into_value()
        else {
            continue;
        };
        if entity.expires_at > height {
            continue;
        }
        let cost = purge_cost(entity.indexed_attribute_count());
        let Some(work) = report
            .work
            .checked_add(cost)
            .filter(|work| *work <= work_limit)
        else {
            report.stopped_at = Some(key);
            break;
        };
        view.update_entity(EntityUpdates::deletion(key))
            .map_err(|e| format!("delete an expired entity: {e:?}"))?;
        report.work = work;
        report.removed += 1;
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
    use arkiv_interfaces::statemanager::BlockRef;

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
        let store = crate::tests::host_store(1);
        let branch = store.begin(None).expect("begin");
        let mut view = view_on(&store, branch);
        for entity in entities {
            view.update_entity(EntityUpdates::create(entity))
                .expect("create");
        }
        StateView::commit(&mut view).expect("stage");
        store.commit(branch).expect("commit");
        store
    }

    fn stored(view: &GolemStateView<HostStore>, key: u8) -> bool {
        view.get_entity([key; 32], ReadMode::ViewWithOverlay)
            .expect("read")
            .into_value()
            .is_some()
    }

    fn keys(keys: &[u8]) -> Vec<Result<EntityAddress, String>> {
        keys.iter().map(|key| Ok([*key; 32])).collect()
    }

    /// Candidates go in the order given, not key order. One that exactly fills
    /// the work limit is removed; the step stops at the next and the rest stay.
    #[test]
    fn candidates_are_removed_in_order_until_one_does_not_fit() {
        let store = store_with([
            entity(1, HEIGHT, 0),
            entity(2, HEIGHT, 2),
            entity(3, HEIGHT, 0),
        ]);
        let mut view = view(&store);
        let limit = purge_cost(0) + purge_cost(2);

        let report = remove_expired(&mut view, HEIGHT, keys(&[3, 2, 1]), limit).unwrap();

        assert_eq!(
            report,
            PurgeReport {
                removed: 2,
                work: limit,
                work_limit: limit,
                stopped_at: Some([1; 32]),
            }
        );
        assert!(!stored(&view, 3) && !stored(&view, 2));
        assert!(stored(&view, 1), "removed past the work limit");

        let mut view = self::view(&store);
        let report = remove_expired(&mut view, HEIGHT, keys(&[1, 2, 3]), limit - 1).unwrap();
        assert_eq!((report.removed, report.stopped_at), (1, Some([2; 32])));
        assert!(stored(&view, 3), "skipped ahead to one that fits");
    }

    /// A candidate already gone, or not expired, costs nothing and is left as
    /// it is.
    #[test]
    fn gone_and_unexpired_candidates_are_skipped() {
        let store = store_with([entity(1, HEIGHT + 1, 0), entity(2, HEIGHT, 0)]);
        let mut view = view(&store);

        let report = remove_expired(&mut view, HEIGHT, keys(&[9, 1, 2]), purge_cost(0)).unwrap();

        assert_eq!(
            report,
            PurgeReport {
                removed: 1,
                work: purge_cost(0),
                work_limit: purge_cost(0),
                stopped_at: None,
            }
        );
        assert!(stored(&view, 1), "removed an entity that has not expired");
        assert!(!stored(&view, 2));
    }

    #[test]
    fn no_candidates_remove_nothing() {
        let store = store_with([entity(1, HEIGHT, 0)]);
        let mut view = view(&store);

        let report = remove_expired(&mut view, HEIGHT, keys(&[]), Gas::MAX).unwrap();

        assert_eq!(
            report,
            PurgeReport {
                work_limit: Gas::MAX,
                ..PurgeReport::default()
            }
        );
        assert!(stored(&view, 1));
    }

    /// Build block 1 over `store` with `purge`, and save it.
    fn save_block_one(store: &HostStore, purge: Option<PurgeStrategy>) {
        use alloy_evm::Evm;
        use arkiv_reth_statemanager::{BlockSeals, ExecutionKey};

        let seals = std::sync::Arc::new(BlockSeals::default());
        crate::tests::sealing_evm_with(store, &seals, purge).finish();
        let root = seals
            .root_of(&ExecutionKey::new(1, vec![]))
            .expect("block 1 is sealed");
        seals
            .adopt(store, 1, [1; 32], root, &[])
            .expect("adopt")
            .expect("block 1 is saved");
    }

    /// Which of two expired entities are still stored once block 1 is built
    /// with `purge` and saved. Entity 2 is created last and expires first.
    fn stored_after_block_one(purge: Option<PurgeStrategy>) -> Vec<u8> {
        let store = store_with([entity(1, 1, 0), entity(2, 0, 0)]);
        save_block_one(&store, purge);
        let view = view(&store);
        [1, 2]
            .into_iter()
            .filter(|key| stored(&view, *key))
            .collect()
    }

    /// With no strategy in the genesis file, the step removes nothing.
    #[test]
    fn without_a_strategy_the_step_removes_nothing() {
        assert_eq!(stored_after_block_one(None), [1, 2]);
    }

    /// With work for one entity, the step removes the one that expired first.
    #[test]
    fn with_expiry_order_the_step_removes_the_oldest_expiry() {
        let expiry_order = PurgeStrategy::ExpiryOrder {
            work_limit: purge_cost(0),
        };
        assert_eq!(stored_after_block_one(Some(expiry_order)), [1]);
    }

    /// A saved block's purge goes into the node's metrics: what it removed,
    /// the work it used, and the expired entities left after it.
    #[test]
    fn a_saved_block_records_its_purge_in_metrics() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        // Two expired entities and work for one, so one is left.
        let store = store_with([entity(1, 1, 0), entity(2, 1, 0)]);
        let expiry_order = PurgeStrategy::ExpiryOrder {
            work_limit: purge_cost(0),
        };
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            save_block_one(&store, Some(expiry_order));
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
                ("arkiv_purge_work_total", DebugValue::Counter(purge_cost(0))),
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
}
