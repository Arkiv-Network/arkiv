//! One `blocks` row per height from genesis. Pruning never renumbers rows.

use alloy_primitives::BlockNumber;
use arkiv_interfaces::store::{SegmentAddress, SegmentRow, StoreError};
use arkiv_reth_statemanager::{HostStore, segments};
use reth_storage_errors::provider::{ProviderError, ProviderResult};

pub(crate) fn block_row(
    store: &HostStore,
    number: BlockNumber,
) -> ProviderResult<Option<SegmentRow>> {
    match store.segment_get(segments::BLOCKS, SegmentAddress::Ordinal(number)) {
        Ok(row) => Ok(row),
        Err(StoreError::Pruned) => Ok(None),
        Err(e) => Err(ProviderError::other(std::io::Error::other(format!(
            "read blocks[{number}]: {e:?}"
        )))),
    }
}

pub(crate) fn check_number(number: BlockNumber, actual: BlockNumber) -> ProviderResult<()> {
    if actual != number {
        return Err(ProviderError::other(std::io::Error::other(format!(
            "blocks[{number}] contains block {actual}"
        ))));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use arkiv_interfaces::entity_records::{MAX_RECORD_CELLS, MAX_RECORD_INDEXED_CELLS};
    use arkiv_interfaces::store::CommitId;
    use arkiv_reth_statemanager::{
        BlockCommits, BlockSeals, ExecutionKey, OwnedBranch, prepare_genesis,
    };
    use reth_provider::BlockHashReader;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn open(dir: &TempDir, window: u64) -> HostStore {
        let config = arkiv_golemdb::GolemDbConfig {
            host_schemas: vec![],
            genesis: arkiv_golemdb::Genesis::new(
                arkiv_golemdb::HashAlgorithm::Keccak256,
                arkiv_golemdb::CellLimits {
                    max_cell_name_len: 32,
                    max_str_len: 128,
                    max_bytes_len: 1024,
                },
                arkiv_golemdb::RecordLimits {
                    max_cells: MAX_RECORD_CELLS as u64,
                    max_indexed_cells: MAX_RECORD_INDEXED_CELLS as u64,
                },
                0,
                None,
                arkiv_golemdb::PricingConfig::zero(),
            ),
            segments: segments::ALL
                .iter()
                .map(|&(name, columns)| arkiv_golemdb::SegmentSpec {
                    name: name.to_owned(),
                    columns,
                })
                .collect(),
        };
        let pruning = Some(arkiv_golemdb::PruningConfig::new(window));
        Arc::new(arkiv_golemdb::GolemDbStore::open(dir.path(), &config, pruning).unwrap())
    }

    fn initialize(store: &HostStore) -> Header {
        let branch = OwnedBranch::begin(store).unwrap();
        let header = Header {
            state_root: branch.seal().unwrap().state_root.into(),
            ..Default::default()
        };
        drop(branch);
        prepare_genesis(store, &header, None, []).unwrap();
        header
    }

    fn append(store: &HostStore, height: u64) -> Header {
        let seals = BlockSeals::default();
        let parent = seals.commits().head_header(store).unwrap();
        let branch = OwnedBranch::begin(store).unwrap();
        let sealed = seals
            .seal(ExecutionKey::new(height, vec![]), branch, None)
            .unwrap();
        let header = Header {
            number: height,
            parent_hash: parent.hash_slow(),
            state_root: sealed.state_root.into(),
            ..Default::default()
        };
        let hash = header.hash_slow();
        let rows = segments::rows_for_block(&header, &[], &[], &[], hash).unwrap();
        let commit = seals
            .adopt(store, height, hash.0, sealed.state_root, &rows)
            .unwrap();
        assert_eq!(commit, Some(CommitId(height + 1)));
        header
    }

    #[test]
    fn a_restarted_node_continues_at_the_next_ordinal() {
        let dir = TempDir::new().unwrap();
        let store = open(&dir, 4);
        let genesis = initialize(&store);
        let first = append(&store, 1);
        drop(store);
        let store = open(&dir, 4);
        let commits = prepare_genesis(&store, &genesis, None, []).unwrap();
        assert_eq!(commits.head_header(&store).unwrap(), first);
        let second = append(&store, 2);
        let state = crate::ArkivStateProvider::latest(
            store.clone(),
            crate::GolemAccounts::new(store.clone(), store.head()),
        );
        for header in [genesis, first, second] {
            assert_eq!(
                state.block_hash(header.number).unwrap(),
                Some(header.hash_slow())
            );
            let row = block_row(&store, header.number).unwrap().unwrap();
            let block = segments::decode_block(&row).unwrap();
            assert!(block.transactions.is_empty());
            assert_eq!(block.header, header);
            assert_eq!(
                commits.by_hash(&store, header.hash_slow().0).unwrap(),
                commits.commit(header.number)
            );
        }
    }

    #[test]
    fn pruning_preserves_the_original_ordinals_of_retained_rows() {
        let dir = TempDir::new().unwrap();
        let store = open(&dir, 1);
        let genesis = initialize(&store);
        let first = append(&store, 1);
        let second = append(&store, 2);
        let third = append(&store, 3);
        let commits = BlockCommits::default();
        let error = prepare_genesis(&store, &genesis, None, []).unwrap_err();
        assert!(error.to_string().contains("pruned"), "{error}");
        assert_eq!(store.head(), CommitId(4));
        for header in [genesis, first] {
            assert_eq!(block_row(&store, header.number).unwrap(), None);
            assert_eq!(commits.by_hash(&store, header.hash_slow().0).unwrap(), None);
        }
        for header in [second, third] {
            let row = block_row(&store, header.number).unwrap().unwrap();
            assert_eq!(segments::decode_block(&row).unwrap().header, header);
            assert_eq!(
                commits.by_hash(&store, header.hash_slow().0).unwrap(),
                commits.commit(header.number)
            );
        }
        assert_eq!(block_row(&store, 4).unwrap(), None);
    }
}
