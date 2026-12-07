use crate::{
    engine::{Candidate, Header, PayloadFields, header},
    rpc::Rpc,
};
use alloy_primitives::{Address, B256, Bytes, U64, U256, address, keccak256};
use alloy_sol_types::{SolCall, SolEvent, SolValue, sol};
use arkiv_bindings::protocol::{
    EEZ_TARGET, EezAction, EezCall, EezFunding, EezRefill, deliverEezPatchCall,
};
use core::num::NonZeroU128;
use eyre::{Result, ensure, eyre};
use serde::Deserialize;
use serde_json::json;

sol! {
    struct PatchBatch {
        bytes32 parent;
        bytes32 head;
        uint64 origin;
        bytes payload;
        bytes32 key;
        bool flag;
        uint64 requestNonce;
    }

    struct SaleBatch {
        bytes32 parent;
        bytes32 head;
        uint64 origin;
        bytes payload;
        bytes32 key;
        address buyer;
        uint64 requestNonce;
    }

    function settleSale(SaleBatch patch, bytes[] proofs);
    event RecordSold(bytes32 indexed key, address indexed buyer, address indexed seller, uint256 price);
    function patchAndRead(PatchBatch patch, bytes[] proofs, bool expectedFlag);
    function payAndPatch(PatchBatch patch, uint128 feeCap, bytes[] proofs, bool expectedFlag);
    function swapAndPatch(PatchBatch patch, uint128 feeCap, uint128 glmOut, bytes[] proofs, bool expectedFlag);
    function refillAndPatch(PatchBatch patch, uint128 feeCap, uint128 glmOut, bytes[] proofs, bool expectedFlag);
    event Transfer(address indexed from, address indexed to, uint256 amount);
    event CrossChainCallExecuted(bytes32 indexed crossChainCallHash, address indexed proxy, address sourceAddress, bytes callData, uint256 value);
    event L2ExecutionPerformed(uint64 indexed rollupId, bytes32 newRoot, uint256 etherBalance);
    event PatchRead(bytes32 indexed key, bool flag);
}

const GLM: Address = address!("7dd9c5cba05e151c895fde1cf355c9a1d5da6429");
const GLM_POOL: Address = address!("531b6a4b3f962208ea8ed5268c642c84bb29be0b");

pub fn delivery(parent: B256, timestamp: u64, call: EezCall) -> deliverEezPatchCall {
    deliverEezPatchCall {
        parent,
        timestamp,
        callData: call.encode(),
    }
}

