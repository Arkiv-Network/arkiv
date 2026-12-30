//! One permanent header per height from genesis.

use alloy_primitives::BlockNumber;
use arkiv_interfaces::store::{SegmentAddress, SegmentRow};
use arkiv_reth_statemanager::{HostStore, segments};
use reth_storage_errors::provider::{ProviderError, ProviderResult};

pub(crate) fn block_row(
    store: &HostStore,
    number: BlockNumber,
) -> ProviderResult<Option<SegmentRow>> {
    match store.segment_get(segments::HEADERS, SegmentAddress::Ordinal(number)) {
        Ok(row) => Ok(row),
        Err(e) => Err(ProviderError::other(std::io::Error::other(format!(
            "read headers[{number}]: {e:?}"
        )))),
    }
}

pub(crate) fn check_number(number: BlockNumber, actual: BlockNumber) -> ProviderResult<()> {
    if actual != number {
        return Err(ProviderError::other(std::io::Error::other(format!(
            "headers[{number}] contains block {actual}"
        ))));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Header, SignableTransaction, TxLegacy, TxType};
    use alloy_primitives::{Address, Signature, U256};
    use arkiv_interfaces::entity_records::{MAX_RECORD_CELLS, MAX_RECORD_INDEXED_CELLS};
    use arkiv_interfaces::store::CommitId;
    use arkiv_reth_statemanager::{BlockSeals, ExecutionKey, OwnedBranch, prepare_genesis};
    use reth_ethereum::{Receipt, TransactionSigned};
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
        let pruning = Some(
            arkiv_golemdb::PruningConfig::new(window)
                .with_segment_retention(segments::HEADERS, arkiv_golemdb::SegmentRetention::All),
        );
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
        append_with_transactions(store, height, &[])
    }

    fn append_with_transactions(
        store: &HostStore,
        height: u64,
        transactions: &[TransactionSigned],
    ) -> Header {
        let seals = BlockSeals::default();
        let parent = seals.commits().head_header(store).unwrap();
        let branch = OwnedBranch::begin(store).unwrap();
        let sealed = seals
            .seal(ExecutionKey::new(height, vec![]), branch, None)
            .unwrap();
        let header = Header {
            number: height,
            parent_hash: parent.hash_slow(),
            transactions_root: alloy_consensus::proofs::calculate_transaction_root(transactions),
            state_root: sealed.state_root.into(),
            ..Default::default()
        };
        let hash = header.hash_slow();
        let senders = vec![Address::repeat_byte(3); transactions.len()];
        let receipts: Vec<_> = (1..=transactions.len())
            .map(|n| Receipt {
                tx_type: TxType::Legacy,
                success: true,
                cumulative_gas_used: n as u64 * 21_000,
                logs: vec![],
            })
            .collect();
        let rows =
            segments::rows_for_block(&header, transactions, &senders, &receipts, hash).unwrap();
        let commit = seals
            .adopt(store, height, hash.0, sealed.state_root, &rows)
            .unwrap();
        assert_eq!(commit, Some(CommitId(height + 1)));
        header
    }

    type TestNode = reth_node_types::NodeTypesWithDBAdapter<
        reth_node_ethereum::EthereumNode,
        Arc<reth_ethereum::provider::db::DatabaseEnv>,
    >;

    /// An empty Reth database ensures every canonical answer comes from GolemDB.
    fn provider(dir: &TempDir, store: HostStore) -> crate::ArkivProvider<TestNode> {
        use reth_ethereum::provider::db;
        use reth_provider::providers::{
            BlockchainProvider, RocksDBBuilder, StaticFileProviderBuilder,
        };
        let files = dir.path().join("static_files");
        std::fs::create_dir_all(&files).unwrap();
        let factory = reth_provider::ProviderFactory::new(
            Arc::new(db::init_db(dir.path().join("reth"), Default::default()).unwrap()),
            reth_chainspec::MAINNET.clone(),
            StaticFileProviderBuilder::read_write(files)
                .build()
                .unwrap(),
            RocksDBBuilder::new(dir.path().join("rocks"))
                .with_default_tables()
                .build()
                .unwrap(),
            reth_ethereum::tasks::Runtime::test(),
        )
        .unwrap();
        let seals = Arc::new(BlockSeals::default());
        let latest = reth_primitives_traits::SealedHeader::seal_slow(
            seals.commits().head_header(&store).unwrap(),
        );
        let inner = BlockchainProvider::with_latest(factory, latest).unwrap();
        crate::ArkivProvider::new(inner, store, seals)
    }

    #[test]
    fn provider_reconstructs_bodies_and_transaction_indices_after_restart() {
        use reth_provider::{BlockNumReader, BlockReader, ReceiptProvider, TransactionsProvider};
        use reth_storage_api::BlockBodyIndicesProvider;
        let dir = TempDir::new().unwrap();
        let store = open(&dir, 1);
        let genesis = initialize(&store);
        let txs: Vec<_> = (0..5)
            .map(|nonce| {
                let tx = TxLegacy {
                    nonce,
                    gas_price: 1,
                    gas_limit: 21_000,
                    ..Default::default()
                };
                TransactionSigned::from(tx.into_signed(Signature::new(
                    U256::from(1),
                    U256::from(1),
                    false,
                )))
            })
            .collect();
        append_with_transactions(&store, 1, &txs[..3]);
        let header = append_with_transactions(&store, 2, &txs[3..]);
        let hash = header.hash_slow();
        append(&store, 3);
        drop(store);

        let store = open(&dir, 1);
        prepare_genesis(&store, &genesis, None, []).unwrap();
        let provider = provider(&dir, store);
        assert!(provider.transactions_by_block(1.into()).is_err());
        assert!(provider.receipts_by_block(1.into()).is_err());
        assert!(provider.block_body_indices(0).is_err());
        assert_eq!(provider.block_hash(0).unwrap(), Some(genesis.hash_slow()));
        assert_eq!(provider.block_number(hash).unwrap(), Some(2));
        assert_eq!(provider.block_number(genesis.hash_slow()).unwrap(), Some(0));
        assert!(provider.block(1.into()).is_err());
        assert_eq!(provider.block(2.into()).unwrap().unwrap().header, header);
        assert!(
            provider
                .block(3.into())
                .unwrap()
                .unwrap()
                .body
                .transactions
                .is_empty()
        );
        let indices = provider.block_body_indices(2).unwrap().unwrap();
        assert_eq!((indices.first_tx_num, indices.tx_count), (3, 2));
        let empty = provider.block_body_indices(3).unwrap().unwrap();
        assert_eq!((empty.first_tx_num, empty.tx_count), (5, 0));
        assert_eq!(
            provider.transactions_by_block(3.into()).unwrap(),
            Some(vec![])
        );
        assert_eq!(provider.receipts_by_block(3.into()).unwrap(), Some(vec![]));
        let recovered = provider
            .recovered_block(hash.into(), Default::default())
            .unwrap()
            .unwrap();
        assert_eq!(recovered.senders(), &[Address::repeat_byte(3); 2]);
        assert_eq!(
            provider.transactions_by_block(2.into()).unwrap().unwrap(),
            txs[3..]
        );
        let receipts = provider.receipts_by_block(hash.into()).unwrap().unwrap();
        assert_eq!(receipts.len(), 2);
        assert_eq!(receipts[1].cumulative_gas_used, 42_000);
        let last = *txs[4].hash();
        assert_eq!(provider.transaction_id(last).unwrap(), Some(4));
        assert_eq!(provider.block_by_transaction_id(4).unwrap(), Some(2));
        let (transaction, meta) = provider
            .transaction_by_hash_with_meta(last)
            .unwrap()
            .unwrap();
        assert_eq!(transaction, txs[4]);
        assert_eq!(
            (meta.block_hash, meta.block_number, meta.index),
            (hash, 2, 1)
        );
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
            assert_eq!(segments::decode_header(&row).unwrap(), header);
            assert_eq!(
                commits.by_hash(&store, header.hash_slow().0).unwrap(),
                commits.commit(header.number)
            );
        }
    }

    #[test]
    fn a_pruned_node_reopens_and_continues_with_all_headers() {
        let dir = TempDir::new().unwrap();
        let store = open(&dir, 1);
        let genesis = initialize(&store);
        let first = append(&store, 1);
        let second = append(&store, 2);
        drop(store);
        let store = open(&dir, 1);
        let commits = prepare_genesis(&store, &genesis, None, []).unwrap();
        assert_eq!(commits.head_header(&store).unwrap(), second);
        let third = append(&store, 3);
        assert_eq!(store.head(), CommitId(4));
        for segment in [segments::TRANSACTIONS, segments::RECEIPTS] {
            for c in [CommitId(1), CommitId(2)] {
                assert_eq!(
                    store.segment_rows_of(segment, c),
                    Err(arkiv_interfaces::store::StoreError::Pruned)
                );
            }
            assert_eq!(store.segment_rows_of(segment, CommitId(3)), Ok(vec![]));
        }
        for header in [genesis, first, second, third] {
            let row = block_row(&store, header.number).unwrap().unwrap();
            assert_eq!(segments::decode_header(&row).unwrap(), header);
            assert_eq!(
                commits.by_hash(&store, header.hash_slow().0).unwrap(),
                commits.commit(header.number)
            );
        }
        assert_eq!(block_row(&store, 4).unwrap(), None);
    }
}
