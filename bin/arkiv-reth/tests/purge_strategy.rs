//! A purge strategy set in the genesis file, on a producer and a follower,
//! while the old purge transaction still runs in the same blocks.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use alloy_network::TransactionBuilder;
use alloy_primitives::{Address, B256, U256};
use alloy_provider::Provider;
use alloy_rpc_types::TransactionRequest;
use alloy_signer_local::PrivateKeySigner;
use arkiv_bindings::{MAX_PURGE_KEYS, Operation};
use arkiv_harness::{
    ArkivClient, DEV_CHAIN_ID, DEV_KEY_0, EntityCreationNonce, Node, NodeBuilder, connect,
    connect_reader, derive_entity_address, hex_quantity,
};
use serde_json::{Value, json};

const READY: Duration = Duration::from_secs(120);

/// How many entities, each with no indexed attribute, one block's purge step
/// may remove.
const STEP_ENTITIES: u64 = 4;

/// Entities sharing one expiry block: more than the old purge takes in a block,
/// so the step finds more expired entities than its budget covers.
const ENTITY_COUNT: u64 = 2 * MAX_PURGE_KEYS as u64;

/// The entities' lifetime, in blocks.
const LIFETIME: u64 = 8;

/// The dev chain with a purge strategy on, written into `dir`. Its budget
/// covers [`STEP_ENTITIES`]: the dev chain charges next to nothing for a
/// deletion, so its price is raised until one more does not fit.
fn genesis_with_purge(dir: &Path) -> PathBuf {
    let dev = concat!(env!("CARGO_MANIFEST_DIR"), "/../../genesis/dev.json");
    let mut genesis: Value =
        serde_json::from_str(&std::fs::read_to_string(dev).expect("read the dev genesis"))
            .expect("parse the dev genesis");
    let gas_limit = hex_quantity(&genesis["gasLimit"]);
    let arkiv = &mut genesis["config"]["arkiv"];
    arkiv["purge"] = json!({ "strategy": "expiry_order", "max_block_gas_percent": 1 });
    arkiv["golemdb"]["metering"]["weights"]["write.record.delete"] =
        json!(gas_limit / 100 / (STEP_ENTITIES + 1));
    let path = dir.join("genesis.json");
    std::fs::write(&path, genesis.to_string()).expect("write the genesis");
    path
}

/// A node on `genesis`, on GolemDB, logging without colour codes so a test can
/// read its purge steps.
fn node(genesis: &Path) -> NodeBuilder {
    NodeBuilder::new(env!("CARGO_BIN_EXE_arkiv-reth"))
        .chain(genesis)
        .arg("--log.stdout.filter")
        .arg("info")
        .arg("--color")
        .arg("never")
}

/// Mine one block on a node that mines a block per transaction, and return
/// its number.
async fn mine_block(client: &ArkivClient<impl Provider>) -> u64 {
    let transfer = TransactionRequest::default()
        .with_to(Address::repeat_byte(0xee))
        .with_value(U256::from(1));
    client
        .provider()
        .send_transaction(transfer)
        .await
        .expect("the pool accepts the transfer")
        .get_receipt()
        .await
        .expect("mined")
        .block_number
        .expect("mined")
}

