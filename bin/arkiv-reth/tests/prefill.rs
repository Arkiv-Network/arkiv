//! The committed prefill fixture, end to end: prefill and finalize it with the
//! built `arkiv-reth prefill`, then start a node on that store and read the
//! prefilled entities back over RPC, and join a second node from a copy of
//! the store, as `docs/prefill-runbook.md` describes.
//!
//! The fixture is `crates/arkiv-prefill/fixtures/small`: two archives, six
//! entities, and the block 0 root and hash they must produce
//! (`expected.json`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use alloy_primitives::{Address, B256, Bytes};
use alloy_provider::Provider;
use alloy_rpc_types::Filter;
use alloy_signer_local::PrivateKeySigner;
use alloy_sol_types::SolEvent;
use arkiv_bindings::{Attribute, AttributeValue, IEntityRegistry, Ident32, Operation};
use arkiv_harness::{
    ARKIV_ADDRESS, ArkivClient, DEV_KEY_0, NodeBuilder, connect, connect_reader, hex_quantity,
    result_keys,
};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_arkiv-reth");
const READY: Duration = Duration::from_secs(90);
const RETENTION_WINDOW: u64 = 10;
const ALICE: &str = "0x1111111111111111111111111111111111111111";
const BOB: &str = "0x2222222222222222222222222222222222222222";

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/arkiv-prefill/fixtures/small")
}

