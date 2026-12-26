//! Player inventory screen handler.
//!
//! This module handles the player's inventory screen (opened with E key).
//! It includes:
//! - The 2x2 crafting grid (inventory crafting)
//! - Armor slots (head, chest, legs, feet)
//! - Main inventory (27 slots)
//! - Hotbar (9 slots)
//! - Offhand slot
//!
//! # Slot Layout
//!
//! The player screen handler uses the following slot indices:
//! - 0: Crafting result
//! - 1-4: Crafting grid (2x2)
//! - 5-8: Armor slots (head, chest, legs, feet)
//! - 9-35: Main inventory
//! - 36-44: Hotbar
//! - 45: Offhand

use super::player_inventory::PlayerInventory;
use crate::crafting::crafting_inventory::CraftingInventory;
use crate::crafting::crafting_screen_handler::{
    CraftingScreenHandler, ResultSlot, recipe_result_cycling_enabled,
};
use crate::crafting::recipes::{RecipeFinderScreenHandler, RecipeInputInventory};
use crate::inventory::Inventory;
use crate::screen_handler::{
    InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, SlotClickEffects,
};
use crate::slot::{ArmorSlot, NormalSlot, Slot};
use pumpkin_data::data_component_impl::{EquipmentSlot, EquipmentType, EquippableImpl};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::screen::WindowType;
use pumpkin_protocol::java::server::play::SlotActionType;
use std::any::Any;
use std::sync::Arc;

/// Screen handler for the player's inventory.
///
/// Manages the player's inventory UI including crafting, armor, and
/// the main inventory. This is the default screen shown when pressing E.
pub struct PlayerScreenHandler {
    /// Core screen handler behavior (slots, sync ID, listeners).
    behaviour: ScreenHandlerBehaviour,
    /// The 2x2 crafting grid inventory.
    crafting_inventory: Arc<dyn RecipeInputInventory>,
    result_slot: Option<Arc<ResultSlot>>,
    // Only used behind a physical owner/cursor/grid checkpoint. The ordinary
    // immediate player handler cannot operate this appended cargo layout.
    worn_cargo_trial: bool,
}

impl RecipeFinderScreenHandler for PlayerScreenHandler {}

impl CraftingScreenHandler<CraftingInventory> for PlayerScreenHandler {}

// TODO: Fully implement this
impl PlayerScreenHandler {
    /// Disconnect saves the remaining cursor together with the inventory. Do
    /// not turn a retained native-menu cursor into an unjournaled item entity
    /// merely because the player has no free inventory slot.
    pub fn close_for_disconnect(&mut self, player: &dyn InventoryPlayer) {
        {
            let mut cursor = self
                .behaviour
                .cursor_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !cursor.is_empty() {
                player.get_inventory().insert_stack_anywhere(&mut cursor);
                if cursor.is_empty() {
                    *cursor = ItemStack::EMPTY.clone();
                }
            }
        }
        self.drop_inventory(player, self.crafting_inventory.clone());
    }

    /// Equipment slot order for armor display.
    const EQUIPMENT_SLOT_ORDER: [EquipmentSlot; 4] = [
        EquipmentSlot::HEAD,
        EquipmentSlot::CHEST,
        EquipmentSlot::LEGS,
        EquipmentSlot::FEET,
    ];

    /// Checks if a slot index is in the hotbar.
    ///
    /// Hotbar slots are 36-44 in the protocol (0-indexed 36-44).
    #[must_use]
    pub fn is_in_hotbar(slot: u8) -> bool {
        (36..=45).contains(&slot)
    }

    /// Gets a slot by its index.
    pub fn get_slot(&self, slot: usize) -> Arc<dyn Slot> {
        self.behaviour.slots[slot].clone()
    }

    /// Creates a new player screen handler.
    ///
    /// # Arguments
    /// - `player_inventory` - The player's inventory
    /// - `window_type` - The window type (usually None for player inventory)
    /// - `sync_id` - The synchronization ID
    pub fn new(
        player_inventory: &Arc<PlayerInventory>,
        window_type: Option<WindowType>,
        sync_id: u8,
        provider: Option<Arc<dyn crate::crafting::recipe_provider::RecipeProvider>>,
    ) -> Self {
        let crafting_inventory: Arc<dyn RecipeInputInventory> =
            Arc::new(CraftingInventory::new(2, 2));

        let mut player_screen_handler = Self {
            behaviour: ScreenHandlerBehaviour::new(sync_id, window_type),
            crafting_inventory: crafting_inventory.clone(),
            result_slot: None,
            worn_cargo_trial: false,
        };

        let result =
            player_screen_handler.add_recipe_slots(crafting_inventory, provider, player_inventory);
        player_screen_handler.result_slot = Some(result);

        // Add armor slots (head, chest, legs, feet)
        for i in 0..4 {
            player_screen_handler.add_slot(Arc::new(ArmorSlot::new(
                player_inventory.clone(),
                39 - i,
                Self::EQUIPMENT_SLOT_ORDER[i].clone(),
            )));
        }

        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();

        // Add main inventory and hotbar
        player_screen_handler.add_player_slots(&player_inventory);

        // Offhand slot (index 40 in player inventory, 45 in screen handler)
        // TODO: onEquipStack callback for offhand
        player_screen_handler.add_slot(Arc::new(NormalSlot::new(player_inventory.clone(), 40)));

        player_screen_handler
    }

