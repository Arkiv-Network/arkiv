mod engine;
mod rpc;
mod settlement;

use alloy_consensus::{SignableTransaction, TxEnvelope};
use alloy_eips::eip2718::Encodable2718;
use alloy_network::TxSignerSync;
use alloy_primitives::{Address, B256, U64};
use alloy_signer_local::PrivateKeySigner;
use arkiv_bindings::protocol::{EezAction, EezCall, EezFunding, EezRefill};
use clap::{Parser, Subcommand};
use core::num::NonZeroU128;
use engine::{Candidate, Forkchoice, Header, header};
use eyre::{Result, ensure};
use rpc::Rpc;
use serde::Deserialize;
use serde_json::{Value, json};
use settlement::{Settlement, delivery};
use std::{fs, path::PathBuf};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Build and import an ordinary Arkiv block to seed the test record.
    Seed {
        #[arg(long)]
        timestamp: u64,
        #[arg(long)]
        output: PathBuf,
    },
    /// Replay the test genesis-to-seed block on a fresh node.
    ImportSeed {
        #[arg(long)]
        candidate: PathBuf,
    },
    /// Simulate one authorized write on a builder with a disposable Arkiv data directory.
    Prepare {
        #[arg(long)]
        timestamp: u64,
        #[arg(long)]
        key: B256,
        #[arg(long)]
        nonce: u64,
        #[arg(long, action = clap::ArgAction::Set)]
        flag: Option<bool>,
        #[arg(long, requires = "seller", conflicts_with = "flag")]
        buyer: Option<Address>,
        #[arg(long, requires = "buyer")]
        seller: Option<Address>,
        #[arg(long, default_value_t)]
        fee_cap: u128,
        #[arg(long)]
        refill_amount: Option<NonZeroU128>,
        #[arg(long)]
        output: PathBuf,
    },
    /// Verify and import an Arkiv update from a finalized Ethereum settlement transaction.
    Follow {
        #[arg(long)]
        transaction: B256,
    },
}

#[derive(Deserialize)]
struct Config {
    arkiv_rpc: String,
    engine_rpc: String,
    jwt_file: PathBuf,
    arkiv_chain_id: u64,
    arkiv_genesis: B256,
    fee_recipient: Address,
    l1_rpc: String,
    proposer: Address,
    proposal_key_file: Option<PathBuf>,
    #[serde(flatten)]
    settlement: Settlement,
}

async fn verify_receipt(arkiv: &Rpc, tx: B256, block: B256) -> Result<()> {
    let receipt: Value = arkiv.call("eth_getTransactionReceipt", json!([tx])).await?;
    ensure!(
        receipt["status"] == "0x1"
            && receipt["blockHash"] == json!(block)
            && receipt["transactionHash"] == json!(tx),
        "expected the successful native Arkiv transaction in the candidate block"
    );
    Ok(())
}