/// A copy of the fixture in `to`, which the prefill can write into: the
/// finalize rewrites its genesis file.
fn copy(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// `arkiv-reth prefill` with the genesis file `chain` and the archives and
/// store in `dir`, with `extra` flags: its output, or its output and errors if
/// it failed.
fn try_prefill(chain: &Path, dir: &Path, extra: &[&str]) -> Result<String, String> {
    let output = Command::new(BIN)
        .arg("prefill")
        .arg("--chain")
        .arg(chain)
        .arg("--archives")
        .arg(dir.join("set.json"))
        .arg("--store")
        .arg(dir.join("golemdb"))
        .args(extra)
        .output()
        .expect("run arkiv-reth prefill");
    let stdout = String::from_utf8(output.stdout).unwrap();
    if output.status.success() {
        Ok(stdout)
    } else {
        Err(format!(
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

/// `arkiv-reth prefill` on the copy in `dir`, with `extra` flags; its output.
fn prefill(dir: &Path, extra: &[&str]) -> String {
    try_prefill(&dir.join("genesis.json"), dir, extra)
        .unwrap_or_else(|error| panic!("arkiv-reth prefill {extra:?} failed:\n{error}"))
}

/// The JSON file at `path`, changed by `edit`.
fn edit_json(path: &Path, edit: impl FnOnce(&mut Value)) {
    let mut json: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    edit(&mut json);
    std::fs::write(path, json.to_string()).unwrap();
}

/// A copy of the fixture in a new directory, not yet prefilled.
fn fixture_copy() -> tempfile::TempDir {
    let work = tempfile::tempdir().unwrap();
    copy(&fixture(), work.path());
    work
}

/// The fixture's second archive's second part, with a line no prefill
/// accepts, so a prefill stops after the first archive.
fn break_second_archive(dir: &Path) -> String {
    let part = dir.join("A1/entities-0002.jsonl");
    let good = std::fs::read_to_string(&part).unwrap();
    std::fs::write(&part, format!("{good}not an entity\n")).unwrap();
    good
}

/// Start a node on `store` under the genesis file `chain`, which must refuse
/// to start; its log.
async fn refusal(chain: &Path, store: &Path) -> String {
    let mut node = NodeBuilder::new(BIN)
        .chain(chain)
        .golemdb_path(store)
        .spawn();
    let status = node.wait_exit(READY).await;
    assert!(!status.success(), "the node exits with an error ({status})");
    std::fs::read_to_string(node.log_path()).unwrap()
}

/// The hash of block `number` on the node `client` reads.
async fn block_hash(client: &arkiv_harness::ArkivClient<impl Provider>, number: u64) -> B256 {
    block_hash_and_root(client, number).await.0
}

/// The hash and state root of block `number` on the node `client` reads.
async fn block_hash_and_root(
    client: &arkiv_harness::ArkivClient<impl Provider>,
    number: u64,
) -> (B256, B256) {
    let header = client
        .provider()
        .get_block_by_number(number.into())
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("block {number}"))
        .header;
    (header.hash, header.state_root)
}

/// A copy of the fixture in a new directory, prefilled and finalized: its
/// `genesis.json` carries block 0's root, its `golemdb` is block 0's store.
/// `funded` are added to the copy's `alloc`, so they can send transactions;
/// with any, block 0 is no longer `expected.json`'s.
fn prefilled(funded: &[Address]) -> tempfile::TempDir {
    prefilled_with(funded, |_| {})
}

/// [`prefilled`], with the copy changed by `edit` before the prefill.
fn prefilled_with(funded: &[Address], edit: impl FnOnce(&Path)) -> tempfile::TempDir {
    let work = fixture_copy();
    if !funded.is_empty() {
        edit_json(&work.path().join("genesis.json"), |genesis| {
            for address in funded {
                genesis["alloc"][address.to_string()] =
                    json!({ "balance": "0x3635c9adc5dea00000" });
            }
        });
    }
    edit(work.path());
    prefill(work.path(), &[]);
    prefill(work.path(), &["--finalize"]);
    work
}

/// The fixture's block 0 root and hash, from `expected.json`.
fn expected() -> (B256, B256) {
    let expected: Value =
        serde_json::from_str(&std::fs::read_to_string(fixture().join("expected.json")).unwrap())
            .unwrap();
    let field = |name: &str| expected[name].as_str().unwrap().parse().unwrap();
    (field("root"), field("blockZeroHash"))
}

/// The entity at `key` (a byte, repeated), as `arkiv_getEntity` returns it.
async fn entity(client: &arkiv_harness::ArkivClient<impl Provider>, key: u8) -> Value {
    client.get_entity(B256::repeat_byte(key)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_starts_on_the_prefilled_fixture() {
    let work = prefilled(&[]);
    let dir = work.path();

    // Block 0 is the fixture's, wherever it is built.
    let (root, hash) = expected();
    let genesis: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("genesis.json")).unwrap()).unwrap();
    assert_eq!(
        genesis["config"]["arkiv"]["prefilledBlockZeroStateRoot"].as_str(),
        Some(root.to_string().as_str())
    );

    // The node starts on the store under the finalized genesis file, and the
    // chain moves on from it.
    let mut node = NodeBuilder::new(BIN)
        .chain(dir.join("genesis.json"))
        .golemdb_path(dir.join("golemdb"))
        .spawn();
    let client = connect_reader(&node.http_url());
    node.wait_ready(&client, READY).await;
    let block_zero = client
        .provider()
        .get_block_by_number(0.into())
        .await
        .unwrap()
        .expect("block 0");
    assert_eq!(block_zero.header.hash, hash);
    assert_eq!(block_zero.header.state_root, root);
    client.wait_for_block(2, READY).await;

    // Every prefilled entity is there, created at block 0.
    assert_eq!(client.entity_count(None, None).await, 6);
    for key in [0xa1, 0xa2, 0xa3, 0xb1, 0xb2, 0xb3] {
        let entity = entity(&client, key).await;
        assert_eq!(hex_quantity(&entity["createdAt"]), 0, "{key:#x}: {entity}");
    }
    // Created by Alice, owned by Bob: the prefill's transfer.
    let transferred = entity(&client, 0xa2).await;
    assert_eq!(
        transferred["creator"]
            .as_str()
            .map(str::to_lowercase)
            .as_deref(),
        Some(ALICE)
    );
    assert_eq!(
        transferred["owner"]
            .as_str()
            .map(str::to_lowercase)
            .as_deref(),
        Some(BOB)
    );
    // An expiry far past max_lifetime, kept as the archive gave it.
    assert_eq!(
        hex_quantity(&entity(&client, 0xb1).await["expiresAt"]),
        1_000_000_000
    );
    // And queryable by attribute, as any entity is.
    assert_eq!(
        client.entity_count(Some("kind = str('note')"), None).await,
        3
    );
}

/// The runbook's join: a second node starts from a copy of the store taken
/// right after the finalize, while the first is already past block 0. It
/// peers with the first, follows it (reth's RPC consensus stands in for a
/// consensus client), and ends up on the same chain with the prefilled
/// entities and the one created after block 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_joins_from_a_copy_of_the_block_zero_store() {
    let signer: PrivateKeySigner = DEV_KEY_0.parse().unwrap();
    let work = prefilled(&[signer.address()]);
    let dir = work.path();
    let joiner_store = dir.join("golemdb-block0");
    std::fs::create_dir_all(&joiner_store).unwrap();
    copy(&dir.join("golemdb"), &joiner_store);

    let mut first = NodeBuilder::new(BIN)
        .chain(dir.join("genesis.json"))
        .golemdb_path(dir.join("golemdb"))
        .http_api("eth,net,admin")
        .spawn();
    let first_client = connect(&first.http_url(), signer);
    first.wait_ready(&first_client, READY).await;

    // An entity created after block 0, then five more blocks, all before the
    // joiner starts.
    let payload = Attribute::from_value(
        Ident32::encode("payload").unwrap(),
        &AttributeValue::Bytes(b"after block 0".to_vec()),
        false,
    )
    .unwrap();
    let receipt = first_client
        .execute(vec![Operation::create(0, 0, 100_000, 0, vec![payload])])
        .await;
    let created = receipt
        .inner
        .logs()
        .iter()
        .filter(|log| log.inner.address == ARKIV_ADDRESS)
        .find_map(|log| IEntityRegistry::EntityCreated::decode_log(&log.inner).ok())
        .expect("an EntityCreated log")
        .entityKey;
    let created_in = receipt.block_number.expect("a mined receipt");
    first_client.wait_for_block(created_in + 5, READY).await;
    let info: Value = first_client
        .provider()
        .raw_request("admin_nodeInfo".into(), serde_json::json!([]))
        .await
        .unwrap();
    let enode = info["enode"].as_str().expect("an enode").to_owned();

    let mut joiner = NodeBuilder::new(BIN)
        .dev(false)
        .chain(dir.join("genesis.json"))
        .golemdb_path(&joiner_store)
        .arg("--trusted-peers")
        .arg(enode)
        .arg("--debug.rpc-consensus-url")
        .arg(first.http_url())
        .spawn();
    let joiner_client = connect_reader(&joiner.http_url());
    joiner.wait_ready(&joiner_client, READY).await;
    let target = first_client.block_number().await + 3;
    joiner_client.wait_for_block(target, READY).await;

    // The same chain: block 0, the block with the create, and every block the
    // joiner followed.
    for number in [0, 1, created_in, target] {
        assert_eq!(
            block_hash(&joiner_client, number).await,
            block_hash(&first_client, number).await,
            "block {number}"
        );
    }
    let peers: String = joiner_client
        .provider()
        .raw_request("net_peerCount".into(), serde_json::json!([]))
        .await
        .unwrap();
    assert_ne!(peers, "0x0", "the joiner peers with the first node");

    // The prefilled entities and the later one, served by the joiner as the
    // first node serves them.
    assert_eq!(joiner_client.entity_count(None, None).await, 7);
    let entity = entity(&joiner_client, 0xb1).await;
    assert_eq!(hex_quantity(&entity["createdAt"]), 0, "{entity}");
    let later = joiner_client.get_entity(created).await;
    assert_eq!(hex_quantity(&later["createdAt"]), created_in, "{later}");
    assert_eq!(later, first_client.get_entity(created).await);
}

/// The expiry block of the short-lived entity
/// [`a_block_zero_entity_expires_alike_on_a_producer_and_a_follower`] adds.
const SHORT_EXPIRY: u64 = 6;

/// A block 0 entity on a producer and a follower: until its expiry block every
/// read on both returns it and its writes work; from then on every read hides
/// it though both still store it, and every write from anyone, a mined delete
/// included, reverts with `EntityNotFound`. A follower restarted across that
/// block agrees on every block's hash and root.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_zero_entity_expires_alike_on_a_producer_and_a_follower() {
    use alloy_sol_types::SolError;

    let signer: PrivateKeySigner = DEV_KEY_0.parse().unwrap();
    let owner = signer.address();
    let stranger = Address::repeat_byte(0xcd);
    let key = B256::repeat_byte(0xc1);
    let work = prefilled_with(&[owner], |dir| {
        let part = dir.join("A0/entities-0001.jsonl");
        let mut lines = std::fs::read_to_string(&part).unwrap();
        let entity = json!({
            "$key": format!("{key:#x}"),
            "$creator": format!("{owner:#x}"),
            "$owner": format!("{owner:#x}"),
            "$expiresAt": SHORT_EXPIRY,
            "kind": "str:expiring",
        });
        lines.push_str(&format!("{entity}\n"));
        std::fs::write(&part, lines).unwrap();
    });
    let dir = work.path();
    let follower_store = dir.join("golemdb-block0");
    std::fs::create_dir_all(&follower_store).unwrap();
    copy(&dir.join("golemdb"), &follower_store);

    // The producer mines a block for each transaction, so the test decides
    // where the chain stands.
    let mut producer = NodeBuilder::new(BIN)
        .chain(dir.join("genesis.json"))
        .golemdb_path(dir.join("golemdb"))
        .http_api("eth,net,admin")
        .mine_on_transaction()
        .spawn();
    let producer_client = connect(&producer.http_url(), signer);
    producer.wait_ready(&producer_client, READY).await;
    // Reads both nodes alike, through the same kind of client.
    let producer_reader = connect_reader(&producer.http_url());
    let info: Value = producer_client
        .provider()
        .raw_request("admin_nodeInfo".into(), json!([]))
        .await
        .unwrap();
    let enode = info["enode"].as_str().expect("an enode").to_owned();
    let mut follower = NodeBuilder::new(BIN)
        .dev(false)
        .chain(dir.join("genesis.json"))
        .golemdb_path(&follower_store)
        .arg("--trusted-peers")
        .arg(enode)
        .arg("--debug.rpc-consensus-url")
        .arg(producer.http_url())
        .spawn();
    let follower_client = connect_reader(&follower.http_url());
    follower.wait_ready(&follower_client, READY).await;
    let nodes = [
        ("producer", &producer_reader),
        ("follower", &follower_client),
    ];

    let payload = Attribute::from_value(
        Ident32::encode("payload").unwrap(),
        &AttributeValue::Bytes(b"late".to_vec()),
        false,
    )
    .unwrap();
    let writes = [
        Operation::patch(key, vec![payload]),
        Operation::extend_expiry(key, SHORT_EXPIRY + 100, 0),
        Operation::transfer_ownership(key, stranger),
        Operation::delete(key),
    ];
    let not_found = Bytes::from(IEntityRegistry::EntityNotFound { entityKey: key }.abi_encode());
    let query = format!("$key = key({key:#x})");
    let kind = Ident32::encode("kind").unwrap().into_word();
    // What one node's reads answer: whether getEntity returns it, how many
    // entities the query and the count find, and the two views.
    let reads = async |client: &ArkivClient<_>| {
        let registry = IEntityRegistry::new(ARKIV_ADDRESS, client.provider());
        let names = registry.customAttributeNames(key);
        let type_id = registry.attributeTypeId(key, kind);
        (
            !client.get_entity(key).await.is_null(),
            result_keys(&client.query(&query, 100, None).await).len(),
            client.entity_count(Some(&query), None).await,
            names.call().await.expect("customAttributeNames"),
            type_id.call().await.expect("attributeTypeId"),
        )
    };
    // `kind` is an indexed str: type 8, with the indexed bit 7 set.
    let live = (true, 1, 1, vec![kind], 0x88);
    let hidden = (false, 0, 0, Vec::new(), 0);
    // Each create mines one block.
    let mine = || producer_client.execute(vec![Operation::create(0, 0, 100_000, 0, vec![])]);

    // The block before the expiry block, on both nodes.
    while producer_client.block_number().await < SHORT_EXPIRY - 1 {
        mine().await;
    }
    follower_client
        .wait_for_block(SHORT_EXPIRY - 1, READY)
        .await;
    for (node, client) in nodes {
        assert_eq!(reads(client).await, live, "{node} serves it");
        for op in &writes {
            let simulated = client
                .simulate_execute("eth_call", vec![op.clone()], owner, None)
                .await;
            if let Err(error) = simulated {
                panic!("{node}: a live entity's write reverted: {error}");
            }
        }
    }

    // The follower is down while the producer mines the expiry block, with a
    // delete of the entity that reverts, and one block more.
    follower.terminate();
    assert!(
        !producer_client
            .try_execute(vec![Operation::delete(key)])
            .await,
        "a delete in the expiry block reverts"
    );
    assert_eq!(producer_client.block_number().await, SHORT_EXPIRY);
    // Today's purge does not remove block 0 entities, so that delete met the
    // stored record, not a purged one, and the reads hide a stored record here.
    assert!(producer_reader.debug_entity_exists(key).await);
    assert_eq!(
        reads(&producer_reader).await,
        hidden,
        "the producer hides it in the expiry block"
    );
    mine().await;
    follower.restart();
    follower.wait_ready(&follower_client, READY).await;
    follower_client
        .wait_for_block(SHORT_EXPIRY + 1, READY)
        .await;

    for number in [SHORT_EXPIRY - 1, SHORT_EXPIRY, SHORT_EXPIRY + 1] {
        assert_eq!(
            block_hash_and_root(&follower_client, number).await,
            block_hash_and_root(&producer_reader, number).await,
            "block {number}"
        );
    }
    for (node, client) in nodes {
        assert_eq!(reads(client).await, hidden, "{node} hides it");
        assert!(client.debug_entity_exists(key).await, "{node} stores it");
        for op in &writes {
            for from in [owner, stranger] {
                let reverted = client
                    .simulate_execute("eth_call", vec![op.clone()], from, None)
                    .await
                    .expect_err("a write to an expired entity reverts");
                assert_eq!(reverted, not_found, "{node}, from {from}");
            }
        }
    }
}

/// Each store an operator can wrongly start a node on is refused with the
/// message the runbook's "When the node refuses to start" table quotes,
/// before the node runs anything. (A store made with other GolemDB settings is
/// in `e2e.rs`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_refuses_a_store_that_does_not_fit_its_genesis_file() {
    let work = prefilled(&[]);
    let dir = work.path();
    let finalized = dir.join("genesis.json");
    let store = dir.join("golemdb");
    // The genesis file as it was before `--finalize`: the fixture's.
    let before_finalize = fixture().join("genesis.json");

    let empty = dir.join("empty");
    std::fs::create_dir_all(&empty).unwrap();

    // The finalized file, with alloc edited after the prefill.
    let edited = dir.join("edited.json");
    std::fs::copy(&finalized, &edited).unwrap();
    edit_json(&edited, |genesis| {
        genesis["alloc"][BOB]["balance"] = json!("0x1");
    });

    // A prefill a bad archive stopped after the first archive.
    let stopped = fixture_copy();
    break_second_archive(stopped.path());
    let chain = stopped.path().join("genesis.json");
    try_prefill(&chain, stopped.path(), &[]).expect_err("the bad archive is refused");

    // Every archive in, `--finalize` not run.
    let unfinalized = fixture_copy();
    prefill(unfinalized.path(), &[]);

    // Finalized from another archive set: one attribute in the second archive.
    let other = fixture_copy();
    let part = other.path().join("A1/entities-0001.jsonl");
    let changed = std::fs::read_to_string(&part)
        .unwrap()
        .replace("str:long-lived", "str:other");
    std::fs::write(&part, changed).unwrap();
    prefill(other.path(), &[]);
    prefill(other.path(), &["--finalize"]);

    // The store of a chain that was not prefilled: a node ran on the genesis
    // file without the field.
    let plain = dir.join("plain");
    let mut node = NodeBuilder::new(BIN)
        .chain(&before_finalize)
        .golemdb_path(&plain)
        .spawn();
    node.wait_ready(&connect_reader(&node.http_url()), READY)
        .await;
    node.terminate();

    let cases = [
        (
            &finalized,
            &empty,
            "the Arkiv store is empty. Run `arkiv-reth prefill` into this store first",
        ),
        (
            &finalized,
            &stopped.path().join("golemdb"),
            "the Arkiv store holds an unfinished prefill: 1 of 2 archives are in",
        ),
        (
            &finalized,
            &unfinalized.path().join("golemdb"),
            "the Arkiv store holds a finished prefill whose block 0 is not finalized yet",
        ),
        (
            &edited,
            &store,
            "the genesis file changed after the prefill",
        ),
        (
            &before_finalize,
            &store,
            "the Arkiv store was prefilled, but the genesis file has no \
             config.arkiv.prefilledBlockZeroStateRoot",
        ),
        (
            &finalized,
            &other.path().join("golemdb"),
            "the Arkiv store's prefill was finalized as another block 0 than this genesis file's",
        ),
        (&finalized, &plain, "the Arkiv store holds another chain"),
    ];
    for (chain, store, message) in cases {
        let log = refusal(chain, store).await;
        assert!(
            log.contains(message),
            "{} on {}: expected {message:?} in\n{log}",
            chain.display(),
            store.display()
        );
    }

    // None of them was written to: the right pair still starts.
    let mut node = NodeBuilder::new(BIN)
        .chain(&finalized)
        .golemdb_path(&store)
        .spawn();
    let client = connect_reader(&node.http_url());
    node.wait_ready(&client, READY).await;
    assert_eq!(block_hash(&client, 0).await, expected().1);
}

/// Lower the genesis file's `min_retention` to [`RETENTION_WINDOW`].
fn lower_min_retention(chain: &Path) {
    edit_json(chain, |genesis| {
        genesis["config"]["arkiv"]["golemdb"]["min_retention"] = json!(RETENTION_WINDOW);
    });
}

/// Run a node, which prunes by default, until block 0's state is pruned, then
/// restart it. It keeps its blocks, and runs on once the restart block leaves
/// the window too: reth needs its safe and finalized blocks for that.
async fn restart_after_block_zero_is_pruned(chain: &Path, store: &Path) {
    let mut node = NodeBuilder::new(BIN)
        .chain(chain)
        .golemdb_path(store)
        .spawn();
    let client = connect_reader(&node.http_url());
    node.wait_ready(&client, READY).await;
    client.wait_for_block(2 * RETENTION_WINDOW, READY).await;
    let pruned = client
        .provider()
        .get_balance(Address::ZERO)
        .number(0)
        .await
        .expect_err("block 0's state is pruned");
    assert!(pruned.to_string().contains("no state found"), "{pruned}");
    let pruned = client
        .provider()
        .raw_request::<_, Value>("arkiv_getEntity".into(), (B256::repeat_byte(0xa1), 0u64))
        .await
        .expect_err("block 0's entities are pruned")
        .to_string();
    assert!(
        pruned.contains("-32006") && pruned.contains("not retained"),
        "{pruned}"
    );

    node.terminate();
    node.restart();
    node.wait_ready(&client, READY).await;
    let block = client.provider().get_block_by_number(1.into()).await;
    assert!(block.unwrap().is_some(), "block 1 is kept");
    let resumed = client.block_number().await;
    assert!(resumed > RETENTION_WINDOW, "resumed at block {resumed}");
    client
        .wait_for_block(resumed + 2 * RETENTION_WINDOW, READY)
        .await;
}

/// A node restarts once block 0 is pruned, and its store still refuses another
/// chain, even one with the same block 0 state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_restarts_after_pruning_block_zero() {
    let work = fixture_copy();
    let chain = work.path().join("genesis.json");
    let store = work.path().join("golemdb");
    lower_min_retention(&chain);
    restart_after_block_zero_is_pruned(&chain, &store).await;

    let other = work.path().join("other.json");
    std::fs::copy(&chain, &other).unwrap();
    edit_json(&other, |genesis| genesis["timestamp"] = json!("0x1"));
    let log = refusal(&other, &store).await;
    assert!(log.contains("the Arkiv store holds another chain"), "{log}");
}

