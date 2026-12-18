use super::*;
use arkiv_interfaces::entity_records::{MAX_RECORD_CELLS, MAX_RECORD_INDEXED_CELLS};
use arkiv_interfaces::store::{
    CellKind, CompareOp, CostUnits, Page, Predicate, RecordMeta, Test, TypeId, WriteDetails,
};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use tempfile::TempDir;

const SEGMENT: &str = "rows";

fn config() -> GolemDbConfig {
    let limits = CellLimits {
        max_cell_name_len: 32,
        max_str_len: 128,
        max_bytes_len: 128 * 1024,
    };
    let record_limits = RecordLimits {
        max_cells: MAX_RECORD_CELLS as u64,
        max_indexed_cells: MAX_RECORD_INDEXED_CELLS as u64,
    };
    GolemDbConfig {
        host_schemas: vec![],
        genesis: Genesis::new(
            HashAlgorithm::Keccak256,
            limits,
            record_limits,
            0,
            None,
            PricingConfig::zero(),
        ),
        segments: vec![SegmentSpec {
            name: SEGMENT.into(),
            columns: 2,
        }],
    }
}

fn priced_config() -> GolemDbConfig {
    let mut config = config();
    config.host_schemas = vec![HostMeteringSchema {
        code_version: arkiv_tokenomics::schedule::HOST_CODE_VERSION,
        weight_names: arkiv_tokenomics::schedule::HOST_WEIGHT_NAMES
            .into_iter()
            .map(str::to_owned)
            .collect(),
    }];
    config.genesis.metering.host_code_version = arkiv_tokenomics::schedule::HOST_CODE_VERSION;
    config.genesis.metering.weights.extend(
        arkiv_tokenomics::schedule::HOST_WEIGHT_NAMES
            .into_iter()
            .zip([14, 2, 3, 64, 65, 7_884_000])
            .map(|(name, value)| (name.to_owned(), value)),
    );
    config
        .genesis
        .metering
        .weights
        .insert("write.record.create".into(), 13);
    config
}

#[test]
fn both_backends_use_and_expose_the_persisted_pricing_model() {
    use arkiv_tokenomics::FeeSchedule;
    let config = priced_config();
    let directory = TempDir::new().unwrap();
    let memory = GolemDbStore::open_memory(&config).unwrap();
    let disk = GolemDbStore::open(directory.path(), &config, None).unwrap();
    let pricing_root = |config: &GolemDbConfig| {
        let store = GolemDbStore::open_memory(config).unwrap();
        let branch = store.begin(None).unwrap();
        store.seal(branch).unwrap().state_root
    };
    let genesis_root = pricing_root(&config);
    for store in [&memory, &disk] {
        let snapshot = store.pricing_snapshot(CommitId::GENESIS).unwrap();
        assert_eq!(snapshot.commit_id, CommitId::GENESIS);
        assert_eq!(snapshot.model.version, 1);
        assert_eq!(snapshot.model.host_code_version, 1);
        assert_eq!(snapshot.model.golemdb_code_version, 2);
        assert_eq!(*snapshot.model.weights, config.genesis.metering.weights);
        assert_eq!(FeeSchedule::from_model(&snapshot.model).unwrap().c_idx, 65);
        let branch = store.begin(None).unwrap();
        let written = store
            .create(
                branch,
                RecordKey([7; 32]),
                vec![("n".into(), field(TypeId::U64, &7u64.to_be_bytes()))],
                None,
            )
            .unwrap();
        assert_eq!(written.receipt.cost, CostUnits(13));
        assert_eq!(written.receipt.priced_at, Some(snapshot.commit_id));
        let commit = store.commit(branch).unwrap();
        let next = store.pricing_snapshot(commit).unwrap();
        assert_eq!(next.commit_id, commit);
        assert_eq!(next.model, snapshot.model);
        assert!(Arc::ptr_eq(&snapshot.model.weights, &next.model.weights));
        assert_eq!(
            store.pricing_snapshot(CommitId::GENESIS),
            Err(StoreError::HandleInvalid)
        );
        assert_eq!(
            store.pricing_snapshot(CommitId(commit.0 + 1)),
            Err(StoreError::HandleInvalid)
        );
    }
    drop(disk);
    let reopened = GolemDbStore::open(directory.path(), &config, None).unwrap();
    assert_eq!(
        *reopened
            .pricing_snapshot(reopened.head())
            .unwrap()
            .model
            .weights,
        config.genesis.metering.weights
    );
    drop(reopened);
    for name in [
        "write.record.create",
        "host.arkiv.capacity_rate",
        "host.arkiv.max_lifetime",
    ] {
        let mut changed = config.clone();
        *changed.genesis.metering.weights.get_mut(name).unwrap() += 1;
        // Prices and the lifetime bound still change the genesis root now
        // that GolemDB stores them in its model instead of a user record.
        assert_ne!(
            pricing_root(&changed),
            genesis_root,
            "genesis root must cover {name}",
        );
        assert!(matches!(
            GolemDbStore::open(directory.path(), &changed, None),
            Err(OpenError::GenesisMismatch)
        ));
    }
}

/// A row of [`SEGMENT`], told apart by `n`.
fn row(n: u8) -> SegmentRow {
    vec![vec![n], Vec::new()]
}

/// Record `n` and a row on a sealed branch, left uncommitted.
fn stage(store: &GolemDbStore, n: u8) -> BranchId {
    let branch = store.begin(None).unwrap();
    let cells = vec![(
        "n".into(),
        attribute(TypeId::U64, &u64::from(n).to_be_bytes()),
    )];
    store
        .create(branch, RecordKey([n; 32]), cells, None)
        .unwrap();
    store.seal(branch).unwrap();
    store.segment_append(branch, SEGMENT, None, row(n)).unwrap();
    branch
}

fn open(dir: &TempDir) -> GolemDbStore {
    GolemDbStore::open(dir.path(), &config(), None).unwrap()
}

