# Arkiv tokenomics V1: Mumbai Implementation

Checked against commit `36ed9e8` (2026-12-04: where the document and the code disagree, the code is right).

## Summary

Arkiv is a reth-based chain without an EVM. Transactions to the Arkiv system address
`0x4400000000000000000000000000000000000044` carry a batch of entity operations: create, patch,
extend, transfer and delete. Any other transaction is a plain value transfer (e.g. the testnet
faucet). Contract creation is blocked.

- **One fee, as on Ethereum.** Every transaction pays `gasUsed × effective gas price`, with
  EIP-1559's base fee and tip. Wallets and the SDK need nothing special.
- **Throughput is bounded by the block gas limit**: `--builder.gaslimit`, else the genesis `gasLimit`. 
- **Gas has two parts.**
  - *Compute gas* pays for calldata and the database work GolemDB meters.
  - *Storage gas* pays for an entity's size multiplied by the blocks it is kept.
- **Fee targets.**
  - The base-fee share of compute gas is burned (Ethereum standard for compute).
  - Fee tips go to the block producer (Ethereum standard).
  - The base-fee share of storage gas is credited to a pool at the Arkiv system address (Arkiv specific). 
- **All metering/price parameters from the genesis file**: 32 GolemDB weights and 6 Arkiv storage parameters.
  Changing them means a new chain.
- **Today's values are placeholders.** On the dev chain the EIP-7623 calldata floor dominates
  compute, and storage costs about $1.80 per GB-month at 1 gwei and $0.10/GLM.


## 1. Gas

- All gas values are whole numbers and `⌈x⌉` rounds up. 
- Every sum and product is checked: an
overflow ends the transaction deterministically as out of gas.
- `gasUsed` is what the receipt shows and what the sender pays. 

```text
gasUsed     = compute_gas + storage_gas + purge_gas       (purge_gas is always 0 so far; see 1.6)

compute_gas = max(tx_gas + golemdb_cost , floor_gas)
tx_gas      = 21,000 + 4  × tokens                        (EIP-2028)
floor_gas   = 21,000 + 10 × tokens                        (EIP-7623)
tokens      = zero_bytes + 4 × nonzero_bytes              (of the calldata)

storage_gas = ⌈ Σ_ops storage_time × capacity_rate / 1,000,000 ⌉
```


### 1.1 Compute gas

Compute gas is built bottom up, in three levels:

- Level 1: a batch's compute gas includes the sum of its entity operations' costs, `golemdb_cost`.
- Level 2: an entity operation costs `op_cost`, the sum of the GolemDB record writes it makes.
- Level 3: a record write costs `write_cost`, the sum of the cell and index reads and writes it needs.

```text
compute_gas   = max(tx_gas + golemdb_cost , floor_gas)          the batch (one transaction)
golemdb_cost  = Σ over the batch's entity operations:  op_cost
op_cost       = arkiv_op_cost + Σ over the operation's record writes:  write_cost
arkiv_op_cost = 0                                               Arkiv's own charge; none yet (3.1)
```

**Level 2: entity operation → record writes.** Each entity is one GolemDB record. Record operations result in the record writes shown below.

| Entity operation | GolemDB record writes |
| --- | --- |
| create | create the entity record; patch the sender's account record (creation nonce + 1) |
| patch | patch the entity record |
| extend, transfer | patch the entity record's system attributes (expiry, owner) |
| delete | delete the entity record |

Reads are charged where a write needs them: every record write pays for the reads it makes
(`read.key`, `read.cell`, `read.term` in level 3). The executor's own reads, separate GolemDB
`get` calls, cost 0 in GolemDB v1.0.0: the sender's creation nonce once per batch, and each entity
before an operation, to check that it exists, is not expired and belongs to the sender.

**Level 3: record write → cells and index entries.** A record is a list of cells: one per
attribute, plus GolemDB's own cells (the key binding, `#key`, `#meta`). Each indexed attribute is
also an entry in the index. A write's cost is a fixed part for the record plus one part per cell
and per index entry it touches, each including the read it needs (GolemDB's
`docs/golemdb-metering.md`, D2):

```text
write_cost  = admission + record_base + Σ cell_cost + Σ index_cost

admission   = write.admission.base
            + entries inspected × write.admission.entry
            + bytes validated   × write.admission.byte
record_base = read.key                                      (read: look up the record's key binding)
            + write.record.{create | patch | delete}

cell_cost   = read.cell                                     (read: the old value; patch and delete only)
            + write.cell.{create | update | delete}
            + cell_trie_depth × write.cell_trie_update
            + cell bytes written × write.cell_byte

index_cost  = read.term                                     (read: look up the term)
            + write.index.{join | leave}
            + index_trie_depth × write.index_trie_update
            + write.index_term_create                       (only if the term is new)
            + index bytes written × write.index_byte
```