    /// Append the real 27 cargo slots to the real player menu's existing
    /// result, crafting grid, armor, main, hotbar and offhand layout. The cargo
    /// inventory is a trial owned by a caller's durable physical item menu;
    /// it must implement its actual insertion filter. Do not install this
    /// trial by itself as a live unmodified client window.
    pub fn attach_worn_cargo_trial(&mut self, cargo: Arc<dyn Inventory>) -> bool {
        if self.worn_cargo_trial
            || self.behaviour.slots.len() != 46
            || cargo.size() != 27
            || self.window_type().is_some()
        {
            return false;
        }
        for index in 0..26 {
            self.add_slot(Arc::new(
                NormalSlot::new(cargo.clone(), index).with_inventory_filter(),
            ));
        }
        self.add_slot(Arc::new(NormalSlot::new(cargo, 26).with_inventory_filter()));
        self.worn_cargo_trial = true;
        true
    }

    /// Move the actual ordinary native 2×2 grid to the acknowledged worn
    /// player view. Only the current screen transition calls this exact
    /// preimage-checked operation; do not drop or duplicate its ingredients.
    pub fn detach_grid_for_worn_cargo(&mut self, expected: &[ItemStack]) -> bool {
        let actual = self.crafting_grid();
        if self.worn_cargo_trial
            || expected.len() != 4
            || actual.len() != 4
            || actual.iter().zip(expected).any(|(a, b)| !a.are_equal(b))
        {
            return false;
        }
        for index in 0..4 {
            self.crafting_inventory
                .set_stack(index, ItemStack::EMPTY.clone());
        }
        self.crafting_inventory.mark_dirty();
        // CraftingInventory::mark_dirty is a no-op. A base menu resumed
        // after real grid transfer must not retain its old cached result.
        if let Some(result) = &self.result_slot {
            result.refill_output();
        }
        true
    }

    /// Reproject the actual full ordered 2×2 preimage onto a private trial.
    /// Empty slots are part of the grid image; never compact it for matching.
    pub fn replace_worn_trial_grid(&mut self, grid: &[ItemStack]) -> bool {
        if !self.worn_cargo_trial || grid.len() != 4 {
            return false;
        }
        for (index, stack) in grid.iter().enumerate() {
            self.crafting_inventory.set_stack(index, stack.clone());
        }
        self.crafting_inventory.mark_dirty();
        // All projection and rollback paths require a fresh result for
        // this exact grid before any private click or full sync. The
        // ordinary listener is intentionally not relied on during trials.
        if let Some(result) = &self.result_slot {
            result.refill_output();
        }
        true
    }

    fn insert_worn_group(&self, stack: &mut ItemStack, range: std::ops::Range<usize>) -> bool {
        let before = stack.item_count;
        // The released worn inventory tries all matching compatible stacks
        // in the group first, then fills eligible empty slots in order.
        if stack.is_stackable() {
            for index in range.clone() {
                if stack.is_empty() {
                    break;
                }
                let slot = self.get_slot(index);
                let mut current = slot.get_stack();
                let cap = slot
                    .get_max_item_count_for_stack(&current)
                    .min(stack.get_max_stack_size());
                let amount = cap.saturating_sub(current.item_count).min(stack.item_count);
                if !current.is_empty()
                    && amount > 0
                    && self.behaviour.can_put_in_slot(index)
                    && current.are_items_and_components_equal(stack)
                    && slot.can_insert(&stack.copy_with_count(stack.item_count.min(cap)))
                {
                    current.increment(amount);
                    stack.decrement(amount);
                    slot.set_stack(current);
                }
            }
        }
        for index in range {
            if stack.is_empty() {
                break;
            }
            let slot = self.get_slot(index);
            let amount = slot
                .get_max_item_count_for_stack(stack)
                .min(stack.item_count);
            if amount > 0
                && self.behaviour.can_put_in_slot(index)
                && slot.get_stack().is_empty()
                && slot.can_insert(&stack.copy_with_count(amount))
            {
                slot.set_stack(stack.split(amount));
                slot.mark_dirty();
            }
        }
        stack.item_count != before
    }

