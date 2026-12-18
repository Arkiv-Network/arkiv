# Purging expired entities

Working notes for the purging discussion: the requirements a purge has to meet, the current implementation, the proposals in [purging-design.md](purging-design.md) and [pawel-pruning-spec-v0.2.md](pawel-pruning-spec-v0.2.md), and a new purge bucket proposal.

## Contents

- [Requirements](#requirements)
- [Approaches](#approaches)
  - [Current implementation (main)](#current-implementation-main)
  - [purging-design](#purging-design)
  - [Pawel's proposal (v0.2)](#pawels-proposal-v02)
  - [Purge bucket proposal (inspired by Krakow discussions)](#purge-bucket-proposal-inspired-by-krakow-discussions)
- [How the approaches meet the requirements](#how-the-approaches-meet-the-requirements)

## Requirements

Compiled from purging-design's requirements, Pawel's normative rules and the discussion so far. R1–R9 are hard requirements; R10–R13 are where the designs trade off.

**Correctness**

- **R1. Invisible to users.** No read, and no operation's success or failure, depends on how far the purge has got. Known gap in every design: a refused write to an expired entity costs more gas while the entity is still stored.
- **R2. Only expired entities, each whole.**
- **R3. Deterministic and verifiable.** What a block removes follows from the parent block's state, the block and the chain's settings alone. Validators re-derive it and reject a block that removes anything else, or less. The producer has no discretion.
- **R4. Fixed order.** Oldest expiry first, then record-ID order. No expired entity is passed over for a cheaper one.
- **R5. No memory outside the chain's state.** Restarts, crashes, re-orgs and nodes joining from a snapshot need nothing rebuilt.
- **R6. Can't invalidate a block.** Nothing the purge meets, such as an entity that's already gone, makes a block invalid.

**Bounds and liveness**

- **R7. Bounded block work.** Transactions plus purge stay within the node capacity `C_block`, the work per block that nodes are sized for, in gas and ideally in time. Each design states where its gas limit sits relative to `C_block`; R7 and R11 are compared as fractions of `C_block`.
- **R8. Progress every block.** While any expired entity is still stored, each block removes at least one.
- **R9. Digests every possible backlog**. Writers can accumulate expiries over months and concentrate them in one block, so the removal work that can expire within any window of a fixed length must not exceed what the purge is guaranteed to remove in such a window, plus a fixed constant. Every expired entity is then removed within a bounded number of blocks, independent of `max_lifetime`.

**Economics and compatibility**

- **R10. Removal is prepaid** by the creator; a patch that raises the cost pays the difference.
- **R11. Users keep their block space.** The purge takes as little of `C_block` as possible from transactions, with a guaranteed minimum share, and doesn't change the expiry a writer asked for.
- **R12. A wave's cost falls on whoever creates it**, not on unrelated users.
- **R13. Constant transaction gas.** The header's `gas_limit` is exactly the space available to transactions, so reth's executor, gas estimation, `eth_feeHistory`, wallets and the base fee work unchanged, no transaction that fits the header limit is rejected because of a hidden reserve, and capacity is predictable.

## Approaches

### Current implementation (main)

Each block opens with a protocol transaction, `purgeExpired(bytes32[])` from `PURGE_CALLER` (signed with a key kept in the source code; the executor rejects this call from anyone else), with a fixed gas limit of 1M (`PURGE_GAS_LIMIT`) and at most 10 keys (`MAX_PURGE_KEYS`) ([arkiv-bindings](../crates/arkiv-bindings/src/lib.rs#L138-L146), [payload builder](../crates/arkiv-reth-payload-builder/src/lib.rs#L574-L600), [executor](../crates/arkiv-reth-executor/src/lib.rs#L631-L636)).

- **Selection:** the producer picks keys from a node-local SQLite table, the "pruning map", ordered by expiry then entity ID. If the map is stale or the query takes over 100 ms, the purge is empty ([chain_pruning_map.rs](../crates/arkiv-reth-payload-builder/src/chain_pruning_map.rs)).
- **Validation:** validators only check the transaction's form and that each key has expired, so a producer can skip entities or purge nothing ([executor](../crates/arkiv-reth-executor/src/lib.rs#L1012-L1070)).
- **Cost:** `purge_cost` = 10,000 + 5,000 per indexed attribute, counted as ordinary block gas. Creators don't pay for removal yet: `purge_gas` is always 0 ([gas.rs](../crates/arkiv-interfaces/src/gas.rs#L30-L38)).
- **Throughput:** at most 10 entities per block; a wave of 100,000 takes 10,000 blocks.

Like Pawel's proposal, it runs first and takes gas from transactions, here up to 1M (~1.7% of 60M); unlike it, the producer chooses what to purge.

### purging-design

[purging-design.md](purging-design.md): an end-of-block purge with a `purge_cursor` in state, oldest expiry first. Its budget is 20% of the gas limit plus the compute gas the transactions left unused, outside block gas used, so nodes are sized for `C_block` = 1.2× the gas limit. It stops at the first entity that doesn't fit and skips entities already gone. Nothing about the purge goes into the block; validators compare state roots. Removal is prepaid from the `#meta` counts. Weak case: it falls behind in long runs of blocks more than ~70% full; the fallback is a fixed 60% budget at the start of the block.

Core property: only at the end of a block is it known how much room the transactions left. A budget that grows with that room lets the purge keep up with any load the fee market sustains while no block does more than 1.2× a full one's work. A fixed budget before the transactions has to give up one of the two (keeping up needs about 60%, so 1.6× block work), unless it takes gas from users as Pawel's proposal does. 

### Pawel's proposal (v0.2)

[pawel-pruning-spec-v0.2.md](pawel-pruning-spec-v0.2.md): a start-of-block purge driven by a sorted query for due entities (retention window `W`, default 0). Whenever anything is due it may use up to 80% of the block's gas, taken from transactions. It stops at the first delete that doesn't fit, which requires GolemDB to leave the state unchanged on a delete over budget. A receipt `(pruned, G_prune)` is part of the block. Removal is prepaid by simulating the delete; backpressure comes from a storage price multiplier on the backlog `L(H)` and refusal of creates above `N_max`.

- **Assumption about `L(H)`.** The spec defines it as the removal work of entities due at H, but increments it on creation and patch. This doc reads it as a counter per `prune_at` block, summed up to H, so entities not yet due don't count. The R12 assessment below rests on this reading.
- **Shared precondition:** the sorted query with a limit and the `count` in every block need GolemDB to answer without reading the whole due set, as the cursor designs do (see the precondition under purge buckets).
- **Open question:** does `G_prune` count toward the block's gas used for EIP-1559? What is the intention?

### Purge bucket proposal (inspired by Krakow discussions)

An extension of purging-design that prevents an expiry bomb from building up instead of dealing with it afterwards. 

The load the purge faces at any block was created by writes up to `max_lifetime` earlier, so backpressure applied when it arrives (a higher base fee, or Pawel's storage price multiplier) hits whoever transacts then, comes too late to shrink the backlog, and charges transactions that add no removal work. Buckets apply it at write time instead, to the writer, priced by the bucket the entity will expire in.

This is the core difference from Pawel's proposal: buckets price or refuse a concentration of expiries when it's written, while Pawel's design accepts it and absorbs it later by taking up to 80% of the block from users. The price of buckets is that they sell only the guaranteed capacity, so a burst that a quiet chain could absorb is priced as if blocks were full.

The proposal leaves open whether the purge runs before or after the block's transactions; its guarantee holds either way (see "To decide or watch").

**Design**

- **Purge:** purging-design's cursor purge with a guaranteed budget `P_block` per block (plus the leftover gas should it run after the transactions). Like both other designs, it stops at the first entity that doesn't fit, relying on Pawel's engine requirement that a delete over budget leaves the state unchanged.
- **Buckets:** `bucket = expiry / bucket_blocks`. Each bucket keeps, in state, the accumulated `#meta` params of the entities expiring in it (entity count, fields, indexed attributes), so its removal cost can be recomputed under the current cost schedule. How each operation updates them is in the table under Pricing. A bucket's totals can be dropped once the cursor has passed it.
- **Node capacity:** the gas limit defines the space for transactions (R13) and `P_block` comes on top, so `C_block` = gas limit + `P_block`, whether the purge runs before or after the transactions.
- **Purge bucket capacity:** `P_bucket = P_block × bucket_blocks`. Not all of it goes into removals: each block can leave up to the largest removal unused (the purge stops at the first entity that doesn't fit), and lookups cost gas. Only `bucket_cap = P_bucket − safety_margin` is sold, so that everything sold is guaranteed to be removed.
- **Create throughput:** removal work added averages at most `bucket_cap / bucket_blocks` per block. This intentionally caps sustained create throughput at what the purge can remove.

**Pricing.** A write always pays its removal work. If the entity operation hits a crowded bucket, premiums are applied:

```
removal_cost = gas to remove the entity                          (#meta formula)
fill         = accumulated removal cost for bucket / bucket_cap  (0 = empty, 1 = full)

base         = removal_cost                                      (at any fill value)
premium      = removal_cost × (multiplier − 1)                   (0 for fill ≤ threshold)

multiplier   = 1                                                 (fill ≤ threshold)
             = max_multiplier ^ exponent                         (threshold < fill ≤ 1)
exponent     = (fill − threshold) / (1 − threshold)

fill > 1  →  the transaction reverts
```

| Operation | Bucket accounting | Base | Premium |
|---|---|---|---|
| Create | Add params to `bucket(expiry)` | `removal_cost` | At the bucket's fill after the write |
| Patch, cost goes up | Add the increase | The increase | On the increase, at its bucket's fill after the write |
| Patch, cost goes down | Subtract the decrease | None, no refund | None |
| Extend | Move params to the new bucket | None, already paid | Full premium of the new bucket, no credit for the old one |
| Transfer | No change | None | None |
| Delete | Subtract params | None, no refund | None |

- **Fill after the write.** Accurate enough, since one transaction barely moves a bucket's fill.
- **At the cap,** a write that would push a bucket's fill past 1 reverts the whole transaction, keeping multi-operation transactions atomic; the sender pays as for any failed operation.
- **No refunds, no credits.** Lowering a bucket's fill returns nothing. An extend gets no credit for the premium paid to the old bucket: a credit would act as a refund, and crediting at the old bucket's current fill would let space bought cheaply in a quiet bucket move into a crowded one for free.
- **Both parts are transaction gas,** through `purge_gas`. Writes into crowded buckets therefore take block space and raise the base fee for everyone; this is accepted to keep a single charge that standard tooling understands. Like any gas, the premium is paid at the transaction's gas price: the base-fee part is burned, and the priority fee (tip) goes to the block builder. Builders earn the same tip per gas as on any other gas, so they have no particular reason to favour writes into crowded buckets.
- **Visible in advance.** `arkiv_estimateGas` reports base and premium separately, so applications can pick a cheaper expiry and see a revert coming.
- **Integer arithmetic** via EIP-4844's `fake_exponential`.

**Starting parameters.** To be settled by load and performance experiments, not fixed estimates:

| Parameter | Value | At a 60M gas limit |
|---|---|---|
| `P_block` | 20% of the gas limit (purging-design's minimum share) | 12M |
| `C_block` | gas limit + `P_block` | 72M |
| `bucket_blocks` | 20,000 | |
| `P_bucket` | `P_block × bucket_blocks` | 240B |
| `safety_margin` | 10% of `P_bucket`, a placeholder until the detailed design derives a sound value | 24B |
| `bucket_cap` | `P_bucket − safety_margin` | 216B |
| `threshold` | 50% | |
| `max_multiplier` | 100 (doubles about every 7.5% of fill above the threshold) | |

- **Create throughput:** with the placeholder margin, about 10.8M gas of removal work per block, about 360 creates of 30,000-gas entities.
- **Charge for a 30,000-gas removal:**

  | Bucket fill | Multiplier | Charge (base + premium), in gas |
  |---|---|---|
  | ≤ 50% | 1 | 30,000 |
  | 60% | 2.5 | 75,000 |
  | 75% | 10 | 300,000 |
  | 90% | 40 | 1.2M |
  | 100% | 100 | 3M |

- **Gas limits:** a write into a full bucket uses 3M gas, 5% of a 60M block. Under the per-transaction cap (EIP-7825, ~16.7M), very large entities are refused near a full bucket while small ones still fit, so crowded buckets fill with small entities. If that's unwanted, lower `max_multiplier` or cap the premium for large entities.

**Proof that it meets R9.** Assumptions:

- **A1. Bucket cap.** The entities whose expiry block falls in a bucket cost at most `bucket_cap` to remove, in total.
- **A2. Guaranteed purge.** In every block the purge has a budget of `P_block` and stops only at an entity that doesn't fit, or when nothing expired is left. What it spends on lookups or leaves unused over a bucket's blocks is at most `safety_margin`, so it removes at least `bucket_cap` over them, or everything that has expired. This holds before the transactions (`P_block` reserved) and after them (`P_block` guaranteed).
- **A3. Order.** Oldest expiry first.

**Claim.** At the end of each bucket's blocks, at most `bucket_cap` is waiting to be purged, all of it from that bucket.

**Proof, bucket by bucket.** Before the first bucket nothing is waiting. Suppose the claim holds at the end of bucket k−1. During bucket k's blocks at most `2 × bucket_cap` is waiting: at most `bucket_cap` left from bucket k−1, plus at most `bucket_cap` expiring in bucket k (A1). Either:

1. **The purge never clears everything during bucket k.** It removes at least `bucket_cap` (A2), oldest first (A3), so bucket k−1's leftover goes first. At most `bucket_cap` remains, all from bucket k.
2. **The purge clears everything at some block of bucket k.** What remains expired after that block: at most `bucket_cap` (A1), all from bucket k.

So the backlog never exceeds `2 × bucket_cap`, the purge is never more than one bucket behind, and no expired entity waits more than 2 buckets, regardless of `max_lifetime` or how expiries are spread within a bucket.

**What the proof relies on in practice:**

- Every write that adds removal work counts against the cap: create, cost-raising patch and extend.
- The purge charges each removal with exactly the cost formula used for bucket accounting.
- The purge gets its full `P_block` in every block.
- Every cost-schedule change comes with a proof that it's safe for the purge design: no bucket's recomputed removal cost exceeds `bucket_cap`, and `safety_margin` still covers what the purge can leave unused or spend on lookups under the new costs.
- **Precondition (shared by all designs):** GolemDB returns a page of an expiry block's entities without reading the whole list. Otherwise lookup time grows with the expiry block's size while its gas doesn't, and one expiry block can hold a whole bucket (~7.2 million entities at 30,000 gas), so the bounds hold in gas but not in time (R7).

**Left to the detailed design:**

- **The removal cost model and `largest_removal`.** One formula, used by both the bucket accounting and the purge's metering. `largest_removal` must follow from protocol limits on entities (such as `ENTITY_MAX_ATTRIBUTES`), enforced at create and patch.
- **A sound `safety_margin`.** It has to cover, over a bucket's blocks, the removal each block can leave unused and every lookup the purge makes, under the cost schedule in force. The 10% above is a placeholder.

**To decide:**

- **Purge before or after the transactions.** The proof holds either way; the choice is about how `P_block` is provided and how fast a backlog drains in practice:

  | | After the transactions (end of block) | Before the transactions (start of block) |
  |---|---|---|
  | Budget per block | `P_block` + gas the transactions left unused | `P_block` only |
  | Worst-case block work | `C_block` = gas limit + `P_block` | The same |
  | A typical backlog | Usually cleared within its expiry block | Drains at the guaranteed rate |
  | R13, constant transaction gas | Kept | Kept only if `P_block` is reserved in every block, even when nothing has expired |
  | Expired entity during its expiry block | Still stored while that block's transactions run, but invisible to them | Removed before the transactions, if it fits |

- **`bucket_blocks`:** smaller buckets tighten the 2-bucket bound but mean more counters and more abrupt price changes at bucket edges.
- **`threshold` and `max_multiplier`:** set from real data so normal use stays at the base price. 50% is conservative, since `bucket_cap` counts only the guaranteed budget and, after the transactions, leftover gas usually adds several times more. Popular expiry dates (end of month, end of year) will cost more.
- **Refusal at the cap:** a writer refused at a full bucket must pick another expiry, a small break of R11 in an extreme case.
- **Removal cost of an owner's delete, suggested to be always 0.** The creator prepaid removal, so a delete that charges its own removal work pays for it a second time. Making it 0 needs no state per entity. To check: the delete's removal work still runs in the block and must stay bounded (R7), even though nobody pays gas for it then.

## How the approaches meet the requirements

| | Current (main) | purging-design | Pawel | Purge buckets |
|---|---|---|---|---|
| R3 Deterministic, no discretion | No, the producer picks | Yes | Yes | Yes |
| R4 Fixed order | Not enforced | Yes | Yes | Yes |
| R5 Nothing outside state | No, node-local pruning map | Yes, cursor in state | Yes, query on state | Yes, cursor and bucket totals in state |
| R6 Can't invalidate a block | Yes, skips missing entities | Yes, skips missing entities | Yes, a missing entity can't occur, since it queries live state | Yes, skips missing entities |
| R7 Block work within `C_block` | Yes, gas limit = `C_block` | Yes, gas limit = `C_block`/1.2 | Yes, gas limit = `C_block` | Yes, gas limit = `C_block` − `P_block` (`C_block`/1.2 at 20%), before or after |
| R8 Progress every block | No, the producer may purge nothing | Yes, minimum ≥ largest removal | Yes, `C_max ≤ G_cap` | Yes, `P_block` covers the largest removal plus lookups |
| R9 Digests every possible backlog | No, 10 entities per block | Partly: drains once blocks average below ~70% full, but nothing bounds a wave, so the wait grows with `max_lifetime`, and sustained fuller blocks have no bound | Partly: every backlog drains, since 80% of the block exceeds the removal work users can add meanwhile, but a wave built over T blocks takes about r × T / 0.8 blocks (r = removal over create cost), so the bound grows with `max_lifetime` | Yes, no entity waits more than 2 buckets |
| R10 Prepaid | No | Yes, `#meta` formula | Yes, simulated delete | Yes, `#meta` formula |
| R11 Users' share of `C_block`, typical / worst | ~98% / ~98% | ~83% / ~83% | ~100% minus what is due / 20% during a wave | ~83% / ~83%, before or after. Writes refused only at a full bucket |
| R12 Wave paid by its creator | No | No, nobody pays | No: everyone gets less block space and pricier creates, and above `N_max` creates and extends are refused, so unrelated users can lose entities they couldn't extend | Mostly: writers to a crowded bucket pay, but the premium, as gas, also raises the base fee |
| R13 Constant transaction gas | Yes | Yes | No | Yes; before the transactions only if `P_block` stays reserved when nothing has expired |

R1 and R2 hold in all four, with the gas gap noted under R1. In every design an unexpected engine error during the purge is a consensus fault; R6 covers what the purge can meet in normal operation.
