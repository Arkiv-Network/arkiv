# Arkiv tokenomics V1.1: storage time pricing options

Proposal, 2026-12-06. Builds on `docs/tokenomics_v1.md`, which describes what is implemented.

## Summary

- **Today storage time is paid as gas.** Its price follows the compute base fee, so storage bought
  in a congested block costs many times what it costs in a quiet one.
- **Storage gas behaves like compute.** It fills the block gas limit, raises the base fee for
  everyone, and caps how much compute and storage fits into a block.
- **Three options:**
  - (A) scale storage gas against the base fee
  - (B) give storage its own fee market, inspired by Ethereum's blob gas
  - (C) pay storage time via the transaction's value, inspired by ENS
- **Recommendation: C.**

## Contents

1. [How storage time is paid today](#1-how-storage-time-is-paid-today)
2. [V1 deficiencies](#2-v1-deficiencies)
3. [Goals for fix](#3-goals-for-fix)
4. [Options](#4-options)
   - [Option A: Keep storage fees constant by making required gas dynamic](#option-a-keep-storage-fees-constant-by-making-required-gas-dynamic)
   - [Option B: Storage fee market, inspired by blob gas](#option-b-storage-fee-market-inspired-by-blob-gas)
   - [Option C: Storage paid in the transaction value](#option-c-storage-paid-in-the-transaction-value)
5. [Comparison](#5-comparison)
6. [Recommendation](#6-recommendation)

## 1. How storage time is paid today

Each create, extend or growing patch buys storage time, measured in storage-unit-blocks: storage
units multiplied by blocks. It is converted to gas and paid with the rest of the transaction:

```text
storage_gas = ⌈ storage_time × capacity_rate / 1,000,000 ⌉          capacity_rate: micro-gas per storage-unit-block
gasUsed     = compute_gas + storage_gas
fee         = gasUsed × effective_price

to the pool        = storage_gas × base_fee
to block producer  = gasUsed × (effective_price − base_fee)           the tip, storage gas included
```

`storage_gas` is part of the transaction's gas used. It counts towards:

- the transaction's gas limit
- the block gas limit
- the block fullness that EIP-1559 uses to set the next base fee.

## 2. V1 deficiencies

1. **Storage price follows compute congestion.** A user who buys a year of storage during heavy
   traffic pays the burst price for the whole year, though storing the data costs the network the
   same.
2. **Storage purchases crowd out compute.** Buying storage time costs the nodes little work at
   purchase time, yet its gas fills blocks and raises the base fee, so storage buyers make compute
   more expensive for everyone.
3. **Tip increases the storage price.** A user who tips to be included faster pays the tip on the
   storage part too, and the block producer earns it on work it does not do.
4. **`gasUsed` mixes work and rent.** Calibration measures node time against gas, and block
   fullness is meant to signal node load; storage gas distorts both.

## 3. Goals for fix

| | Criterion |
| --- | --- |
| R1 | The storage price should not depend on compute congestion. |
| R2 | Buying storage time should not reduce compute capacity. |
| R3 | Standard wallets and Ethereum tooling can send the transaction. |
| R4 | The cost can be estimated before sending. |
| R5 | Simple to explain and understand. |

Managing database growth is intentionally left out here as this topic should be handled together
with purge design.

## 4. Options

### Option A: Keep storage fees constant by making required gas dynamic

Set the storage price in wei and convert it to gas at the block's base fee, so that storage gas
times the base fee is constant.

```text
storage_price = wei per storage-unit-block    (today: capacity_rate, in micro-gas per storage-unit-block)

storage_gas   = ⌈ storage_time × storage_price / base_fee ⌉
storage paid  = storage_gas × effective_price
              = storage_time
                × storage_price
                × effective_price / base_fee
```

**Pros:**

- One fee and no new interface
- Wallets, `eth_estimateGas` and receipts work as today
- The pool receives a fixed amount per storage-unit-block

**Cons:**

- **Storage still uses block gas.** In quiet blocks, when the base fee is low, storage takes the
  most gas. This reduces compute capacity and raises the base fee.
- **`gasUsed` still mixes compute and storage.**
- **Inaccurate estimates.** Storage gas grows as the base fee falls. A transaction estimated at one
  base fee and included after the base fee dropped may run out of gas.
- **The tip still multiplies storage**, unless storage gas is divided by the effective price, which
  feels messy as the gas amount also depends on each sender's tip.

### Option B: Storage fee market, inspired by blob gas

#### How blob gas works

EIP-4844 gives Ethereum a second fee dimension for blobs.

- Blob gas has its own per-block target and maximum.
- Blob gas doesn't count towards the block's normal gas used.
- The blob base fee follows the blob gas used above target, accumulated as `excess_blob_gas`, and
  like the normal base fee grows exponentially while blocks stay above target.
- A blob transaction (type 3) adds a field `max_fee_per_blob_gas`. The blob fee is taken from the
  balance on top of the gas fee and burned; there is no tip on it.
- Nodes keep blobs for about 18 days. The resource is bandwidth and short-term disk per block.

#### Applied to storage time

Storage time gets its own dimension: a storage base fee in wei per storage-unit-block, its own
target, and a per-transaction maximum storage fee. Storage leaves the block gas limit, and only
storage demand moves the storage price.

**Pros:**

- Clean separation of compute and storage time
- The sender can cap the storage time price

**Cons:**

- **Blobs expire quickly.** Storage time might stay for a long time, no guaranteed short-term
  expiry as for blobs.
- **Spot price is a poor fit.** The blob fee is built to spike and adjust in a short time window. A
  user buying a year of storage locks the spike price in for the year.
- **Wallets cannot send it.** A maximum storage fee needs a new transaction type, with support in
  reth, alloy, the SDK and wallets. Consumer wallets mostly do not support even type 3 for blobs.

### Option C: Storage paid in the transaction value

Storage is paid in the transaction's `value`, compute is paid in gas. ENS registers and renews
`.eth` names this way: `register` and `renew` are payable, a price oracle quotes the rent for a
duration and gas pays only for the compute.

```text
storage_price = wei per storage-unit-block
storage_fee   = ⌈ Σ_ops storage_time × storage_price ⌉    (over batch of entity ops)

gasUsed       = compute_gas                               (no storage gas)

on revert         →  no value taken (e.g. value < storage_fee)
on success        →  storage_fee to the pool
                     value − storage_fee back to sender
```

- **`value` is a cap,** like the gas limit: a patch or extend depends on the entity's size, so the
  sender sends at least the estimate and gets the rest back.
- **Estimation:**
  - `eth_estimateGas` works as today when the request carries the value.
  - A new `arkiv_estimateStorageFee(batch)` returns the required value.
- The SDK can get value and fees from the RPC.
- **Wallets show the payment** as a value sent to the Arkiv system address, separate from the fee.

**Pros:**

- **Independent compute and storage prices**, the two dimensions do not interfere with each other.
- **Best block compute capacity**, buying a lot of storage does not reduce block compute capacity.
- Standard wallets and tooling can work as intended.

**Cons:**

- **SDK changes.** The SDK must also determine and set the value field.

## 5. Comparison

| | A: scaled gas | B: storage fee market | C: value field |
| --- | --- | --- | --- |
| R1: independent of compute congestion | only at zero tip | Ok; storage bursts spike it | Ok |
| R2: does not reduce compute capacity | no: uses block gas, raises the base fee | Ok | Ok |
| R3: wallets and tooling support | Ok | hard, new transaction type, needs SDK upgrade | Ok; the SDK sets the value |
| R4: estimable | unreliable for falling fees | new RPC function | new RPC function |
| R5: explainability | simple | complex | moderate |

## 6. Recommendation

**Option C**:

- it removes all of today's deficiencies
- it works with standard wallets

**Why not option A**: it keeps storage in the block gas limit and allows for unreliable estimates
when base fees fall.

**Why not option B**: it needs a new transaction type, wallet integration is hard and a per-block
spot price is a poor fit for long-term storage.