    fn move_worn_cargo(
        &self,
        stack: &mut ItemStack,
        source: usize,
        equipment: &EquipmentSlot,
    ) -> bool {
        let preferred = if equipment.slot_type() == EquipmentType::HumanoidArmor {
            usize::try_from(8 - equipment.get_entity_slot_id())
                .ok()
                .filter(|slot| (5..9).contains(slot))
        } else if matches!(equipment, EquipmentSlot::OffHand(_)) {
            Some(45)
        } else {
            None
        };
        let empty_preferred = preferred.filter(|slot| self.get_slot(*slot).get_stack().is_empty());
        // A partial success in the first group prevents fallback for this
        // invocation; the actual native QUICK_MOVE outer repeat is unchanged.
        worn_cargo_groups(source, empty_preferred).is_some_and(|groups| {
            groups
                .into_iter()
                .any(|range| self.insert_worn_group(stack, range))
        })
    }

    #[must_use]
    pub fn crafting_grid(&self) -> Vec<ItemStack> {
        self.result_slot
            .as_ref()
            .map_or_else(Vec::new, |slot| slot.grid_snapshot())
    }

    /// The exact transient inventory behind a currently payable native result.
    ///
    /// The action must still hold this screen and compare the full observed grid.
    pub fn crafting_payment_input(&self) -> Option<Arc<dyn RecipeInputInventory>> {
        if !self.result_slot.as_ref()?.exposes_paid_result() {
            return None;
        }
        Some(self.crafting_inventory.clone())
    }

    #[must_use]
    pub fn selected_recipe_id(&self) -> Option<String> {
        self.result_slot.as_ref()?.selected_recipe_id()
    }

    pub fn select_crafting_recipe(&self, ordinal: usize) -> bool {
        self.result_slot
            .as_ref()
            .is_some_and(|slot| slot.select_recipe(ordinal))
    }

    pub fn select_crafting_recipe_by_id(&self, id: &str) -> bool {
        self.result_slot
            .as_ref()
            .is_some_and(|slot| slot.select_recipe_by_id(id))
    }
}

/// Exact group order of the released 73-slot worn cargo menu. Preferred
/// empty native armor/offhand has no secondary group even on refusal.
fn worn_cargo_groups(
    source: usize,
    preferred: Option<usize>,
) -> Option<Vec<std::ops::Range<usize>>> {
    if source >= 73 {
        return None;
    }
    if source < 9 || source == 45 {
        return Some(vec![9..45, 46..73]);
    }
    if let Some(slot) = preferred {
        if !(5..9).contains(&slot) && slot != 45 {
            return None;
        }
        return Some(std::iter::once(slot..slot + 1).collect());
    }
    Some(if source < 36 {
        vec![46..73, 36..45]
    } else if source < 45 {
        vec![9..36, 46..73]
    } else {
        vec![36..45, 9..36]
    })
}

#[test]
fn worn_cargo_group_order_uses_actual_player_layout() {
    assert_eq!(worn_cargo_groups(0, None), Some(vec![9..45, 46..73]));
    assert_eq!(worn_cargo_groups(45, None), Some(vec![9..45, 46..73]));
    assert_eq!(worn_cargo_groups(9, None), Some(vec![46..73, 36..45]));
    assert_eq!(worn_cargo_groups(44, None), Some(vec![9..36, 46..73]));
    assert_eq!(worn_cargo_groups(72, None), Some(vec![36..45, 9..36]));
    assert_eq!(
        worn_cargo_groups(9, Some(6)),
        Some(std::iter::once(6..7).collect())
    );
    assert_eq!(
        worn_cargo_groups(40, Some(45)),
        Some(std::iter::once(45..46).collect())
    );
    assert_eq!(worn_cargo_groups(73, None), None);
}