/// A store that keeps `window` commits of history besides the head.
fn open_with_window(dir: &TempDir, window: u64) -> GolemDbStore {
    GolemDbStore::open(dir.path(), &config(), Some(PruningConfig::new(window))).unwrap()
}

fn cell(kind: CellKind, type_id: TypeId, value: &[u8]) -> Cell {
    Cell {
        kind,
        type_id,
        value: value.to_vec(),
    }
}

fn attribute(type_id: TypeId, value: &[u8]) -> Cell {
    cell(CellKind::Attribute, type_id, value)
}

fn field(type_id: TypeId, value: &[u8]) -> Cell {
    cell(CellKind::Field, type_id, value)
}

/// Print a record's `#meta` counts, as Arkiv's record carries them. A deleted
/// record has none.
fn print_meta(step: &str, store: &GolemDbStore, branch: BranchId, key: RecordKey) {
    let read = store
        .get(ReadTarget::Branch(branch), key, None, None)
        .unwrap_or_else(|error| panic!("reading #meta after {step}: {error:?}"))
        .into_value();
    match read {
        Some(record) => match record.meta {
            Some(meta) => println!(
                "{step} #meta: {} cells, {} cell bytes, {} indexed cells, {} index bytes",
                meta.cells, meta.cell_bytes, meta.indexed_cells, meta.index_bytes
            ),
            None => println!("{step} #meta: missing"),
        },
        None => println!("{step} #meta: none, the record is gone"),
    }
}

/// GolemDB's `#meta` becomes the record's size, and one that does not decode
/// is a corrupt store: never a record whose size is unknown.
#[test]
fn meta_decodes_or_the_read_fails() {
    let with_meta = |value: golemdb::CellValue| golemdb::Record {
        key: golemdb::RecordKey([1; 32]),
        cells: [(golemdb::CellNameRef::raw(b"#meta").into(), value)]
            .into_iter()
            .collect(),
    };
    let meta_of = |value| arkiv_record(&with_meta(value)).map(|record| record.meta);

    let valid = golemdb::RecordMeta {
        cells: 2,
        cell_bytes: 33,
        indexed_cells: 1,
        index_bytes: 11,
    };
    assert_eq!(
        meta_of(valid.encode()),
        Ok(Some(RecordMeta {
            cells: 2,
            cell_bytes: 33,
            indexed_cells: 1,
            index_bytes: 11,
        })),
        "a valid #meta is the record's size"
    );
    assert_eq!(
        meta_of(golemdb::CellValue::from_u64(7)),
        Err(StoreError::Internal),
        "a #meta that is not a bytes32 field"
    );
    let impossible = golemdb::RecordMeta {
        indexed_cells: 3,
        ..valid
    };
    assert_eq!(
        meta_of(impossible.encode()),
        Err(StoreError::Internal),
        "counts no record can have: more indexed cells than cells"
    );
}

fn read(store: &GolemDbStore, target: ReadTarget, key: u8) -> Result<Record, StoreError> {
    Ok(store
        .get(target, RecordKey([key; 32]), None, None)?
        .into_value()
        .expect("record exists"))
}

/// Commit one record, keyed by `n`, on a branch over the head.
fn commit_record(store: &GolemDbStore, n: u8) -> CommitId {
    let branch = store.begin(Some(store.head())).unwrap();
    let cells = vec![(
        "n".into(),
        attribute(TypeId::U64, &u64::from(n).to_be_bytes()),
    )];
    store
        .create(branch, RecordKey([n; 32]), cells, None)
        .unwrap();
    store.commit(branch).unwrap()
}

#[test]
fn every_type_round_trips() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let mut cells = vec![
        ("$key".into(), attribute(TypeId::KEY, &[7; 32])),
        ("b".into(), attribute(TypeId::BOOL, &[1])),
        ("i".into(), attribute(TypeId::I32, &(-5i32).to_be_bytes())),
        ("u".into(), attribute(TypeId::U256, &[0xab; 32])),
        ("d".into(), attribute(TypeId::DEC, &[0xff; 32])),
        ("h".into(), attribute(TypeId::BYTES32, &[9; 32])),
        ("p".into(), field(TypeId::BYTES, b"payload")),
        ("s".into(), attribute(TypeId::STR, b"hello")),
        ("n".into(), attribute(TypeId::U64, &42u64.to_be_bytes())),
        ("a".into(), attribute(TypeId::ADDR, &[3; 20])),
    ];
    let branch = store.begin(None).unwrap();
    store
        .create(branch, RecordKey([1; 32]), cells.clone(), None)
        .unwrap();
    let commit = store.commit(branch).unwrap();

    let mut read = read(&store, ReadTarget::Commit(commit), 1).unwrap().cells;
    read.sort_by(|a, b| a.0.cmp(&b.0));
    cells.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(read, cells);
}

/// GolemDB's own records sit at fixed keys a caller can name; none is Arkiv's.
#[test]
fn golemdb_system_keys_hold_no_record() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    commit_record(&store, 1);
    let branch = store.begin(Some(store.head())).unwrap();
    for system in golemdb_cells::system::ALL {
        for target in [ReadTarget::Commit(store.head()), ReadTarget::Branch(branch)] {
            let read = store.get(target, RecordKey(system.key), None, None);
            assert_eq!(read.map(Metered::into_value), Ok(None), "{system:?}");
        }
    }
}

/// A `key` cell reads back as a `KEY`, the type it was written with.
#[test]
#[ignore = "GolemDB has no key type: it stores a key as a bytes32 and reads it back as one"]
fn a_key_cell_reads_back_as_key() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = store.begin(None).unwrap();
    let cells = vec![("ref".into(), attribute(TypeId::KEY, &[5; 32]))];
    store
        .create(branch, RecordKey([1; 32]), cells, None)
        .unwrap();
    let record = read(&store, ReadTarget::Branch(branch), 1).unwrap();
    assert_eq!(record.cell("ref").unwrap().type_id, TypeId::KEY);
}