- Which cells a write touches: a create creates every attribute cell plus GolemDB's three own cells;
  a patch reads and updates `#meta` and touches only the attributes it changes; a delete deletes
  every cell. An indexed attribute whose value changes leaves its old term and joins the new one.
- Every name such as `write.cell.create` is one of the 32 GolemDB weights from genesis. GolemDB
  returns each write's cost with its ledger, the count per weight, so `write_cost = Σ count × weight`
  can be checked from the receipt.
- Trie depth is modelled as `⌈log₁₆ N⌉` of the trie's size at block start, capped at 7, so a
  larger database charges slightly more per write.
- Work rolled back by a revert is still charged. Standalone reads, queries and immutable-log rows
  have declared weights but are not metered in execution yet. RPC queries are not charged.
- Arkiv adds no charge of its own (`arkiv_op_cost = 0`). Its in-memory checks, key derivation,
  the receipt and its free check reads above are considered covered by the 21,000 base. Whether
  operations need a base cost of their own is open (section 3.1).
- Event logs, one per successful operation, are not charged yet (section 3.1).

### 1.2 Storage gas

An entity's size, from GolemDB's per-record metadata (`#meta`) over all its attributes, user and
system attributes alike:

```text
storage_units = cell_bytes × cell_byte_units + index_bytes × index_byte_units
              + cells × c_cell + indexed_cells × c_idx

growth        = max(units(written) − units(deleted) , 0)      (for one write)
```

| Operation | Storage time bought, in unit-blocks |
| --- | --- |
| create | `growth × (expires_at − current_block)`; growth is the entity's whole size |
| patch | `growth × (expires_at − current_block)`; a shrinking patch buys nothing, refunds nothing |
| extend | `units_before × (new_expires_at − old_expires_at)` |
| transfer, delete | 0; a delete refunds nothing |

`capacity_rate` is in micro-gas per unit per block. Rounding is applied once per transaction, so a
batch never pays more than the same storage bought in one operation.

### 1.3 Payment

```text
effective_price    = min(max_fee_per_gas , base_fee + max_priority_fee_per_gas)
fee paid by sender = gasUsed × effective_price

burned             = compute_gas × base_fee
to the pool        = storage_gas × base_fee
to block producer  = gasUsed × (effective_price − base_fee)
```

- The sender pays for gas used, not the gas limit, but must be able to afford
  `gas_limit × max_fee_per_gas + value` before execution, as on Ethereum.
- The pool is the balance of the Arkiv system address. Nothing pays out of it yet.
- The base fee follows EIP-1559, with one Arkiv rule: it never falls below the genesis block's
  base fee.

### 1.4 Failures

| Outcome | Gas charged | Storage and entity changes |
| --- | --- | --- |
| Success | `gasUsed` | kept |
| Business-rule revert or undecodable calldata | `min( max(tx_gas + golemdb_cost_so_far, floor_gas), gas_limit)` | none |
| Out of gas or overflow | the whole `gas_limit` | none |

Undecodable calldata runs no operation, so its `golemdb_cost_so_far` is 0 and it pays
`max(tx_gas, floor_gas)`. The
executor checks the gas limit before each operation (compute so far) and after it (compute,
storage and floor). A gas limit below `max(tx_gas, floor_gas)` makes the transaction invalid.

### 1.5 Limits

- **Maximum lifetime.** A create or extend may not set an expiry more than `max_lifetime` blocks
  after the current block. It bounds the remaining lifetime, so an entity can be extended again
  and again, paying as it goes. Expiries never shorten, permanent expiry is refused, and breaking
  the rule reverts with `ExpiryBeyondMaxLifetime`.
- **Size limits** from the genesis `cell_limits` and `record_limits`: name, string and bytes
  lengths, and cells and indexed cells per entity.

### 1.6 Purge

A protocol transaction at the start of every block removes expired entities. Nobody pays for it:

- it removes at most 10 entities (`MAX_PURGE_KEYS`) within a 1M gas limit; the rest wait
- each removal counts a provisional `10,000 + 5,000 × indexed attributes` gas, not a GolemDB cost
- its gas counts towards the block's `gasUsed`

`purge_gas`, a deletion reserve paid at creation, is part of the formula but always 0.

### 1.7 Worked example

With `capacity_rate = 14`, an entity of 1,556 units kept for 3,888,000 blocks (90 days at 2 s):

```text
storage_gas = ⌈1,556 × 3,888,000 × 14 / 10⁶⌉ = ⌈84,696.192⌉ = 84,697 gas  ≈ 0.0000847 GLM at 1 gwei

per unit per 30 days = 14 × 1,296,000 / 10⁶ = 18.144 gas
1 GB for 30 days     = 18.144 × 10⁹ gas = 18.144 GLM at 1 gwei ≈ $1.81 at $0.10/GLM
```