async fn tracked_hash(arkiv: &Rpc, tag: &str, genesis: B256) -> Result<B256> {
    let header: Option<Header> = arkiv
        .call("eth_getBlockByNumber", json!([tag, false]))
        .await?;
    Ok(header.map_or(genesis, |header| header.hash))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let config: Config = serde_json::from_slice(&fs::read(args.config)?)?;
    let arkiv = Rpc::new(config.arkiv_rpc, None)?;
    let api = Rpc::new(config.engine_rpc, Some(&config.jwt_file))?;
    let chain: U64 = arkiv.call("eth_chainId", json!([])).await?;
    ensure!(
        chain.to::<u64>() == config.arkiv_chain_id
            && header(&arkiv, json!("0x0")).await?.hash == config.arkiv_genesis,
        "wrong Arkiv chain or genesis"
    );
    let head = header(&arkiv, json!("latest")).await?;
    let finalized: Option<Header> = arkiv
        .call("eth_getBlockByNumber", json!(["finalized", false]))
        .await?;
    let base = Forkchoice {
        head: head.hash,
        safe: tracked_hash(&arkiv, "safe", config.arkiv_genesis).await?,
        finalized: finalized
            .as_ref()
            .map_or(config.arkiv_genesis, |head| head.hash),
    };
    match args.command {
        Command::Seed { timestamp, output } => {
            ensure!(head.number.is_zero(), "seed requires genesis");
            let candidate = engine::build(&api, base, timestamp, config.fee_recipient).await?;
            let fields = candidate.fields()?;
            ensure!(
                fields.parent_hash == head.hash && fields.transactions.len() >= 2,
                "seed is missing a user transaction"
            );
            let choice = Forkchoice {
                head: fields.block_hash,
                ..base
            };
            engine::import(&api, &candidate, choice).await?;
            fs::write(output, serde_json::to_vec(&candidate)?)?;
            println!("{}", json!({"head": fields.block_hash}));
        }
        Command::ImportSeed { candidate } => {
            let candidate: Candidate = serde_json::from_slice(&fs::read(candidate)?)?;
            let fields = candidate.fields()?;
            ensure!(
                head.number.is_zero() && fields.parent_hash == head.hash,
                "seed must extend genesis"
            );
            let choice = Forkchoice {
                head: fields.block_hash,
                ..base
            };
            engine::import(&api, &candidate, choice).await?;
            println!("{}", json!({"head": fields.block_hash}));
        }
        Command::Prepare {
            timestamp,
            key,
            nonce,
            flag,
            buyer,
            seller,
            fee_cap,
            refill_amount,
            output,
        } => {
            ensure!(
                timestamp > head.timestamp.to::<u64>(),
                "preview must extend the current head"
            );
            let action = match (
                flag,
                buyer,
                seller,
                NonZeroU128::new(fee_cap),
                refill_amount,
            ) {
                (Some(flag), None, None, None, None) => EezAction::Patch {
                    flag,
                    funding: EezFunding::Owner,
                },
                (Some(flag), None, None, Some(cap), None) => EezAction::Patch {
                    flag,
                    funding: EezFunding::Reserve(cap),
                },
                (Some(flag), None, None, Some(cap), Some(amount)) if amount <= cap => {
                    EezAction::Patch {
                        flag,
                        funding: EezFunding::Refill(
                            EezRefill::new(cap, amount)
                                .ok_or_else(|| eyre::eyre!("EEZ refill exceeds its cap"))?,
                        ),
                    }
                }
                (None, Some(buyer), Some(seller), None, None) => {
                    EezAction::Transfer { seller, buyer }
                }
                _ => return Err(eyre::eyre!("invalid record operation or fee options")),
            };
            let call = delivery(
                head.hash,
                timestamp,
                EezCall {
                    key,
                    source_chain_id: config.settlement.l1_chain_id,
                    source_contract: config.settlement.anchor,
                    nonce,
                    action,
                },
            );
            let key_file = config
                .proposal_key_file
                .as_ref()
                .ok_or_else(|| eyre::eyre!("preview requires a proposal key file"))?;
            let signer: PrivateKeySigner = fs::read_to_string(key_file)?
                .trim()
                .parse()
                .map_err(|_| eyre::eyre!("invalid proposal key file"))?;
            ensure!(
                signer.address() == config.proposer,
                "proposal key does not match the configured proposer"
            );
            let number = head
                .number
                .to::<u64>()
                .checked_add(1)
                .ok_or_else(|| eyre::eyre!("Arkiv block number overflow"))?;
            let mut transaction = call.transaction(config.arkiv_chain_id, number);
            let signature = signer.sign_transaction_sync(&mut transaction)?;
            let raw = TxEnvelope::Eip1559(transaction.into_signed(signature)).encoded_2718();
            let candidate = engine::with_patch(
                &api,
                raw.into(),
                engine::build(&api, base, timestamp, config.fee_recipient),
            )
            .await?;
            let fields = candidate.fields()?;
            let tx =
                candidate.check_patch(&fields, config.arkiv_chain_id, config.proposer, &call)?;
            engine::validate(&api, &candidate).await?;
            fs::write(output, serde_json::to_vec(&candidate)?)?;
            engine::set_head(
                &api,
                Forkchoice {
                    head: fields.block_hash,
                    ..base
                },
            )
            .await?;
            verify_receipt(&arkiv, tx, fields.block_hash).await?;
            println!(
                "{}",
                json!({"head": fields.block_hash, "systemTransaction": tx})
            );
        }
        Command::Follow { transaction } => {
            let l1 = Rpc::new(config.l1_rpc, None)?;
            let settled = config.settlement.patch(&l1, transaction).await?;
            let fields = &settled.fields;
            let tx = settled.candidate.check_patch(
                fields,
                config.arkiv_chain_id,
                config.proposer,
                &settled.call,
            )?;
            ensure!(
                if head.hash == fields.block_hash {
                    head.parent_hash == fields.parent_hash && head.number == fields.block_number
                } else {
                    head.hash == fields.parent_hash
                        && head.number.to::<u64>().checked_add(1) == Some(fields.block_number.to())
                },
                "settled update does not match the Arkiv head"
            );
            ensure!(
                finalized.as_ref().is_none_or(|head| {
                    head.hash == fields.block_hash || head.number < fields.block_number
                }),
                "settlement would move Arkiv finality back"
            );
            engine::validate(&api, &settled.candidate).await?;
            engine::set_head(
                &api,
                Forkchoice {
                    head: fields.block_hash,
                    safe: fields.block_hash,
                    finalized: fields.block_hash,
                },
            )
            .await?;
            println!(
                "{}",
                json!({
                    "head": fields.block_hash, "l1Block": settled.header.hash,
                    "systemTransaction": tx, "record": settled.operation.key,
                })
            );
        }
    }
    Ok(())
}
