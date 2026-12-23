//! Entities read and written as native store records.
//!
//! # Read modes
//!
//! Both [`ReadMode`]s are honourable here. `Store::get` accepts either target, so
//! `ViewWithOverlay` reads through the branch (seeing this view's staged writes)
//! and `ViewOnBase` reads the origin commit.
//!
//! # The commitment
//!
//! [`GolemStateView::digest`] is `Store::branch_digest`, unchanged. That value becomes
//! the block's state root, which is the whole reason entities are laid out by
//! [`entity_records`] — a spec-level mapping — rather than by this crate.

use alloc::vec::Vec;

use arkiv_interfaces::entity::Entity;
use arkiv_interfaces::entity_records::{self, RecordError};
use arkiv_interfaces::primitives::EntityAddress;
use arkiv_interfaces::statemanager::{
    Commitment, EntityDeletion, EntityStore, EntityUpdates, ReadMode, StoredEntity,
};
use arkiv_interfaces::store::{Budget, CellChange, CellName, Metered, Receipt, Store, StoreError};

use crate::view::{GolemStateView, ViewError};

/// Why an entity operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntityError {
    /// The store rejected the read or write.
    Store(StoreError),
    /// A record could not be mapped to or from an entity.
    Record(RecordError),
    /// The key is reserved for an account, where no
    /// entity is written.
    AccountKey(EntityAddress),
}

impl From<StoreError> for EntityError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<RecordError> for EntityError {
    fn from(error: RecordError) -> Self {
        Self::Record(error)
    }
}

/// Merge `next` onto `base` so the result is still net-against-base.
///
/// A field `next` does not mention keeps `base`'s value; one it does mention wins.
/// Two writes to the same entity in one view therefore collapse into the single
/// entry [`EntityStore::get_uncommitted_deltas`] promises, rather than two the
/// consumer would have to fold itself.
fn merge(base: &mut EntityUpdates, next: EntityUpdates) {
    base.entity = next.entity;
    // A delete is terminal: nothing after it in the same view can un-delete, because
    // a later create is a different entity lifecycle, not a field update.
    base.delete = next.delete;
    if next.creator.is_some() {
        base.creator = next.creator;
    }
    if next.owner.is_some() {
        base.owner = next.owner;
    }
    if next.created_at.is_some() {
        base.created_at = next.created_at;
    }
    if next.updated_at.is_some() {
        base.updated_at = next.updated_at;
    }
    if next.expires_at.is_some() {
        base.expires_at = next.expires_at;
    }
    if next.creation_flags.is_some() {
        base.creation_flags = next.creation_flags;
    }
    if next.attributes.is_some() {
        base.attributes = next.attributes;
    }
}

impl<S: Store> GolemStateView<S> {
    /// Read an entity with its record's size, or `None` if it does not exist
    /// at that read mode. The receipt is kept either way. A full read always
    /// carries the size, so a record without one is a store fault. A reserved
    /// key holds no entity, so it reads as `None` without a read.
    fn get_stored(
        &self,
        address: EntityAddress,
        read: ReadMode,
    ) -> Result<Metered<Option<StoredEntity>>, EntityError> {
        self.read_stored(address, read, None)
    }

    /// The entity with its record's size, read whole or only the cells
    /// `projection` names: with [`entity_records::system_projection`], the
    /// entity without its attributes.
    fn read_stored(
        &self,
        address: EntityAddress,
        read: ReadMode,
        projection: Option<&[CellName]>,
    ) -> Result<Metered<Option<StoredEntity>>, EntityError> {
        let Some(key) = entity_records::record_key(address) else {
            return Ok(Metered::new(None, Receipt::default()));
        };
        let record = self.store.get(self.target(read), key, projection, None)?;
        let stored = record
            .value
            .as_ref()
            .map(|record| {
                Ok::<_, EntityError>(StoredEntity {
                    entity: entity_records::from_record(record)?,
                    meta: record.meta.ok_or(StoreError::Internal)?,
                })
            })
            .transpose()?;
        Ok(Metered::new(stored, record.receipt))
    }

    /// [`get_stored`](Self::get_stored), without the size.
    fn get(
        &self,
        address: EntityAddress,
        read: ReadMode,
    ) -> Result<Metered<Option<Entity>>, EntityError> {
        Ok(self
            .get_stored(address, read)?
            .map(|found| found.map(|stored| stored.entity)))
    }

