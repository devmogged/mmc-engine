use std::any::Any;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use crate::inventory::Inventory;
use pumpkin_data::Enchantment;
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{EnchantmentsImpl, StoredEnchantmentsImpl};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::screen::WindowType;

use crate::{
    player::player_inventory::PlayerInventory,
    screen_handler::{InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, offer_or_drop_stack},
    slot::{NormalSlot, Slot},
    window_property::{Anvil, WindowProperty},
};

pub struct AnvilRules {
    pub repair_material: fn(&ItemStack, &ItemStack) -> Option<bool>,
    pub prevents_wear: fn(&ItemStack) -> bool,
}

static ANVIL_RULES: OnceLock<AnvilRules> = OnceLock::new();

/// Install anvil rules before the server starts.
pub fn install_anvil_rules(rules: AnvilRules) {
    let _ = ANVIL_RULES.set(rules);
}

/// A two-input recipe consumes the left stack and part or all of the right stack.
pub struct AnvilRecipe {
    pub output: ItemStack,
    pub levels: i32,
    pub addition_count: u8,
}

pub struct AnvilRecipes {
    /// May be called repeatedly as the inputs or name change. None uses vanilla.
    pub preview: fn(&ItemStack, &ItemStack, Option<&str>) -> Option<AnvilRecipe>,
    /// Observe a completed combination, including vanilla results, with both original inputs.
    pub taken: fn(&dyn InventoryPlayer, &ItemStack, &ItemStack, &ItemStack),
}

static ANVIL_RECIPES: OnceLock<AnvilRecipes> = OnceLock::new();

pub fn install_anvil_recipes(recipes: AnvilRecipes) {
    let _ = ANVIL_RECIPES.set(recipes);
}

pub struct AnvilResultSlot {
    pub inventory: Arc<dyn Inventory>,
    pub index: usize,
    pub id: AtomicU8,
    pub cost: Arc<AtomicI32>,
    pub repair_item_count_cost: Arc<AtomicI32>,
    pub only_renaming: Arc<AtomicBool>,
}

impl AnvilResultSlot {
    #[must_use]
    pub fn new(
        inventory: Arc<dyn Inventory>,
        index: usize,
        cost: Arc<AtomicI32>,
        repair_item_count_cost: Arc<AtomicI32>,
        only_renaming: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inventory,
            index,
            id: AtomicU8::new(0),
            cost,
            repair_item_count_cost,
            only_renaming,
        }
    }
}

impl Slot for AnvilResultSlot {
    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.inventory.clone()
    }

    fn get_index(&self) -> usize {
        self.index
    }

    fn set_id(&self, id: usize) {
        self.id.store(id as u8, Ordering::Relaxed);
    }

    fn can_insert(&self, _stack: &ItemStack) -> bool {
        false
    }

    fn can_take_items(&self, player: &dyn InventoryPlayer) -> bool {
        let cost = self.cost.load(Ordering::Relaxed);
        (player.has_infinite_materials() || player.experience_level() >= cost) && cost > 0
    }

    fn on_take_item(&self, player: &dyn InventoryPlayer, stack: &ItemStack) {
        let addition = self.inventory.get_stack(1);
        let observer = ANVIL_RECIPES
            .get()
            .filter(|_| !addition.is_empty() && !self.only_renaming.load(Ordering::Relaxed))
            .map(|recipes| (recipes, self.inventory.get_stack(0)));
        let damage_allowed = ANVIL_RULES
            .get()
            .is_none_or(|rules| !(rules.prevents_wear)(&addition));
        let cost = self.cost.load(Ordering::Relaxed);
        if !player.has_infinite_materials() {
            player.add_experience_levels(-cost);
        }

        let repair_item_count_cost = self.repair_item_count_cost.load(Ordering::Relaxed);
        if repair_item_count_cost > 0 {
            if !addition.is_empty() && addition.item_count > repair_item_count_cost as u8 {
                let remaining = addition.item_count - repair_item_count_cost as u8;
                self.inventory
                    .set_stack(1, addition.copy_with_count(remaining));
            } else {
                self.inventory.set_stack(1, ItemStack::EMPTY.clone());
            }
        } else if !self.only_renaming.load(Ordering::Relaxed) {
            self.inventory.set_stack(1, ItemStack::EMPTY.clone());
        }

        self.cost.store(0, Ordering::Relaxed);
        self.inventory.set_stack(0, ItemStack::EMPTY.clone());
        player.use_anvil(damage_allowed);
        if let Some((recipes, input)) = observer {
            (recipes.taken)(player, &input, &addition, stack);
        }
        self.mark_dirty();
    }

    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
}

