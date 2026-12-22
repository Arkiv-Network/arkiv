# Purging expired entities

Every Arkiv entity has an expiry block. From that block on, nobody can read or change the entity, but its data stays in the chain's state until it is purged. Deleting an entity changes the state root, so every node must purge the same entities in the same block.

## What gets purged

In each block, the node looks up the entities that have expired and deletes them, starting with the ones that expired first. Entities that expired in the same block are deleted in the order they were created. If one transaction created several of them, that is the order of its operations.

The lookup uses the state of the parent block. Transactions in the current block can't affect the result, because an expired entity can't be changed, and creating or extending an entity always gives it an expiry in a later block. Every node therefore gets the same list, and a block that purges anything else is invalid.

The purge uses no data outside the chain's state, so a node that restarts or joins from a snapshot has nothing to rebuild.

## The purge budget

The purge budget limits how much gas the purge can use in one block. It is a percentage of the block's gas limit, set in the genesis file.

GolemDB charges for each delete, and those charges count against the budget. Before each delete, the purge tells GolemDB how much of the budget is left. If the delete would cost more than that, GolemDB rejects it without changing the entity, and the purge stops for this block. The work GolemDB did for the rejected delete still counts. The next block starts again from that entity.

If more entities have expired than the budget covers, the rest stay hidden and wait for later blocks. There is no limit on how many entities can expire in the same block, so a very large group can take many blocks to clear.

The budget must be large enough to delete the largest entity the chain allows. Otherwise the purge would get stuck on it. It must also be high enough for the purge to keep up with the entities users create.

## Position in the block

The purge is a protocol transaction that comes right before the user transactions. It lists the entities being deleted, and every node checks that list against its own. Users can't send this transaction, and a block with nothing to purge doesn't include one.

The gas used by the purge is part of the block's `gasUsed`, so the purge and the user transactions share the block's gas limit. The base fee therefore reflects the purge's work too, and can go up while a backlog is being cleared.

A bridge or the Ethereum Economic Zone (EEZ) may later add its own transactions to the block. Bridge transactions go before the purge, and EEZ transactions go after the user transactions. How they share the block's gas with the purge is part of that later work.

## Paying for the purge

Nobody pays at the moment an entity is purged. Instead, the creator should pay for it in advance, when creating the entity. If a later patch makes the entity more expensive to delete, whoever sends the patch should pay the difference. How that is calculated and charged is outside the scope of this document, and the purge doesn't depend on it.
