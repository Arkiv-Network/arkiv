//! [`GolemDbStore`]: Arkiv's [`Store`] over GolemDB, in-process.
//!
//! It translates; what GolemDB lacks is [`StoreError::NotImplemented`], with
//! two placeholders: record versions are always 0 and `branch_hash` is a
//! constant. Once another branch commits, an older branch is dead: the adapter
//! reports it and never retries or rebases it. A record reads at any commit
//! in the history window, but queries and counts run at the head only.
//! Immutable segments use GolemDB's ordinal and key indexes. Each segment
//! follows the state history window unless configured with its own retention.
//!
//! A commit is durable once it returns; a branch not yet committed is lost
//! when the store closes or the process dies. Dropping the last clone closes
//! the database.
//!
//! `head` panics if it cannot read the head. A full disk or database, and any
//! other I/O failure, is `Internal`, which callers must treat as fatal. A stale
//! branch or commit is `HandleInvalid`, and a commit older than the history
//! GolemDB keeps is `Pruned`.

mod convert;
mod reader_slots;

use std::path::Path;
use std::sync::Arc;

use arkiv_interfaces::store::{
    BranchId, BranchInfo, BranchVersion, Budget, Cell, CellChange, CellKind, CellName, CommitId,
    Filter, Metered, Origin, Query, QueryResult, ReadTarget, Record, RecordChange, RecordKey,
    RecordVersion, SealedCommit, SegmentAddress, SegmentKey, SegmentOrdinal, SegmentRow, Store,
    StoreError, StoreExt, WriteOp, WriteOutcome,
};
use golemdb_api as golemdb;
use golemdb_api::{Api, ApiError};
use golemdb_storage_mdbx::MdbxStore;

pub use golemdb_api::{
    CellLimits, Genesis, HashAlgorithm, HostMeteringSchema, OpenError, PricingConfig,
    PruningConfig, RecordLimits, SegmentRetention,
};

use convert::{
    arkiv_query_result, arkiv_receipt, arkiv_record, branch_id, commit_id, count_op,
    golemdb_budget, golemdb_cell, golemdb_commit, immutable_data_address, immutable_data_key,
    immutable_data_row, metered_result, query_op, record_key, segment_row, store_error,
};
use reader_slots::{MDBX_READER_SLOTS, ReaderSlots};

/// Fixed when the database is created; reopening with anything else fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GolemDbConfig {
    /// GolemDB's settings, as the chain's genesis file gives them. They declare
    /// no segments; those are [`segments`](Self::segments).
    pub genesis: Genesis,
    /// The segments rows may be appended to.
    pub segments: Vec<SegmentSpec>,
    /// The host's own pricing weights, by name, that GolemDB stores beside its
    /// own. The adapter passes them on without knowing what they mean.
    pub host_schemas: Vec<HostMeteringSchema>,
}

/// A segment: its name, and how many byte columns each of its rows has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentSpec {
    pub name: String,
    pub columns: usize,
}

/// Commits per segment file, the span GolemDB's design uses.
const SHARD_SPAN: u64 = 500_000;

/// Where segment files go, under the database's directory. GolemDB's own
/// default, so a database made before the adapter named it opens as it did.
const SEGMENT_FILES: &str = "immutable-data";

impl GolemDbConfig {
    fn open_config(&self) -> Result<golemdb::OpenConfig, OpenError> {
        Ok(golemdb::OpenConfig::new(self.full_genesis()?)
            .with_host_schemas(self.host_schemas.clone()))
    }