pub struct AnvilScreenHandler {
    pub inventory: Arc<dyn Inventory>,
    behaviour: ScreenHandlerBehaviour,
    pub item_name: Option<String>,
    pub repair_cost: Arc<AtomicI32>,
    pub repair_item_count_cost: Arc<AtomicI32>,
    pub only_renaming: Arc<AtomicBool>,
}

#[must_use]
pub fn validate_name(name: &str) -> Option<String> {
    let filtered: String = name.chars().filter(|&c| c >= ' ' && c != '\x7F').collect();
    (filtered.chars().count() <= 50).then_some(filtered)
}

#[must_use]
pub const fn calculate_increased_repair_cost(base_cost: i32) -> i32 {
    let doubled = (base_cost as i64) * 2 + 1;
    if doubled > i32::MAX as i64 {
        i32::MAX
    } else {
        doubled as i32
    }
}

#[must_use]
pub fn get_component_type(stack: &ItemStack) -> DataComponent {
    if stack.item == &Item::ENCHANTED_BOOK {
        DataComponent::StoredEnchantments
    } else {
        DataComponent::Enchantments
    }
}

#[must_use]
pub fn can_store_enchantments(stack: &ItemStack) -> bool {
    if stack.is_empty() {
        return false;
    }
    stack.has_data_component(get_component_type(stack))
}

#[must_use]
pub fn get_enchantments_for_crafting(stack: &ItemStack) -> Vec<(&'static Enchantment, i32)> {
    if stack.is_empty() {
        return Vec::new();
    }
    if stack.item == &Item::ENCHANTED_BOOK {
        if let Some(stored) = stack.get_data_component::<StoredEnchantmentsImpl>() {
            return stored
                .enchantment
                .iter()
                .map(|(e, lvl)| (*e, *lvl))
                .collect();
        }
    } else if let Some(ench) = stack.get_data_component::<EnchantmentsImpl>() {
        return ench.enchantment.iter().map(|(e, lvl)| (*e, *lvl)).collect();
    }
    Vec::new()
}