/// GolemDB takes a `BOOL` of 0 or 1 only, which is why Arkiv stores
/// `$creationFlags`, a byte holding up to 3, as `BYTES`.
#[test]
fn a_bool_above_one_is_refused() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = store.begin(None).unwrap();
    let cells = vec![("f".into(), field(TypeId::BOOL, &[2]))];
    assert_eq!(
        store.create(branch, RecordKey([1; 32]), cells, None),
        Err(StoreError::InvalidArgument)
    );
}

/// Which is why Arkiv stores them as one `BYTES` byte: an entity with every
/// creation flag set, plus an unindexed blob, writes and reads back whole.
#[test]
fn an_entity_with_creation_flags_round_trips() {
    use arkiv_interfaces::entity::{Attribute, AttributeValue, CreationFlags, Entity};
    use arkiv_interfaces::entity_records::{from_record, record_key, to_cells};

    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = store.begin(None).unwrap();
    let entity = Entity {
        key: [1; 32],
        creation_flags: CreationFlags::READONLY | CreationFlags::PERMISSIONLESS_EXTENSION,
        attributes: vec![
            Attribute::unindexed(b"body".to_vec(), AttributeValue::Bytes(vec![7; 3])),
            Attribute::new(b"level".to_vec(), AttributeValue::Int(1)),
        ],
        ..Entity::default()
    };
    store
        .create(
            branch,
            record_key(entity.key).unwrap(),
            to_cells(&entity).unwrap(),
            None,
        )
        .unwrap();
    let record = read(&store, ReadTarget::Branch(branch), 1).unwrap();
    let mut back = from_record(&record).unwrap();
    back.attributes.sort_by(|a, b| a.key.cmp(&b.key));
    assert_eq!(back, entity);
}

/// Once another branch commits, every call on an older one is refused, reads
/// included.
#[test]
fn a_stale_branch_is_dead() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let winner = store.begin(None).unwrap();
    let loser = store.begin(None).unwrap();
    store.commit(winner).unwrap();

    let stale = Err(StoreError::HandleInvalid);
    assert_eq!(
        read(&store, ReadTarget::Branch(loser), 1).map(|_| ()),
        stale
    );
    assert_eq!(
        store
            .create(loser, RecordKey([1; 32]), vec![], None)
            .map(|_| ()),
        stale
    );
    assert_eq!(store.commit(loser).map(|_| ()), stale);
    assert_eq!(store.head(), CommitId(1));
}

/// A branch starts at the head only. A read at an older commit is answered
/// while the history window holds it; one outside the window, or past the
/// head, is as stale as a branch over an older commit.
#[test]
fn no_branch_over_an_older_commit_nor_a_read_outside_history() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let first = commit_record(&store, 1);
    let second = commit_record(&store, 2);

    assert_eq!(store.begin(Some(first)), Err(StoreError::HandleInvalid));
    assert!(read(&store, ReadTarget::Commit(first), 1).is_ok());
    assert_eq!(
        read(&store, ReadTarget::Commit(CommitId(second.0 + 1)), 1).map(|_| ()),
        Err(StoreError::HandleInvalid)
    );

    drop(store);
    let store = open_with_window(&dir, 1);
    commit_record(&store, 3);
    assert!(read(&store, ReadTarget::Commit(second), 2).is_ok());
    assert_eq!(
        read(&store, ReadTarget::Commit(first), 1).map(|_| ()),
        Err(StoreError::HandleInvalid)
    );
}

/// Retention is the commits a record reads at: every one in an archive, the
/// window behind the head in a store that prunes, and once pruning has swept,
/// never more than the history left, even reopened as an archive.
#[test]
fn retention_is_the_history_a_record_reads_at() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let first = commit_record(&store, 1);
    let head = commit_record(&store, 2);
    assert_eq!(store.retention(), (CommitId(0), head));
    drop(store);

    // GolemDB sweeps a due commit at the latest 50 commits on.
    let store = open_with_window(&dir, 1);
    for n in 3..60 {
        commit_record(&store, n);
    }
    let head = commit_record(&store, 60);
    assert_eq!(store.retention(), (CommitId(head.0 - 1), head));
    drop(store);

    let store = open(&dir);
    let (oldest, _) = store.retention();
    assert!(oldest > first, "pruned history stays gone: {oldest:?}");
    assert!(read(&store, ReadTarget::Commit(oldest), 1).is_ok());
    assert_eq!(
        read(&store, ReadTarget::Commit(CommitId(oldest.0 - 1)), 1).map(|_| ()),
        Err(StoreError::HandleInvalid)
    );
}

#[test]
fn a_commit_publishes_the_sealed_root() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = store.begin(None).unwrap();
    let sealed = store.seal(branch).unwrap();
    assert_eq!(store.commit(branch), Ok(sealed.commit_nr));
    assert_eq!(store.head(), sealed.commit_nr);
}

#[test]
fn reopening_keeps_head_and_records_but_not_another_config() {
    let dir = TempDir::new().unwrap();
    let head = commit_record(&open(&dir), 1);

    let store = open(&dir);
    assert_eq!(store.head(), head);
    assert!(read(&store, ReadTarget::Commit(head), 1).is_ok());
    drop(store);

    let mut limits = config();
    limits.genesis.cell_limits.max_str_len += 1;
    let mut record_limits = config();
    record_limits.genesis.record_limits.max_cells += 1;
    let mut segments = config();
    segments.segments[0].columns += 1;
    let mut hash = config();
    hash.genesis.hash_function = HashAlgorithm::Blake3;
    for other in [limits, record_limits, segments, hash] {
        assert!(matches!(
            GolemDbStore::open(dir.path(), &other, None),
            Err(OpenError::GenesisMismatch)
        ));
    }
}

