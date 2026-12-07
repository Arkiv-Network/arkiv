use alloy_primitives::{Address, keccak256};
use alloy_sol_types::SolValue;
use arkiv_bindings::protocol::{EezAction, EezCall};
use arkiv_interfaces::entity::{AttributeValue, Entity};
use arkiv_interfaces::primitives::UserAddress;

pub(crate) const PATCH_GRANT: &[u8] = b"eezPatchGrant";
pub(crate) const SALE_GRANT: &[u8] = b"eezSaleGrant";
pub(crate) const FLAG: &[u8] = b"eezFlag";

pub(crate) fn permits(call: EezCall, entity: &Entity) -> bool {
    let owner = Address::from(entity.owner);
    let (grant, expected) = match call.action {
        EezAction::Patch { .. } => {
            if call.nonce.checked_add(1).is_none() {
                return false;
            }
            (PATCH_GRANT, patch_grant(call, entity.owner, call.nonce))
        }
        EezAction::Transfer { seller, buyer } => {
            if seller != owner || buyer.is_zero() || buyer == owner {
                return false;
            }
            let hash = keccak256(
                (
                    owner,
                    call.source_chain_id,
                    call.source_contract,
                    Address::ZERO,
                    call.nonce,
                    buyer,
                )
                    .abi_encode(),
            );
            (SALE_GRANT, hash.0)
        }
    };
    entity.attributes.iter().any(|attribute| {
        attribute.key == grant && attribute.value == AttributeValue::Bytes32(expected)
    })
}

pub(crate) fn patch_grant(call: EezCall, owner: UserAddress, nonce: u64) -> [u8; 32] {
    keccak256(
        (
            Address::from(owner),
            call.source_chain_id,
            call.source_contract,
            Address::ZERO,
            nonce,
        )
            .abi_encode(),
    )
    .0
}