struct Expected {
    parent: B256,
    head: B256,
    origin: u64,
    payload: Bytes,
    key: B256,
    nonce: u64,
    action: EezAction,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Included {
    block_hash: B256,
    block_number: U64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    #[serde(flatten)]
    included: Included,
    transaction_hash: B256,
    to: Address,
    status: U64,
    logs: Vec<Log>,
}

#[derive(Deserialize)]
struct Log {
    address: Address,
    topics: Vec<B256>,
    data: Bytes,
}

#[derive(Deserialize)]
struct Transaction {
    #[serde(flatten)]
    included: Included,
    hash: B256,
    to: Address,
    input: Bytes,
    value: U256,
}

#[derive(Deserialize)]
pub struct Settlement {
    pub l1_chain_id: u64,
    pub l1_genesis: B256,
    pub anchor: Address,
    pub registry: Address,
    pub proxy: Address,
    pub rollup_id: u64,
}

pub struct SettledPatch {
    pub candidate: Candidate,
    pub call: deliverEezPatchCall,
    pub header: Header,
    pub fields: PayloadFields,
    pub operation: EezCall,
}

impl Settlement {
    pub async fn patch(&self, rpc: &Rpc, tx_hash: B256) -> Result<SettledPatch> {
        let chain: U64 = rpc.call("eth_chainId", json!([])).await?;
        ensure!(
            chain.to::<u64>() == self.l1_chain_id
                && header(rpc, json!("0x0")).await?.hash == self.l1_genesis,
            "wrong Ethereum chain"
        );
        let finalized = header(rpc, json!("finalized")).await?;
        let receipt: Option<Receipt> = rpc
            .call("eth_getTransactionReceipt", json!([tx_hash]))
            .await?;
        let receipt = receipt.ok_or_else(|| eyre!("missing settlement receipt"))?;
        ensure!(
            receipt.transaction_hash == tx_hash
                && receipt.to == self.anchor
                && receipt.status == U64::from(1)
                && receipt.included.block_number <= finalized.number,
            "expected a successful finalized transaction to the configured anchor"
        );
        let canonical = header(rpc, json!(receipt.included.block_number)).await?;
        ensure!(
            receipt.included.block_hash == canonical.hash,
            "settlement is not canonical"
        );
        let tx: Transaction = rpc
            .call("eth_getTransactionByHash", json!([tx_hash]))
            .await?;
        ensure!(
            tx.hash == tx_hash
                && tx.to == self.anchor
                && tx.included.block_hash == canonical.hash
                && tx.included.block_number == canonical.number,
            "transaction and receipt identify different settlements"
        );
        let expected = if tx.input.starts_with(&settleSaleCall::SELECTOR) {
            let sale = settleSaleCall::abi_decode_validate(&tx.input)?.patch;
            let mut seller = None;
            for log in &receipt.logs {
                if log.address != self.anchor
                    || log.topics.first() != Some(&RecordSold::SIGNATURE_HASH)
                {
                    continue;
                }
                let event =
                    RecordSold::decode_raw_log_validate(log.topics.iter().copied(), &log.data)?;
                ensure!(
                    event.key == sale.key
                        && event.buyer == sale.buyer
                        && !tx.value.is_zero()
                        && event.price == tx.value
                        && seller.replace(event.seller).is_none(),
                    "unexpected sale payment event"
                );
            }
            Expected {
                parent: sale.parent,
                head: sale.head,
                origin: sale.origin,
                payload: sale.payload,
                key: sale.key,
                nonce: sale.requestNonce,
                action: EezAction::Transfer {
                    seller: seller.ok_or_else(|| eyre!("missing sale payment event"))?,
                    buyer: sale.buyer,
                },
            }
        } else {
            Self::patch_operation(&tx, &receipt.logs, self.anchor)?
        };
        let candidate: Candidate = serde_json::from_slice(&expected.payload)?;
        let fields = candidate.fields()?;
        ensure!(
            fields.block_hash == expected.head && fields.parent_hash == expected.parent,
            "wrong candidate hash"
        );
        ensure!(
            expected.origin < canonical.number.to::<u64>(),
            "origin must precede settlement"
        );
        let operation = EezCall {
            key: expected.key,
            source_chain_id: self.l1_chain_id,
            source_contract: self.anchor,
            nonce: expected.nonce,
            action: expected.action,
        };
        let call = delivery(expected.parent, fields.timestamp.to(), operation);
        self.verify_events(&receipt.logs, &expected, &call)?;
        Ok(SettledPatch {
            candidate,
            call,
            header: canonical,
            fields,
            operation,
        })
    }

