use crate::rpc::Rpc;
use alloy_consensus::{Transaction, TxEnvelope};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Address, B256, Bytes, U64, keccak256};
use alloy_sol_types::SolCall;
use arkiv_bindings::protocol::{
    EEZ_CLEAR_METHOD, EEZ_STAGE_METHOD, EEZ_TARGET, deliverEezPatchCall, purgeExpiredCall,
};
use eyre::{Result, ensure, eyre};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::future::Future;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Header {
    pub hash: B256,
    pub number: U64,
    pub timestamp: U64,
    pub parent_hash: B256,
}

pub async fn header(rpc: &Rpc, block: Value) -> Result<Header> {
    rpc.call("eth_getBlockByNumber", json!([block, false]))
        .await
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    execution_payload: Value,
    execution_requests: Vec<Bytes>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PayloadFields {
    pub parent_hash: B256,
    pub block_hash: B256,
    pub block_number: U64,
    pub timestamp: U64,
    pub transactions: Vec<Bytes>,
}

impl Candidate {
    pub fn fields(&self) -> Result<PayloadFields> {
        Ok(PayloadFields::deserialize(&self.execution_payload)?)
    }

    pub fn check_patch(
        &self,
        fields: &PayloadFields,
        chain: u64,
        proposer: Address,
        call: &deliverEezPatchCall,
    ) -> Result<B256> {
        ensure!(
            fields.parent_hash == call.parent && fields.timestamp.to::<u64>() == call.timestamp,
            "wrong patch parent or timestamp"
        );
        let [purge, patch] = fields.transactions.as_slice() else {
            return Err(eyre!("expected purge followed by exactly one patch"));
        };
        let mut purge_bytes = purge.as_ref();
        let purge_tx = TxEnvelope::decode_2718(&mut purge_bytes)?;
        ensure!(
            purge_bytes.is_empty()
                && purge_tx.to() == Some(EEZ_TARGET)
                && purge_tx.input().starts_with(&purgeExpiredCall::SELECTOR),
            "invalid purge transaction"
        );
        let mut input = patch.as_ref();
        let TxEnvelope::Eip1559(signed) = TxEnvelope::decode_2718(&mut input)? else {
            return Err(eyre!("invalid EEZ transaction envelope"));
        };
        ensure!(
            input.is_empty()
                && signed.tx() == &call.transaction(chain, fields.block_number.to())
                && signed.recover_signer()? == proposer,
            "candidate patch bytes do not match the L1 call"
        );
        ensure!(
            self.execution_requests.is_empty(),
            "unexpected execution requests"
        );
        Ok(keccak256(patch))
    }
}

pub async fn with_patch<T>(
    rpc: &Rpc,
    transaction: Bytes,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    let lease: B256 = rpc.call(EEZ_STAGE_METHOD, json!([transaction])).await?;
    let result = operation.await;
    let released: Result<bool> = rpc.call(EEZ_CLEAR_METHOD, json!([lease])).await;
    match (result, released) {
        (Ok(value), Ok(true)) => Ok(value),
        (Err(error), Ok(true)) => Err(error),
        (Ok(_), release) => Err(eyre!("stage lease release failed: {release:?}")),
        (Err(error), release) => {
            Err(error.wrap_err(format!("stage lease release failed: {release:?}")))
        }
    }
}

#[derive(Clone, Copy)]
pub struct Forkchoice {
    pub head: B256,
    pub safe: B256,
    pub finalized: B256,
}

async fn update(rpc: &Rpc, choice: Forkchoice, attributes: Value) -> Result<Value> {
    let result: Value = rpc
        .call(
            "engine_forkchoiceUpdatedV3",
            json!([{
                "headBlockHash": choice.head,
                "safeBlockHash": choice.safe,
                "finalizedBlockHash": choice.finalized
            }, attributes]),
        )
        .await?;
    ensure!(
        result["payloadStatus"]["status"] == "VALID",
        "forkchoice rejected: {result}"
    );
    Ok(result)
}

pub async fn build(
    rpc: &Rpc,
    choice: Forkchoice,
    timestamp: u64,
    fee_recipient: Address,
) -> Result<Candidate> {
    let result = update(
        rpc,
        choice,
        json!({
            "timestamp": U64::from(timestamp),
            "prevRandao": B256::ZERO,
            "suggestedFeeRecipient": fee_recipient,
            "withdrawals": [],
            "parentBeaconBlockRoot": B256::ZERO
        }),
    )
    .await?;
    let payload_id = result
        .get("payloadId")
        .filter(|id| id.is_string())
        .ok_or_else(|| eyre!("engine did not return a payload ID"))?;
    rpc.call("engine_getPayloadV5", json!([payload_id])).await
}

pub async fn validate(rpc: &Rpc, candidate: &Candidate) -> Result<()> {
    let blob_hashes: [B256; 0] = [];
    let status: Value = rpc
        .call(
            "engine_newPayloadV4",
            (
                &candidate.execution_payload,
                blob_hashes,
                B256::ZERO,
                &candidate.execution_requests,
            ),
        )
        .await?;
    ensure!(status["status"] == "VALID", "payload rejected: {status}");
    Ok(())
}

pub async fn import(rpc: &Rpc, candidate: &Candidate, choice: Forkchoice) -> Result<()> {
    validate(rpc, candidate).await?;
    set_head(rpc, choice).await
}

pub async fn set_head(rpc: &Rpc, choice: Forkchoice) -> Result<()> {
    update(rpc, choice, Value::Null).await?;
    Ok(())
}
