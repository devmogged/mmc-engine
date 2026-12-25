//! Physical inventory-change witnesses. Never grant an advancement from a container result,
//! a cursor, or a speculative craft callback.
use super::predicate::{CriterionConditions, InventoryItemSnapshot};
use crate::entity::player::Player;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::Inventory;
use pumpkin_inventory::native_menu::PlayerSnapshot;
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_inventory::screen_handler::{ScreenHandlerBehaviour, ScreenHandlerListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

type Item = InventoryItemSnapshot<'static>;

fn item(stack: &ItemStack) -> Option<Item> {
    (!stack.is_empty()).then_some((stack.item.registry_key, u32::from(stack.item_count), &[]))
}

#[derive(Default)]
struct Contents {
    items: Vec<Item>,
    full: usize,
    empty: usize,
}

impl Contents {
    fn record(&mut self, stack: Option<&ItemStack>) {
        if let Some((stack, item)) = stack.and_then(|stack| item(stack).map(|item| (stack, item))) {
            self.items.push(item);
            self.full += usize::from(stack.item_count >= stack.get_max_stack_size());
        } else {
            self.empty += 1;
        }
    }

    fn observed(inventory: &PlayerInventory) -> Option<Self> {
        // Do not acquire a blocking lock inside a screen callback or accept a partial snapshot.
        let main = inventory.main_inventory.try_read().ok()?;
        let equipment = inventory.entity_equipment.try_lock().ok()?;
        let mut contents = Self::default();
        for stack in main.iter() {
            contents.record(Some(stack));
        }
        for slot in inventory.equipment_slots.values() {
            contents.record(equipment.equipment.get(slot));
        }
        Some(contents)
    }
}

struct Change {
    changed: Vec<Item>,
    contents: Option<Contents>,
}

impl Change {
    fn matches(&self, conditions: &CriterionConditions) -> bool {
        match conditions {
            CriterionConditions::InventoryChanged(pred) => self.contents.as_ref().map_or_else(
                || {
                    // An exact single-stack event never depends on other slots unless the
                    // criterion has slot bounds. Don't fill missing inventory facts with zeroes.
                    pred.slots.is_none()
                        && pred.items.len() <= 1
                        && pred.matches(&[], &self.changed, 0, 0, 0)
                },
                |contents| {
                    pred.matches(
                        &contents.items,
                        &self.changed,
                        contents.full,
                        contents.empty,
                        contents.items.len(),
                    )
                },
            ),
            CriterionConditions::Custom { .. } => true,
            _ => false,
        }
    }
}

pub(in crate::entity::player) struct InventoryListener {
    inventory: Arc<PlayerInventory>,
    pending: Mutex<Vec<Change>>,
    dirty: AtomicBool,
}

impl InventoryListener {
    pub(in crate::entity::player) fn new(inventory: Arc<PlayerInventory>) -> Self {
        Self {
            inventory,
            pending: Mutex::default(),
            dirty: AtomicBool::new(false),
        }
    }

    fn queue(&self, change: Change) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(change);
        self.dirty.store(true, Ordering::Release);
    }

    pub(in crate::entity::player) fn record_committed(
        &self,
        before: &PlayerSnapshot,
        after: &PlayerSnapshot,
    ) {
        let mut changed = Vec::new();
        let mut contents = Contents::default();
        let mut any_changed = false;
        let mut record = |old: Option<&ItemStack>, next: Option<&ItemStack>| {
            contents.record(next);
            let old = old.filter(|stack| !stack.is_empty());
            let next = next.filter(|stack| !stack.is_empty());
            let same = match (old, next) {
                (None, None) => true,
                (Some(old), Some(next)) => {
                    old.item_count == next.item_count && old.are_items_and_components_equal(next)
                }
                _ => false,
            };
            if !same {
                any_changed = true;
                changed.extend(next.and_then(item));
            }
        };

        for (old, next) in before.main().iter().zip(after.main()) {
            record(Some(old), Some(next));
        }
        for slot in self.inventory.equipment_slots.values() {
            record(
                before.equipment().equipment.get(slot),
                after.equipment().equipment.get(slot),
            );
        }
        if any_changed {
            self.queue(Change {
                changed,
                contents: Some(contents),
            });
        }
    }

    pub(in crate::entity::player) fn publish(&self, player: &Player) {
        if !self.dirty.load(Ordering::Acquire) {
            return;
        }
        let Ok(advancements) = player.advancements.try_lock() else {
            // Don't drop a witnessed acquisition if a save or another award is still in progress.
            return;
        };
        self.dirty.store(false, Ordering::Relaxed);
        let events =
            std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
        if player.is_connectionless_actor() || events.is_empty() {
            return;
        }
        // The individual layout and changed-stack witnesses stay paired, even for several
        // menu changes in one tick. Award only outside the menu and inventory locks.
        Player::dispatch_criterion_event(advancements, "minecraft:inventory_changed", |cond| {
            events.iter().any(|change| change.matches(cond))
        });
    }
}