    fn patch_operation(tx: &Transaction, logs: &[Log], anchor: Address) -> Result<Expected> {
        let (patch, expected_flag, fee_cap, refill_amount) = if tx
            .input
            .starts_with(&refillAndPatchCall::SELECTOR)
        {
            let input = refillAndPatchCall::abi_decode_validate(&tx.input)?;
            ensure!(
                input.glmOut > 0 && input.glmOut <= input.feeCap,
                "invalid refill amount"
            );
            let mut matching = 0;
            for log in logs {
                if log.address == GLM && log.topics.first() == Some(&Transfer::SIGNATURE_HASH) {
                    let transfer =
                        Transfer::decode_raw_log_validate(log.topics.iter().copied(), &log.data)?;
                    if transfer.from == GLM_POOL
                        && transfer.to == anchor
                        && transfer.amount == U256::from(input.glmOut)
                    {
                        matching += 1;
                    }
                }
            }
            ensure!(matching == 1, "expected the deposited GLM from the pool");
            (
                input.patch,
                input.expectedFlag,
                input.feeCap,
                Some(input.glmOut),
            )
        } else if tx.input.starts_with(&payAndPatchCall::SELECTOR) {
            let input = payAndPatchCall::abi_decode_validate(&tx.input)?;
            ensure!(input.feeCap != 0, "paid patch must set a fee cap");
            (input.patch, input.expectedFlag, input.feeCap, None)
        } else if tx.input.starts_with(&swapAndPatchCall::SELECTOR) {
            let input = swapAndPatchCall::abi_decode_validate(&tx.input)?;
            ensure!(
                input.feeCap != 0 && input.glmOut != 0,
                "invalid swap payment"
            );
            (input.patch, input.expectedFlag, input.feeCap, None)
        } else {
            let input = patchAndReadCall::abi_decode_validate(&tx.input)?;
            (input.patch, input.expectedFlag, 0, None)
        };
        ensure!(
            expected_flag == patch.flag,
            "inconsistent requested and returned flags"
        );
        let funding = match (
            NonZeroU128::new(fee_cap),
            refill_amount.and_then(NonZeroU128::new),
        ) {
            (Some(cap), Some(amount)) => EezFunding::Refill(
                EezRefill::new(cap, amount)
                    .ok_or_else(|| eyre::eyre!("EEZ refill exceeds its cap"))?,
            ),
            (Some(cap), None) => EezFunding::Reserve(cap),
            (None, _) => EezFunding::Owner,
        };
        Ok(Expected {
            parent: patch.parent,
            head: patch.head,
            origin: patch.origin,
            payload: patch.payload,
            key: patch.key,
            nonce: patch.requestNonce,
            action: EezAction::Patch {
                flag: patch.flag,
                funding,
            },
        })
    }

