# EEZ ingress

The ingress driver lets an Ethereum settlement commit a record update or
ownership transfer on an Arkiv chain. Arkiv applies the operation in Rust.

## Chain configuration

Set `config.arkiv.eez.proposer` to the Arkiv proposal signer's address and
`config.arkiv.eez.sourceChainId` to the settlement chain ID. Set genesis
`extraData` to the following 32 bytes in order.

1. The four-byte tag `0x41455a01`.
2. The eight-byte big-endian source chain ID.
3. The 20-byte proposer address.

The node checks this commitment at startup. The profile uses metered
GolemDB. Chains without an EEZ profile use the existing execution rules.

## Build and follow

The proposer signs the Arkiv protocol transaction. Its signature covers
the Arkiv chain ID, block number, parent, timestamp and complete call.
The Engine API staging methods hold a pending proposal during block
construction. Nodes validate received blocks from their chain config
and signed transaction bytes.

An EEZ delivery block contains the Arkiv purge transaction followed by
one signed EEZ transaction. Run `prepare` on a dedicated preview node
with the proposal key. It imports the preview there so the operator can
inspect the result. Run `follow` on a separate node for the chain users
read. That node imports candidates from finalized settlements.

The Arkiv executor checks the current owner's grant against the source
chain, contract and request nonce. A write advances the grant nonce.
A sale checks the seller and buyer and consumes the grant. If a fee or
state check fails, the builder discards the candidate block.

The follower reads the transaction and receipt from its trusted
settlement RPC. It checks finality, canonical inclusion, the EEZ registry
events and the exact Arkiv operation. It validates the candidate through
the Engine API before advancing the safe and finalized heads. Each
operator must configure an RPC backed by a settlement node it trusts.
An authorized proposer can build an unsafe Arkiv candidate before L1
settlement. Treat it as provisional until the follower finalizes it.

## Fees

The owner pays in native GLM for a sale or a direct update. A sponsored
update draws from the reserve for its source chain and contract. A
reserve refill names the exact amount in the signed call. It debits that
amount from prefunded native GLM inventory and credits the reserve. The
reserve pays the Arkiv execution fee up to the signed cap. The reserve
keeps any unused GLM. The L1 swap and the native inventory are separate
balances and have separate funding.