/// Create record `n`, patch record `n - 1` and commit, as a block would.
fn commit_block(store: &GolemDbStore, n: u8) -> SealedCommit {
    let branch = store.begin(Some(store.head())).unwrap();
    let value = |n: u8| attribute(TypeId::U64, &u64::from(n).to_be_bytes());
    store
        .create(
            branch,
            RecordKey([n; 32]),
            vec![("n".into(), value(n))],
            None,
        )
        .unwrap();
    if n > 1 {
        let changes = vec![("n".into(), CellChange::Set(value(0)))];
        store
            .patch(branch, RecordKey([n - 1; 32]), None, changes, None)
            .unwrap();
    }
    let sealed = store.seal(branch).unwrap();
    store.commit(branch).unwrap();
    sealed
}

/// Every node must seal the same roots for the same writes, whether or not it
/// restarted in between.
#[test]
fn roots_do_not_depend_on_a_restart() {
    let (steady_dir, restarted_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let steady = open(&steady_dir);
    let mut state_roots = Vec::new();
    for n in 1..=3 {
        let restarted = open(&restarted_dir);
        let sealed = commit_block(&steady, n);
        assert_eq!(commit_block(&restarted, n), sealed, "commit {n}");
        state_roots.push(sealed.state_root);
    }
    state_roots.dedup();
    assert_eq!(state_roots.len(), 3, "every commit changes the root");
}

/// Set in the child process of `a_killed_process_keeps_only_its_commits`: the
/// directory it opens.
const CHILD_DIR: &str = "ARKIV_GOLEMDB_TEST_CHILD_DIR";

/// A child process commits record 1 and a row under a tag, stages record 2
/// and another row on a branch it never commits, and is killed while it holds
/// the store, so no cleanup runs.
#[test]
fn a_killed_process_keeps_only_its_commits() {
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        let store = GolemDbStore::open(dir.as_ref(), &config(), None).unwrap();
        store.commit_tagged(stage(&store, 1), [1; 32]).unwrap();
        stage(&store, 2);
        eprintln!("ready");
        loop {
            std::thread::park();
        }
    }

    let dir = TempDir::new().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::a_killed_process_keeps_only_its_commits",
            "--nocapture",
        ])
        .env(CHILD_DIR, dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let ready = BufReader::new(child.stderr.take().unwrap())
        .lines()
        .next()
        .and_then(Result::ok);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(ready.as_deref(), Some("ready"));

    let store = open(&dir);
    assert_eq!(store.head(), CommitId(1));
    assert!(read(&store, ReadTarget::Commit(CommitId(1)), 1).is_ok());
    let uncommitted = store
        .get(
            ReadTarget::Commit(CommitId(1)),
            RecordKey([2; 32]),
            None,
            None,
        )
        .unwrap();
    assert!(uncommitted.into_value().is_none());
    assert_eq!(
        store.segment_get(SEGMENT, SegmentAddress::Ordinal(0)),
        Ok(Some(row(1)))
    );
    assert_eq!(
        store.segment_get(SEGMENT, SegmentAddress::Ordinal(1)),
        Ok(None)
    );
    assert_eq!(store.commit_by_tag([1; 32]), Ok(Some(CommitId(1))));
    assert_eq!(store.tag_of(CommitId(1)), Ok(Some([1; 32])));
}

/// Rows staged on a sealed branch appear with its commit, each readable by
/// its ordinal, by its key if it has one, and among its commit's rows.
#[test]
fn segment_rows_appear_with_their_commit() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = store.begin(None).unwrap();
    store.seal(branch).unwrap();
    let key = SegmentKey([7; 32]);
    let writes = [(SEGMENT, Some(key), row(0)), (SEGMENT, None, row(1))];
    assert_eq!(store.segment_append_many(branch, &writes), Ok(vec![0, 1]));
    assert_eq!(
        store.segment_get(SEGMENT, SegmentAddress::Ordinal(0)),
        Ok(None)
    );

    let commit = store.commit(branch).unwrap();
    assert_eq!(
        store.segment_rows_of(SEGMENT, commit),
        Ok(vec![row(0), row(1)])
    );
    assert_eq!(store.segment_rows_of(SEGMENT, CommitId(0)), Ok(vec![]));
    assert_eq!(
        store.segment_rows_of(SEGMENT, CommitId(commit.0 + 1)),
        Err(StoreError::NotFound)
    );
    assert_eq!(
        store.segment_get(SEGMENT, SegmentAddress::Key(key)),
        Ok(Some(row(0)))
    );
    assert_eq!(
        store.segment_get(SEGMENT, SegmentAddress::Ordinal(1)),
        Ok(Some(row(1)))
    );
    assert_eq!(
        store.segment_get(SEGMENT, SegmentAddress::Ordinal(2)),
        Ok(None)
    );
}

/// Arkiv appends only after seal, so a row can never move a root.
#[test]
fn appends_need_a_sealed_branch() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = store.begin(None).unwrap();
    assert_eq!(
        store.segment_append(branch, SEGMENT, None, row(0)),
        Err(StoreError::NotSealed)
    );
    assert_eq!(
        store.segment_append_many(branch, &[(SEGMENT, None, row(0))]),
        Err(StoreError::NotSealed)
    );
}

/// A reused key names the newest row, whether the older one is staged or
/// committed. The older rows keep their ordinals.
#[test]
fn a_reused_segment_key_names_the_newest_row() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let key = SegmentKey([7; 32]);
    let append = |rows: &[u8]| {
        let branch = store.begin(None).unwrap();
        store.seal(branch).unwrap();
        for &n in rows {
            store
                .segment_append(branch, SEGMENT, Some(key), row(n))
                .unwrap();
        }
        store.commit(branch).unwrap();
    };

    append(&[0, 1]);
    let named = || store.segment_get(SEGMENT, SegmentAddress::Key(key));
    assert_eq!(named(), Ok(Some(row(1))));
    append(&[2]);
    assert_eq!(named(), Ok(Some(row(2))));
    assert_eq!(
        store.segment_get(SEGMENT, SegmentAddress::Ordinal(0)),
        Ok(Some(row(0)))
    );
}

