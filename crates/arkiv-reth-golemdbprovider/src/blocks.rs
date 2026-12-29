//! The `blocks` segment by height.
//!
//! One row is appended per committed block and ordinals are dense, so a height
//! is `base + ordinal`, where `base` is the number of the segment's first
//! block. It is not necessarily genesis or one: a node that began appending
//! partway through a chain has its own first block at ordinal 0.

use alloy_primitives::BlockNumber;
use arkiv_interfaces::store::{SegmentAddress, SegmentOrdinal, SegmentRow, StoreError};
use arkiv_reth_statemanager::{HostStore, segments};
use reth_storage_errors::provider::{ProviderError, ProviderResult};
use std::sync::OnceLock;

/// The `blocks` row at `ordinal`, or `None` if the store has none there: past
/// the end of the segment, or older than the store keeps.
pub(crate) fn block_row(
    store: &HostStore,
    ordinal: SegmentOrdinal,
) -> ProviderResult<Option<SegmentRow>> {
    Ok(match read(store, segments::BLOCKS, ordinal)? {
        Row::Kept(row) => Some(row),
        Row::Pruned | Row::PastEnd => None,
    })
}

/// The number of the segment's first block, read once into `cache`.
///
/// Row 0 holds it until pruning drops that row; then the oldest row kept
/// does, less its ordinal. The base cannot change, because a row provably
/// cannot move: appends require a sealed branch. An empty segment answers
/// `None` and is not cached, so the first block to arrive sets the base.
pub(crate) fn blocks_base(
    store: &HostStore,
    cache: &OnceLock<BlockNumber>,
    number_of: impl Fn(&SegmentRow) -> ProviderResult<BlockNumber>,
) -> ProviderResult<Option<BlockNumber>> {
    if let Some(base) = cache.get() {
        return Ok(Some(*base));
    }
    let Some((ordinal, row)) = oldest_kept(store, segments::BLOCKS)? else {
        return Ok(None);
    };
    let number = number_of(&row)?;
    let base = number.checked_sub(ordinal).ok_or_else(|| {
        failure(format!(
            "blocks row #{ordinal} holds block {number}, below the ordinal"
        ))
    })?;
    let _ = cache.set(base);
    Ok(Some(base))
}

/// The oldest row of `segment` the store keeps, with its ordinal.
///
/// Rows are pruned below some ordinal and kept from it on, so it is found by
/// galloping to an ordinal that is not pruned and bisecting below it: a few
/// dozen reads.
///
/// ToDo: The current implementation is inefficient, this can be replaced with a direct call
/// to GolemDB's API once https://github.com/Arkiv-Network/golemdb/issues/239 is implemented.
pub(crate) fn oldest_kept(
    store: &HostStore,
    segment: &str,
) -> ProviderResult<Option<(SegmentOrdinal, SegmentRow)>> {
    let mut found = read(store, segment, 0)?;
    if !matches!(found, Row::Pruned) {
        return Ok(kept_at(0, found));
    }
    // `low` is pruned, and `high`, once the gallop stops, is not.
    let mut low = 0;
    let mut high = 1;
    loop {
        found = read(store, segment, high)?;
        if !matches!(found, Row::Pruned) {
            break;
        }
        low = high;
        high = high
            .checked_mul(2)
            .ok_or_else(|| failure(format!("every {segment} row is pruned")))?;
    }
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        match read(store, segment, middle)? {
            Row::Pruned => low = middle,
            row => {
                high = middle;
                found = row;
            }
        }
    }
    Ok(kept_at(high, found))
}

fn kept_at(ordinal: SegmentOrdinal, row: Row) -> Option<(SegmentOrdinal, SegmentRow)> {
    match row {
        Row::Kept(row) => Some((ordinal, row)),
        Row::Pruned | Row::PastEnd => None,
    }
}

/// What the store holds at one ordinal of a segment.
enum Row {
    Kept(SegmentRow),
    /// Older than the store keeps.
    Pruned,
    PastEnd,
}

fn read(store: &HostStore, segment: &str, ordinal: SegmentOrdinal) -> ProviderResult<Row> {
    match store.segment_get(segment, SegmentAddress::Ordinal(ordinal)) {
        Ok(Some(row)) => Ok(Row::Kept(row)),
        Ok(None) => Ok(Row::PastEnd),
        Err(StoreError::Pruned) => Ok(Row::Pruned),
        Err(e) => Err(failure(format!(
            "golemdb segment_get({segment}, #{ordinal}): {e:?}"
        ))),
    }
}

fn failure(message: String) -> ProviderError {
    ProviderError::other(std::io::Error::other(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arkiv_interfaces::entity_records::{MAX_RECORD_CELLS, MAX_RECORD_INDEXED_CELLS};
    use std::sync::Arc;
    use tempfile::TempDir;

    /// A store keeping `window` commits besides the head, or every commit,
    /// whose `blocks` rows hold blocks `first..first + count`, one a commit.
    fn store_with_blocks(
        dir: &TempDir,
        window: Option<u64>,
        first: BlockNumber,
        count: u64,
    ) -> HostStore {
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
            segments: vec![arkiv_golemdb::SegmentSpec {
                name: segments::BLOCKS.to_owned(),
                columns: 2,
            }],
        };
        let pruning = window.map(arkiv_golemdb::PruningConfig::new);
        let store: HostStore =
            Arc::new(arkiv_golemdb::GolemDbStore::open(dir.path(), &config, pruning).unwrap());
        for number in first..first + count {
            let branch = store.begin(None).unwrap();
            store.seal(branch).unwrap();
            let row = vec![number.to_be_bytes().to_vec(), Vec::new()];
            store
                .segment_append(branch, segments::BLOCKS, None, row)
                .unwrap();
            store.commit(branch).unwrap();
        }
        store
    }

    /// The block number the test rows carry.
    fn number_of(row: &SegmentRow) -> ProviderResult<BlockNumber> {
        let bytes = row[0].as_slice().try_into().expect("eight bytes");
        Ok(BlockNumber::from_be_bytes(bytes))
    }

    fn base(store: &HostStore) -> Option<BlockNumber> {
        blocks_base(store, &OnceLock::new(), number_of).unwrap()
    }

    #[test]
    fn the_base_is_the_first_rows_block() {
        let dir = TempDir::new().unwrap();
        assert_eq!(base(&store_with_blocks(&dir, None, 10, 3)), Some(10));
    }

    #[test]
    fn an_empty_segment_has_no_base() {
        let dir = TempDir::new().unwrap();
        assert_eq!(base(&store_with_blocks(&dir, None, 10, 0)), None);
    }

    /// Once pruning drops row 0, the oldest row kept gives the base, at every
    /// window: the bisection must land on that row, not a neighbour.
    #[test]
    fn the_base_outlives_its_row() {
        for window in [0, 1, 4, 30, 31, 32] {
            let dir = TempDir::new().unwrap();
            let store = store_with_blocks(&dir, Some(window), 10, 40);
            assert_eq!(block_row(&store, 0).unwrap(), None, "window {window}");
            assert_eq!(base(&store), Some(10), "window {window}");
        }
    }

    #[test]
    fn a_pruned_row_and_one_past_the_end_are_both_absent() {
        let dir = TempDir::new().unwrap();
        let store = store_with_blocks(&dir, Some(1), 10, 4);
        assert_eq!(block_row(&store, 1).unwrap(), None);
        assert!(block_row(&store, 2).unwrap().is_some());
        assert_eq!(block_row(&store, 4).unwrap(), None);
    }
}