    /// [`genesis`](Self::genesis) with the host's segments, as LZ4-compressed
    /// byte columns.
    fn full_genesis(&self) -> Result<Genesis, OpenError> {
        if self.genesis.immutable_data.is_some() {
            return Err(OpenError::InvalidConfig(
                "the genesis sets `immutable_data`, but the node declares its own segments".into(),
            ));
        }
        if self.segments.is_empty() {
            return Ok(self.genesis.clone());
        }
        let segments = self
            .segments
            .iter()
            .map(|spec| golemdb::ImmutableDataSegment {
                name: spec.name.clone(),
                columns: (0..spec.columns)
                    .map(|column| golemdb::ImmutableDataColumn::new(format!("c{column}")))
                    .collect(),
                compression: golemdb::ImmutableDataCompression::Lz4,
            })
            .collect();
        let mut genesis = self.genesis.clone();
        genesis.immutable_data = Some(golemdb::ImmutableDataConfig {
            shard_span: SHARD_SPAN,
            segments,
        });
        Ok(genesis)
    }
}

#[derive(Clone)]
pub struct GolemDbStore {
    database: golemdb::Database,
    // Immutable segments need a temporary directory even with MemoryStore.
    // Drop it after the database and only after the last clone is gone.
    _memory_directory: Option<Arc<tempfile::TempDir>>,
}

impl core::fmt::Debug for GolemDbStore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GolemDbStore").finish_non_exhaustive()
    }
}

impl GolemDbStore {
    /// Open `directory`, creating it with `config` if it is new. Only one
    /// process may open a directory. `pruning` is how many past commits to
    /// keep by default. Per-segment overrides may keep rows longer.
    /// Opening with `None` keeps all remaining history.
    ///
    /// A read that finds every MDBX reader slot held waits for one.
    pub fn open(
        directory: &Path,
        config: &GolemDbConfig,
        pruning: Option<PruningConfig>,
    ) -> Result<Self, OpenError> {
        Self::open_with_reader_slots(directory, config, pruning, MDBX_READER_SLOTS)
    }

    /// [`open`](Self::open), with at most `reader_slots` reads open at once.
    fn open_with_reader_slots(
        directory: &Path,
        config: &GolemDbConfig,
        pruning: Option<PruningConfig>,
        reader_slots: usize,
    ) -> Result<Self, OpenError> {
        let mut open = config
            .open_config()?
            .with_immutable_data_directory(directory.join(SEGMENT_FILES));
        if let Some(pruning) = pruning {
            open = open.with_pruning(pruning);
        }
        let store = ReaderSlots::new(MdbxStore::open(directory)?, reader_slots);
        Ok(Self {
            database: golemdb::Database::from_store(store, &open)?,
            _memory_directory: None,
        })
    }

    /// A new database in memory, created with `config`; gone when the last
    /// clone drops. It computes the same roots as one on disk.
    pub fn open_memory(config: &GolemDbConfig) -> Result<Self, OpenError> {
        let directory = Arc::new(tempfile::TempDir::new().map_err(OpenError::Io)?);
        let config = config
            .open_config()?
            .with_immutable_data_directory(directory.path());
        Ok(Self {
            database: golemdb::Database::from_store(golemdb_storage::MemoryStore::new(), &config)?,
            _memory_directory: Some(directory),
        })
    }

    /// Arkiv appends only after seal; GolemDB itself would take the row
    /// sooner.
    fn ensure_sealed(&self, branch: BranchId) -> Result<(), StoreError> {
        let info = self
            .database
            .branch_info(branch_id(branch))
            .map_err(store_error)?;
        if info.sealed {
            Ok(())
        } else {
            Err(StoreError::NotSealed)
        }
    }

    fn append(
        &self,
        branch: BranchId,
        segment: &str,
        key: Option<SegmentKey>,
        row: &SegmentRow,
    ) -> Result<SegmentOrdinal, StoreError> {
        self.database
            .immutable_data_append(
                branch_id(branch),
                segment,
                key.map(immutable_data_key),
                immutable_data_row(row),
            )
            .map_err(store_error)
    }
}