/// Outside the history window, a row is `Pruned` by ordinal and absent by
/// key, and so are a commit's rows and its tag.
#[test]
fn rows_outside_the_history_window_are_pruned() {
    let dir = TempDir::new().unwrap();
    let store = open_with_window(&dir, 1);
    let key = SegmentKey([7; 32]);
    let commit = |n: u8, key: Option<SegmentKey>| {
        let branch = stage(&store, n);
        if key.is_some() {
            store.segment_append(branch, SEGMENT, key, row(n)).unwrap();
        }
        store.commit_tagged(branch, [n; 32]).unwrap()
    };
    let pruned = commit(1, Some(key));
    let kept = commit(2, None);
    commit(3, None);

    assert_eq!(
        store.segment_get(SEGMENT, SegmentAddress::Ordinal(0)),
        Err(StoreError::Pruned)
    );
    assert_eq!(
        store.segment_get(SEGMENT, SegmentAddress::Key(key)),
        Ok(None)
    );
    assert_eq!(
        store.segment_rows_of(SEGMENT, pruned),
        Err(StoreError::Pruned)
    );
    assert_eq!(store.commit_by_tag([1; 32]), Ok(None));
    assert_eq!(store.segment_rows_of(SEGMENT, kept), Ok(vec![row(2)]));
    assert_eq!(store.commit_by_tag([2; 32]), Ok(Some(kept)));
}

/// A row goes only to a segment the host declared, with that segment's column
/// count.
#[test]
fn a_row_must_fit_a_declared_segment() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = store.begin(None).unwrap();
    store.seal(branch).unwrap();
    assert_eq!(
        store.segment_append(branch, "other", None, row(0)),
        Err(StoreError::NotFound)
    );
    assert_eq!(
        store.segment_append(branch, SEGMENT, None, vec![vec![0]]),
        Err(StoreError::InvalidArgument)
    );
    assert_eq!(
        store.segment_append(branch, tags::SEGMENT, None, row(0)),
        Err(StoreError::InvalidArgument)
    );
}

/// Every commit keeps its tag, if it has one, and the state root it sealed.
#[test]
fn a_commit_keeps_its_tag_and_its_root() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let commit = |n: u8, tag: Option<[u8; 32]>| {
        let branch = stage(&store, n);
        let sealed = store.seal(branch).unwrap();
        let committed = match tag {
            Some(tag) => store.commit_tagged(branch, tag),
            None => store.commit(branch),
        };
        assert_eq!(committed, Ok(sealed.commit_nr));
        sealed
    };
    let untagged = commit(1, None);
    let tagged = commit(2, Some([9; 32]));

    assert_eq!(store.commit_by_tag([9; 32]), Ok(Some(tagged.commit_nr)));
    assert_eq!(store.tag_of(tagged.commit_nr), Ok(Some([9; 32])));
    assert_eq!(store.tag_of(untagged.commit_nr), Ok(None));
    for sealed in [untagged, tagged] {
        assert_eq!(store.commit_hash(sealed.commit_nr), Ok(sealed.state_root));
    }

    // Nothing for an unused tag, the empty genesis, or a commit yet to come.
    assert_eq!(store.commit_by_tag([8; 32]), Ok(None));
    assert_eq!(store.tag_of(CommitId(0)), Ok(None));
    assert_eq!(store.tag_of(CommitId(3)), Ok(None));
    assert_eq!(store.commit_hash(CommitId(0)), Err(StoreError::NotFound));
}

/// A reused tag names the newest commit. The older commit keeps it, read
/// from the commit.
#[test]
fn a_reused_tag_names_the_newest_commit() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let first = store.commit_tagged(stage(&store, 1), [9; 32]).unwrap();
    let second = store.commit_tagged(stage(&store, 2), [9; 32]).unwrap();

    assert_eq!(second, CommitId(first.0 + 1));
    assert_eq!(store.commit_by_tag([9; 32]), Ok(Some(second)));
    assert_eq!(store.tag_of(first), Ok(Some([9; 32])));
    assert_eq!(store.tag_of(second), Ok(Some([9; 32])));
}

/// Tags and roots are read back from disk after a reopen, both ways.
#[test]
fn tags_and_roots_survive_a_reopen() {
    let dir = TempDir::new().unwrap();
    let sealed = {
        let store = open(&dir);
        let branch = stage(&store, 1);
        let sealed = store.seal(branch).unwrap();
        store.commit_tagged(branch, [9; 32]).unwrap();
        sealed
    };

    let store = open(&dir);
    assert_eq!(store.commit_by_tag([9; 32]), Ok(Some(sealed.commit_nr)));
    assert_eq!(store.tag_of(sealed.commit_nr), Ok(Some([9; 32])));
    assert_eq!(store.commit_hash(sealed.commit_nr), Ok(sealed.state_root));
}

/// The adapter names the directory of segment files itself. It must be the one
/// GolemDB uses when none is named, or a database made earlier loses its rows.
#[test]
fn segment_files_are_where_golemdb_puts_them_by_default() {
    let dir = TempDir::new().unwrap();
    let commit = {
        let store = open(&dir);
        store.commit(stage(&store, 1)).unwrap()
    };

    let database = golemdb::Database::open(dir.path(), &config().open_config().unwrap()).unwrap();
    let rows = database
        .immutable_data_rows_of(
            SEGMENT,
            golemdb_commit(commit),
            &golemdb::ImmutableDataReadOptions::all(),
        )
        .unwrap();
    assert_eq!(
        rows.iter().map(segment_row).collect::<Vec<_>>(),
        vec![row(1)]
    );
}