## 2. Getting to calibrated parameters

- **Engine weights** answer *how much work is this?* Tune them by measurement, proportional to
  node time and I/O.
- **Storage parameters** (`capacity_rate`, unit weights, `max_lifetime`) answer *what should
  holding data cost?* Set them from economic targets: price per GB-month, acceptable database
  growth, and the largest entity one transaction should buy.

Steps:

1. **Measure** block build, follower validation and GolemDB commit times (p95/p99) on a local node
   or Kurtosis with rabdi's genesis and a database pre-filled to several months of state.
2. **Calibrate engine weights** by fitting time against ledgers logged with
   `--log.stdout.filter 'arkiv::golemdb::metering=debug'`; then decide whether the calldata floor
   should stay dominant.
3. **Raise the block gas limit** step by step (e.g. 30M → 45M → 60M), keeping a full block under
   about a third of the 2-second slot.
4. **Set storage parameters** from the targets, and check that the largest intended entity fits
   the per-transaction gas limit for its full lifetime.
5. **Repeat on a fresh test chain** for each set of values: pricing cannot change on a running
   chain yet.

## 3. TODO

Every new or changed price parameter goes into the genesis file and so needs a new chain.

### 3.1 Gaps in what is charged

- [ ] **Charge for event logs.** Each successful operation adds an event log to the receipt, and
  nothing pays for it. Decide on a formula: Ethereum's `375 + 375 × topics + 8 × data bytes`
  would be 1,500 to 2,012 gas per Arkiv event. A reverted batch writes no logs, so either charge
  logs on success only, from the batch's results, or keep log gas spent on a revert as Ethereum
  does, as a deliberate choice.
- [ ] **Decide whether Arkiv operations need base costs.** Arkiv's own work per operation
  (in-memory validity checks, key derivation, the receipt entry, and the record reads that check
  existence, expiry and ownership, which GolemDB does not charge) is now assumed covered by the
  21,000 transaction base (1.1). That base is paid once per transaction, so a batch of hundreds of
  operations pays it once. A fixed base cost per operation type (create, patch, extend, transfer,
  delete) would fix that. It must cover only work GolemDB does not already meter, or that work is
  charged twice. Size it from the measurements in section 2, step 1.

### 3.2 Purge

- [ ] **Design and Implement Purging.** 
- [ ] **Make the purge paid.** Replace the `purge_gas` value (now always 0) with a deterministic value that covers the removal of the record and the maintenance of the indexes.

### 3.3 Storage pool

- [ ] **Decide what the pool pays for.** Storage fees accumulate at the Arkiv system address and
  nothing pays out of it.

### 3.4 Calibration and operations

- [ ] **Replace the placeholder values** for the 32 GolemDB weights and the 6 storage parameters by
  following section 2.
- [ ] **Measure the nodes' reserve** beyond the block gas limit, and set `--builder.gaslimit` from it.
- [ ] **Allow pricing to change on a running chain**, e.g. parameters activated at a fork block,
  so calibration does not need a new chain each time.

## 4. Where it is in the code

| What | Where |
| --- | --- |
| Gas meter: compute, floor, storage rounding | `crates/arkiv-tokenomics/src/meter.rs` |
| Storage units | `crates/arkiv-tokenomics/src/units.rs` |
| Storage time per operation, lifetime rule | `crates/arkiv-tokenomics/src/storage_time.rs` |
| Host parameters, read from genesis | `crates/arkiv-tokenomics/src/schedule.rs` |
| Batch execution and metering per operation | `crates/arkiv-reth-executor/src/arkiv.rs` (`run_batch`, `stage_op`) |
| Calldata gas, settlement, pool credit | `crates/arkiv-reth-executor/src/lib.rs` (`tx_gas`, `floor_gas`, `charge_sender`, `credit_pool`) |
| Per-block pricing snapshot | `crates/arkiv-reth-executor/src/lib.rs` (`BlockPricing`) |
| Base-fee floor | `crates/arkiv-reth-chainspec/src/lib.rs` (`next_block_base_fee`) |
| Purge transaction | `crates/arkiv-reth-payload-builder/src/lib.rs` (`protocol_transaction`) |
| Provisional costs: purge, plus `PlaceholderCost` for stores that report no costs (in-memory, prefill) | `crates/arkiv-interfaces/src/gas.rs` |
| GolemDB weights and their cost formulas | GolemDB repository: `crates/metering`, `docs/golemdb-metering.md` |
| Genesis format | `docs/genesis-spec.md` |