pub fn set_enchantments(result: &mut ItemStack, enchantments: Vec<(&'static Enchantment, i32)>) {
    if result.is_empty() {
        return;
    }
    if enchantments.is_empty() {
        result.patch.retain(|(id, _)| {
            *id != DataComponent::Enchantments && *id != DataComponent::StoredEnchantments
        });
        return;
    }
    if result.item == &Item::ENCHANTED_BOOK
        || result
            .get_data_component::<StoredEnchantmentsImpl>()
            .is_some()
    {
        let stored = StoredEnchantmentsImpl {
            enchantment: Cow::Owned(enchantments),
        };
        result.set_data_component(stored);
    } else {
        let ench = EnchantmentsImpl {
            enchantment: Cow::Owned(enchantments),
        };
        result.set_data_component(ench);
    }
}

impl AnvilScreenHandler {
    #[expect(clippy::needless_pass_by_value)]
    pub fn new(
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        inventory: Arc<dyn Inventory>,
    ) -> Self {
        let cost = Arc::new(AtomicI32::new(0));
        let repair_item_count_cost = Arc::new(AtomicI32::new(0));
        let only_renaming = Arc::new(AtomicBool::new(false));

        let mut handler = Self {
            inventory: inventory.clone(),
            behaviour: ScreenHandlerBehaviour::new(sync_id, Some(WindowType::Anvil)),
            item_name: None,
            repair_cost: cost.clone(),
            repair_item_count_cost: repair_item_count_cost.clone(),
            only_renaming: only_renaming.clone(),
        };

        // Slot 0: Input slot
        handler.add_slot(Arc::new(NormalSlot::new(inventory.clone(), 0)));
        // Slot 1: Additional slot
        handler.add_slot(Arc::new(NormalSlot::new(inventory.clone(), 1)));
        // Slot 2: Result slot
        handler.add_slot(Arc::new(AnvilResultSlot::new(
            inventory.clone(),
            2,
            cost,
            repair_item_count_cost,
            only_renaming,
        )));

        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();
        handler.add_player_slots(&player_inventory);

        handler
    }

    pub fn set_item_name(&mut self, name: &str, has_infinite_materials: bool) -> bool {
        let validated_name = validate_name(name);
        if let Some(validated_name) = validated_name
            && self.item_name.as_deref() != Some(&validated_name)
        {
            self.item_name = Some(validated_name.clone());
            let result_stack = self.inventory.get_stack(2);
            if !result_stack.is_empty() {
                let mut updated_stack = result_stack;
                if validated_name.trim().is_empty() {
                    updated_stack.remove_custom_name();
                } else {
                    updated_stack.set_custom_name(validated_name);
                }
                self.inventory.set_stack(2, updated_stack);
            }
            self.create_result(has_infinite_materials);
            return true;
        }
        false
    }

    pub fn update_item_name(&mut self, name: &str) {
        self.set_item_name(name, false);
    }

    pub fn update_result_slot(&mut self) {
        self.create_result(false);
    }

    pub fn set_repair_cost(&mut self, cost: i32) {
        self.repair_cost.store(cost, Ordering::Relaxed);
        if let Some(sync_handler) = self.behaviour.sync_handler.as_ref() {
            let (property_id, property_value) =
                WindowProperty::new(Anvil::RepairCost, cost.clamp(0, i16::MAX as i32) as i16)
                    .into_tuple();
            sync_handler.update_property(
                &self.behaviour,
                property_id as i32,
                property_value as i32,
            );
        }
    }

    #[must_use]
    pub fn get_cost(&self) -> i32 {
        self.repair_cost.load(Ordering::Relaxed)
    }

    #[allow(clippy::too_many_lines)]
    pub fn create_result(&mut self, has_infinite_materials: bool) {
        let input = self.inventory.get_stack(0);
        self.only_renaming.store(false, Ordering::Relaxed);
        self.repair_item_count_cost.store(0, Ordering::Relaxed);
        if input.is_empty() {
            self.set_repair_cost(0);
            self.inventory.set_stack(2, ItemStack::EMPTY.clone());
            return;
        }
        let addition = self.inventory.get_stack(1);
        if !addition.is_empty()
            && let Some(recipes) = ANVIL_RECIPES.get()
            && let Some(recipe) = (recipes.preview)(&input, &addition, self.item_name.as_deref())
        {
            self.apply_recipe(recipe, addition.item_count, has_infinite_materials);
            return;
        }
        self.set_repair_cost(1);
        let mut price: i32 = 0;
        let mut tax: i64 = 0;
        let mut naming_cost: i32 = 0;

        if can_store_enchantments(&input) {
            let mut result = input.clone();
            let mut enchantments = get_enchantments_for_crafting(&result);
            tax += input.get_repair_cost() as i64 + addition.get_repair_cost() as i64;

            if !addition.is_empty() {
                let using_book = addition.item == &Item::ENCHANTED_BOOK
                    || addition
                        .get_data_component::<StoredEnchantmentsImpl>()
                        .is_some_and(|s| !s.enchantment.is_empty());

                if result.is_damageable()
                    && ANVIL_RULES
                        .get()
                        .and_then(|rules| (rules.repair_material)(&input, &addition))
                        .unwrap_or_else(|| input.is_valid_repair_item(&addition))
                {
                    let max_damage = result.get_max_damage().unwrap_or(0);
                    let mut repair_amount = result.get_damage().min(max_damage / 4);
                    if repair_amount <= 0 {
                        self.inventory.set_stack(2, ItemStack::EMPTY.clone());
                        self.set_repair_cost(0);
                        return;
                    }

                    let mut count = 0;
                    while repair_amount > 0 && count < addition.item_count as i32 {
                        let result_damage = result.get_damage() - repair_amount;
                        result.set_damage(result_damage);
                        price += 1;
                        repair_amount = result.get_damage().min(max_damage / 4);
                        count += 1;
                    }

                    self.repair_item_count_cost.store(count, Ordering::Relaxed);
                } else {
                    if !using_book && (result.item != addition.item || !result.is_damageable()) {
                        self.inventory.set_stack(2, ItemStack::EMPTY.clone());
                        self.set_repair_cost(0);
                        return;
                    }

                    if result.is_damageable() && !using_book {
                        let max_damage = result.get_max_damage().unwrap_or(0);
                        let remaining1 = max_damage - input.get_damage();
                        let remaining2 =
                            addition.get_max_damage().unwrap_or(0) - addition.get_damage();
                        let additional = remaining2 + max_damage * 12 / 100;
                        let remaining = remaining1 + additional;
                        let mut result_damage = max_damage - remaining;
                        if result_damage < 0 {
                            result_damage = 0;
                        }

                        if result_damage < result.get_damage() {
                            result.set_damage(result_damage);
                            price += 2;
                        }
                    }

                    let additional_enchantments = get_enchantments_for_crafting(&addition);
                    let mut is_any_enchantment_compatible = false;
                    let mut is_any_enchantment_not_compatible = false;

                    for (enchantment, entry_level) in additional_enchantments {
                        let current = enchantments
                            .iter()
                            .find(|(e, _)| *e == enchantment)
                            .map_or(0, |(_, lvl)| *lvl);
                        let mut level = if current == entry_level {
                            entry_level + 1
                        } else {
                            entry_level.max(current)
                        };

                        let mut compatible =
                            if has_infinite_materials || input.item == &Item::ENCHANTED_BOOK {
                                true
                            } else {
                                enchantment.can_enchant(input.item)
                            };

                        for (other, _) in &enchantments {
                            if *other != enchantment && !other.are_compatible(enchantment) {
                                compatible = false;
                                price += 1;
                            }
                        }

                        if compatible {
                            is_any_enchantment_compatible = true;
                            if level > enchantment.max_level {
                                level = enchantment.max_level;
                            }

                            if let Some(entry) =
                                enchantments.iter_mut().find(|(e, _)| *e == enchantment)
                            {
                                entry.1 = level;
                            } else {
                                enchantments.push((enchantment, level));
                            }

                            let mut fee = enchantment.anvil_cost as i32;
                            if using_book {
                                fee = 1.max(fee / 2);
                            }

                            price += fee * level;
                            if input.item_count > 1 {
                                price = 40;
                            }
                        } else {
                            is_any_enchantment_not_compatible = true;
                        }
                    }

                    if is_any_enchantment_not_compatible && !is_any_enchantment_compatible {
                        self.inventory.set_stack(2, ItemStack::EMPTY.clone());
                        self.set_repair_cost(0);
                        return;
                    }
                }
            }

            let input_hover_name = input.get_hover_name();
            if let Some(item_name) = &self.item_name
                && !item_name.trim().is_empty()
            {
                // The stock client echoes its prefilled registered-item label even when the
                // player did not type. Never charge or persist that wire-only name as a rename.
                if item_name != &input_hover_name
                    && pumpkin_protocol::codec::item_stack_seralizer::implicit_wire_name(&input)
                        != Some(item_name.as_str())
                {
                    naming_cost = 1;
                    price += naming_cost;
                    result.set_custom_name(item_name.clone());
                }
            } else if input.has_custom_name() {
                naming_cost = 1;
                price += naming_cost;
                result.remove_custom_name();
            }

            let final_price = if price <= 0 {
                0
            } else {
                (tax + price as i64).clamp(0, i32::MAX as i64) as i32
            };
            self.set_repair_cost(final_price);
            if price <= 0 {
                result = ItemStack::EMPTY.clone();
            }

            if naming_cost == price && naming_cost > 0 {
                if self.repair_cost.load(Ordering::Relaxed) >= 40 {
                    self.set_repair_cost(39);
                }
                self.only_renaming.store(true, Ordering::Relaxed);
            }

            if self.repair_cost.load(Ordering::Relaxed) >= 40 && !has_infinite_materials {
                result = ItemStack::EMPTY.clone();
            }

            if !result.is_empty() {
                let mut base_cost = result.get_repair_cost();
                if base_cost < addition.get_repair_cost() {
                    base_cost = addition.get_repair_cost();
                }

                if naming_cost != price || naming_cost == 0 {
                    base_cost = calculate_increased_repair_cost(base_cost);
                }

                result.set_repair_cost(base_cost);
                set_enchantments(&mut result, enchantments);
            }

            self.inventory.set_stack(2, result);
            self.send_content_updates();
        } else {
            self.inventory.set_stack(2, ItemStack::EMPTY.clone());
            self.set_repair_cost(0);
        }
    }

    fn apply_recipe(&mut self, recipe: AnvilRecipe, available: u8, creative: bool) {
        // The result slot settles the entire recipe on any take, including a partial pickup.
        if recipe.output.is_empty()
            || recipe.output.item_count != 1
            || recipe.levels <= 0
            || !(1..=available).contains(&recipe.addition_count)
        {
            self.set_repair_cost(0);
            self.inventory.set_stack(2, ItemStack::EMPTY.clone());
        } else {
            self.set_repair_cost(recipe.levels);
            self.repair_item_count_cost
                .store(i32::from(recipe.addition_count), Ordering::Relaxed);
            let output = if recipe.levels >= 40 && !creative {
                ItemStack::EMPTY.clone()
            } else {
                recipe.output
            };
            self.inventory.set_stack(2, output);
        }
        self.send_content_updates();
    }
}

impl ScreenHandler for AnvilScreenHandler {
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

    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        self.default_on_closed(player);
        self.inventory.on_close();
        // Drop inputs from anvil
        for i in 0..2 {
            let stack = self.inventory.remove_stack(i);
            if !stack.is_empty() {
                offer_or_drop_stack(player, stack);
            }
        }
        self.inventory.set_stack(2, ItemStack::EMPTY.clone());
    }

    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        let mut stack_left = ItemStack::EMPTY.clone();
        let slot = self.get_behaviour().slots[slot_index as usize].clone();

        if slot.has_stack() {
            let mut slot_stack = slot.get_stack();
            stack_left = slot_stack.clone();

            match slot_index.cmp(&2) {
                std::cmp::Ordering::Equal => {
                    // Result slot: from anvil to player
                    if !slot.can_take_items(player) {
                        return ItemStack::EMPTY.clone();
                    }
                    if !self.insert_item(&mut slot_stack, 3, 39, true) {
                        return ItemStack::EMPTY.clone();
                    }
                    slot.on_quick_move_crafted(slot_stack.clone(), stack_left.clone());
                    slot.on_take_item(player, &stack_left);
                    self.create_result(player.has_infinite_materials());
                    self.send_content_updates();
                    return stack_left;
                }
                std::cmp::Ordering::Less => {
                    // Input slots (0, 1): from anvil to player
                    if !self.insert_item(&mut slot_stack, 3, 39, false) {
                        return ItemStack::EMPTY.clone();
                    }
                }
                std::cmp::Ordering::Greater => {
                    // From player to anvil input slots (0..2)
                    if !self.insert_item(&mut slot_stack, 0, 2, false) {
                        return ItemStack::EMPTY.clone();
                    }
                }
            }

            if slot_stack.item_count == stack_left.item_count {
                return ItemStack::EMPTY.clone();
            }

            slot.set_stack_prev(slot_stack.clone(), stack_left.clone());
            slot.on_take_item(player, &slot_stack);
            slot.mark_dirty();
            self.create_result(player.has_infinite_materials());
            self.send_content_updates();
        }

        stack_left
    }

    fn on_slot_click(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: pumpkin_protocol::java::server::play::SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        self.internal_on_slot_click(slot_index, button, action_type, player);
        self.create_result(player.has_infinite_materials());
        self.send_content_updates();
    }
}