    fn verify_events(
        &self,
        logs: &[Log],
        patch: &Expected,
        call: &deliverEezPatchCall,
    ) -> Result<()> {
        let expected = keccak256(
            (
                false,
                self.anchor,
                0u64,
                EEZ_TARGET,
                self.rollup_id,
                U256::ZERO,
                0u64,
                &call.callData,
            )
                .abi_encode_params(),
        );
        let mut call_index = None;
        let mut root_index = None;
        let mut outcome_index = None;
        for (index, log) in logs.iter().enumerate() {
            let Some(signature) = log.topics.first() else {
                continue;
            };
            if log.address == self.registry && *signature == CrossChainCallExecuted::SIGNATURE_HASH
            {
                let event = CrossChainCallExecuted::decode_raw_log_validate(
                    log.topics.iter().copied(),
                    &log.data,
                )?;
                ensure!(
                    event.crossChainCallHash == expected
                        && event.proxy == self.proxy
                        && event.sourceAddress == self.anchor
                        && event.callData == call.callData
                        && event.value.is_zero()
                        && call_index.replace(index).is_none(),
                    "unexpected EEZ call event"
                );
            }
            if log.address == self.registry && *signature == L2ExecutionPerformed::SIGNATURE_HASH {
                let event = L2ExecutionPerformed::decode_raw_log_validate(
                    log.topics.iter().copied(),
                    &log.data,
                )?;
                ensure!(
                    event.rollupId == self.rollup_id
                        && event.newRoot == patch.head
                        && root_index.replace(index).is_none(),
                    "unexpected EEZ root event"
                );
            }
            if log.address == self.anchor {
                match patch.action {
                    EezAction::Patch { flag, .. } if *signature == PatchRead::SIGNATURE_HASH => {
                        let event = PatchRead::decode_raw_log_validate(
                            log.topics.iter().copied(),
                            &log.data,
                        )?;
                        ensure!(
                            event.key == patch.key
                                && event.flag == flag
                                && outcome_index.replace(index).is_none(),
                            "unexpected patch read event"
                        );
                    }
                    EezAction::Transfer { .. } if *signature == RecordSold::SIGNATURE_HASH => {
                        ensure!(
                            outcome_index.replace(index).is_none(),
                            "duplicate sale payment event"
                        );
                    }
                    _ => {}
                }
            }
        }
        let (Some(call), Some(root), Some(outcome)) = (call_index, root_index, outcome_index)
        else {
            return Err(eyre!(
                "settlement is missing the EEZ call, root, or outcome event"
            ));
        };
        ensure!(
            call < outcome && root < outcome,
            "outcome did not follow EEZ execution"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log<E: SolEvent>(address: Address, event: E) -> Log {
        let data = event.encode_log_data();
        Log {
            address,
            topics: data.topics().to_vec(),
            data: data.data,
        }
    }

    fn patch_receipt() -> (Settlement, Expected, deliverEezPatchCall, [Log; 3]) {
        let settlement = Settlement {
            l1_chain_id: 10200,
            l1_genesis: B256::repeat_byte(1),
            anchor: Address::repeat_byte(2),
            registry: Address::repeat_byte(3),
            proxy: Address::repeat_byte(4),
            rollup_id: 5,
        };
        let expected = Expected {
            parent: B256::repeat_byte(6),
            head: B256::repeat_byte(7),
            origin: 8,
            payload: Bytes::new(),
            key: B256::repeat_byte(9),
            nonce: 0,
            action: EezAction::Patch {
                flag: true,
                funding: EezFunding::Owner,
            },
        };
        let input = delivery(
            expected.parent,
            10,
            EezCall {
                key: expected.key,
                source_chain_id: settlement.l1_chain_id,
                source_contract: settlement.anchor,
                nonce: expected.nonce,
                action: expected.action,
            },
        );
        let digest = keccak256(
            (
                false,
                settlement.anchor,
                0u64,
                EEZ_TARGET,
                settlement.rollup_id,
                U256::ZERO,
                0u64,
                &input.callData,
            )
                .abi_encode_params(),
        );
        let logs = [
            log(
                settlement.registry,
                L2ExecutionPerformed {
                    rollupId: settlement.rollup_id,
                    newRoot: expected.head,
                    etherBalance: U256::ZERO,
                },
            ),
            log(
                settlement.registry,
                CrossChainCallExecuted {
                    crossChainCallHash: digest,
                    proxy: settlement.proxy,
                    sourceAddress: settlement.anchor,
                    callData: input.callData.clone(),
                    value: U256::ZERO,
                },
            ),
            log(
                settlement.anchor,
                PatchRead {
                    key: expected.key,
                    flag: true,
                },
            ),
        ];
        (settlement, expected, input, logs)
    }

    #[test]
    fn verifies_the_call_root_and_read_in_the_same_receipt() {
        let (settlement, expected, input, logs) = patch_receipt();
        settlement.verify_events(&logs, &expected, &input).unwrap();
    }

    #[test]
    fn refuses_a_successful_receipt_with_a_different_root() {
        let (settlement, expected, input, mut logs) = patch_receipt();
        logs[0] = log(
            settlement.registry,
            L2ExecutionPerformed {
                rollupId: settlement.rollup_id,
                newRoot: B256::ZERO,
                etherBalance: U256::ZERO,
            },
        );
        assert!(settlement.verify_events(&logs, &expected, &input).is_err());
    }

    #[test]
    fn refuses_a_successful_receipt_with_a_different_call() {
        let (settlement, expected, input, mut logs) = patch_receipt();
        let mut event = CrossChainCallExecuted::decode_raw_log_validate(
            logs[1].topics.iter().copied(),
            &logs[1].data,
        )
        .unwrap();
        event.callData = Bytes::new();
        logs[1] = log(settlement.registry, event);
        assert!(settlement.verify_events(&logs, &expected, &input).is_err());
    }

    #[test]
    fn refuses_a_successful_receipt_with_a_different_read() {
        let (settlement, expected, input, mut logs) = patch_receipt();
        logs[2] = log(
            settlement.anchor,
            PatchRead {
                key: expected.key,
                flag: false,
            },
        );
        assert!(settlement.verify_events(&logs, &expected, &input).is_err());
    }
}
