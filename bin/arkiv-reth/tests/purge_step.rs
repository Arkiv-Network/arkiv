//! Each time a node builds or checks a block, the purge step runs once, and the
//! block seals its Arkiv state, a block with no transactions included.
//!
//! An arkiv-reth producer does not build empty blocks today, because every block
//! opens with the purge transaction. So these tests are the consensus client of
//! nodes with no dev miner: they ask a node for a payload over the Engine API,
//! empty some payloads, and hand the same blocks to every node.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alloy_primitives::{Address, B256, Bloom, Bytes};
use alloy_provider::Provider;
use alloy_rpc_types_engine::{
    CancunPayloadFields, Claims, ExecutionPayload, ExecutionPayloadSidecar, ExecutionPayloadV3,
    JwtSecret, PraguePayloadFields,
};
use alloy_signer_local::PrivateKeySigner;
use arkiv_harness::{ArkivClient, DEV_KEY_0, Node, NodeBuilder, connect};
use reth::primitives::proofs;
use reth_ethereum::TransactionSigned;
use serde_json::{Value, json};

const READY: Duration = Duration::from_secs(120);

const STEP_LOGGED: &str = "purge step ran";
const SEAL_LOGGED: &str = "Arkiv state seal finished";

/// An empty block's state root is the one its node computes; refused, the
/// block names it. Any root but that one.
const WRONG_ROOT: B256 = B256::repeat_byte(0x11);

