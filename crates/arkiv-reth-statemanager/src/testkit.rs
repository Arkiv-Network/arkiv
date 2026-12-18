//! What this crate's unit tests share.

use crate::HostStore;

/// A fresh GolemDB in memory, with Arkiv's limits and segments and no prices.
pub(crate) fn memory_golemdb() -> HostStore {
    use arkiv_interfaces::constants::{
        MAX_ATTRIBUTE_NAME_BYTES, MAX_BYTES_VALUE_LEN, MAX_STR_BYTES,
    };
    use arkiv_interfaces::entity_records::{MAX_RECORD_CELLS, MAX_RECORD_INDEXED_CELLS};
    let limit = |bytes: usize| u32::try_from(bytes).unwrap();
    let config = arkiv_golemdb::GolemDbConfig {
        host_schemas: vec![],
        genesis: arkiv_golemdb::Genesis::new(
            arkiv_golemdb::HashAlgorithm::Keccak256,
            arkiv_golemdb::CellLimits {
                max_cell_name_len: limit(MAX_ATTRIBUTE_NAME_BYTES),
                max_str_len: limit(MAX_STR_BYTES),
                max_bytes_len: limit(MAX_BYTES_VALUE_LEN),
            },
            arkiv_golemdb::RecordLimits {
                max_cells: MAX_RECORD_CELLS as u64,
                max_indexed_cells: MAX_RECORD_INDEXED_CELLS as u64,
            },
            0,
            None,
            arkiv_golemdb::PricingConfig::zero(),
        ),
        segments: crate::segments::ALL
            .iter()
            .map(|&(name, columns)| arkiv_golemdb::SegmentSpec {
                name: name.to_owned(),
                columns,
            })
            .collect(),
    };
    std::sync::Arc::new(arkiv_golemdb::GolemDbStore::open_memory(&config).unwrap())
}