/// Which of `keys` the node still stores at its newest block, expired or not.
async fn stored(client: &ArkivClient<impl Provider>, keys: &[B256]) -> Vec<B256> {
    let mut left = Vec::new();
    for key in keys {
        if client.debug_entity_exists(*key).await {
            left.push(*key);
        }
    }
    left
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

/// For each line `log` holds of block `height`'s saved purge: how many entities
/// the step removed, and how many expired entities are left.
fn purge_lines(log: &str, height: u64) -> Vec<(u64, u64)> {
    let saved = format!("block saved with its purge height={height} ");
    log.lines()
        .filter(|line| line.contains(&saved))
        .map(|line| {
            let field = |name: &str| -> u64 {
                line.split(' ')
                    .find_map(|field| field.strip_prefix(name))
                    .unwrap_or_else(|| panic!("no {name} in {line}"))
                    .parse()
                    .expect("a count")
            };
            (field("removed="), field("expired_left="))
        })
        .collect()
}

/// `node`'s purge line for each block from `first` to `last`. Waits for the
/// last: blocks are saved in order, each possibly after the next is built.
async fn purges(node: &Node, first: u64, last: u64) -> Vec<(u64, u64)> {
    let started = Instant::now();
    while purge_lines(&log(node), last).is_empty() {
        assert!(started.elapsed() < READY, "block {last} is not saved");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let log = log(node);
    (first..=last)
        .map(|height| {
            let lines = purge_lines(&log, height);
            assert_eq!(lines.len(), 1, "block {height}'s purge, logged once");
            lines[0]
        })
        .collect()
}

/// What one block removed, read from the chain.
#[derive(Debug)]
struct Removed {
    /// Entities the purge step removed.
    by_step: u64,
    /// Entities the purge transaction removed.
    by_transaction: u64,
    /// Expired entities still stored after the block.
    left: u64,
}

/// With a purge strategy on, a producer and a follower agree on every block,
/// also across a follower restart, until no expired entity is left. In the
/// expiry block the step removes exactly what its budget covers, in some
/// block both purges remove entities, and the producer's log matches the chain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_and_a_follower_purge_alike_with_a_strategy_on() {
    let dir = tempfile::tempdir().expect("a test directory");
    let genesis = genesis_with_purge(dir.path());
    let signer: PrivateKeySigner = DEV_KEY_0.parse().expect("dev key");
    let caller = signer.address();
    let mut producer = node(&genesis)
        .http_api("eth,net,admin")
        .mine_on_transaction()
        .spawn();
    let client = connect(&producer.http_url(), signer);
    producer.wait_ready(&client, READY).await;
    let info: Value = client
        .provider()
        .raw_request("admin_nodeInfo".into(), json!([]))
        .await
        .expect("admin_nodeInfo");
    let enode = info["enode"].as_str().expect("an enode").to_owned();
    let mut follower = node(&genesis)
        .dev(false)
        .arg("--trusted-peers")
        .arg(enode)
        .arg("--debug.rpc-consensus-url")
        .arg(producer.http_url())
        .spawn();
    let follower_client = connect_reader(&follower.http_url());
    follower.wait_ready(&follower_client, READY).await;

    client
        .execute(
            (0..ENTITY_COUNT)
                .map(|_| Operation::create(0, 0, LIFETIME, 0, vec![]))
                .collect(),
        )
        .await;
    let keys: Vec<B256> = (0..ENTITY_COUNT)
        .map(|nonce| {
            B256::from(derive_entity_address(
                DEV_CHAIN_ID,
                &caller.into_array(),
                EntityCreationNonce::new(nonce),
                0,
            ))
        })
        .collect();
    let expires_at = hex_quantity(&client.get_entity(keys[0]).await["expiresAt"]);
    while client.block_number().await < expires_at - 1 {
        mine_block(&client).await;
    }
    let producer_reader = connect_reader(&producer.http_url());
    let last = expires_at + ENTITY_COUNT.div_ceil(STEP_ENTITIES) - 1;
    let mut left = stored(&producer_reader, &keys).await;
    assert_eq!(left, keys, "the entities stored before the expiry block");
    let mut removed = Vec::new();
    for number in expires_at..=last {
        assert_eq!(mine_block(&client).await, number);
        let named = client.purged_in_block(number).await;
        let after = stored(&producer_reader, &keys).await;
        // The purge transaction runs first, so the named entities that are gone
        // are its own. The step removed the rest.
        let gone: Vec<&B256> = left.iter().filter(|key| !after.contains(key)).collect();
        let by_transaction = gone.iter().filter(|key| named.contains(key)).count();
        removed.push(Removed {
            by_step: (gone.len() - by_transaction) as u64,
            by_transaction: by_transaction as u64,
            left: after.len() as u64,
        });
        left = after;
        if number == expires_at {
            follower_client.wait_for_block(expires_at, READY).await;
            assert_eq!(
                stored(&follower_client, &keys).await,
                left,
                "the entities left after the expiry block"
            );
            follower.terminate();
        }
    }
    follower.restart();
    follower.wait_ready(&follower_client, READY).await;
    follower_client.wait_for_block(last, READY).await;

    for (name, reader) in [
        ("producer", &producer_reader),
        ("follower", &follower_client),
    ] {
        let left = stored(reader, &keys).await;
        assert!(
            left.is_empty(),
            "{name} still stores expired entities after block {last}: {left:?}"
        );
    }
    for number in 0..=last {
        assert_eq!(
            hash_and_root(&producer_reader, number).await,
            hash_and_root(&follower_client, number).await,
            "block {number}"
        );
    }
    assert_eq!(
        removed[0].by_step, STEP_ENTITIES,
        "the step in the expiry block"
    );
    assert!(
        removed
            .iter()
            .any(|block| block.by_step > 0 && block.by_transaction > 0),
        "no block where both purges removed entities, from block {expires_at}: {removed:?}"
    );
    // The producer's log has to say the same. A saved block takes its line by
    // state root, and each block's transfer makes its build's root unique.
    assert_eq!(
        purges(&producer, expires_at, last).await,
        removed
            .iter()
            .map(|block| (block.by_step, block.left))
            .collect::<Vec<_>>(),
        "the producer's purge lines, (removed, expired_left) from block {expires_at}"
    );
}