/// The same on a prefilled store, where block 0 follows the prefill's commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_restarts_on_a_prefilled_store_after_pruning_block_zero() {
    let work = prefilled_with(&[], |dir| lower_min_retention(&dir.join("genesis.json")));
    let dir = work.path();
    restart_after_block_zero_is_pruned(&dir.join("genesis.json"), &dir.join("golemdb")).await;
}

/// A block older than `ARKIV_STORE_TX_HISTORY` keeps is refused as pruned,
/// and so are its receipts and logs. So is its header, though the store has
/// it: reth reads the whole block to serve one. The Engine API answers `null`
/// for it instead, and still returns the other blocks of the request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_with_pruned_transactions_is_refused_as_pruned() {
    let signer: PrivateKeySigner = DEV_KEY_0.parse().unwrap();
    let work = prefilled_with(&[signer.address()], |dir| {
        lower_min_retention(&dir.join("genesis.json"));
    });
    let mut node = NodeBuilder::new(BIN)
        .chain(work.path().join("genesis.json"))
        .golemdb_path(work.path().join("golemdb"))
        .env("ARKIV_STORE_TX_HISTORY", RETENTION_WINDOW.to_string())
        // Slow enough that the recent block is still kept after the restart.
        .block_time("1s")
        .spawn();
    let client = connect(&node.http_url(), signer);
    node.wait_ready(&client, READY).await;
    let create = || client.execute(vec![Operation::create(0, 0, 100_000, 0, vec![])]);
    let old = create().await;
    let block = old.block_number.expect("a mined receipt");
    client
        .wait_for_block(block + 2 * RETENTION_WINDOW, READY)
        .await;
    let recent = create().await;

    // reth caches recent blocks, so read them from a fresh process.
    node.terminate();
    node.restart();
    node.wait_ready(&client, READY).await;
    let provider = client.provider();
    let kept = provider
        .get_transaction_receipt(recent.transaction_hash)
        .await;
    assert!(kept.unwrap().is_some(), "a recent receipt is kept");

    let count = recent.block_number.expect("a mined receipt") - block + 1;
    let hashes = json!([[old.block_hash, recent.block_hash]]);
    let range = json!([format!("{block:#x}"), format!("{count:#x}")]);
    for (method, params) in [
        ("engine_getPayloadBodiesByHashV1", hashes),
        ("engine_getPayloadBodiesByRangeV1", range),
    ] {
        let reply = node.engine(method, params);
        let bodies = reply.as_array().expect("a list of bodies");
        assert!(bodies[0].is_null(), "{method}: the old block is pruned");
        let last = &bodies[bodies.len() - 1];
        assert!(last["transactions"].is_array(), "{method}: {last}");
    }

    let number = [format!("{block:#x}")];
    let logs = Filter::new().select(block);
    let reads = [
        provider
            .raw_request::<_, Value>("eth_getHeaderByNumber".into(), number)
            .await
            .map(drop),
        provider.get_block_by_number(block.into()).await.map(drop),
        provider.get_block_receipts(block.into()).await.map(drop),
        provider.get_logs(&logs).await.map(drop),
    ];
    for read in reads {
        let error = read.expect_err("the block is pruned").to_string();
        assert!(error.contains("pruned history unavailable"), "{error}");
    }
    // By hash, nothing tells a pruned transaction from an unknown one.
    let transaction = provider.get_transaction_by_hash(old.transaction_hash).await;
    assert!(transaction.unwrap().is_none());
    let receipt = provider.get_transaction_receipt(old.transaction_hash).await;
    assert!(receipt.unwrap().is_none());
}