    /// Apply `updates` to an entity, creating it if it does not exist, and
    /// return the combined receipt of its read and write. An absent delete
    /// succeeds with a zero receipt until failed-call receipts are supported.
    /// Errors do not roll back writes; the caller owns the transaction frame.
    fn update(&mut self, updates: EntityUpdates) -> Result<Metered<()>, EntityError> {
        let address = updates.entity;
        // A write there would land on the account's or the schedule's record.
        let Some(key) = entity_records::record_key(address) else {
            return Err(EntityError::AccountKey(address));
        };

        if updates.delete {
            // Absent is not an error: a view may tombstone something it also
            // created, and the net delta is still a deletion.
            let deleted = match self.store.delete(self.branch, key, None, None) {
                Ok(deleted) => deleted,
                Err(StoreError::NotFound) => Metered::new((), Receipt::default()),
                Err(error) => return Err(error.into()),
            };
            self.record(address, updates);
            return Ok(deleted);
        }

        // An update that leaves the attributes alone, a transfer's or an
        // extend's, writes only the system cells it sets, without reading the
        // record first. A patch of an absent record fails, and the
        // read-modify-write below creates it instead.
        if updates.attributes.is_none() {
            let changes: Vec<(CellName, CellChange)> =
                entity_records::system_cells_set_by(&updates)?
                    .into_iter()
                    .map(|(name, cell)| (name, CellChange::Set(cell)))
                    .collect();
            if !changes.is_empty() {
                match self.store.patch(self.branch, key, None, changes, None) {
                    Ok(written) => {
                        self.record(address, updates);
                        return Ok(Metered::new((), written.receipt));
                    }
                    Err(StoreError::NotFound) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }

        // Read-modify-write through the overlay, so two updates in one view compose.
        let existing = self.get(address, ReadMode::ViewWithOverlay)?;
        let mut entity = existing.value.clone().unwrap_or_default();
        updates.apply_to(&mut entity);
        let cells = entity_records::to_cells(&entity)?;

        let written = match existing.value {
            None => self.store.create(self.branch, key, cells, None)?.receipt,
            Some(previous) => {
                // Patch rather than replace, and remove the cells that are no longer
                // there: an attribute dropped from the entity must leave the record,
                // or it stays queryable and the index answers with a ghost.
                let previous_cells = entity_records::to_cells(&previous)?;
                let mut changes: Vec<(CellName, CellChange)> = cells
                    .iter()
                    .map(|(name, cell)| (name.clone(), CellChange::Set(cell.clone())))
                    .collect();
                for (name, _) in &previous_cells {
                    if !cells.iter().any(|(kept, _)| kept == name) {
                        changes.push((name.clone(), CellChange::Remove));
                    }
                }
                self.store
                    .patch(self.branch, key, None, changes, None)?
                    .receipt
            }
        };
        self.record(address, updates);
        let mut receipt = existing.receipt;
        receipt.accumulate(&written);
        Ok(Metered::new((), receipt))
    }

    fn delete_with_budget(
        &mut self,
        address: EntityAddress,
        budget: Budget,
    ) -> Result<EntityDeletion, EntityError> {
        let Some(key) = entity_records::record_key(address) else {
            return Err(EntityError::AccountKey(address));
        };
        match self.store.delete(self.branch, key, None, Some(budget)) {
            Ok(deleted) => {
                self.record(address, EntityUpdates::deletion(address));
                Ok(EntityDeletion::Deleted {
                    cost: deleted.receipt.cost,
                })
            }
            Err(StoreError::OutOfBudget { spent }) => Ok(EntityDeletion::OverBudget { spent }),
            Err(error) => Err(error.into()),
        }
    }

    fn record(&mut self, address: EntityAddress, updates: EntityUpdates) {
        self.staged
            .entry(address)
            .and_modify(|base| merge(base, updates.clone()))
            .or_insert(updates);
    }

    /// The net-against-base change per touched entity, ascending.
    fn uncommitted_deltas(&self) -> Vec<EntityUpdates> {
        self.staged.values().cloned().collect()
    }
}

impl<S: Store> EntityStore for GolemStateView<S> {
    type Error = ViewError;

    fn get_entity_with_meta(
        &self,
        address: EntityAddress,
        read: ReadMode,
    ) -> Result<Metered<Option<StoredEntity>>, Self::Error> {
        self.get_stored(address, read).map_err(Into::into)
    }

    fn get_entity_system_fields(
        &self,
        address: EntityAddress,
        read: ReadMode,
    ) -> Result<Metered<Option<StoredEntity>>, Self::Error> {
        self.read_stored(address, read, Some(&entity_records::system_projection()))
            .map_err(Into::into)
    }

    fn update_entity(&mut self, updates: EntityUpdates) -> Result<Metered<()>, Self::Error> {
        self.update(updates).map_err(Into::into)
    }

    fn delete_entity(
        &mut self,
        address: EntityAddress,
        budget: Budget,
    ) -> Result<EntityDeletion, Self::Error> {
        self.delete_with_budget(address, budget).map_err(Into::into)
    }

    fn get_uncommitted_deltas(&self) -> Result<Vec<EntityUpdates>, Self::Error> {
        Ok(self.uncommitted_deltas())
    }

    /// The writes are already on the branch; what clears is the delta log,
    /// which only this view keeps.
    fn commit_store(&mut self) -> Result<Commitment, Self::Error> {
        self.staged.clear();
        self.shared_commitment()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;
    use alloc::vec;
    use arkiv_interfaces::entity::{Attribute, AttributeValue, CreationFlags};

    fn entity(key: u8) -> Entity {
        Entity {
            key: [key; 32],
            creator: [1; 20],
            owner: [2; 20],
            created_at: 1,
            updated_at: 1,
            expires_at: 100,
            creation_flags: CreationFlags::NONE,
            attributes: vec![
                Attribute::unindexed(b"body".to_vec(), AttributeValue::Bytes(vec![key])),
                Attribute::new(b"level".to_vec(), AttributeValue::Int(10)),
            ],
        }
    }

    use arkiv_golemdb::GolemDbStore;
    use arkiv_interfaces::primitives::UserBalance;
    use arkiv_interfaces::statemanager::AccountBalancesStore;
    use arkiv_interfaces::store::{ReadTarget, RecordKey};

    use crate::view::tests::{priced_view, view};

    #[test]
    fn a_created_entity_reads_back_through_the_overlay() {
        let mut view = view();
        view.update(EntityUpdates::create(entity(1)))
            .expect("create");
        let back = view
            .get([1; 32], ReadMode::ViewWithOverlay)
            .expect("read")
            .value;
        assert_eq!(back, Some(entity(1)));
    }

    #[test]
    fn base_reads_do_not_see_staged_writes() {
        // The distinction the two read modes exist for. `ViewOnBase` must answer as
        // of the origin commit even after this view has written.
        let mut view = view();
        view.update(EntityUpdates::create(entity(1)))
            .expect("create");
        assert_eq!(
            view.get([1; 32], ReadMode::ViewOnBase).expect("read").value,
            None
        );
        assert!(
            view.get([1; 32], ReadMode::ViewWithOverlay)
                .expect("read")
                .value
                .is_some()
        );
    }

    /// A deletion is made for its exact cost. For less, nothing changes and
    /// what it spent stays within the budget.
    #[test]
    fn a_deletion_keeps_to_its_budget() {
        let created = || {
            let mut view = priced_view();
            view.update(EntityUpdates::create(entity(1)))
                .expect("create");
            view
        };
        let cost = created()
            .update(EntityUpdates::deletion([1; 32]))
            .expect("delete")
            .receipt
            .cost;
        let mut view = created();
        let before = view.uncommitted_deltas();

        let short = Budget(cost.0 - 1);
        match view.delete_entity([1; 32], short) {
            Ok(EntityDeletion::OverBudget { spent }) => assert!(spent.0 <= short.0),
            other => panic!("{other:?}"),
        }
        let read = view.get([1; 32], ReadMode::ViewWithOverlay).expect("read");
        assert_eq!(read.value, Some(entity(1)));
        assert_eq!(view.uncommitted_deltas(), before);

        assert_eq!(
            view.delete_entity([1; 32], Budget(cost.0)),
            Ok(EntityDeletion::Deleted { cost })
        );
        assert!(view.uncommitted_deltas()[0].delete, "not staged as deleted");
        assert!(view.delete_entity([1; 32], Budget(cost.0)).is_err());
    }

    #[test]
    fn a_partial_update_leaves_other_fields_alone() {
        let mut view = view();
        view.update(EntityUpdates::create(entity(1)))
            .expect("create");
        view.update(EntityUpdates {
            entity: [1; 32],
            owner: Some([9; 20]),
            ..Default::default()
        })
        .expect("update");
        let back = view
            .get([1; 32], ReadMode::ViewWithOverlay)
            .expect("read")
            .value
            .unwrap();
        assert_eq!(back.owner, [9; 20]);
        assert_eq!(
            back.attributes,
            entity(1).attributes,
            "untouched fields survive"
        );
    }

    #[test]
    fn a_dropped_attribute_leaves_the_record() {
        // If a removed attribute's cell lingers, the index keeps matching it and the
        // query answers with an entity that no longer has the attribute.
        let mut view = view();
        view.update(EntityUpdates::create(entity(1)))
            .expect("create");
        view.update(EntityUpdates {
            entity: [1; 32],
            attributes: Some(vec![]),
            ..Default::default()
        })
        .expect("update");
        let back = view
            .get([1; 32], ReadMode::ViewWithOverlay)
            .expect("read")
            .value
            .unwrap();
        assert!(back.attributes.is_empty());

        let record = view
            .store
            .get(
                ReadTarget::Branch(view.branch),
                entity_records::record_key([1; 32]).unwrap(),
                None,
                None,
            )
            .expect("get")
            .into_value()
            .unwrap();
        assert!(
            record.cell("level").is_none(),
            "the cell itself must be gone"
        );
    }

    #[test]
    fn deleting_removes_the_record() {
        let mut view = view();
        view.update(EntityUpdates::create(entity(1)))
            .expect("create");
        view.update(EntityUpdates::deletion([1; 32]))
            .expect("delete");
        assert_eq!(
            view.get([1; 32], ReadMode::ViewWithOverlay)
                .expect("read")
                .value,
            None
        );
    }

    #[test]
    fn deleting_something_absent_is_not_an_error() {
        let mut view = view();
        view.update(EntityUpdates::deletion([7; 32]))
            .expect("tombstone without a record");
    }

    const ACCOUNT: [u8; 20] = [0xaa; 20];

    /// A view where `ACCOUNT` holds a balance, and the key its record sits at.
    fn funded_account() -> (GolemStateView<GolemDbStore>, EntityAddress) {
        let mut view = view();
        view.set_balance(ACCOUNT, UserBalance::from_u64(500))
            .expect("fund");
        (view, RecordKey::from_address(ACCOUNT).0)
    }

    #[test]
    fn an_account_key_holds_no_entity() {
        // The account's record is there, but it is not an entity's, so it is
        // not even read.
        let (view, key) = funded_account();
        let read = view.get(key, ReadMode::ViewWithOverlay).expect("read");
        assert_eq!(read.value, None);
        assert_eq!(read.receipt, Receipt::default());
    }

    #[test]
    fn an_entity_write_to_an_account_key_is_refused() {
        // A delete there would take the account's balance and nonces with it.
        let (mut view, key) = funded_account();
        assert_eq!(
            view.update(EntityUpdates::deletion(key)),
            Err(EntityError::AccountKey(key))
        );
        assert_eq!(
            view.update(EntityUpdates::create(Entity { key, ..entity(1) })),
            Err(EntityError::AccountKey(key))
        );
        assert_eq!(
            view.get_balance(ACCOUNT, ReadMode::ViewWithOverlay)
                .expect("balance"),
            UserBalance::from_u64(500)
        );
    }

    #[test]
    fn two_writes_to_one_entity_collapse_into_one_delta() {
        // The trait promises one net-against-base entry per touched entity. Two
        // entries would make a consumer fold them itself, which is exactly the bug
        // the contract exists to prevent.
        let mut view = view();
        view.update(EntityUpdates::create(entity(1)))
            .expect("create");
        view.update(EntityUpdates {
            entity: [1; 32],
            owner: Some([9; 20]),
            ..Default::default()
        })
        .expect("update");

        let deltas = view.uncommitted_deltas();
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].owner, Some([9; 20]), "the later write wins");
        assert_eq!(
            deltas[0].attributes,
            Some(entity(1).attributes),
            "the earlier one is not lost"
        );
    }

    #[test]
    fn deltas_come_back_in_ascending_entity_order() {
        let mut view = view();
        for key in [3u8, 1, 2] {
            view.update(EntityUpdates::create(entity(key)))
                .expect("create");
        }
        let keys: Vec<u8> = view
            .uncommitted_deltas()
            .iter()
            .map(|d| d.entity[0])
            .collect();
        assert_eq!(keys, vec![1, 2, 3]);
    }

    #[test]
    fn a_delete_after_a_write_nets_to_a_deletion() {
        let mut view = view();
        view.update(EntityUpdates::create(entity(1)))
            .expect("create");
        view.update(EntityUpdates::deletion([1; 32]))
            .expect("delete");
        let deltas = view.uncommitted_deltas();
        assert_eq!(deltas.len(), 1);
        assert!(deltas[0].delete);
    }

    #[test]
    fn an_unrepresentable_attribute_name_is_reported() {
        let mut view = view();
        let mut bad = entity(1);
        bad.attributes = vec![Attribute::new(vec![0xff, 0xfe], AttributeValue::Int(1))];
        assert_eq!(
            view.update(EntityUpdates::create(bad)),
            Err(EntityError::Record(RecordError::AttributeNameNotUtf8))
        );
    }

    #[test]
    fn a_string_attribute_survives_the_round_trip() {
        let mut view = view();
        let mut with_str = entity(1);
        with_str.attributes = vec![Attribute::new(
            b"name".to_vec(),
            AttributeValue::Str(String::from("bob")),
        )];
        view.update(EntityUpdates::create(with_str.clone()))
            .expect("create");
        assert_eq!(
            view.get([1; 32], ReadMode::ViewWithOverlay)
                .expect("read")
                .value,
            Some(with_str)
        );
    }
}