#[test]
fn worn_cargo_projection_and_native_base_detach_refresh_stable_recipe_epoch() {
    use crate::{
        SimpleInventory, crafting::recipe_provider::RecipeProvider,
        entity_equipment::EntityEquipment,
    };
    use pumpkin_data::item::Item;
    use pumpkin_protocol::codec::recipe::DynamicRecipe;
    use std::sync::Mutex;

    // The mutable server provider has a stable nonzero revision. A dirty
    // ingredient must still invalidate its result even without a reload.
    struct StableRecipeProvider;
    impl RecipeProvider for StableRecipeProvider {
        fn get_dynamic_recipes(&self) -> Arc<[DynamicRecipe]> {
            Arc::from(Vec::<DynamicRecipe>::new())
        }
        fn recipe_revision(&self) -> Option<u64> {
            Some(7)
        }
    }
    let gear = [
        (36, EquipmentSlot::FEET),
        (37, EquipmentSlot::LEGS),
        (38, EquipmentSlot::CHEST),
        (39, EquipmentSlot::HEAD),
        (40, EquipmentSlot::OFF_HAND),
    ]
    .into_iter()
    .collect();
    let inventory = Arc::new(PlayerInventory::new(
        Arc::new(Mutex::new(EntityEquipment::new())),
        Arc::new(gear),
    ));
    let provider: Arc<dyn RecipeProvider> = Arc::new(StableRecipeProvider);
    let log = ItemStack::new(1, &Item::OAK_LOG);
    let empty = vec![ItemStack::EMPTY.clone(); 4];
    let mut grid = empty.clone();
    grid[0] = log.clone();
    let mut extended = PlayerScreenHandler::new(&inventory, None, 1, Some(provider.clone()));
    assert!(extended.attach_worn_cargo_trial(Arc::new(SimpleInventory::new(27))));
    assert!(extended.replace_worn_trial_grid(&grid));
    let result = extended.get_slot(0).get_stack();
    assert_eq!(
        (result.item.id, result.item_count),
        (Item::OAK_PLANKS.id, 4)
    );
    assert!(extended.replace_worn_trial_grid(&empty));
    assert!(extended.get_slot(0).get_stack().is_empty());
    assert!(extended.replace_worn_trial_grid(&grid));
    assert_eq!(extended.get_slot(0).get_stack().item_count, 4);

    let mut base = PlayerScreenHandler::new(&inventory, None, 0, Some(provider));
    base.get_slot(1).set_stack(log);
    base.send_content_updates();
    let result = base.get_slot(0).get_stack();
    assert_eq!(
        (result.item.id, result.item_count),
        (Item::OAK_PLANKS.id, 4)
    );
    assert!(base.detach_grid_for_worn_cargo(&grid));
    assert!(base.get_slot(0).get_stack().is_empty());
    assert!(base.crafting_grid().iter().all(ItemStack::is_empty));
}

#[test]
fn retired_base_cannot_publish_global_cursor_until_real_ordinary_restore() {
    use crate::entity_equipment::EntityEquipment;
    use pumpkin_data::item::Item;
    let inventory = Arc::new(PlayerInventory::new(
        Arc::new(std::sync::Mutex::new(EntityEquipment::new())),
        Arc::default(),
    ));
    let mut base = PlayerScreenHandler::new(&inventory, None, 0, None);
    let paid = ItemStack::new(3, &Item::EMERALD);
    let behaviour = base.get_behaviour_mut();
    behaviour
        .previous_cursor_stack
        .set_received_stack(paid.clone());
    // The actual nonempty cursor moved to the acknowledged extended view.
    // A later base slot sync must not replace the global cursor's tracked
    // value with its now empty retired physical cursor.
    behaviour.cursor_sync_suspended = true;
    base.check_cursor_stack_updates();
    assert!(
        base.get_behaviour_mut()
            .previous_cursor_stack
            .is_in_sync(&paid)
    );
    base.get_behaviour_mut().cursor_sync_suspended = false;
    base.check_cursor_stack_updates();
    assert!(
        base.get_behaviour_mut()
            .previous_cursor_stack
            .is_in_sync(ItemStack::EMPTY)
    );
}

#[test]
fn worn_cargo_native_trial_retains_real_grid_and_partial_group_order() {
    use crate::{SimpleInventory, entity_equipment::EntityEquipment};
    use pumpkin_data::item::Item;
    use std::sync::Mutex;
    let gear = [
        (36, EquipmentSlot::FEET),
        (37, EquipmentSlot::LEGS),
        (38, EquipmentSlot::CHEST),
        (39, EquipmentSlot::HEAD),
        (40, EquipmentSlot::OFF_HAND),
    ]
    .into_iter()
    .collect();
    let inventory = Arc::new(PlayerInventory::new(
        Arc::new(Mutex::new(EntityEquipment::new())),
        Arc::new(gear),
    ));
    let cargo = Arc::new(SimpleInventory::new(27));
    let mut screen = PlayerScreenHandler::new(&inventory, None, 1, None);
    assert_eq!(screen.get_behaviour().slots.len(), 46);
    assert!(screen.get_slot(0).is_recipe_result());
    assert!(!screen.attach_worn_cargo_trial(Arc::new(SimpleInventory::new(9))));
    assert!(screen.attach_worn_cargo_trial(cargo.clone()));
    assert_eq!(screen.get_behaviour().slots.len(), 73);
    assert!(screen.get_slot(0).is_recipe_result());
    assert!(!screen.allows_immediate_slot_click());
    assert!(screen.replace_worn_trial_grid(&[
        ItemStack::new(1, &Item::STONE),
        ItemStack::EMPTY.clone(),
        ItemStack::new(1, &Item::DIRT),
        ItemStack::EMPTY.clone(),
    ]));
    let grid = screen.crafting_grid();
    assert_eq!(grid.len(), 4);
    assert_eq!(grid[0].item.id, Item::STONE.id);
    assert!(grid[1].is_empty());
    assert_eq!(grid[2].item.id, Item::DIRT.id);
    for index in 0..27 {
        cargo.set_stack(
            index,
            ItemStack::new(if index == 0 { 63 } else { 64 }, &Item::STONE),
        );
    }
    let mut offered = ItemStack::new(2, &Item::STONE);
    assert!(screen.move_worn_cargo(&mut offered, 9, &EquipmentSlot::MAIN_HAND));
    assert_eq!(cargo.get_stack(0).item_count, 64);
    assert_eq!(offered.item_count, 1);
    assert!(screen.get_slot(36).get_stack().is_empty());
    assert!(screen.move_worn_cargo(&mut offered, 9, &EquipmentSlot::MAIN_HAND));
    assert!(offered.is_empty());
    assert_eq!(screen.get_slot(36).get_stack().item_count, 1);
}