impl Store for GolemDbStore {
    fn pricing_snapshot(
        &self,
        at: CommitId,
    ) -> Result<arkiv_interfaces::store::PricingSnapshot, StoreError> {
        use arkiv_interfaces::store::{PricingModel, PricingSnapshot};
        let commit = Some(golemdb_commit(at));
        let model = self.database.metering_model(commit).map_err(store_error)?;
        let weights = self
            .database
            .model_weights(commit, Some(model.active.version))
            .map_err(store_error)?;
        if model.commit_id != weights.commit_id || model.active.version != weights.version {
            return Err(StoreError::Internal);
        }
        Ok(PricingSnapshot {
            commit_id: commit_id(model.commit_id),
            model: PricingModel {
                version: weights.version,
                golemdb_code_version: model.active.golemdb_code_version,
                host_code_version: model.active.host_code_version,
                weights: weights.weights,
            },
        })
    }

    /// Panics if the head cannot be read: an I/O failure, where stopping is
    /// the only safe answer.
    fn head(&self) -> CommitId {
        commit_id(
            self.database
                .head()
                .expect("GolemDB could not read its head"),
        )
    }

    /// GolemDB branches only over the head, so `at` must be the head.
    fn begin(&self, at: Option<CommitId>) -> Result<BranchId, StoreError> {
        let branch = self.database.begin().map_err(store_error)?;
        if let Some(at) = at {
            let origin = self.database.branch_info(branch).map_err(store_error)?;
            if commit_id(origin.commit_id) != at {
                let _ = self.database.discard(branch);
                return Err(StoreError::HandleInvalid);
            }
        }
        Ok(BranchId(branch.get()))
    }

    fn checkpoint(&self, branch: BranchId) -> Result<(), StoreError> {
        self.database
            .checkpoint(branch_id(branch))
            .map_err(store_error)
    }

    fn rollback(&self, branch: BranchId) -> Result<(), StoreError> {
        self.database
            .rollback(branch_id(branch))
            .map_err(store_error)
    }

    fn seal(&self, branch: BranchId) -> Result<SealedCommit, StoreError> {
        let sealed = self.database.seal(branch_id(branch)).map_err(store_error)?;
        Ok(SealedCommit {
            commit_nr: commit_id(sealed.commit_id),
            state_root: sealed.state_root,
            index_root: sealed.index_root,
        })
    }

    fn discard(&self, branch: BranchId) -> Result<(), StoreError> {
        self.database
            .discard(branch_id(branch))
            .map_err(store_error)
    }

    fn commit(&self, root: BranchId) -> Result<CommitId, StoreError> {
        self.database
            .commit(branch_id(root))
            .map(commit_id)
            .map_err(store_error)
    }

    fn branch_info(&self, branch: BranchId) -> Result<BranchInfo, StoreError> {
        let info = self
            .database
            .branch_info(branch_id(branch))
            .map_err(store_error)?;
        Ok(BranchInfo {
            origin: Origin::Commit(commit_id(info.commit_id)),
            version: BranchVersion(info.version),
            depth: 0,
        })
    }

    fn create(
        &self,
        branch: BranchId,
        key: RecordKey,
        cells: Vec<(CellName, Cell)>,
        budget: Option<Budget>,
    ) -> Result<Metered<RecordKey>, StoreError> {
        let mut operation = golemdb::RecordOp::create(record_key(key), golemdb_budget(budget));
        for (name, cell) in &cells {
            let value = golemdb_cell(cell)?;
            operation = match cell.kind {
                CellKind::Attribute => operation.attribute(name, value),
                CellKind::Field => operation.field(name, value),
            };
        }
        metered_result("create", self.database.create(branch_id(branch), operation))
            .map(|metered| metered.map(|key| RecordKey(key.0)))
    }