/// A node with no dev miner, so the test is the only thing driving its engine.
/// On GolemDB, whose empty seal differs from its parent's root, and logging its
/// purge steps and seals without colour codes, so a test can count them.
async fn spawn() -> (Node, ArkivClient<impl Provider + Clone>) {
    let mut node = NodeBuilder::new(env!("CARGO_BIN_EXE_arkiv-reth"))
        .dev(false)
        .chain(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../genesis/dev.json"))
        .golemdb_store()
        .arg("--log.stdout.filter")
        .arg("info,arkiv::purge=debug,arkiv::timing=debug")
        .arg("--color")
        .arg("never")
        .spawn();
    let signer: PrivateKeySigner = DEV_KEY_0.parse().expect("dev key");
    let client = connect(&node.http_url(), signer);
    node.wait_ready(&client, READY).await;
    (node, client)
}

/// One Engine API call, authenticated with the node's JWT secret. The whole
/// JSON-RPC reply, error included.
fn engine(node: &Node, method: &str, params: Value) -> Value {
    let secret = JwtSecret::from_file(&node.datadir().join("jwt.hex")).expect("jwt.hex");
    let iat = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time")
        .as_secs();
    let token = secret.encode(&Claims { iat, exp: None }).expect("jwt");
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", node.authrpc_port())).expect("authrpc");
    write!(
        stream,
        "POST / HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .expect("send");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("receive");
    let (_, reply) = raw.split_once("\r\n\r\n").expect("an HTTP body");
    serde_json::from_str(reply.trim()).expect("a JSON body")
}

/// The result of an Engine API call that must not fail.
fn result(node: &Node, method: &str, params: Value) -> Value {
    let reply = engine(node, method, params);
    assert!(reply.get("error").is_none(), "{method}: {reply}");
    reply["result"].clone()
}

/// The payload `node` builds on `parent`.
fn build(node: &Node, parent: B256, timestamp: u64) -> Value {
    let fcu = result(
        node,
        "engine_forkchoiceUpdatedV3",
        json!([
            {"headBlockHash": parent, "safeBlockHash": parent, "finalizedBlockHash": parent},
            {"timestamp": format!("0x{timestamp:x}"), "prevRandao": B256::ZERO,
             "suggestedFeeRecipient": Address::ZERO, "withdrawals": [],
             "parentBeaconBlockRoot": B256::ZERO},
        ]),
    );
    assert_eq!(fcu["payloadStatus"]["status"], "VALID", "{fcu}");
    result(node, "engine_getPayloadV5", json!([fcu["payloadId"]]))["executionPayload"].clone()
}

/// `payload` with no transactions, and the header fields that follow from them
/// set as for an empty block. Its state root and hash are still the full one's.
fn emptied(mut payload: Value) -> Value {
    payload["transactions"] = json!([]);
    payload["gasUsed"] = json!("0x0");
    // The root of an empty list, of receipts as of transactions.
    payload["receiptsRoot"] = json!(proofs::calculate_transaction_root::<TransactionSigned>(&[]));
    payload["logsBloom"] = json!(Bloom::ZERO);
    payload
}

/// Give `payload` the state root `root`, and the block hash that goes with it.
fn with_root(payload: &mut Value, root: B256) -> B256 {
    payload["stateRoot"] = json!(root);
    let v3: ExecutionPayloadV3 = serde_json::from_value(payload.clone()).expect("a V3 payload");
    let sidecar = ExecutionPayloadSidecar::v4(
        CancunPayloadFields {
            parent_beacon_block_root: B256::ZERO,
            versioned_hashes: vec![],
        },
        PraguePayloadFields::new(Vec::<Bytes>::new()),
    );
    let block = ExecutionPayload::V3(v3)
        .try_into_block_with_sidecar::<TransactionSigned>(&sidecar)
        .expect("payload into block");
    let hash = block.header.hash_slow();
    payload["blockHash"] = json!(hash);
    hash
}

/// Give the empty `payload` the state root `node` computes for it, and return
/// its hash. `node` must refuse it with a wrong root first, and name its own.
fn honest(node: &Node, payload: &mut Value) -> B256 {
    with_root(payload, WRONG_ROOT);
    let status = submit(node, payload);
    assert_eq!(
        status["status"], "INVALID",
        "an empty block with a wrong state root was accepted: {status}"
    );
    let error = status["validationError"]
        .as_str()
        .expect("a validation error");
    let root = error
        .split(|c: char| !c.is_ascii_hexdigit() && c != 'x')
        .filter(|word| word.starts_with("0x") && word.len() == 66)
        .map(|word| word.parse::<B256>().expect("a root"))
        .find(|root| *root != WRONG_ROOT)
        .unwrap_or_else(|| panic!("no state root in {error}"));
    with_root(payload, root)
}

fn submit(node: &Node, payload: &Value) -> Value {
    result(
        node,
        "engine_newPayloadV4",
        json!([payload, [], B256::ZERO, []]),
    )
}

/// Validate `payload` on `node` and make it the head.
fn give(node: &Node, payload: &Value, hash: B256) {
    let status = submit(node, payload);
    assert_eq!(status["status"], "VALID", "{status}");
    make_head(node, hash);
}

fn make_head(node: &Node, hash: B256) {
    let fcu = result(
        node,
        "engine_forkchoiceUpdatedV3",
        json!([{"headBlockHash": hash, "safeBlockHash": hash, "finalizedBlockHash": hash}, Value::Null]),
    );
    assert_eq!(fcu["payloadStatus"]["status"], "VALID", "{fcu}");
}

async fn hash_and_root(client: &ArkivClient<impl Provider>, number: u64) -> (B256, B256) {
    let header = client
        .provider()
        .get_block_by_number(number.into())
        .await
        .expect("eth_getBlockByNumber")
        .unwrap_or_else(|| panic!("block {number}"))
        .header;
    (header.hash, header.state_root)
}

fn log(node: &Node) -> String {
    std::fs::read_to_string(node.log_path()).expect("the node log")
}

/// How many lines of `log` carry `message` for block `height`.
fn count(log: &str, message: &str, height: u64) -> usize {
    let needle = format!("{message} height={height} ");
    log.lines().filter(|line| line.contains(&needle)).count()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time")
        .as_secs()
}

/// An empty block's state root is its own, not its parent's, and is checked
/// like any other block's: a wrong one is refused. With the right one the block
/// is saved, so the next block builds on it and reads at the tip answer.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_block_is_checked_and_saved() {
    let (node, client) = spawn().await;
    let (genesis, genesis_root) = hash_and_root(&client, 0).await;

    let mut payload = emptied(build(&node, genesis, now()));
    let hash = honest(&node, &mut payload);
    assert_ne!(
        payload["stateRoot"],
        json!(genesis_root),
        "the empty block kept its parent's state root"
    );
    give(&node, &payload, hash);

    let next = build(&node, hash, now() + 1);
    assert_eq!(
        next["parentHash"],
        json!(hash),
        "the next block builds on the empty one"
    );
    client
        .provider()
        .get_balance(Address::ZERO)
        .await
        .expect("a read at the tip answers");
    assert!(
        count(&log(&node), STEP_LOGGED, 1) >= 1,
        "no purge step ran in the empty block"
    );
}

/// Two nodes handed the same blocks, every other one empty, agree on every
/// block's hash and state root, also when one of them stops and restarts
/// across an empty block. That node only validates, so it runs the purge step
/// exactly once per block.
#[tokio::test(flavor = "multi_thread")]
async fn two_nodes_agree_on_every_block_also_across_a_restart() {
    const BLOCKS: u64 = 6;
    // The follower misses blocks 3 and 4, the second of them empty.
    const STOP_AFTER: u64 = 2;
    const RESTART_AFTER: u64 = 4;

    let (producer, producer_client) = spawn().await;
    let (mut follower, follower_client) = spawn().await;
    let (mut parent, _) = hash_and_root(&producer_client, 0).await;
    assert_eq!(hash_and_root(&follower_client, 0).await.0, parent);

    let mut timestamp = now();
    let mut follower_log = String::new();
    let mut missed = Vec::new();
    for number in 1..=BLOCKS {
        timestamp += 1;
        let mut payload = build(&producer, parent, timestamp);
        let hash = if number % 2 == 0 {
            payload = emptied(payload);
            honest(&producer, &mut payload)
        } else {
            serde_json::from_value(payload["blockHash"].clone()).expect("a block hash")
        };
        give(&producer, &payload, hash);
        if follower.is_running() {
            give(&follower, &payload, hash);
        } else {
            missed.push((payload, hash));
        }
        if number == STOP_AFTER {
            // Stopped once the empty block is saved: a read at the tip waits
            // for the head's commit. A node stopped before that restarts a
            // block behind, empty or not, and is sent that block again.
            follower_client
                .provider()
                .get_balance(Address::ZERO)
                .await
                .expect("a read at the tip");
            // A restart starts a new log.
            follower_log += &log(&follower);
            follower.terminate();
        }
        if number == RESTART_AFTER {
            follower.restart();
            follower.wait_ready(&follower_client, READY).await;
            // As a consensus client does: first the head the node had, then the
            // blocks it missed.
            let (head, _) = hash_and_root(&follower_client, STOP_AFTER).await;
            make_head(&follower, head);
            for (payload, hash) in missed.drain(..) {
                give(&follower, &payload, hash);
            }
        }
        parent = hash;
    }
    follower_log += &log(&follower);

    for number in 0..=BLOCKS {
        assert_eq!(
            hash_and_root(&follower_client, number).await,
            hash_and_root(&producer_client, number).await,
            "block {number}"
        );
    }
    let producer_log = log(&producer);
    for number in 1..=BLOCKS {
        assert!(
            count(&producer_log, STEP_LOGGED, number) >= 1,
            "the producer ran no purge step in block {number}"
        );
        assert_eq!(
            count(&follower_log, STEP_LOGGED, number),
            1,
            "the follower's purge steps in block {number}"
        );
        assert_eq!(
            count(&follower_log, SEAL_LOGGED, number),
            1,
            "the follower's seals of block {number}"
        );
    }
}