impl ScreenHandler for PlayerScreenHandler {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_behaviour(&self) -> &ScreenHandlerBehaviour {
        &self.behaviour
    }

    fn get_behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour {
        &mut self.behaviour
    }
    fn on_slot_click(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        if self.worn_cargo_trial {
            return;
        }
        let cursor_empty = self
            .behaviour
            .cursor_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        if recipe_result_cycling_enabled()
            && cursor_empty
            && slot_index == 0
            && button == 1
            && action_type == SlotActionType::Pickup
            && self
                .result_slot
                .as_ref()
                .is_some_and(|slot| slot.cycle_recipe())
        {
            self.sync_state();
            return;
        }
        self.internal_on_slot_click(slot_index, button, action_type, player);
    }

    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        self.default_on_closed(player);
        //TODO: this.craftingResultInventory.clear();
        self.drop_inventory(player, self.crafting_inventory.clone());
    }

    /// Performs quick move (shift-click) for the given slot.
    ///
    /// The quick move logic depends on the source slot:
    /// - Crafting result (0) -> Player inventory (from end)
    /// - Crafting grid (1-4) -> Player inventory (from start)
    /// - Armor slots (5-8) -> Player inventory, unequips
    /// - Armor items -> Armor slots if empty
    /// - Offhand items -> Offhand slot if empty
    /// - Main inventory (9-35) -> Hotbar
    /// - Hotbar (36-44) -> Main inventory
    fn allows_immediate_slot_click(&self) -> bool {
        !self.worn_cargo_trial
    }

    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        self.quick_move_with_effects(player, slot_index, &mut SlotClickEffects::Immediate)
    }

    fn quick_move_with_effects(
        &mut self,
        player: &dyn InventoryPlayer,
        slot_index: i32,
        effects: &mut SlotClickEffects<'_>,
    ) -> ItemStack {
        if self.worn_cargo_trial && !effects.is_staged() {
            return ItemStack::EMPTY.clone();
        }
        let Ok(index) = usize::try_from(slot_index) else {
            return ItemStack::EMPTY.clone();
        };
        let Some(slot) = self.get_behaviour().slots.get(index).cloned() else {
            return ItemStack::EMPTY.clone();
        };

        if slot.has_stack() && slot.can_take_items(player) {
            let mut slot_stack = slot.get_stack();
            let stack_prev = slot_stack.clone();

            let equipment_slot = slot_stack
                .get_data_component::<EquippableImpl>()
                .map_or(&EquipmentSlot::MAIN_HAND, |equippable| equippable.slot);

            // Quick move logic based on source slot
            let success = if self.worn_cargo_trial {
                self.move_worn_cargo(&mut slot_stack, index, equipment_slot)
            } else if slot_index == 0 {
                // From crafting result slot (0) -> Player Inventory (9-45, from end)
                self.insert_item(&mut slot_stack, 9, 45, true)
            } else if (1..5).contains(&slot_index) {
                // From craft ingredient slots (1-4) -> Player Inventory (9-45, from start)
                self.insert_item(&mut slot_stack, 9, 45, false)
            } else if (5..9).contains(&slot_index) {
                // From armour slots (5-8) -> Player Inventory (9-45, from start)
                let result = self.insert_item(&mut slot_stack, 9, 45, false);

                if result {
                    effects.equipment(player, equipment_slot, ItemStack::EMPTY);
                }
                result
            } else if equipment_slot.slot_type() == EquipmentType::HumanoidArmor
                && self
                    .get_slot((8 - equipment_slot.get_entity_slot_id()) as usize)
                    .get_cloned_stack()
                    .is_empty()
                && self
                    .get_slot((8 - equipment_slot.get_entity_slot_id()) as usize)
                    .can_insert(&slot_stack)
            {
                // Into empty armour slots (5-8)
                let index = 8 - equipment_slot.get_entity_slot_id();
                let result = self.insert_item(&mut slot_stack, index, index + 1, false);

                if result {
                    let equipped = self.get_slot(index as usize).get_cloned_stack();
                    effects.equipment(player, equipment_slot, &equipped);
                }
                result
            } else if matches!(equipment_slot, EquipmentSlot::OffHand(_))
                && slot_index != 45
                && self.get_slot(45).get_cloned_stack().is_empty()
            {
                // Into empty offhand slot (45)
                let index = 45;
                let result = self.insert_item(&mut slot_stack, index, index + 1, false);

                if result {
                    effects.equipment(player, &EquipmentSlot::OFF_HAND, &stack_prev);
                }
                result
            } else if slot_index == 45 {
                // From offhand (45) -> Player Inventory (9-44)
                let result = self.insert_item(&mut slot_stack, 9, 45, false);

                if result {
                    // The remainder stays in the offhand, an empty one clears it
                    let remaining = if slot_stack.is_empty() {
                        ItemStack::EMPTY
                    } else {
                        &slot_stack
                    };
                    effects.equipment(player, &EquipmentSlot::OFF_HAND, remaining);
                }
                result
            } else if (9..36).contains(&slot_index) {
                // From main inventory (9-35) -> Hotbar (36-44)
                self.insert_item(&mut slot_stack, 36, 45, false)
            } else if (36..45).contains(&slot_index) {
                // From hotbar (36-44) -> Main inventory (9-35)
                self.insert_item(&mut slot_stack, 9, 36, false)
            } else {
                // Fallback to moving into the player inventory area
                self.insert_item(&mut slot_stack, 9, 45, false)
            };

            if !success {
                return ItemStack::EMPTY.clone();
            }

            let stack = slot_stack.clone();

            if stack.is_empty() {
                slot.set_stack_prev(ItemStack::EMPTY.clone(), stack_prev.clone());
            } else {
                slot.set_stack(stack.clone());
            }

            if stack.item_count == stack_prev.item_count {
                return ItemStack::EMPTY.clone();
            }

            let mut taken_stack = stack_prev.clone();
            taken_stack.set_count(stack_prev.item_count - stack.item_count);
            slot.on_take_item_with_effects(player, &taken_stack, effects);

            if slot_index == 0 {
                // From crafting result slot (0)
                // Notify the result slot to refill
                slot.on_quick_move_crafted(stack.clone(), stack_prev.clone());
                // For crafting result slot, drop any remaining items
                if !stack.is_empty() {
                    effects.drop_item(player, stack, false);
                }
            }

            return stack_prev;
        }

        // Nothing changed
        ItemStack::EMPTY.clone()
    }
}