/// A prefill stopped by a bad archive resumes, once the archive is fixed,
/// after the archive already in, and reaches the fixture's block 0: the same
/// as a run that never stopped.
#[test]
fn a_prefill_stopped_by_a_bad_archive_resumes_to_the_same_block_zero() {
    let work = fixture_copy();
    let dir = work.path();
    let good = break_second_archive(dir);
    let chain = dir.join("genesis.json");
    let error = try_prefill(&chain, dir, &[]).expect_err("the bad archive is refused");
    // The first archive is in; the error names the bad line.
    assert!(error.contains("committed as commit 2"), "{error}");
    assert!(
        error.contains("A1/entities-0002.jsonl:2: not a JSON object"),
        "{error}"
    );

    std::fs::write(dir.join("A1/entities-0002.jsonl"), good).unwrap();
    let resumed = prefill(dir, &[]);
    assert_eq!(
        resumed.matches("committed as commit").count(),
        1,
        "only the second archive is written:\n{resumed}"
    );
    let finalized = prefill(dir, &["--finalize"]);
    let (root, hash) = expected();
    assert!(
        finalized.contains(&format!("state root {root}, hash {hash}")),
        "{finalized}"
    );
}

/// A finalize that commits block 0 but cannot write the genesis file names
/// the root, and so does running it again. Added to the file by hand, as the
/// runbook says, the root starts the node on the fixture's block 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finalize_that_cannot_write_the_genesis_file_is_finished_by_hand() {
    use std::os::unix::fs::PermissionsExt;

    let work = fixture_copy();
    let dir = work.path();
    prefill(dir, &[]);
    // The genesis file in a read-only directory: it cannot be replaced.
    let locked = dir.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::copy(dir.join("genesis.json"), locked.join("genesis.json")).unwrap();
    let mode = |mode| std::fs::Permissions::from_mode(mode);
    std::fs::set_permissions(&locked, mode(0o555)).unwrap();
    let chain = locked.join("genesis.json");
    let failed = try_prefill(&chain, dir, &["--finalize"]);
    let again = try_prefill(&chain, dir, &["--finalize"]);
    std::fs::set_permissions(&locked, mode(0o755)).unwrap();

    let (root, hash) = expected();
    let failed = failed.expect_err("the genesis file's directory is read-only (not root?)");
    assert!(
        failed.contains("block 0 is committed, but writing") && failed.contains(&root.to_string()),
        "{failed}"
    );
    let again = again.expect_err("block 0 is already committed");
    assert!(
        again.contains(&format!("block 0's root is {root}, its hash {hash}")),
        "{again}"
    );

    let by_hand = dir.join("genesis.json");
    edit_json(&by_hand, |genesis| {
        genesis["config"]["arkiv"]["prefilledBlockZeroStateRoot"] = json!(root.to_string());
    });
    let mut node = NodeBuilder::new(BIN)
        .chain(&by_hand)
        .golemdb_path(dir.join("golemdb"))
        .spawn();
    let client = connect_reader(&node.http_url());
    node.wait_ready(&client, READY).await;
    assert_eq!(block_hash(&client, 0).await, hash);
    assert_eq!(client.entity_count(None, None).await, 6);
}