impl ScreenHandlerListener for InventoryListener {
    fn on_slots_changed(&self, handler: &ScreenHandlerBehaviour, changed: &[usize]) {
        let owner: Arc<dyn Inventory> = self.inventory.clone();
        let mut owned = changed
            .iter()
            .copied()
            .filter(|&i| {
                let slot = &handler.slots[i];
                !slot.is_recipe_result() && Arc::ptr_eq(&owner, &slot.get_inventory())
            })
            .peekable();
        if owned.peek().is_none() {
            return;
        }
        self.queue(Change {
            changed: owned
                .filter_map(|i| item(&handler.tracked_stacks[i]))
                .collect(),
            contents: Contents::observed(&self.inventory),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::player::advancement::predicate::InventoryChangedPredicate;
    use serde_json::json;

    #[test]
    fn committed_menu_witness_ignores_selection_and_recognizes_exact_owned_cells() {
        use pumpkin_data::item::Item as NativeItem;
        let live = Arc::new(PlayerInventory::new(Arc::default(), Arc::default()));
        let listener = InventoryListener::new(Arc::clone(&live));
        let before = PlayerSnapshot::capture(&live);
        live.set_selected_slot(1);
        listener.record_committed(&before, &PlayerSnapshot::capture(&live));
        assert!(!listener.dirty.load(Ordering::Acquire));

        live.main_inventory.write().unwrap()[0] = ItemStack::new(16, &NativeItem::ENDER_PEARL);
        let after = PlayerSnapshot::capture(&live);
        listener.record_committed(&before, &after);
        let pearl = CriterionConditions::InventoryChanged(InventoryChangedPredicate::from_value(
            &json!({"items":[{"items":"minecraft:ender_pearl"}],"slots":{"full":1,"occupied":1}}),
        ));
        let local = CriterionConditions::InventoryChanged(InventoryChangedPredicate::from_value(
            &json!({"items":[{"items":"minecraft:ender_pearl"}]}),
        ));
        let mut pending = listener.pending.lock().unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].matches(&pearl));
        pending.clear();
        drop(pending);

        live.main_inventory.write().unwrap()[1] = ItemStack::new(1, &NativeItem::STICK);
        listener.record_committed(&after, &PlayerSnapshot::capture(&live));
        assert!(!listener.pending.lock().unwrap()[0].matches(&local));
    }

    #[test]
    fn slot_bounds_use_actual_item_caps_and_the_same_observed_broadcast() {
        use pumpkin_data::item::Item as NativeItem;
        let single = CriterionConditions::InventoryChanged(InventoryChangedPredicate::from_value(
            &json!({"items":[{"items":"minecraft:diamond_pickaxe"}],"slots":{"full":2,"occupied":3,"empty":1}}),
        ));
        let pick = ItemStack::new(1, &NativeItem::DIAMOND_PICKAXE);
        let mut contents = Contents::default();
        for stack in [
            &pick,
            &ItemStack::new(16, &NativeItem::ENDER_PEARL),
            &ItemStack::new(7, &NativeItem::STICK),
        ] {
            contents.record(Some(stack));
        }
        contents.record(None);
        let mut event = Change {
            changed: vec![item(&pick).unwrap()],
            contents: Some(contents),
        };
        assert!(event.matches(&single));
        event.changed = vec![("stick", 7, &[])];
        assert!(!event.matches(&single));
        event.contents = None;
        assert!(!event.matches(&single));
    }

    #[test]
    fn unrelated_pickup_does_not_earn_a_retained_item_but_multi_uses_inventory() {
        let mechanism: Item = ("create:precision_mechanism", 1, &[]);
        let sticks: Item = ("stick", 8, &[]);
        let make = |items| {
            CriterionConditions::InventoryChanged(InventoryChangedPredicate::from_value(
                &json!({"items": items}),
            ))
        };
        let single = make(json!([{"items":"create:precision_mechanism"}]));
        let count = make(json!([{"items":"minecraft:stick","count":{"min":8}}]));
        let multi =
            make(json!([{"items":"minecraft:stick"}, {"items":"create:precision_mechanism"}]));
        let mut event = Change {
            changed: vec![sticks],
            contents: Some(Contents {
                items: vec![mechanism, sticks],
                full: 0,
                empty: 39,
            }),
        };
        assert!(!event.matches(&single));
        assert!(event.matches(&count));
        assert!(event.matches(&multi));
        event.changed = vec![mechanism];
        assert!(event.matches(&single));
        assert!(!event.matches(&count));
        event.changed.clear(); // real slot emptied
        assert!(!event.matches(&single));
        assert!(event.matches(&multi));
        event.contents = None;
        assert!(!event.matches(&multi));
    }
}