#[cfg(test)]
mod ordinary_projection_tests {
    use super::*;
    use crate::{
        entity_equipment::EntityEquipment,
        screen_handler::SlotClickEffect,
        sync_handler::SyncHandler,
    };
    use pumpkin_data::{item::Item, sound::Sound, statistic::StatisticCategory};
    use pumpkin_protocol::{
        ClientPacket, ServerPacket,
        java::client::play::{
            CSetContainerContent, CSetContainerProperty, CSetContainerSlot, CSetCursorItem,
            CSetPlayerInventory, CSetSelectedSlot,
        },
    };
    use pumpkin_util::version::JavaMinecraftVersion;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    struct Frame {
        id: i32,
        slots: Vec<ItemStack>,
        cursor: ItemStack,
    }

    struct Capture {
        inventory: Arc<PlayerInventory>,
        frames: Mutex<Vec<Frame>>,
        incremental: AtomicUsize,
        equipment: Mutex<Vec<(EquipmentSlot, ItemStack)>>,
    }

    impl InventoryPlayer for Capture {
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn drop_item(&self, _item: ItemStack, _retain_ownership: bool) {}
        fn get_inventory(&self) -> Arc<PlayerInventory> {
            self.inventory.clone()
        }
        fn has_infinite_materials(&self) -> bool {
            false
        }
        fn is_creative(&self) -> bool {
            false
        }
        fn experience_level(&self) -> i32 {
            0
        }
        fn add_experience_levels(&self, _levels: i32) {}
        fn enchantment_seed(&self) -> i32 {
            0
        }
        fn set_enchantment_seed(&self, _seed: i32) {}
        fn enqueue_inventory_packet(
            &self,
            packet: &CSetContainerContent,
            _window: Option<WindowType>,
        ) {
            // Exercise the actual 26.3 wire encoding, not a mock slot mapping.
            let version = JavaMinecraftVersion::V_26_3;
            let mut bytes = Vec::new();
            assert!(packet.write_packet_data(&mut bytes, &version).is_ok());
            let mut input = bytes.as_slice();
            let Ok(decoded) = CSetContainerContent::read(&mut input, &version) else {
                panic!("invalid full base inventory frame");
            };
            assert!(input.is_empty());
            self.frames
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Frame {
                    id: decoded.window_id.0,
                    slots: decoded
                        .slot_data
                        .iter()
                        .map(|stack| stack.0.as_ref().clone())
                        .collect(),
                    cursor: decoded.carried_item.0.as_ref().clone(),
                });
        }
        fn enqueue_slot_packet(
            &self,
            _packet: &CSetContainerSlot,
            _window: Option<WindowType>,
            _slots: usize,
        ) {
            self.incremental.fetch_add(1, Ordering::Relaxed);
        }
        fn enqueue_cursor_packet(&self, _packet: &CSetCursorItem) {
            self.incremental.fetch_add(1, Ordering::Relaxed);
        }
        fn enqueue_property_packet(
            &self,
            _packet: &CSetContainerProperty,
            _window: Option<WindowType>,
        ) {
        }
        fn enqueue_slot_set_packet(&self, _packet: &CSetPlayerInventory) {}
        fn enqueue_set_held_item_packet(&self, _packet: &CSetSelectedSlot) {}
        fn enqueue_equipment_change(&self, slot: &EquipmentSlot, stack: &ItemStack) {
            self.equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((slot.clone(), stack.clone()));
        }
        fn award_experience(&self, _amount: i32) {}
        fn increment_stat(&self, _category: StatisticCategory, _id: i32, _amount: i32) {}
        fn play_block_sound(&self, _sound: Sound, _pitch: f32) {}
    }

    #[test]
    fn ordinary_full_frame_clears_predicted_armor_without_moving_the_real_stack() {
        let inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(
                [
                    (36, EquipmentSlot::FEET),
                    (37, EquipmentSlot::LEGS),
                    (38, EquipmentSlot::CHEST),
                    (39, EquipmentSlot::HEAD),
                    (40, EquipmentSlot::OFF_HAND),
                ]
                .into_iter()
                .collect(),
            ),
        ));
        let shell = ItemStack::new(1, &Item::PAPER);
        let carried = ItemStack::new(2, &Item::EMERALD);
        inventory.set_slot(0, shell.clone());
        let mut screen = PlayerScreenHandler::new(&inventory, None, 0, None);
        *screen
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = carried.clone();
        let player = Arc::new(Capture {
            inventory: inventory.clone(),
            frames: Mutex::new(Vec::new()),
            incremental: AtomicUsize::new(0),
            equipment: Mutex::new(Vec::new()),
        });
        let sync = Arc::new(SyncHandler::new());
        sync.store_player(player.clone());
        screen.update_sync_handler(sync);
        player
            .frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();

        // A client-only equip prediction leaves the real owner and all
        // previous server slot images unchanged. Incremental sync is silent.
        screen.send_content_updates();
        assert_eq!(player.incremental.load(Ordering::Relaxed), 0);
        assert!(
            player
                .frames
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );

        // This is the exact full-sync operation used by the final restoration.
        screen.sync_state();
        let frames = player
            .frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(frames.len(), 1);
        let frame = &frames[0];
        assert_eq!(frame.id, 0);
        assert_eq!(frame.slots.len(), 46);
        assert!(frame.slots[6].is_empty());
        assert!(frame.slots[36].are_equal(&shell));
        assert!(frame.cursor.are_equal(&carried));
        assert!(inventory.get_slot(38).is_empty());
        assert!(inventory.get_slot(0).are_equal(&shell));
    }

    fn equipment_inventory() -> Arc<PlayerInventory> {
        Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(
                [
                    (36, EquipmentSlot::FEET),
                    (37, EquipmentSlot::LEGS),
                    (38, EquipmentSlot::CHEST),
                    (39, EquipmentSlot::HEAD),
                    (40, EquipmentSlot::OFF_HAND),
                ]
                .into_iter()
                .collect(),
            ),
        ))
    }

    fn equipment_capture(inventory: &Arc<PlayerInventory>) -> Capture {
        Capture {
            inventory: inventory.clone(),
            frames: Mutex::new(Vec::new()),
            incremental: AtomicUsize::new(0),
            equipment: Mutex::new(Vec::new()),
        }
    }

    fn take_equipment(player: &Capture) -> Vec<(EquipmentSlot, ItemStack)> {
        std::mem::take(
            &mut *player
                .equipment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    #[test]
    fn number_swap_notifies_only_changed_owned_equipment() {
        let inventory = equipment_inventory();
        let player = equipment_capture(&inventory);
        let mut screen = PlayerScreenHandler::new(&inventory, None, 0, None);
        let mut helmet = ItemStack::new(1, &Item::IRON_HELMET);
        helmet.set_damage(7);
        let mut other = ItemStack::new(1, &Item::GOLDEN_HELMET);
        other.set_damage(3);
        let paper = ItemStack::new(1, &Item::PAPER);
        let emerald = ItemStack::new(3, &Item::EMERALD);
        inventory.set_slot(39, helmet.clone());

        // The actual ordinary number key removes head equipment into the
        // empty hotbar. The precise empty HEAD notice must already exist.
        screen.on_slot_click(5, 0, SlotActionType::Swap, &player);
        assert!(inventory.get_slot(39).is_empty());
        assert!(inventory.get_slot(0).are_equal(&helmet));
        let notices = take_equipment(&player);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, EquipmentSlot::HEAD);
        assert!(notices[0].1.is_empty());

        screen.on_slot_click(5, 0, SlotActionType::Swap, &player);
        assert!(inventory.get_slot(39).are_equal(&helmet));
        assert!(inventory.get_slot(0).is_empty());
        let notices = take_equipment(&player);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, EquipmentSlot::HEAD);
        assert!(notices[0].1.are_equal(&helmet));

        // Non-armor on the button still refuses without any speculative notice.
        inventory.set_slot(0, paper.clone());
        screen.on_slot_click(5, 0, SlotActionType::Swap, &player);
        assert!(inventory.get_slot(39).are_equal(&helmet));
        assert!(inventory.get_slot(0).are_equal(&paper));
        assert!(take_equipment(&player).is_empty());

        // Button 40 can change both real equipment slots; each once and exact.
        inventory.set_slot(40, other.clone());
        screen.on_slot_click(5, 40, SlotActionType::Swap, &player);
        assert!(inventory.get_slot(39).are_equal(&other));
        assert!(inventory.get_slot(40).are_equal(&helmet));
        let notices = take_equipment(&player);
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0].0, EquipmentSlot::HEAD);
        assert!(notices[0].1.are_equal(&other));
        assert_eq!(notices[1].0, EquipmentSlot::OFF_HAND);
        assert!(notices[1].1.are_equal(&helmet));

        screen.on_slot_click(45, 0, SlotActionType::Swap, &player);
        assert!(inventory.get_slot(40).are_equal(&paper));
        assert!(inventory.get_slot(0).are_equal(&helmet));
        let notices = take_equipment(&player);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, EquipmentSlot::OFF_HAND);
        assert!(notices[0].1.are_equal(&paper));

        inventory.set_slot(1, emerald.clone());
        screen.on_slot_click(37, 40, SlotActionType::Swap, &player);
        assert!(inventory.get_slot(40).are_equal(&emerald));
        assert!(inventory.get_slot(1).are_equal(&paper));
        let notices = take_equipment(&player);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].0, EquipmentSlot::OFF_HAND);
        assert!(notices[0].1.are_equal(&emerald));

        screen.on_slot_click(45, 40, SlotActionType::Swap, &player);
        assert!(inventory.get_slot(40).are_equal(&emerald));
        assert!(take_equipment(&player).is_empty());
    }

    #[test]
    fn number_swap_distinguishes_foreign_slots_and_deferred_trials() {
        let live = equipment_inventory();
        let trial = equipment_inventory();
        let foreign = equipment_inventory();
        let player = equipment_capture(&live);
        let live_helmet = ItemStack::new(1, &Item::GOLDEN_HELMET);
        let mut trial_helmet = ItemStack::new(1, &Item::IRON_HELMET);
        trial_helmet.set_damage(5);
        live.set_slot(39, live_helmet.clone());
        trial.set_slot(39, trial_helmet.clone());
        foreign.set_slot(39, trial_helmet.clone());

        let mut screen = PlayerScreenHandler::new(&trial, None, 0, None);
        let mut effects = Vec::new();
        screen.on_slot_click_with_effects(
            5,
            0,
            SlotActionType::Swap,
            &player,
            &mut SlotClickEffects::Staged {
                inventory: &trial,
                effects: &mut effects,
            },
        );
        assert!(trial.get_slot(39).is_empty());
        assert!(trial.get_slot(0).are_equal(&trial_helmet));
        assert!(live.get_slot(39).are_equal(&live_helmet));
        assert!(live.get_slot(0).is_empty());
        assert!(take_equipment(&player).is_empty());
        assert_eq!(effects.len(), 1);
        assert!(matches!(
            &effects[0],
            SlotClickEffect::Equipment(slot, stack)
                if *slot == EquipmentSlot::HEAD && stack.is_empty()
        ));
        // Refusing the trial drops its effects, not the live equipment.
        drop(effects);

        // Even a deliberately colliding protocol index and equipment index
        // do not make some other inventory the player's native head slot.
        let mut screen = PlayerScreenHandler::new(&live, None, 0, None);
        screen.get_behaviour_mut().slots[5] = Arc::new(ArmorSlot::new(
            foreign.clone(),
            39,
            EquipmentSlot::HEAD,
        ));
        screen.on_slot_click(5, 0, SlotActionType::Swap, &player);
        assert!(live.get_slot(39).are_equal(&live_helmet));
        assert!(foreign.get_slot(39).is_empty());
        assert!(live.get_slot(0).are_equal(&trial_helmet));
        assert!(take_equipment(&player).is_empty());
    }
}