    fn get(
        &self,
        target: ReadTarget,
        key: RecordKey,
        projection: Option<&[CellName]>,
        budget: Option<Budget>,
    ) -> Result<Metered<Option<Record>>, StoreError> {
        // GolemDB's own records sit at fixed keys a caller can name. None is
        // Arkiv's, and `#recordKeys` holds a cell for every record there is.
        // Answered without asking GolemDB, so nothing is spent.
        if golemdb_cells::system::by_key(&key.0).is_some() {
            return Ok(Metered::new(None, Default::default()));
        }
        let target = match target {
            ReadTarget::Branch(branch) => golemdb::ReadTarget::Branch(branch_id(branch)),
            ReadTarget::Commit(commit) => golemdb::ReadTarget::Commit(golemdb_commit(commit)),
        };
        let mut operation = golemdb::RecordOp::get(record_key(key), golemdb_budget(budget));
        if let Some(names) = projection {
            operation = operation.only(names.iter().map(String::as_bytes));
        }
        let golemdb::Metered { result, receipt } = self.database.get(target, operation);
        match result {
            // Absent is an answer, not a failure, and it was paid for.
            Err(ApiError::NotFound | ApiError::CellNotFound { .. }) => {
                Ok(Metered::new(None, arkiv_receipt(&receipt)))
            }
            result => {
                let read = metered_result("get", golemdb::Metered::new(result, receipt))?;
                Ok(Metered::new(Some(arkiv_record(&read.value)?), read.receipt))
            }
        }
    }

    /// GolemDB has no record versions, so a version guard cannot be honoured.
    fn patch(
        &self,
        branch: BranchId,
        key: RecordKey,
        expected_version: Option<RecordVersion>,
        changes: Vec<(CellName, CellChange)>,
        budget: Option<Budget>,
    ) -> Result<Metered<RecordVersion>, StoreError> {
        if expected_version.is_some() {
            return Err(StoreError::NotImplemented);
        }
        let mut operation = golemdb::RecordOp::patch(record_key(key), golemdb_budget(budget));
        for (name, change) in &changes {
            operation = match change {
                // A write, as in `create`, not GolemDB's `set`: `set` only
                // replaces a cell the record already holds, and keeps its
                // stored kind. Arkiv's `Set` adds a missing cell, which the
                // account and entity paths rely on, and gives it the kind it
                // names, which is how an attribute becomes indexed.
                CellChange::Set(cell) => {
                    let value = golemdb_cell(cell)?;
                    match cell.kind {
                        CellKind::Attribute => operation.attribute(name, value),
                        CellKind::Field => operation.field(name, value),
                    }
                }
                CellChange::Remove => operation.remove(name),
            };
        }
        metered_result("patch", self.database.patch(branch_id(branch), operation))
            .map(|metered| metered.map(|()| RecordVersion(0)))
    }

    fn delete(
        &self,
        branch: BranchId,
        key: RecordKey,
        expected_version: Option<RecordVersion>,
        budget: Option<Budget>,
    ) -> Result<Metered<()>, StoreError> {
        if expected_version.is_some() {
            return Err(StoreError::NotImplemented);
        }
        metered_result(
            "delete",
            self.database.delete(
                branch_id(branch),
                golemdb::RecordOp::delete(record_key(key), golemdb_budget(budget)),
            ),
        )
    }

    /// The query runs as written, so what GolemDB cannot run yet, a `Not`, is
    /// `NotImplemented`. Matches come in the sort's order, or with no sort in
    /// GolemDB's own order, the order the records were created in, which also
    /// orders the ties of a sort. Paging runs over that order within GolemDB's
    /// own query limit, over which a page is `LimitExceeded`.
    fn query(
        &self,
        at: Option<CommitId>,
        query: &Query,
        budget: Option<Budget>,
    ) -> Result<Metered<QueryResult>, StoreError> {
        let page = metered_result(
            "query",
            self.database
                .query(at.map(golemdb_commit), query_op(query, budget)?),
        )?;
        Ok(Metered::new(arkiv_query_result(&page.value)?, page.receipt))
    }

    /// A count does not page, so it runs whenever GolemDB can express the
    /// filter.
    fn count(
        &self,
        at: Option<CommitId>,
        filter: &Filter,
        budget: Option<Budget>,
    ) -> Result<Metered<u64>, StoreError> {
        metered_result(
            "count",
            self.database
                .count(at.map(golemdb_commit), count_op(filter, budget)?),
        )
    }