/// GolemDB opens one read for each call. On a single reader slot, a call that
/// opened a second read while it held the first would wait for itself and hang
/// this test, as it would hang a node whose slots are all taken.
#[test]
fn no_call_needs_a_second_reader_slot() {
    let dir = TempDir::new().unwrap();
    let store = GolemDbStore::open_with_reader_slots(dir.path(), &config(), None, 1).unwrap();

    commit_block(&store, 1);
    commit_block(&store, 2);
    let tagged = store.commit_tagged(stage(&store, 3), [9; 32]).unwrap();
    assert_eq!(store.head(), tagged);

    // Reads of committed state.
    read(&store, ReadTarget::Commit(tagged), 3).unwrap();
    let query = Query {
        filter: n_at_least(0),
        page: Page {
            offset: 0,
            limit: 10,
        },
        ..Query::default()
    };
    assert_eq!(
        store.query(None, &query, None).unwrap().value.records.len(),
        3
    );
    assert_eq!(store.count(None, &n_at_least(0), None).unwrap().value, 3);
    store.pricing_snapshot(tagged).unwrap();
    assert_eq!(store.segment_rows_of(SEGMENT, tagged), Ok(vec![row(3)]));
    assert_eq!(
        store.segment_get(SEGMENT, SegmentAddress::Ordinal(0)),
        Ok(Some(row(3)))
    );
    assert_eq!(store.commit_by_tag([9; 32]), Ok(Some(tagged)));
    assert_eq!(store.tag_of(tagged), Ok(Some([9; 32])));
    store.commit_hash(tagged).unwrap();

    // A branch's own reads, and its ways back and out.
    let branch = store.begin(Some(tagged)).unwrap();
    store.checkpoint(branch).unwrap();
    store
        .delete(branch, RecordKey([3; 32]), None, None)
        .unwrap();
    read(&store, ReadTarget::Branch(branch), 2).unwrap();
    store.rollback(branch).unwrap();
    store.branch_info(branch).unwrap();
    store.discard(branch).unwrap();
}

/// `commit_tags` is the adapter's own, so a host segment of that name is a
/// duplicate GolemDB refuses at open.
#[test]
fn a_host_segment_may_not_be_named_commit_tags() {
    let dir = TempDir::new().unwrap();
    let mut config = config();
    config.segments.push(SegmentSpec {
        name: tags::SEGMENT.into(),
        columns: 1,
    });
    let error = GolemDbStore::open(dir.path(), &config, None).unwrap_err();
    assert!(error.to_string().contains("duplicate"), "{error}");
}

/// The same writes give the same roots in memory as on disk.
#[test]
fn a_database_in_memory_has_the_roots_of_one_on_disk() {
    let dir = TempDir::new().unwrap();
    let on_disk = open(&dir);
    let in_memory = GolemDbStore::open_memory(&config()).unwrap();
    let roots: Vec<_> = [&on_disk, &in_memory]
        .into_iter()
        .map(|store| {
            let branch = stage(store, 1);
            let commit = store.commit_tagged(branch, [9; 32]).unwrap();
            store.commit_hash(commit).unwrap()
        })
        .collect();
    assert_eq!(roots[0], roots[1]);
}

/// Segments are the host's and the adapter's, so a genesis that declares its
/// own is refused, and nothing is created.
#[test]
fn a_genesis_with_segments_is_refused() {
    let dir = TempDir::new().unwrap();
    let mut config = config();
    config.genesis.immutable_data = Some(golemdb::ImmutableDataConfig {
        shard_span: SHARD_SPAN,
        segments: vec![tags::segment()],
    });
    let error = GolemDbStore::open(dir.path(), &config, None).unwrap_err();
    assert!(matches!(error, OpenError::InvalidConfig(_)), "{error}");
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

/// A commit's tag row is found by the commit that published it, not by
/// position, so a stray second row spoils only that commit's tag.
#[test]
fn a_stray_tag_row_spoils_only_its_commit() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = stage(&store, 1);
    // What a second, racing commit of the same branch would stage.
    let stray = TagRow {
        commit: 1,
        tag: None,
        state_root: [0; 32],
    };
    store
        .database
        .immutable_data_append(branch_id(branch), tags::SEGMENT, None, stray.to_row())
        .unwrap();
    let spoiled = store.commit(branch).unwrap();
    let next = store.commit_tagged(stage(&store, 2), [9; 32]).unwrap();

    assert_eq!(store.tag_of(spoiled), Err(StoreError::Internal));
    assert_eq!(store.tag_of(next), Ok(Some([9; 32])));
    assert!(store.commit_hash(next).is_ok());
}

/// A commit that fails in storage takes its tag row back off: a retry fails
/// the same way, not on its own leftover row, and the tag stays free.
#[test]
fn a_failed_commit_leaves_no_tag_row() {
    let dir = TempDir::new().unwrap();
    // Too small for the branch below, so its commit fails as full.
    let options = golemdb::MdbxOptions {
        max_map_size: 1024 * 1024,
        growth_step: 64 * 1024,
        ..Default::default()
    };
    let store = GolemDbStore {
        _memory_directory: None,
        database: golemdb::Database::open_with_options(
            dir.path(),
            &golemdb::OpenConfig::new(config().full_genesis().unwrap()),
            options,
        )
        .unwrap(),
        pruning: None,
        history_floor: CommitId(0),
    };
    let branch = store.begin(None).unwrap();
    for n in 0..10 {
        let payload = vec![n; 128 * 1024];
        let cells = vec![("p".into(), field(TypeId::BYTES, &payload))];
        store
            .create(branch, RecordKey([n; 32]), cells, None)
            .unwrap();
    }
    assert_eq!(
        store.commit_tagged(branch, [9; 32]),
        Err(StoreError::Internal)
    );
    assert_eq!(
        store.commit_tagged(branch, [9; 32]),
        Err(StoreError::Internal)
    );

    store.discard(branch).unwrap();
    let commit = store.commit_tagged(stage(&store, 1), [9; 32]).unwrap();
    assert_eq!(commit, CommitId(1));
    assert_eq!(store.tag_of(commit), Ok(Some([9; 32])));
}

