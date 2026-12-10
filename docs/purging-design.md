# Purging expired entities

Status: draft for review. Tracked in [#379] and [#380].

## Summary

Every entity has an expiry block. From that block on the entity is dead: no read returns it, and a
write to it fails as if it had never existed. It stays stored until the purge takes it out of the
chain's state, and since that changes the state root, every node has to remove the same entities in
the same block without being told which.

We propose that every node purges at the end of each block, after its transactions, oldest expiry
first, with a cursor in the state recording how far it has got. The budget is 20% of the gas limit
plus the compute gas the transactions left unused. Entities that do not fit wait, invisible, for
the next block, and nothing about the purge appears in the block.

Only at the end of a block is it known how much room its transactions left. That lets the purge keep
up with any load the fee market can sustain while no block does more than 1.2 times the work of a
full one. A fixed budget before the transactions has to give up one of the two.

## Requirements

An entity passes through these states, and this document is about the purge.

```mermaid
flowchart LR
  C["created"] --> L["live<br/>reads find it, writes work"]
  L -->|"expiry block is reached<br/>(a rule, nothing runs)"| D["dead, still in state<br/>reads do not find it<br/>writes fail"]
  D -->|"purge<br/>(every node, the same way)"| G["gone from state<br/>and from the state root"]
  G -->|"history pruning<br/>(GolemDB, each node on its own)"| X["gone from disk"]
```

The purge must guarantee, after every block:

1. No read, and no operation's success or failure, depends on how far the purge has got.
2. Only dead entities are removed, each one whole.
3. What a block removes follows from the parent block's state, the block and the chain's settings
   alone. A block that removes anything else is invalid.
4. Dead entities are removed oldest expiry first, then in creation order, and none is passed over.
5. The purge's work in a block has a fixed maximum, and so has the block's total.
6. The purge takes nothing from users: no block space, no change to the base fee, and not the expiry
   a writer asked for.
7. A restart, a crash, a re-org or a node joining from a snapshot needs nothing rebuilt, because the
   purge keeps no memory outside the chain's state.
8. Nothing the purge meets can make a block invalid.

And over time, under any load the fee market can sustain, the number of dead entities stays bounded
and none waits for ever.

Freeing disk space is left to GolemDB's history pruning, and erasure is not promised: past blocks
still hold the entity. Proofs of query results are not designed for.

## Design

The design adds one value to the chain's state and one step to the end of every block. The value,
`purge_cursor`, is the oldest expiry block that may still hold entities; every entity that expired
before it is gone. It lives in a reserved GolemDB record, so the state root covers it, and starts at
1.

The step runs on every node after the block's last transaction. It looks up the entities whose
expiry block is the cursor, through GolemDB's `$expiresAt` index, and deletes them in creation
order. When none are left, the cursor moves to the next expiry block. The step ends when the cursor
passes the current block or the budget runs out.

The budget is the minimum budget, 20% of the gas limit, plus the compute gas the block's
transactions left unused. Compute gas pays for work in the block; storage gas pays for keeping bytes
over time and is not counted, since it causes no work in the block. The purge adds nothing to the
block's gas used, so it takes no block space and does not move the base fee.

At the end of block `N` every node runs:

```
minimum = max(purge_min_share * gas_limit,
              cost of removing the largest entity + purge_read_cost)
budget  = minimum + (gas_limit - compute gas used by the block's transactions)
c       = purge_cursor

while c <= N and budget >= purge_read_cost:
    budget -= purge_read_cost
    page = next page of entities whose $expiresAt is c,
           read from the parent block's state, in record-ID order
    for entity in page:
        if entity is no longer in the state: skip it
        cost = delete(entity, limit = budget)
        if the delete did not fit: stop        # c stays where it is
        budget -= cost
    if that was the last page for c:
        c += 1                                 # this expiry block is clear

purge_cursor = c
```

`purge_min_share` (0.2) and `purge_read_cost`, the charge for one lookup, are set at genesis.

The lookup reads the parent block's state, since GolemDB queries see only committed state, so every
node selects the same entities. That is still right at the end of the block: every entity in an
expiry block up to `N` was dead throughout block `N`, and writes to dead entities fail, so the
block's transactions cannot have changed what the lookup returns.

The purge stops at the first entity that does not fit rather than skip it, so that the order does
not depend on sizes. GolemDB refuses a delete over its limit and writes nothing, so the minimum
budget never falls below the largest removal plus one lookup: at most about 930,000 gas at today's
limits, against 6 million at a 30 million gas limit.

An entity the lookup returns but that is already gone is skipped, so the purge cannot fail a block.
Nothing about it travels in the block: a validator runs the same step, and a block whose producer
purged differently, or not at all, has a different state root and is rejected.

Each entity prepays its removal when it is created. A delete's cost depends only on how many fields
the record stores and how many of them are indexed, counts GolemDB keeps in every record's `#meta`,
so the creating transaction prices it with GolemDB's deletion formula, plus a margin against later
price changes. A patch that raises the counts pays the difference.

## An example

Take a gas limit of 30 million and entities with four indexed attributes and a 1 KiB payload, which
cost about 85,000 gas each to remove. When the transactions use half the gas limit, the purge has 6
million plus the 15 million left unused, room for about 240 removals, so unless more expire at once
each entity goes in its expiry block.

Now suppose an application gave 900 entities the same expiry block, 1000. From block 1000 no query
returns them. If blocks stay half full, the purge removes about 240 in each of blocks 1000 to 1002
and the rest in block 1003. If every block is full, it has only the minimum budget, about 70
removals per block, and the last go in block 1012. Either way the chain holds dead entities for a
few blocks, and no read or write result shows it.

Such waves happen: on rabdi, Arkiv's test network, at least 30,000 entities expired within a few
hours of a burst of writes. Without a budget, removing 100,000 entities due in one block would take
about 17 seconds, eight blocks' time.

## Why this budget

Removal work cannot arrive faster than entities are created, and the fee market keeps blocks about
half full on average, since a higher average makes the base fee climb without end. A removal costs
up to about as much as the creation did: we measured 0.17 to 0.97 of its cost, the least for
entities with a large payload, since a delete pays nothing per byte. So if every transaction is a
create, which anyone can choose, the purge needs about half the gas limit per block to keep up. This
assumes the payment for removal does not count in block gas.

A fixed 20% falls short: in half-full blocks of the example's creates, about 115 entities are
created per block and 20% removes about 70. A purge before the transactions cannot know how heavy
the block will be, so to keep up it must reserve about half the gas limit in every block. A fixed
60% does, and meets every requirement, but then a block can do 1.6 times the work of a full one.
Nodes are sized for the gas limit plus the purge, so on the same hardware the gas limit has to be a
quarter lower, for good, to cover a load the fee market makes rare. A fixed 60% is still the
strongest alternative, simpler than this design, and the one to fall back to if running at the end
proves unacceptable.

To keep the heaviest block near a full one, the budget has to shrink when the transactions are
heavy, which is known only after they have run. The other way is to take from users, their block
space or their expiry, as the alternatives below do. Of keeping up, bounded blocks, taking nothing
from users and running first, a design can have three; we give up running first.

Running first would mean an entity is gone before the transactions of its expiry block run. Here it
is still stored while they run, and the expiry rule refuses any write to it, as it must in every
design, since a backlog leaves dead entities in the state.

The cost of this design is one weak case. If blocks stay more than about 1.2 / (1 + r) full, where r
is a removal's cost over its creation's, 73% for the example's entity, the purge falls behind. The
fee market does not let such a run last: at 75% full the base fee rises about 6% per block, and the
backlog drains once the run ends. After 100 full blocks on test nodes it was 52,000 entities behind,
and clear 44 blocks later.

The chart shows what each budget removed per block on test nodes, and how long a backlog takes to
clear.

![How fast each purge strategy clears a backlog of expired entities](purging-rates.svg)

## Alternatives considered

### A cap on entities per expiry block

[#351] allows at most 128 entities per expiry block. A write aimed at a full one is recorded with the
next block that has room, up to 64 blocks later, and fails after that. Every block then removes
exactly what expires in it, and the state never holds a dead entity. But a writer no longer gets the
expiry it asked for, and what it gets depends on what others wrote. In our model, 95% of writes fail
when they share one end date, and someone who fills each coming expiry block makes 98% of other
users' writes fail, for 55% of each block.

### Purging first, with gas taken from users

Pawel's earlier proposal purges at the start of the block with up to 80% of the gas limit whenever
anything is due, leaving users the rest. It keeps up under every load, and no block does more than a
full one's work. Users pay: on test nodes, while 30,000 expired entities waited, 14 of the 36
transactions offered per block got in, and whoever makes a million entities expire at once holds
everyone to a fifth of the block for 1,056 blocks. Its back-pressure, a storage price that rises
while the purge lags and a refusal of creates above a limit, lets the same wave price out or block
everyone's writes.

## Limits and open questions

Lookups slow down in a very large expiry block. GolemDB reads the whole list of entities sharing an
expiry block before it cuts a page, so a lookup took 22 ms with a million of them, against a flat
`purge_read_cost`. Beyond that size the purge needs GolemDB to return the first entries of a list
without reading all of it.

GolemDB charges a delete by the fields it removes, not by their bytes, so the bound of 1.2 times a
full block holds in gas but not in time: an entity with large values takes longer to remove than its
cost says. Bounding that belongs to GolemDB's cost model or to a limit on entity size.

A refused write to an expired entity costs more gas before the purge than after, because the write
reads the record first and a stored record costs more to read than a missing one. Gas used therefore
shows how far the purge has got, the one place the design falls short of the first guarantee.
Charging a refused write the same either way would close it.

Open questions:

1. The minimum share. 20% caps the heaviest block at 1.2 times a full one and removes about 70 of
   the example's entities in a full block. The least that keeps up is about 6%, since blocks leave
   nearly half the gas limit unused on average. Both depend on the removal ratio, to be pinned with
   the price schedule and measured on a node.
2. Storage between expiry and purge. The storage payment ends at expiry, but nodes keep the entity
   until it is purged. With this budget the gap is nil in ordinary blocks and bounded after a wave,
   but who pays for it is open.
3. How the payment for removal is charged, and whether it counts in block gas. If it does, blocks
   hold fewer creates, a smaller fixed budget before the transactions can keep up, and this design
   should be revisited.

[#351]: https://github.com/Arkiv-Network/arkiv/pull/351
[#379]: https://github.com/Arkiv-Network/arkiv/issues/379
[#380]: https://github.com/Arkiv-Network/arkiv/issues/380
