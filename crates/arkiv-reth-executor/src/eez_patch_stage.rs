use std::{sync::RwLock, time::Instant};

#[path = "eez_patch_lease.rs"]
mod lease;
use lease::PatchLeaseSlot;

use alloy_consensus::{Transaction, TxEnvelope};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{B256, Bytes};
use alloy_sol_types::SolCall;
#[cfg(test)]
use arkiv_bindings::IEezArkivPatch::eezPatchRecordCall;
use arkiv_bindings::protocol::{EEZ_MAX_TRANSACTION_BYTES, EezCall, deliverEezPatchCall};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageError {
    Malformed,
    Busy,
    Unavailable,
}

impl core::fmt::Display for StageError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.write_str(match self {
            Self::Malformed => "malformed EEZ proposal",
            Self::Busy => "EEZ patch slot is busy",
            Self::Unavailable => "EEZ patch slot is unavailable",
        })
    }
}

impl std::error::Error for StageError {}

#[derive(Debug, Default)]
pub struct EezPatchStage(RwLock<PatchLeaseSlot<StagedPatch>>);

#[derive(Debug, Clone)]
pub struct StagedPatch {
    pub transaction: TxEnvelope,
    pub parent: B256,
    pub timestamp: u64,
}

impl EezPatchStage {
    pub fn stage(&self, bytes: Bytes) -> Result<B256, StageError> {
        if bytes.len() > EEZ_MAX_TRANSACTION_BYTES {
            return Err(StageError::Malformed);
        }
        let mut input = bytes.as_ref();
        let transaction = TxEnvelope::decode_2718(&mut input).map_err(|_| StageError::Malformed)?;
        let request = deliverEezPatchCall::abi_decode_validate(transaction.input())
            .map_err(|_| StageError::Malformed)?;
        if !input.is_empty()
            || request.abi_encode().as_slice() != transaction.input().as_ref()
            || EezCall::decode(&request.callData).is_none()
        {
            return Err(StageError::Malformed);
        }
        self.0
            .write()
            .map_err(|_| StageError::Unavailable)?
            .acquire(
                StagedPatch {
                    transaction,
                    parent: request.parent,
                    timestamp: request.timestamp,
                },
                Instant::now(),
            )
            .map(B256::from)
    }

    pub fn clear(&self, id: B256) -> Result<bool, StageError> {
        Ok(self
            .0
            .write()
            .map_err(|_| StageError::Unavailable)?
            .release(id.0))
    }

    pub fn current(&self) -> Result<Option<StagedPatch>, StageError> {
        Ok(self
            .0
            .read()
            .map_err(|_| StageError::Unavailable)?
            .current(Instant::now())
            .cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::SignableTransaction;
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Signature, U256};

    fn input(timestamp: u64) -> Bytes {
        let call = deliverEezPatchCall {
            parent: B256::ZERO,
            timestamp,
            callData: eezPatchRecordCall {
                key: B256::ZERO,
                sourceChainId: 1,
                sourceContract: alloy_primitives::Address::ZERO,
                requestNonce: 0,
                flag: true,
            }
            .abi_encode()
            .into(),
        };
        TxEnvelope::Eip1559(call.transaction(1, 2).into_signed(Signature::new(
            U256::ONE,
            U256::ONE,
            false,
        )))
        .encoded_2718()
        .into()
    }

    #[test]
    fn releasing_the_active_request_allows_the_next_request() {
        let stage = EezPatchStage::default();
        let first = stage.stage(input(1)).unwrap();
        assert_eq!(stage.current().unwrap().unwrap().timestamp, 1);
        assert!(stage.clear(first).unwrap());
        let next = stage.stage(input(2)).unwrap();
        assert_ne!(first, next);
        assert!(stage.clear(next).unwrap());
        assert!(stage.current().unwrap().is_none());
    }

    #[test]
    fn a_malformed_request_leaves_the_current_request_in_place() {
        let stage = EezPatchStage::default();
        stage.stage(input(1)).unwrap();
        assert!(stage.stage(Bytes::from_static(&[0; 4])).is_err());
        assert_eq!(stage.current().unwrap().unwrap().timestamp, 1);
    }
}