#[test]
fn recipe_respects_the_level_cap_and_clears_stale_previews() {
    use crate::{SimpleInventory, entity_equipment::EntityEquipment};
    use std::sync::Mutex;

    let player = Arc::new(PlayerInventory::new(
        Arc::new(Mutex::new(EntityEquipment::new())),
        Arc::default(),
    ));
    let mut handler = AnvilScreenHandler::new(1, &player, Arc::new(SimpleInventory::new(3)));
    let recipe = |levels| AnvilRecipe {
        output: ItemStack::new(1, &Item::DIAMOND_PICKAXE),
        levels,
        addition_count: 2,
    };
    handler.apply_recipe(recipe(39), 2, false);
    assert!(!handler.inventory.get_stack(2).is_empty());
    assert_eq!(handler.repair_item_count_cost.load(Ordering::Relaxed), 2);
    handler.apply_recipe(recipe(40), 2, false);
    assert!(handler.inventory.get_stack(2).is_empty());
    assert_eq!(handler.get_cost(), 40);
    handler.apply_recipe(recipe(40), 2, true);
    assert!(!handler.inventory.get_stack(2).is_empty());
    handler.apply_recipe(recipe(1), 1, true);
    assert!(handler.inventory.get_stack(2).is_empty());
    assert_eq!(handler.get_cost(), 0);
}