/// A round trip cannot catch a wrong sign flip, because the flip undoes
/// itself. These bytes go under the state root, so pin them to GolemDB's own
/// encoding.
#[test]
fn signed_values_encode_as_golemdb_does() {
    let attribute_kind =
        |value: golemdb::CellValue| value.with_kind(golemdb::CellKind::Attribute).unwrap();
    let int = convert::golemdb_cell(&attribute(TypeId::I32, &(-5i32).to_be_bytes()));
    assert_eq!(int, Ok(attribute_kind(golemdb::CellValue::from_i32(-5))));

    let mut minus_five = [0xff; 32];
    minus_five[31] = 0xfb;
    let dec = convert::golemdb_cell(&attribute(TypeId::DEC, &minus_five));
    assert_eq!(
        dec,
        Ok(attribute_kind(golemdb::CellValue::from_dec256_unscaled_be(
            minus_five
        )))
    );
}

/// `begin` opens the first frame; one rollback undoes it, the next is refused.
#[test]
fn rolling_back_past_the_first_frame_is_handle_invalid() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = store.begin(None).unwrap();
    store.rollback(branch).unwrap();
    assert_eq!(store.rollback(branch), Err(StoreError::HandleInvalid));
}

/// Arkiv's `Set` writes the cell whether or not the record holds it yet, and
/// with the kind it names. The state layer relies on both: an account record
/// is created with one of its cells and patched with the others, an entity
/// update can add an attribute, and one can make an attribute indexed or not.
#[test]
fn a_patch_adds_missing_cells_and_gives_them_their_kind() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = store.begin(None).unwrap();
    let seven = 7u64.to_be_bytes();
    store
        .create(
            branch,
            RecordKey([1; 32]),
            vec![
                ("n".into(), attribute(TypeId::U64, &seven)),
                ("tag".into(), field(TypeId::STR, b"x")),
            ],
            None,
        )
        .unwrap();
    // Indexed, then not; not, then indexed; and a cell the record lacks.
    let changes = vec![
        ("n".into(), CellChange::Set(field(TypeId::U64, &seven))),
        ("tag".into(), CellChange::Set(attribute(TypeId::STR, b"y"))),
        ("added".into(), CellChange::Set(field(TypeId::STR, b"z"))),
    ];
    store
        .patch(branch, RecordKey([1; 32]), None, changes, None)
        .unwrap();

    let record = read(&store, ReadTarget::Branch(branch), 1).unwrap();
    assert_eq!(record.cell("n"), Some(&field(TypeId::U64, &seven)));
    assert_eq!(record.cell("tag"), Some(&attribute(TypeId::STR, b"y")));
    assert_eq!(record.cell("added"), Some(&field(TypeId::STR, b"z")));

    // The index follows the kinds: `tag` is found now, and `n` no longer is.
    store.commit(branch).unwrap();
    let tag_is_y = Filter::Predicate(Predicate {
        cell: "tag".into(),
        test: Test::Compare {
            op: CompareOp::Eq,
            type_id: TypeId::STR,
            value: b"y".to_vec(),
        },
    });
    let count = |filter: &Filter| store.count(None, filter, None).map(|n| n.into_value());
    assert_eq!(count(&tag_is_y), Ok(1));
    assert_eq!(count(&n_at_least(7)), Ok(0));
}

/// The filter `n >= at_least`, on [`commit_record`]'s cell.
fn n_at_least(at_least: u64) -> Filter {
    Filter::Predicate(Predicate {
        cell: "n".into(),
        test: Test::Compare {
            op: CompareOp::Gte,
            type_id: TypeId::U64,
            value: at_least.to_be_bytes().to_vec(),
        },
    })
}

/// A count does not page, so GolemDB runs it, at the head only.
#[test]
fn a_count_runs_at_the_head() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let first = commit_record(&store, 1);
    let head = commit_record(&store, 2);
    let count = |at| {
        store
            .count(at, &n_at_least(2), None)
            .map(|n| n.into_value())
    };
    assert_eq!(count(None), Ok(1));
    assert_eq!(count(Some(head)), Ok(1));
    assert_eq!(count(Some(first)), Err(StoreError::HandleInvalid));
}

/// GolemDB pages now, so an Arkiv query runs: the page skips its offset and
/// holds the matches its limit admits. An offset past the last match is an
/// empty page, not an error.
#[test]
fn a_query_pages_at_the_head() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    commit_record(&store, 1);
    commit_record(&store, 2);
    let keys = |offset, limit| {
        let query = Query {
            filter: n_at_least(1),
            page: Page { offset, limit },
            ..Query::default()
        };
        store.query(None, &query, None).map(|page| {
            page.into_value()
                .records
                .iter()
                .map(|record| record.key.0[0])
                .collect::<Vec<u8>>()
        })
    };
    assert_eq!(keys(0, 10), Ok(vec![1, 2]));
    assert_eq!(keys(0, 1), Ok(vec![1]));
    assert_eq!(keys(1, 10), Ok(vec![2]));
    assert_eq!(keys(2, 10), Ok(vec![]));
}

/// GolemDB caps a page at its own query limit, which `arkiv_query`'s largest
/// page matches, so an over-cap page is a structural limit.
#[test]
fn a_page_over_golemdbs_query_limit_is_limit_exceeded() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    commit_record(&store, 1);
    let query = Query {
        filter: n_at_least(1),
        page: Page {
            offset: 0,
            limit: 1_000,
        },
        ..Query::default()
    };
    assert_eq!(
        store
            .query(None, &query, None)
            .map(|page| page.into_value()),
        Err(StoreError::LimitExceeded)
    );
}

/// A filter over GolemDB's caps is a structural limit, not a fatal store
/// failure.
#[test]
fn a_query_over_a_cap_is_limit_exceeded() {
    let error = golemdb::ApiError::LimitExceeded {
        limit: "filter depth",
        max: 64,
    };
    assert_eq!(convert::store_error(error), StoreError::LimitExceeded);
}

