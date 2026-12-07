//! Protocol-only wire types used between the block producer and followers.
//!
//! These calls are not part of the client-facing [`IEntityRegistry`] ABI.
//!
//! [`IEntityRegistry`]: crate::IEntityRegistry

use crate::IEezArkivPatch::{
    eezPaidPatchRecordCall, eezPatchRecordCall, eezRefilledPatchRecordCall,
};
use crate::IEezArkivSale::eezTransferAuthorizedRecordCall;
use alloy_consensus::TxEip1559;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256};
use alloy_sol_types::{SolCall, SolValue};
use core::num::NonZeroU128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EezFunding {
    Owner,
    Reserve(NonZeroU128),
    Refill(EezRefill),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EezRefill {
    cap: NonZeroU128,
    amount: NonZeroU128,
}

impl EezRefill {
    pub fn new(cap: NonZeroU128, amount: NonZeroU128) -> Option<Self> {
        (amount <= cap).then_some(Self { cap, amount })
    }

    pub const fn cap(self) -> NonZeroU128 {
        self.cap
    }

    pub const fn amount(self) -> NonZeroU128 {
        self.amount
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EezAction {
    Patch { flag: bool, funding: EezFunding },
    Transfer { seller: Address, buyer: Address },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EezCall {
    pub key: B256,
    pub source_chain_id: u64,
    pub source_contract: Address,
    pub nonce: u64,
    pub action: EezAction,
}

impl EezCall {
    pub fn decode(data: &[u8]) -> Option<Self> {
        let (key, source_chain_id, source_contract, nonce, action) = match data.get(..4)? {
            selector if selector == eezPatchRecordCall::SELECTOR && data.len() == 164 => {
                let call = eezPatchRecordCall::abi_decode_validate(data).ok()?;
                (
                    call.key,
                    call.sourceChainId,
                    call.sourceContract,
                    call.requestNonce,
                    EezAction::Patch {
                        flag: call.flag,
                        funding: EezFunding::Owner,
                    },
                )
            }
            selector if selector == eezPaidPatchRecordCall::SELECTOR && data.len() == 196 => {
                let call = eezPaidPatchRecordCall::abi_decode_validate(data).ok()?;
                (
                    call.key,
                    call.sourceChainId,
                    call.sourceContract,
                    call.requestNonce,
                    EezAction::Patch {
                        flag: call.flag,
                        funding: EezFunding::Reserve(NonZeroU128::new(call.feeCap)?),
                    },
                )
            }
            selector if selector == eezRefilledPatchRecordCall::SELECTOR && data.len() == 228 => {
                let call = eezRefilledPatchRecordCall::abi_decode_validate(data).ok()?;
                let cap = NonZeroU128::new(call.feeCap)?;
                let refill = EezRefill::new(cap, NonZeroU128::new(call.refillAmount)?)?;
                (
                    call.key,
                    call.sourceChainId,
                    call.sourceContract,
                    call.requestNonce,
                    EezAction::Patch {
                        flag: call.flag,
                        funding: EezFunding::Refill(refill),
                    },
                )
            }
            selector
                if selector == eezTransferAuthorizedRecordCall::SELECTOR && data.len() == 196 =>
            {
                let call = eezTransferAuthorizedRecordCall::abi_decode_validate(data).ok()?;
                (
                    call.key,
                    call.sourceChainId,
                    call.sourceContract,
                    call.requestNonce,
                    EezAction::Transfer {
                        seller: call.seller,
                        buyer: call.buyer,
                    },
                )
            }
            _ => return None,
        };
        Some(Self {
            key,
            source_chain_id,
            source_contract,
            nonce,
            action,
        })
    }

    pub fn encode(self) -> Bytes {
        let Self {
            key,
            source_chain_id,
            source_contract,
            nonce,
            action,
        } = self;
        match action {
            EezAction::Patch {
                flag,
                funding: EezFunding::Owner,
            } => eezPatchRecordCall {
                key,
                sourceChainId: source_chain_id,
                sourceContract: source_contract,
                requestNonce: nonce,
                flag,
            }
            .abi_encode(),
            EezAction::Patch {
                flag,
                funding: EezFunding::Reserve(cap),
            } => eezPaidPatchRecordCall {
                key,
                sourceChainId: source_chain_id,
                sourceContract: source_contract,
                requestNonce: nonce,
                flag,
                feeCap: cap.get(),
            }
            .abi_encode(),
            EezAction::Patch {
                flag,
                funding: EezFunding::Refill(refill),
            } => eezRefilledPatchRecordCall {
                key,
                sourceChainId: source_chain_id,
                sourceContract: source_contract,
                requestNonce: nonce,
                flag,
                feeCap: refill.cap().get(),
                refillAmount: refill.amount().get(),
            }
            .abi_encode(),
            EezAction::Transfer { seller, buyer } => eezTransferAuthorizedRecordCall {
                key,
                sourceChainId: source_chain_id,
                sourceContract: source_contract,
                requestNonce: nonce,
                seller,
                buyer,
            }
            .abi_encode(),
        }
        .into()
    }
}

pub fn eez_fee_reserve(source_chain: u64, source_contract: Address) -> Address {
    eez_funding_account(b"Arkiv EEZ fee reserve", source_chain, source_contract)
}

pub fn eez_refill_inventory(source_chain: u64, source_contract: Address) -> Address {
    eez_funding_account(b"Arkiv EEZ refill inventory", source_chain, source_contract)
}

fn eez_funding_account(domain: &[u8], source_chain: u64, source_contract: Address) -> Address {
    Address::from_word(alloy_primitives::keccak256(
        (domain, source_chain, source_contract).abi_encode_params(),
    ))
}

pub const EEZ_STAGE_METHOD: &str = "engine_stageArkivEezPatchV3";
pub const EEZ_CLEAR_METHOD: &str = "engine_clearArkivEezPatchV3";
pub const EEZ_SYSTEM_GAS_LIMIT: u64 = 1_000_000;
pub const EEZ_MAX_CALL_DATA: usize = 388;
pub const EEZ_MAX_TRANSACTION_BYTES: usize = 640;
pub const EEZ_TARGET: Address =
    Address::new(arkiv_interfaces::constants::ethereum::ARKIV_RETH_ADDRESS);

alloy_sol_types::sol! {
    /// Removes expired entities selected by the block producer.
    function purgeExpired(bytes32[] entityKeys);
    function deliverEezPatch(bytes32 parent, uint64 timestamp, bytes callData);
}

impl deliverEezPatchCall {
    pub fn transaction(&self, chain_id: u64, number: u64) -> TxEip1559 {
        TxEip1559 {
            chain_id,
            nonce: number,
            gas_limit: EEZ_SYSTEM_GAS_LIMIT,
            max_fee_per_gas: u128::MAX,
            max_priority_fee_per_gas: 0,
            to: TxKind::Call(EEZ_TARGET),
            value: U256::ZERO,
            input: Bytes::from(self.abi_encode()),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_sol_types::SolCall;

    const PURGE_EXPIRED_SELECTOR: [u8; 4] = [0xad, 0x9e, 0x3f, 0x1c];

    #[test]
    fn purge_selector_is_pinned() {
        assert_eq!(purgeExpiredCall::SELECTOR, PURGE_EXPIRED_SELECTOR);
        assert_eq!(
            &alloy_primitives::keccak256("purgeExpired(bytes32[])")[..4],
            PURGE_EXPIRED_SELECTOR
        );
    }

    #[test]
    fn eez_calls_round_trip_with_fixed_width_arguments() {
        let cap = NonZeroU128::new(u128::MAX).unwrap();
        let cases = [
            (
                EezAction::Patch {
                    flag: true,
                    funding: EezFunding::Owner,
                },
                164,
            ),
            (
                EezAction::Patch {
                    flag: false,
                    funding: EezFunding::Reserve(cap),
                },
                196,
            ),
            (
                EezAction::Patch {
                    flag: true,
                    funding: EezFunding::Refill(EezRefill::new(cap, cap).unwrap()),
                },
                228,
            ),
            (
                EezAction::Transfer {
                    seller: Address::repeat_byte(3),
                    buyer: Address::repeat_byte(4),
                },
                196,
            ),
        ];
        for (action, len) in cases {
            let call = EezCall {
                key: B256::repeat_byte(1),
                source_chain_id: 10200,
                source_contract: Address::repeat_byte(2),
                nonce: u64::MAX,
                action,
            };
            let encoded = call.encode();
            assert_eq!(encoded.len(), len);
            assert_eq!(EezCall::decode(&encoded), Some(call));
            let mut trailing = encoded.to_vec();
            trailing.push(0);
            assert_eq!(EezCall::decode(&trailing), None);
        }
    }

    #[test]
    fn refill_requires_an_amount_within_its_cap() {
        let cap = NonZeroU128::new(1).unwrap();
        let amount = NonZeroU128::new(2).unwrap();
        assert!(EezRefill::new(cap, amount).is_none());
    }
}