    /// A constant. The one production caller discards it, and GolemDB has no
    /// digest of an unsealed branch.
    fn branch_hash(&self, _branch: BranchId) -> Result<[u8; 32], StoreError> {
        Ok([0; 32])
    }

    fn segment_append(
        &self,
        branch: BranchId,
        segment: &str,
        key: Option<SegmentKey>,
        row: SegmentRow,
    ) -> Result<SegmentOrdinal, StoreError> {
        self.ensure_sealed(branch)?;
        self.append(branch, segment, key, &row)
    }

    /// One sealed check for the batch, and no row copied first.
    fn segment_append_many(
        &self,
        branch: BranchId,
        writes: &[(&str, Option<SegmentKey>, SegmentRow)],
    ) -> Result<Vec<SegmentOrdinal>, StoreError> {
        self.ensure_sealed(branch)?;
        writes
            .iter()
            .map(|(segment, key, row)| self.append(branch, segment, *key, row))
            .collect()
    }

    fn segment_get(
        &self,
        segment: &str,
        address: SegmentAddress,
    ) -> Result<Option<SegmentRow>, StoreError> {
        let read = self.database.immutable_data_get(
            segment,
            immutable_data_address(address),
            &golemdb::ImmutableDataReadOptions::all(),
        );
        match read {
            Ok(row) => Ok(Some(segment_row(&row))),
            Err(ApiError::NotFound) => Ok(None),
            Err(error) => Err(store_error(error)),
        }
    }

    fn segment_ordinal_of(
        &self,
        segment: &str,
        key: SegmentKey,
    ) -> Result<Option<SegmentOrdinal>, StoreError> {
        match self
            .database
            .immutable_data_ordinal_of(segment, immutable_data_key(key))
        {
            Ok(ordinal) => Ok(Some(ordinal)),
            Err(ApiError::NotFound) => Ok(None),
            Err(error) => Err(store_error(error)),
        }
    }

    fn segment_range_of(
        &self,
        segment: &str,
        commit: CommitId,
    ) -> Result<core::ops::Range<SegmentOrdinal>, StoreError> {
        self.database
            .immutable_data_range_of(segment, golemdb_commit(commit))
            .map_err(segment_commit_error)
    }

    fn segment_rows_of(
        &self,
        segment: &str,
        commit: CommitId,
    ) -> Result<Vec<SegmentRow>, StoreError> {
        let rows = self
            .database
            .immutable_data_rows_of(
                segment,
                golemdb_commit(commit),
                &golemdb::ImmutableDataReadOptions::all(),
            )
            .map_err(segment_commit_error)?;
        Ok(rows.iter().map(segment_row).collect())
    }
}

fn segment_commit_error(error: ApiError) -> StoreError {
    match error {
        ApiError::CommitUnavailable { .. } => StoreError::NotFound,
        other => store_error(other),
    }
}

impl StoreExt for GolemDbStore {
    fn changes(&self, _commit: CommitId) -> Result<Vec<RecordChange>, StoreError> {
        Err(StoreError::NotImplemented)
    }

    /// All or nothing would need a checkpoint, and a successful batch would
    /// leave that frame open on the caller's branch; GolemDB cannot fold it
    /// back.
    fn apply(
        &self,
        _branch: BranchId,
        _ops: Vec<WriteOp>,
        _budget: Option<Budget>,
    ) -> Result<Metered<Vec<WriteOutcome>>, StoreError> {
        Err(StoreError::NotImplemented)
    }

    fn get_many(
        &self,
        _target: ReadTarget,
        _keys: &[RecordKey],
        _projection: Option<&[CellName]>,
        _budget: Option<Budget>,
    ) -> Result<Metered<Vec<Option<Record>>>, StoreError> {
        Err(StoreError::NotImplemented)
    }
}

#[cfg(test)]
mod tests;