/// GolemDB's receipt reaches Arkiv: each write reports what it did to the
/// record's user cells, sized by GolemDB's rule, `(8 + name) + (1 + value)`
/// per cell and `name + 2 + value` per index entry.
#[test]
fn writes_report_golemdbs_details() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = store.begin(None).unwrap();
    let key = RecordKey([1; 32]);

    // Cell bytes: record ID (8) + name, then type tag (1) + value.
    // Index bytes: name + 0x00 separator (1) + type tag (1) + value.
    //
    // `n`, a u64 attribute:
    //   cell bytes  key:(8 + 1) + value:(1 + 8) = 18
    let cell_bytes_n = 18;
    //   index bytes  1 + 2 + 8 = 11
    let index_bytes_n = 11;

    // `note`, a str field holding "hi":
    //   cell bytes  (8 + 4) + (1 + 2) = 15
    let cell_bytes_note = 15;
    //   no index entry: a field is not indexed
    let index_bytes_note = 0;

    let created = store
        .create(
            branch,
            key,
            vec![
                ("n".into(), attribute(TypeId::U64, &7u64.to_be_bytes())),
                ("note".into(), field(TypeId::STR, b"hi")),
            ],
            None,
        )
        .unwrap()
        .receipt;
    // For inspection: `cargo test -p arkiv-golemdb writes_report -- --nocapture`.
    print_meta("create", &store, branch, key);
    println!("create receipt: {created:#?}");

    assert_eq!(created.priced_at, Some(store.head()));
    assert_eq!(created.details.cells_created, 2);
    assert_eq!(created.details.cells_updated, 0);
    assert_eq!(created.details.cells_deleted, 0);
    assert_eq!(created.details.index_joins, 1);
    assert_eq!(created.details.index_leaves, 0);
    assert_eq!(
        created.details.cell_bytes_written,
        cell_bytes_n + cell_bytes_note
    );
    assert_eq!(created.details.cell_bytes_deleted, 0);
    assert_eq!(
        created.details.index_bytes_written,
        index_bytes_n + index_bytes_note
    );
    assert_eq!(created.details.index_bytes_deleted, 0);

    // A new value for `n` leaves its old index term and joins the new one.
    let patched = store
        .patch(
            branch,
            key,
            None,
            vec![
                (
                    "n".into(),
                    CellChange::Set(attribute(TypeId::U64, &8u64.to_be_bytes())),
                ),
                ("note".into(), CellChange::Remove),
            ],
            None,
        )
        .unwrap()
        .receipt;
    print_meta("patch", &store, branch, key);
    println!("patch receipt: {patched:#?}");

    // The new `n` has the same size as the old one: both are u64 values.
    assert_eq!(patched.priced_at, Some(store.head()));
    assert_eq!(patched.details.cells_created, 0);
    assert_eq!(patched.details.cells_updated, 1); // `n` was updated.
    assert_eq!(patched.details.cells_deleted, 1); // `note` was removed.
    assert_eq!(patched.details.index_leaves, 1); // the old `n` leaves its index.
    assert_eq!(patched.details.index_joins, 1); // The new `n` joins its index.
    assert_eq!(patched.details.cell_bytes_written, cell_bytes_n); // only the new `n` was written (same size as old value)
    assert_eq!(
        patched.details.cell_bytes_deleted,
        cell_bytes_n + cell_bytes_note
    );
    assert_eq!(patched.details.index_bytes_written, index_bytes_n);
    assert_eq!(
        patched.details.index_bytes_deleted,
        index_bytes_n + index_bytes_note
    );

    // Only `n` is left, and it goes with the record.
    let deleted = store.delete(branch, key, None, None).unwrap().receipt;
    print_meta("delete", &store, branch, key);
    println!("delete receipt: {deleted:#?}");

    assert_eq!(deleted.priced_at, Some(store.head()));
    assert_eq!(deleted.details.cells_created, 0);
    assert_eq!(deleted.details.cells_updated, 0);
    assert_eq!(deleted.details.cells_deleted, 1);
    assert_eq!(deleted.details.index_joins, 0);
    assert_eq!(deleted.details.index_leaves, 1);
    assert_eq!(deleted.details.cell_bytes_written, 0);
    assert_eq!(deleted.details.cell_bytes_deleted, cell_bytes_n);
    assert_eq!(deleted.details.index_bytes_written, 0);
    assert_eq!(deleted.details.index_bytes_deleted, index_bytes_n);
}

/// A read of a missing record is an answer, and it still carries its receipt.
#[test]
fn a_missing_record_still_has_a_receipt() {
    let dir = TempDir::new().unwrap();
    let store = open(&dir);
    let branch = store.begin(None).unwrap();
    let read = store
        .get(ReadTarget::Branch(branch), RecordKey([9; 32]), None, None)
        .unwrap();
    // For inspection: `cargo test -p arkiv-golemdb a_missing_record -- --nocapture`.
    println!("get receipt (missing record): {:#?}", read.receipt);
    assert_eq!(read.value, None);
    assert_eq!(read.receipt.priced_at, Some(store.head()));
    assert_eq!(
        read.receipt.details,
        WriteDetails::ZERO,
        "a read writes nothing"
    );
}

/// Running out of budget is a verdict on the call, not a store failure, and
/// what was spent by then is on GolemDB's receipt, not in its error.
#[test]
fn running_out_of_budget_reports_what_the_receipt_spent() {
    let mut receipt = golemdb::Receipt::default();
    receipt.cost = 7;
    let outcome = golemdb::Metered::<()>::new(
        Err(golemdb::ApiError::OutOfBudget { required: Some(9) }),
        receipt,
    );
    assert_eq!(
        convert::metered_result("create", outcome),
        Err(StoreError::OutOfBudget {
            spent: CostUnits(7)
        })
    );
}
