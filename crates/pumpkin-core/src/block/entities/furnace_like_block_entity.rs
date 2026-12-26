use pumpkin_data::{Block, BlockId, item_stack::ItemStack, recipes::CookingRecipeKind};

use crate::server::recipe::CookingRecipe;

use crate::block::entities::{
    BlockEntity, PropertyDelegate, blasting_furnace::BlastingFurnaceBlockEntity,
    furnace::FurnaceBlockEntity, smoker::SmokerBlockEntity,
};
pub use pumpkin_inventory::ExperienceContainer;
use pumpkin_inventory::{Clearable, Inventory};

/// `FurnaceLikeProperties::handles_block_id` also matches `REDSTONE_WALL_TORCH`, which shares the
/// same `lit`+`facing` property layout as the cooking blocks - so it can't be used to guard
/// against a furnace/blast furnace/smoker entity outliving its block.
pub(crate) fn is_cooking_block(block: &Block) -> bool {
    matches!(
        block.id,
        BlockId::FURNACE | BlockId::BLAST_FURNACE | BlockId::SMOKER
    ) || crate::block::blocks::furnace::is_registered_furnace(block)
}

pub(crate) fn can_accept_recipe_output_from_items(
    items: &[ItemStack; 3],
    recipe: Option<&CookingRecipe>,
    max_count: u8,
) -> bool {
    let Some(recipe) = recipe else {
        return false;
    };
    if items[0].is_empty() {
        return false;
    }
    let result = ItemStack::new(recipe.count, recipe.result);
    let output = &items[2];
    (output.is_empty() || output.are_items_and_components_equal(&result))
        && u16::from(output.item_count) + u16::from(recipe.count)
            <= u16::from(max_count.min(result.get_max_stack_size()))
}

const PREFERRED_RECIPE: &str = "moddedmc:cooking_recipe";

pub fn cooking_machine(
    inventory: &dyn Inventory,
) -> Option<(&dyn CookingBlockEntityBase, CookingRecipeKind)> {
    let inventory = inventory.as_any();
    if let Some(furnace) = inventory.downcast_ref::<FurnaceBlockEntity>() {
        return Some((furnace, CookingRecipeKind::Smelting));
    }
    if let Some(furnace) = inventory.downcast_ref::<BlastingFurnaceBlockEntity>() {
        return Some((furnace, CookingRecipeKind::Blasting));
    }
    inventory
        .downcast_ref::<SmokerBlockEntity>()
        .map(|furnace| {
            (
                furnace as &dyn CookingBlockEntityBase,
                CookingRecipeKind::Smoking,
            )
        })
}

#[derive(Default)]
pub struct RecipesUsedSlot(
    std::sync::OnceLock<Box<std::sync::Mutex<std::collections::HashMap<String, u32>>>>,
);

impl RecipesUsedSlot {
    #[must_use]
    pub const fn new() -> Self {
        Self(std::sync::OnceLock::new())
    }

    #[must_use]
    pub fn from_map(map: std::collections::HashMap<String, u32>) -> Self {
        let slot = Self::new();
        if !map.is_empty() {
            let _ = slot.0.set(Box::new(std::sync::Mutex::new(map)));
        }
        slot
    }

    pub fn lock_or_init(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, u32>> {
        self.0
            .get_or_init(|| Box::new(std::sync::Mutex::new(std::collections::HashMap::new())))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn get(&self) -> Option<&std::sync::Mutex<std::collections::HashMap<String, u32>>> {
        self.0.get().map(std::ops::Deref::deref)
    }
}

#[derive(Default)]
pub(crate) struct CookingPreference {
    pub(crate) revision: std::sync::atomic::AtomicU64,
    recipe: std::sync::OnceLock<Box<std::sync::RwLock<Option<String>>>>,
}

impl CookingPreference {
    pub(crate) fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound) -> Self {
        let recipe_lock = std::sync::OnceLock::new();
        let has_recipe = nbt.get_string(PREFERRED_RECIPE).is_some_and(|recipe| {
            let _ = recipe_lock.set(Box::new(std::sync::RwLock::new(Some(recipe.to_owned()))));
            true
        });
        Self {
            revision: std::sync::atomic::AtomicU64::new(u64::from(has_recipe)),
            recipe: recipe_lock,
        }
    }

    pub(crate) fn read(&self) -> Option<std::sync::RwLockReadGuard<'_, Option<String>>> {
        self.recipe.get().map(|lock| {
            lock.read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
    }

    pub(crate) fn write(&self) -> std::sync::RwLockWriteGuard<'_, Option<String>> {
        self.recipe
            .get_or_init(|| Box::new(std::sync::RwLock::new(None)))
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn write_nbt(&self, nbt: &mut pumpkin_nbt::compound::NbtCompound) {
        if let Some(recipe) = self.read()
            && let Some(recipe) = recipe.as_deref()
        {
            nbt.put_string(PREFERRED_RECIPE, recipe.to_owned());
        }
    }
}

// The native fuel provider accepts a positive signed Int. Keep the historical
// unsigned Short image for old saves and use a precise Int for a longer burn.
pub(crate) fn read_lit_counter(nbt: &pumpkin_nbt::compound::NbtCompound, name: &str) -> u32 {
    use pumpkin_nbt::tag::NbtTag;
    match nbt.get(name) {
        Some(NbtTag::Short(value)) => u32::from(*value as u16),
        Some(NbtTag::Int(value)) => (*value).max(0) as u32,
        _ => 0,
    }
}

pub(crate) fn write_lit_counter(
    nbt: &mut pumpkin_nbt::compound::NbtCompound,
    name: &str,
    value: u32,
) {
    if let Ok(legacy) = u16::try_from(value) {
        nbt.put_short(name, legacy as i16);
    } else {
        nbt.put_int(name, value.min(i32::MAX as u32) as i32);
    }
}

/// Trait for extracting smelting experience from cooking block entities.
pub trait CookingBlockEntityBase:
    Sync + Send + Inventory + PropertyDelegate + BlockEntity + Clearable
{
    fn get_cooking_time_spent(&self) -> u16;
    fn get_cooking_total_time(&self) -> u16;
    fn get_lit_time_remaining(&self) -> u16;
    fn get_lit_total_time(&self) -> u16;

    /// Track that a recipe was used (for XP calculation on extraction)
    /// Uses the recipe ID as the recipe identifier
    fn add_recipe_used(&self, recipe: &CookingRecipe);
    /// Extract and reset accumulated experience, returning the total as an integer
    /// Calculates XP from tracked recipes and clears the `recipes_used` map
    fn extract_experience_from_recipes(&self, experience: &dyn Fn(&str) -> Option<f32>) -> i32;

    fn get_input_item(&self) -> ItemStack;
    fn get_fuel_item(&self) -> ItemStack;
    fn get_output_item(&self) -> ItemStack;

    fn set_cooking_time_spent(&self, spent_time: u16);
    fn set_cooking_total_time(&self, total_time: u16);
    fn set_lit_time_remaining(&self, remaining_time: u16);
    fn set_lit_total_time(&self, total_time: u16);

    fn is_burning(&self) -> bool;
    fn can_accept_recipe_output(&self, recipe: Option<&CookingRecipe>, max_count: u8) -> bool;
    fn craft_recipe(&self, recipe: &CookingRecipe, input: &ItemStack, revision: u64) -> bool;
    fn select_cooking_recipe(&self, server: &crate::server::Server, ordinal: usize) -> bool;
    /// Pin a matching transfer without replacing the ingredients or restarting the same recipe.
    fn select_cooking_recipe_by_id(&self, server: &crate::server::Server, id: &str) -> bool {
        if !pumpkin_inventory::crafting::crafting_screen_handler::recipe_result_cycling_enabled() {
            return false;
        }
        let input = self.get_input_item();
        !input.is_empty() && self.place_cooking_recipe(server, &input, &input, id)
    }

    fn place_cooking_recipe(
        &self,
        server: &crate::server::Server,
        before: &ItemStack,
        after: &ItemStack,
        recipe: &str,
    ) -> bool;
    fn selected_cooking_recipe_id(&self, server: &crate::server::Server) -> Option<String>;
}

#[macro_export]
macro_rules! impl_cooking_block_entity_base {
    ($struct_name:ty, $recipe_kind:expr) => {
        impl CookingBlockEntityBase for $struct_name {
            fn get_cooking_time_spent(&self) -> u16 {
                self.cooking_time_spent.load(Ordering::Relaxed)
            }

            fn get_cooking_total_time(&self) -> u16 {
                self.cooking_total_time.load(Ordering::Relaxed)
            }

            // Keep the existing narrow WASM/Host query contract. Native
            // ticking, persistence and properties use the full counters.
            fn get_lit_time_remaining(&self) -> u16 {
                u16::try_from(self.lit_time_remaining_full()).unwrap_or(u16::MAX)
            }

            fn get_lit_total_time(&self) -> u16 {
                u16::try_from(self.lit_total_time_full()).unwrap_or(u16::MAX)
            }

            fn get_input_item(&self) -> ItemStack {
                let items = self
                    .items
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                items[0].clone()
            }

            fn get_fuel_item(&self) -> ItemStack {
                let items = self
                    .items
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                items[1].clone()
            }

            fn get_output_item(&self) -> ItemStack {
                let items = self
                    .items
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                items[2].clone()
            }

            fn set_cooking_time_spent(&self, spent_time: u16) {
                self.cooking_time_spent.store(spent_time, Ordering::Relaxed);
            }

            fn set_cooking_total_time(&self, total_time: u16) {
                self.cooking_total_time.store(total_time, Ordering::Relaxed);
            }

            fn set_lit_time_remaining(&self, remaining_time: u16) {
                self.set_lit_time_remaining_full(u32::from(remaining_time));
            }

            fn set_lit_total_time(&self, total_time: u16) {
                self.set_lit_total_time_full(u32::from(total_time));
            }

            fn is_burning(&self) -> bool {
                self.lit_time_remaining_full() > 0
            }

            fn add_recipe_used(&self, recipe: &$crate::server::recipe::CookingRecipe) {
                // Track recipe usage by recipe ID for XP calculation
                let recipe_id = recipe.id.to_string();
                let mut recipes = self.recipes_used.lock_or_init();
                *recipes.entry(recipe_id).or_insert(0) += 1;
            }

            fn extract_experience_from_recipes(
                &self,
                experience: &dyn Fn(&str) -> Option<f32>,
            ) -> i32 {
                // Calculate total XP from tracked recipes and clear the map (vanilla behavior)
                let Some(lock) = self.recipes_used.get() else {
                    return 0;
                };
                let mut recipes = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut total_xp: f32 = 0.0;
                for (recipe_id, count) in recipes.iter() {
                    // Look up the recipe's XP value
                    if let Some(xp) = experience(recipe_id) {
                        total_xp += xp * (*count as f32);
                    }
                }
                recipes.clear();
                total_xp.floor() as i32
            }

            fn can_accept_recipe_output(
                &self,
                recipe: Option<&$crate::server::recipe::CookingRecipe>,
                max_count: u8,
            ) -> bool {
                if recipe.is_none() {
                    return false;
                }
                let Ok(items) = self.items.try_read() else {
                    return false;
                };
                $crate::block::entities::furnace_like_block_entity::can_accept_recipe_output_from_items(
                    &items, recipe, max_count,
                )
            }
            fn craft_recipe(
                &self,
                recipe: &$crate::server::recipe::CookingRecipe,
                input: &ItemStack,
                revision: u64,
            ) -> bool {
                let Ok(mut items) = self.items.try_write() else {
                    return false;
                };
                let result = ItemStack::new(recipe.count, recipe.result);
                if self.cooking_preference.revision.load(Ordering::Acquire) != revision
                    || items[0].is_empty()
                    || !items[0].are_items_and_components_equal(input)
                    || (!items[2].is_empty() && !items[2].are_items_and_components_equal(&result))
                    || u16::from(items[2].item_count) + u16::from(recipe.count)
                        > u16::from(
                            self.get_max_count_per_stack()
                                .min(result.get_max_stack_size()),
                        )
                {
                    return false;
                }
                if items[2].is_empty() {
                    items[2] = result;
                } else {
                    items[2].increment(recipe.count);
                }
                self.add_recipe_used(recipe);
                if items[0].item.id == pumpkin_data::item::Item::WET_SPONGE.id
                    && !items[1].is_empty()
                    && items[1].item.id == pumpkin_data::item::Item::BUCKET.id
                {
                    items[1] = ItemStack::new(1, &pumpkin_data::item::Item::WATER_BUCKET);
                }
                items[0].decrement(1);
                true
            }

            fn selected_cooking_recipe_id(
                &self,
                server: &$crate::server::Server,
            ) -> Option<String> {
                let input = self.get_input_item();
                let preferred = self.cooking_preference.read();
                let manager = &server.recipe_manager;
                preferred
                    .as_deref()
                    .and_then(Option::as_deref)
                    .and_then(|id| manager.preferred_cooking(input.item, &$recipe_kind, id))
                    .or_else(|| manager.cooking_choices(input.item, &$recipe_kind, 1).pop())
                    .map(|choice| choice.id.into_owned())
            }

            fn select_cooking_recipe(
                &self,
                server: &$crate::server::Server,
                ordinal: usize,
            ) -> bool {
                if ordinal >= 64 {
                    return false;
                }
                let Ok(items) = self.items.try_write() else {
                    return false;
                };
                if items[0].is_empty() {
                    return false;
                }
                let Some(choice) = server
                    .recipe_manager
                    .cooking_choices(items[0].item, &$recipe_kind, ordinal + 1)
                    .into_iter()
                    .nth(ordinal)
                else {
                    return false;
                };
                self.apply_cooking_choice(choice, false);
                drop(items);
                true
            }

            fn place_cooking_recipe(
                &self,
                server: &$crate::server::Server,
                before: &ItemStack,
                after: &ItemStack,
                recipe: &str,
            ) -> bool {
                let Some(choice) = server.recipe_manager.preferred_cooking(after.item, &$recipe_kind, recipe) else {
                    return false;
                };
                let same_input = before.are_items_and_components_equal(after);
                let cycling = pumpkin_inventory::crafting::crafting_screen_handler::recipe_result_cycling_enabled();
                let revision = self.cooking_preference.revision.load(Ordering::Acquire);
                // Topping up a manually started default recipe must not restart its timer.
                let keep_progress = cycling && same_input
                    && self.selected_cooking_recipe_id(server).as_deref() == Some(recipe);
                let Ok(mut items) = self.items.try_write() else {
                    return false;
                };
                // A hopper or furnace tick may have changed this slot since placement was planned.
                if self.cooking_preference.revision.load(Ordering::Acquire) != revision
                    || items[0].item_count != before.item_count
                    || !items[0].are_items_and_components_equal(before)
                {
                    return false;
                }
                items[0].clone_from(after);
                self.on_stack_set(0, same_input, after);
                if cycling {
                    self.apply_cooking_choice(choice, keep_progress);
                }
                self.mark_dirty();
                true
            }
        }

        impl $struct_name {
            fn lit_time_remaining_full(&self) -> u32 {
                self.lit_time_remaining.load(Ordering::Relaxed)
            }

            fn lit_total_time_full(&self) -> u32 {
                self.lit_total_time.load(Ordering::Relaxed)
            }

            fn set_lit_time_remaining_full(&self, ticks: u32) {
                self.lit_time_remaining
                    .store(ticks.min(i32::MAX as u32), Ordering::Relaxed);
            }

            fn set_lit_total_time_full(&self, ticks: u32) {
                self.lit_total_time
                    .store(ticks.min(i32::MAX as u32), Ordering::Relaxed);
            }

            fn apply_cooking_choice(&self, choice: $crate::server::recipe::CookingRecipe, keep_progress: bool) {
                let mut preference = self.cooking_preference.write();
                if preference.as_deref() != Some(choice.id.as_ref()) {
                    *preference = Some(choice.id.into_owned());
                    if !keep_progress {
                        self.set_cooking_total_time(choice.ticks as u16);
                        self.set_cooking_time_spent(0);
                    }
                    self.cooking_preference
                        .revision
                        .fetch_add(1, Ordering::Release);
                    self.mark_dirty();
                }
            }
        }
    };
}

#[macro_export]
macro_rules! impl_property_delegate_for_cooking {
    ($struct_name:ty) => {
        impl $crate::block::entities::PropertyDelegate for $struct_name {
            fn get_property(&self, index: i32) -> i32 {
                match index {
                    0 => self.lit_time_remaining_full() as i32,
                    1 => self.lit_total_time_full() as i32,
                    2 => self.get_cooking_time_spent() as i32,
                    3 => self.get_cooking_total_time() as i32,
                    _ => 0,
                }
            }

            fn set_property(&self, index: i32, value: i32) {
                match index {
                    0 => self.set_lit_time_remaining_full(value.max(0) as u32),
                    1 => self.set_lit_total_time_full(value.max(0) as u32),
                    2 => self.set_cooking_time_spent(value as u16),
                    3 => self.set_cooking_total_time(value as u16),
                    _ => {}
                }
            }

            fn get_properties_size(&self) -> i32 {
                4
            }
        }
    };
}

#[macro_export]
macro_rules! impl_clearable_for_cooking {
    ($struct_name:ty) => {
        impl pumpkin_inventory::Clearable for $struct_name {
            fn clear(&self) {
                let mut items = self
                    .items
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                items.fill_with(|| ItemStack::EMPTY.clone());
                self.mark_dirty();
            }
        }
    };
}

#[macro_export]
macro_rules! impl_experience_container_for_cooking {
    ($struct_name:ty) => {
        impl $crate::block::entities::furnace_like_block_entity::ExperienceContainer
            for $struct_name
        {
            fn extract_experience(&self, recipe: &dyn Fn(&str) -> Option<f32>) -> i32 {
                // Delegate to the CookingBlockEntityBase method
                self.extract_experience_from_recipes(recipe)
            }
        }
    };
}

#[macro_export]
macro_rules! impl_inventory_for_cooking {
    ($struct_name:ty, $recipe_kind:expr) => {
        impl pumpkin_inventory::Inventory for $struct_name {
            fn size(&self) -> usize {
                Self::INVENTORY_SIZE
            }

            fn is_empty(&self) -> bool {
                let items = self
                    .items
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                items.iter().all(|s| s.is_empty())
            }

            fn get_stack(&self, slot: usize) -> ItemStack {
                let items = self
                    .items
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                items[slot].clone()
            }

            fn remove_stack(&self, slot: usize) -> ItemStack {
                let mut items = self
                    .items
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let removed = std::mem::replace(&mut items[slot], ItemStack::EMPTY.clone());
                self.mark_dirty();
                removed
            }

            fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
                let mut items = self
                    .items
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let res = if !items[slot].is_empty() && amount > 0 {
                    items[slot].split(amount)
                } else {
                    ItemStack::EMPTY.clone()
                };
                self.mark_dirty();
                res
            }

            fn set_stack(&self, slot: usize, stack: ItemStack) {
                let mut items = self
                    .items
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let is_same_item = !stack.is_empty()
                    && ItemStack::are_items_and_components_equal(&items[slot], &stack);

                items[slot] = stack.clone();
                self.on_stack_set(slot, is_same_item, &stack);

                // Always consider the inventory changed when setting a stack
                self.mark_dirty();
            }

            fn update_stack(
                &self,
                slot: usize,
                update: &mut dyn FnMut(&mut ItemStack) -> bool,
            ) -> bool {
                let mut items = self
                    .items
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(stack) = items.get_mut(slot) else {
                    return false;
                };
                let old = (slot == 0).then(|| stack.clone());
                if !update(stack) {
                    return false;
                }
                let is_same_item = old.is_some_and(|old| {
                    !stack.is_empty() && ItemStack::are_items_and_components_equal(&old, stack)
                });
                self.on_stack_set(slot, is_same_item, stack);
                true
            }

            fn mark_dirty(&self) {
                self.dirty.store(true, Ordering::Relaxed);
                self.comparator_dirty.store(true, Ordering::Relaxed);
            }

            fn try_update_stack(
                &self,
                slot: usize,
                update: &mut dyn FnMut(&mut ItemStack) -> bool,
            ) -> bool {
                let Ok(mut items) = self.items.try_write() else {
                    return false;
                };
                let Some(stack) = items.get_mut(slot) else {
                    return false;
                };
                let mut next = stack.clone();
                if !update(&mut next) {
                    return false;
                }
                let same =
                    !next.is_empty() && ItemStack::are_items_and_components_equal(stack, &next);
                *stack = next;
                self.on_stack_set(slot, same, stack);
                true
            }

            fn try_update_inventory(
                &self,
                update: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
            ) -> bool {
                let Ok(mut items) = self.items.try_write() else {
                    return false;
                };
                let before = items.clone();
                let mut next = before.clone();
                if !update(before.as_slice(), next.as_mut_slice()) {
                    return false;
                }
                for (slot, stack) in next.iter().enumerate() {
                    if !(before[slot].is_empty() && stack.is_empty())
                        && (before[slot].item_count != stack.item_count
                            || !ItemStack::are_items_and_components_equal(&before[slot], stack))
                    {
                        let same = slot == 0
                            && !stack.is_empty()
                            && ItemStack::are_items_and_components_equal(&before[slot], stack);
                        items[slot] = stack.clone();
                        self.on_stack_set(slot, same, &items[slot]);
                    }
                }
                true
            }

            fn is_valid_slot_for(&self, slot: usize, stack: &ItemStack) -> bool {
                match slot {
                    2 => false,
                    1 => {
                        stack.is_cooking_fuel()
                            || (stack.item.id == pumpkin_data::item::Item::BUCKET.id
                                && self.get_stack(1).item.id != pumpkin_data::item::Item::BUCKET.id)
                    }
                    _ => slot < Self::INVENTORY_SIZE,
                }
            }

            fn is_valid_slot_for_inventory(
                &self,
                slot: usize,
                stack: &ItemStack,
                inventory: &[ItemStack],
            ) -> bool {
                match slot {
                    2 => false,
                    1 => {
                        stack.is_cooking_fuel()
                            || (stack.item.id == pumpkin_data::item::Item::BUCKET.id
                                && inventory.get(1).is_some_and(|current| {
                                    current.item.id != pumpkin_data::item::Item::BUCKET.id
                                }))
                    }
                    _ => slot < Self::INVENTORY_SIZE,
                }
            }

            fn is_sided(&self) -> bool {
                true
            }

            fn get_slots_for_face(
                &self,
                direction: pumpkin_data::BlockDirection,
            ) -> &'static [usize] {
                match direction {
                    pumpkin_data::BlockDirection::Down => &[2, 1],
                    pumpkin_data::BlockDirection::Up => &[0],
                    _ => &[1],
                }
            }

            fn can_take_item_through_face(
                &self,
                slot: usize,
                stack: &ItemStack,
                direction: pumpkin_data::BlockDirection,
            ) -> bool {
                use pumpkin_data::tag::Taggable;
                if direction == pumpkin_data::BlockDirection::Down && slot == 1 {
                    stack
                        .item
                        .has_tag(&pumpkin_data::tag::Item::MINECRAFT_FURNACE_FUEL_BOTTOM_TAKEABLE)
                } else {
                    true
                }
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }

        impl $struct_name {
            /// Vanilla `AbstractFurnaceBlockEntity.setItem`: a different input item restarts cooking.
            fn on_stack_set(&self, slot: usize, is_same_item: bool, stack: &ItemStack) {
                if slot == 0 && !is_same_item {
                    self.set_cooking_total_time(Self::input_cooking_time(stack));
                    self.set_cooking_time_spent(0);
                }
            }

            fn input_cooking_time(stack: &ItemStack) -> u16 {
                pumpkin_data::recipes::get_cooking_recipe_with_ingredient(stack.item, $recipe_kind)
                    .map_or(0, |recipe| recipe.cookingtime as u16)
            }
        }
    };
}

#[macro_export]
macro_rules! impl_block_entity_for_cooking {
    ($struct_name:ty,$recipe_kind:expr) => {
        impl $struct_name {
            fn write_cooking_nbt(
                &self,
                nbt: &mut pumpkin_nbt::compound::NbtCompound,
                recipes: Option<&std::collections::HashMap<String, u32>>,
            ) {
                nbt.put_short("cooking_total_time", self.get_cooking_total_time() as i16);
                nbt.put_short("cooking_time_spent", self.get_cooking_time_spent() as i16);
                $crate::block::entities::furnace_like_block_entity::write_lit_counter(nbt, "lit_total_time", self.lit_total_time_full());
                $crate::block::entities::furnace_like_block_entity::write_lit_counter(nbt, "lit_time_remaining", self.lit_time_remaining_full());
                if let Some(recipes) = recipes
                    && !recipes.is_empty()
                {
                    let mut used = pumpkin_nbt::compound::NbtCompound::new();
                    for (recipe_id, count) in recipes {
                        used.put_int(recipe_id.as_str(), *count as i32);
                    }
                    nbt.put_compound("RecipesUsed", used);
                }
            }

            pub(crate) fn cooking_timers_changed(
                &self,
                saved: &pumpkin_nbt::compound::NbtCompound,
            ) -> bool {
                use $crate::block::entities::furnace_like_block_entity::read_lit_counter;

                saved.get_short("cooking_total_time").unwrap_or(0) != self.get_cooking_total_time() as i16
                    || saved.get_short("cooking_time_spent").unwrap_or(0) != self.get_cooking_time_spent() as i16
                    || read_lit_counter(saved, "lit_total_time") != self.lit_total_time_full()
                    || read_lit_counter(saved, "lit_time_remaining") != self.lit_time_remaining_full()
            }

            fn update_lit_block_state(&self, world: &Arc<$crate::world::World>, lit: bool) {
                let (furnace_block, furnace_block_state) =
                    world.get_block_and_state(&self.position);
                if $crate::block::entities::furnace_like_block_entity::is_cooking_block(
                    furnace_block,
                ) && let Some(next) = furnace_block.with_property(
                    furnace_block_state.id,
                    pumpkin_data::block_properties::Property::Lit(lit),
                ) {
                    world.set_block_state(
                        &self.position,
                        next,
                        $crate::world::BlockFlags::NOTIFY_ALL,
                    );
                }
            }
        }

        impl $crate::block::entities::BlockEntity for $struct_name {
            fn needs_tick(&self) -> bool {
                if self.is_burning()
                    || self.get_cooking_time_spent() != 0
                    || self.is_comparator_dirty()
                {
                    return true;
                }
                let Ok(items) = self.items.try_read() else {
                    return true;
                };
                !items[0].is_empty() && !items[1].is_empty()
            }

            #[expect(clippy::too_many_lines)]
            fn tick(
                &self,
                world: &Arc<$crate::world::World>,
            ) {
                let was_burning = self.is_burning();
                let mut is_dirty = false;
                if was_burning {
                    self.lit_time_remaining.fetch_sub(1, Ordering::Relaxed);
                }

                let Ok(items_guard) = self.items.try_read() else {
                    return;
                };

                let is_burning_now = self.is_burning();
                let top_empty = items_guard[0].is_empty();
                let bottom_empty = items_guard[1].is_empty();

                if !is_burning_now && (top_empty || bottom_empty) {
                    drop(items_guard);
                    if self.get_cooking_time_spent() > 0 {
                        let _ = self.cooking_time_spent.try_update(
                            Ordering::Acquire,
                            Ordering::Acquire,
                            |v| {
                                Some(
                                    v.saturating_sub(2)
                                        .min(self.cooking_total_time.load(Ordering::Acquire)),
                                )
                            },
                        );
                    }
                    if was_burning {
                        self.update_lit_block_state(world, false);
                        self.mark_dirty();
                    }
                    return;
                }

                if top_empty {
                    drop(items_guard);
                    self.set_cooking_time_spent(0);
                    return;
                }

                let top_item = &items_guard[0];
                let recipe_revision = self.cooking_preference.revision.load(Ordering::Acquire);
                let preferred = if recipe_revision != 0 {
                    self.cooking_preference.read()
                } else {
                    None
                };
                let furnace_recipe = preferred
                    .as_deref()
                    .and_then(Option::as_deref)
                    .and_then(|id| {
                        world
                            .server
                            .upgrade()?
                            .recipe_manager
                            .preferred_cooking(top_item.item, &$recipe_kind, id)
                    })
                    .or_else(|| {
                        $crate::server::recipe::cooking_recipe(world, top_item.item, $recipe_kind)
                    });
                drop(preferred);

                let can_accept_output =
                    $crate::block::entities::furnace_like_block_entity::can_accept_recipe_output_from_items(
                        &items_guard,
                        furnace_recipe.as_ref(),
                        self.get_max_count_per_stack(),
                    );
                let top_registry_key = top_item.item.registry_key;
                let fuel_info = (!is_burning_now && can_accept_output).then(|| {
                    let is_fast = matches!(
                        $recipe_kind,
                        CookingRecipeKind::Blasting | CookingRecipeKind::Smoking
                    );
                    let bottom_item = &items_guard[1];
                    let fuel_ticks = bottom_item.cooking_fuel_ticks(is_fast).unwrap_or(0);
                    (bottom_item.item.registry_key, fuel_ticks)
                });
                let cooking_spent = self.get_cooking_time_spent();
                let top_clone = (can_accept_output
                    && (cooking_spent == 0
                        || cooking_spent.wrapping_add(1) == self.get_cooking_total_time()))
                .then(|| top_item.clone());
                drop(items_guard);

                if let Some((bottom_registry_key, adjusted_fuel_ticks)) = fuel_info {
                    let mut burn_ticks = adjusted_fuel_ticks;
                    let mut burn_cancelled = false;
                    if let Some(server) = world.server.upgrade() {
                        let mut burn_event =
                            $crate::plugin::api::events::inventory::furnace_burn::FurnaceBurnEvent::new(
                                self.position,
                                bottom_registry_key.to_string(),
                                adjusted_fuel_ticks,
                            );
                        burn_event = server.plugin_manager.fire_blocking(&server, burn_event);
                        if burn_event.cancelled {
                            burn_cancelled = true;
                        } else {
                            burn_ticks = burn_event.burn_time;
                        }
                    }
                    if !burn_cancelled {
                        self.set_lit_time_remaining_full(burn_ticks);
                        self.set_lit_total_time_full(burn_ticks);

                        if self.is_burning() {
                            is_dirty = true;
                            if let Ok(mut items_guard) = self.items.try_write()
                                && !items_guard[1].is_empty()
                            {
                                let remainder = items_guard[1].crafting_remainder();
                                items_guard[1].decrement(1);
                                if let Some(remainder_stack) = remainder {
                                    if items_guard[1].is_empty() {
                                        items_guard[1] = remainder_stack;
                                    } else {
                                        drop(items_guard);
                                        let pos = self.position.to_centered_f64();
                                        let entity = $crate::entity::Entity::new(
                                            world.clone(),
                                            pos,
                                            &pumpkin_data::entity::EntityType::ITEM,
                                        );
                                        world.spawn_entity(std::sync::Arc::new(
                                            $crate::entity::item::ItemEntity::new(
                                                entity,
                                                remainder_stack,
                                            ),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }

                if self.is_burning() && can_accept_output {
                    let mut start_cancelled = false;
                    if self.get_cooking_time_spent() == 0 {
                        if let Some(recipe) = &furnace_recipe {
                            self.set_cooking_total_time(recipe.ticks as u16);
                        }
                        if let Some(server) = world.server.upgrade() {
                            let mut start_event =
                                $crate::plugin::api::events::inventory::furnace_start_smelt::FurnaceStartSmeltEvent::new(
                                    self.position,
                                    top_registry_key.to_string(),
                                    u32::from(self.get_cooking_total_time()),
                                );
                            start_event =
                                server.plugin_manager.fire_blocking(&server, start_event);
                            if start_event.cancelled {
                                start_cancelled = true;
                            } else {
                                self.set_cooking_total_time(start_event.cooking_time as u16);
                            }
                        }
                    }
                    if !start_cancelled {
                        let spent = self
                            .cooking_time_spent
                            .fetch_add(1, Ordering::Relaxed)
                            .wrapping_add(1);

                        if spent == self.get_cooking_total_time() {
                            self.set_cooking_time_spent(0);
                            if let Some(cooking_recipe) = furnace_recipe {
                                let cooking_total_time = cooking_recipe.ticks;
                                self.set_cooking_total_time(cooking_total_time as u16);

                                let mut smelt_cancelled = false;
                                if let Some(server) = world.server.upgrade() {
                                    let mut smelt_event =
                                        $crate::plugin::api::events::inventory::furnace_smelt::FurnaceSmeltEvent::new(
                                            self.position,
                                            top_registry_key.to_string(),
                                            cooking_recipe.result.identifier().into_owned(),
                                        );
                                    smelt_event =
                                        server.plugin_manager.fire_blocking(&server, smelt_event);
                                    if smelt_event.cancelled {
                                        smelt_cancelled = true;
                                    }
                                }
                                if !smelt_cancelled {
                                    let input = top_clone.unwrap_or_else(|| self.get_input_item());
                                    is_dirty |=
                                        self.craft_recipe(&cooking_recipe, &input, recipe_revision);
                                }
                            }
                        }
                    }
                } else {
                    self.set_cooking_time_spent(0);
                }

                if was_burning != self.is_burning() {
                    is_dirty = true;
                    self.update_lit_block_state(world, self.is_burning());
                }

                if is_dirty {
                    self.mark_dirty();
                }
            }

            fn resource_location(&self) -> &'static str {
                Self::ID
            }

            fn get_position(&self) -> BlockPos {
                self.position
            }

            fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
            where
                Self: Sized,
            {
                let cooking_total_time = AtomicU16::new(
                    nbt.get_short("cooking_total_time")
                        .map_or(0, |cooking_total_time| cooking_total_time as u16),
                );
                let cooking_time_spent = AtomicU16::new(
                    nbt.get_short("cooking_time_spent")
                        .map_or(0, |cooking_time_spent| cooking_time_spent as u16),
                );
                let lit_total_time = AtomicU32::new(
                    $crate::block::entities::furnace_like_block_entity::read_lit_counter(nbt, "lit_total_time"),
                );
                let lit_time_remaining = AtomicU32::new(
                    $crate::block::entities::furnace_like_block_entity::read_lit_counter(nbt, "lit_time_remaining"),
                );
                // Load RecipesUsed from NBT (vanilla format: map of recipe ID -> craft count)
                let mut recipes_used_map = HashMap::new();
                if let Some(recipes_compound) = nbt.get_compound("RecipesUsed") {
                    for (recipe_id, tag) in &recipes_compound.child_tags {
                        if let pumpkin_nbt::tag::NbtTag::Int(count) = tag {
                            recipes_used_map.insert(recipe_id.to_string(), *count as u32);
                        }
                    }
                }

                let mut furnace = Self {
                    position,
                    dirty: AtomicBool::new(false),
                    comparator_dirty: AtomicBool::new(false),
                    items: std::sync::RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
                    cooking_total_time,
                    cooking_time_spent,
                    lit_total_time,
                    lit_time_remaining,
                    recipes_used: $crate::block::entities::furnace_like_block_entity::RecipesUsedSlot::from_map(recipes_used_map),
                    cooking_preference: $crate::block::entities::furnace_like_block_entity::CookingPreference::from_nbt(nbt),
                    metadata: $crate::block::entities::ContainerMetadata::from_nbt(nbt),
                };
                pumpkin_inventory::sync_read_items_from_nbt(nbt, furnace.items.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner));

                furnace
            }

            fn write_nbt(&self, nbt: &mut pumpkin_nbt::compound::NbtCompound) {
                if let Some(lock) = self.recipes_used.get() {
                    let recipes = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    self.write_cooking_nbt(nbt, Some(&recipes));
                } else {
                    self.write_cooking_nbt(nbt, None);
                }

                self.cooking_preference.write_nbt(nbt);
                self.write_inventory_nbt(nbt, true);
                self.metadata.write_nbt(nbt);
            }

            fn try_inventory_checkpoint(
                &self,
                edit: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
                persist: &mut dyn FnMut(
                    &pumpkin_nbt::compound::NbtCompound,
                    &pumpkin_nbt::compound::NbtCompound,
                ) -> bool,
            ) -> bool {
                let Ok(mut stacks) = self.items.try_write() else {
                    return false;
                };
                let mut next = stacks.clone();
                if !edit(&*stacks, &mut next) {
                    return false;
                }
                let recipes = if let Some(lock) = self.recipes_used.get() {
                    let Ok(guard) = lock.try_lock() else {
                        return false;
                    };
                    Some(guard)
                } else {
                    None
                };
                let mut before = pumpkin_nbt::compound::NbtCompound::new();
                self.write_identity(&mut before);
                self.write_cooking_nbt(&mut before, recipes.as_deref());
                self.cooking_preference.write_nbt(&mut before);
                self.metadata.write_nbt(&mut before);
                $crate::block::entities::write_checkpoint_items(&*stacks, &mut before);

                let change_input = !(stacks[0].is_empty() && next[0].is_empty())
                    && (next[0].is_empty()
                        || !stacks[0].are_items_and_components_equal(&next[0]));
                let cooking_time = change_input.then(|| Self::input_cooking_time(&next[0]));
                let mut after = before.clone();
                $crate::block::entities::write_checkpoint_items(&next, &mut after);
                if let Some(time) = cooking_time {
                    after.put_short("cooking_total_time", time as i16);
                    after.put_short("cooking_time_spent", 0);
                }
                if !persist(&before, &after) {
                    return false;
                }
                *stacks = next;
                if let Some(time) = cooking_time {
                    self.set_cooking_total_time(time);
                    self.set_cooking_time_spent(0);
                }
                true
            }

            fn apply_item_components(&self, stack: &ItemStack) {
                self.metadata.apply_item_components(stack);
                let mut items = self
                    .items
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                $crate::block::entities::apply_container_items_to_slice(stack, &mut *items);
            }

            fn collect_item_components(&self, stack: &mut ItemStack) {
                self.metadata.collect_name_only(stack);
            }

            fn collect_pick_item_components(&self, stack: &mut ItemStack) {
                self.metadata.collect_item_components(stack);
                let items = self
                    .items
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                $crate::block::entities::collect_container_items_from_slice(&*items, stack);
            }

            fn get_lock(&self) -> Option<pumpkin_data::data_component_impl::LockImpl> {
                self.metadata.get_lock()
            }

            fn get_custom_name(&self) -> Option<pumpkin_util::text::TextComponent> {
                self.metadata.get_custom_name()
            }

            fn get_inventory(
                self: Arc<Self>,
            ) -> Option<Arc<dyn pumpkin_inventory::Inventory>> {
                Some(self)
            }

            fn is_comparator_dirty(&self) -> bool {
                self.comparator_dirty.load(Ordering::Relaxed)
            }

            fn clear_comparator_dirty(&self) {
                self.comparator_dirty.store(false, Ordering::Relaxed);
            }


            fn is_dirty(&self) -> bool {
                self.dirty.load(Ordering::Relaxed)
            }

            fn clear_dirty(&self) {
                self.dirty.store(false, Ordering::Relaxed);
            }

            fn chunk_data_nbt(&self) -> Option<pumpkin_nbt::compound::NbtCompound> {
                let mut nbt = pumpkin_nbt::compound::NbtCompound::new();
                nbt.put_short("cooking_total_time", self.get_cooking_total_time() as i16);
                nbt.put_short("cooking_time_spent", self.get_cooking_time_spent() as i16);
                $crate::block::entities::furnace_like_block_entity::write_lit_counter(&mut nbt, "lit_total_time", self.lit_total_time_full());
                $crate::block::entities::furnace_like_block_entity::write_lit_counter(&mut nbt, "lit_time_remaining", self.lit_time_remaining_full());

                if let Some(lock) = self.recipes_used.get()
                    && let Ok(recipes) = lock.lock()
                    && !recipes.is_empty()
                {
                        let mut recipes_compound = pumpkin_nbt::compound::NbtCompound::new();
                        for (recipe_id, count) in recipes.iter() {
                            recipes_compound.put(
                                recipe_id.as_str(),
                                pumpkin_nbt::tag::NbtTag::Int(*count as i32),
                            );
                        }
                    nbt.put(
                        "RecipesUsed",
                        pumpkin_nbt::tag::NbtTag::Compound(recipes_compound),
                    );
                }

                self.cooking_preference.write_nbt(&mut nbt);
                if let Ok(guard) = self.items.try_read() {
                    pumpkin_inventory::sync_write_items_to_nbt(&*guard, &mut nbt);
                }
                Some(nbt)
            }

            fn bedrock_block_actor_data(&self, _state_id: pumpkin_data::BlockStateId) -> Option<pumpkin_nbt::compound::NbtCompound> {
                let bedrock_id = match $recipe_kind {
                    pumpkin_data::recipes::CookingRecipeKind::Smelting => "Furnace",
                    pumpkin_data::recipes::CookingRecipeKind::Blasting => "BlastFurnace",
                    pumpkin_data::recipes::CookingRecipeKind::Smoking => "Smoker",
                    _ => "Furnace",
                };
                Some($crate::block::entities::furnace_like_block_entity::build_furnace_actor(
                    bedrock_id,
                    self.position,
                    self.get_cooking_time_spent(),
                    self.get_lit_time_remaining(),
                    self.get_lit_total_time(),
                    0,
                    None,
                ))
            }

            fn as_any(&self) -> &dyn std::any::Any {
                self
            }

            fn to_property_delegate(
                self: Arc<Self>,
            ) -> Option<Arc<dyn $crate::block::entities::PropertyDelegate>> {
                Some(self as Arc<dyn $crate::block::entities::PropertyDelegate>)
            }

            fn to_experience_container(
                self: Arc<Self>,
            ) -> Option<
                Arc<dyn $crate::block::entities::furnace_like_block_entity::ExperienceContainer>,
            > {
                Some(
                    self as Arc<
                        dyn $crate::block::entities::furnace_like_block_entity::ExperienceContainer,
                    >,
                )
            }
        }
    };
}

/// Builds the Bedrock block-actor NBT for cooking appliances (Furnace, Smoker, `BlastFurnace`).
#[must_use]
pub fn build_furnace_actor(
    id: &'static str,
    position: pumpkin_util::math::position::BlockPos,
    cook_time: u16,
    lit_remaining: u16,
    lit_total: u16,
    stored_xp: i32,
    custom_name: Option<&str>,
) -> pumpkin_nbt::compound::NbtCompound {
    super::bedrock::BedrockBlockActorBuilder::new(id, position)
        .custom_name(custom_name)
        .put_short("BurnTime", lit_remaining as i16)
        .put_short("BurnDuration", lit_total as i16)
        .put_short("CookTime", cook_time as i16)
        .put_short("StoredXPInt", stored_xp.clamp(0, i16::MAX as i32) as i16)
        .finish()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Weak};

    use arc_swap::ArcSwap;
    use pumpkin_config::world::LevelConfig;
    use pumpkin_data::{
        Block,
        block_properties::FurnaceLikeProperties,
        dimension::Dimension,
        item::Item,
        recipes::{
            CookingRecipeKind, CookingRecipeType, RECIPES_COOKING,
            get_cooking_recipe_with_ingredient, get_recipe_experience,
        },
    };
    use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
    use pumpkin_util::{
        math::{position::BlockPos, vector2::Vector2},
        world_seed::Seed,
    };
    use pumpkin_world::{chunk::ChunkData, level::Level, world::BlockFlags, world_info::LevelData};

    use super::*;
    use crate::block::registry::default_registry;
    use crate::world::World;

    fn fixture_world(folder: &tempfile::TempDir) -> std::io::Result<Arc<World>> {
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD.clone(),
        )?;
        let world = World::load(
            level,
            Arc::new(ArcSwap::from_pointee(LevelData::default(Seed(0)))),
            Dimension::OVERWORLD.clone(),
            default_registry(),
            Weak::new(),
        );
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        Ok(world)
    }

    fn roundtrip_lit_counters<T: CookingBlockEntityBase>() -> Result<(), &'static str> {
        let position = BlockPos::new(0, 64, 0);
        let mut legacy = NbtCompound::new();
        legacy.put_short("lit_total_time", -7936);
        legacy.put_short("lit_time_remaining", -7937);
        let furnace = T::from_nbt(&legacy, position);
        assert_eq!(furnace.get_lit_total_time(), 57_600);
        assert_eq!(furnace.get_lit_time_remaining(), 57_599);

        for (total, remaining) in [
            (57_600, 57_599),
            (65_536, 65_535),
            (i32::MAX, i32::MAX - 201),
        ] {
            furnace.set_property(1, total);
            furnace.set_property(0, remaining);
            assert_eq!(furnace.get_property(1), total);
            assert_eq!(furnace.get_property(0), remaining);
            assert!(furnace.is_burning());
            assert_eq!(
                furnace.get_lit_total_time(),
                u16::try_from(total).unwrap_or(u16::MAX)
            );

            let mut saved = NbtCompound::new();
            furnace.write_nbt(&mut saved);
            let visible = furnace.chunk_data_nbt().ok_or("missing chunk projection")?;
            for nbt in [&saved, &visible] {
                let expected = |value: i32| {
                    u16::try_from(value)
                        .map_or(NbtTag::Int(value), |legacy| NbtTag::Short(legacy as i16))
                };
                assert_eq!(nbt.get("lit_total_time"), Some(&expected(total)));
                assert_eq!(nbt.get("lit_time_remaining"), Some(&expected(remaining)));
            }
            let restored = T::from_nbt(&saved, position);
            assert_eq!(restored.get_property(1), total);
            assert_eq!(restored.get_property(0), remaining);
        }
        Ok(())
    }

    #[test]
    fn wide_lit_counters_preserve_native_and_legacy_save_images() -> Result<(), &'static str> {
        roundtrip_lit_counters::<FurnaceBlockEntity>()?;
        roundtrip_lit_counters::<SmokerBlockEntity>()?;
        roundtrip_lit_counters::<BlastingFurnaceBlockEntity>()?;
        Ok(())
    }

    #[test]
    fn cooking_recipe_index_and_experience_match_linear_scan() {
        let kinds = [
            CookingRecipeKind::Blasting,
            CookingRecipeKind::Smelting,
            CookingRecipeKind::Smoking,
            CookingRecipeKind::CampfireCooking,
        ];
        for id in 0..Item::VANILLA_COUNT {
            let Some(item) = Item::from_vanilla_id(id) else {
                continue;
            };
            for kind in &kinds {
                let expected = RECIPES_COOKING
                    .iter()
                    .find_map(|entry| match (entry, kind) {
                        (CookingRecipeType::Blasting(r), CookingRecipeKind::Blasting)
                        | (CookingRecipeType::Smelting(r), CookingRecipeKind::Smelting)
                        | (CookingRecipeType::Smoking(r), CookingRecipeKind::Smoking)
                        | (
                            CookingRecipeType::CampfireCooking(r),
                            CookingRecipeKind::CampfireCooking,
                        ) => r.ingredient.match_item(item).then_some(r.recipe_id),
                        _ => None,
                    });
                let actual =
                    get_cooking_recipe_with_ingredient(item, kind.clone()).map(|r| r.recipe_id);
                assert_eq!(
                    actual, expected,
                    "mismatch for {} ({kind:?})",
                    item.registry_key
                );
            }
        }

        for entry in RECIPES_COOKING {
            let recipe = match entry {
                CookingRecipeType::Blasting(r)
                | CookingRecipeType::Smelting(r)
                | CookingRecipeType::Smoking(r)
                | CookingRecipeType::CampfireCooking(r) => r,
            };
            let expected = RECIPES_COOKING.iter().find_map(|candidate| {
                let r = match candidate {
                    CookingRecipeType::Blasting(r)
                    | CookingRecipeType::Smelting(r)
                    | CookingRecipeType::Smoking(r)
                    | CookingRecipeType::CampfireCooking(r) => r,
                };
                (r.recipe_id == recipe.recipe_id).then_some(r.experience)
            });
            assert_eq!(get_recipe_experience(recipe.recipe_id), expected);
        }
        assert_eq!(get_recipe_experience("minecraft:nonexistent_recipe"), None);
    }

    #[tokio::test]
    async fn furnace_tick_cooldown_empty_input_and_smelt_cycle()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = fixture_world(&folder)?;

        let unlit_state =
            FurnaceLikeProperties::default(&Block::FURNACE).to_state_id(&Block::FURNACE);
        let mut lit_props = FurnaceLikeProperties::default(&Block::FURNACE);
        lit_props.lit = true;
        let lit_state = lit_props.to_state_id(&Block::FURNACE);

        // 1. Idle furnace cooldown decrement when fuel is out.
        let idle_pos = BlockPos::new(1, 64, 1);
        world.set_block_state(&idle_pos, unlit_state, BlockFlags::empty());
        let idle = FurnaceBlockEntity::new(idle_pos);
        idle.set_cooking_total_time(200);
        idle.set_cooking_time_spent(10);
        idle.tick(&world);
        assert_eq!(idle.get_cooking_time_spent(), 8);
        assert!(!idle.is_burning());
        assert!(!idle.is_dirty());

        // 2. Burning furnace with empty input resets progress while lit, then clears lit on expiry.
        let empty_pos = BlockPos::new(2, 64, 1);
        world.set_block_state(&empty_pos, lit_state, BlockFlags::empty());
        let empty_burning = FurnaceBlockEntity::new(empty_pos);
        empty_burning.set_lit_time_remaining(2);
        empty_burning.set_lit_total_time(200);
        empty_burning.set_cooking_total_time(200);
        empty_burning.set_cooking_time_spent(50);
        empty_burning.tick(&world);
        assert!(empty_burning.is_burning());
        assert_eq!(empty_burning.get_cooking_time_spent(), 0);
        assert!(FurnaceLikeProperties::from_state_id(world.get_block_state(&empty_pos).id).lit);

        empty_burning.tick(&world);
        assert!(!empty_burning.is_burning());
        assert!(!FurnaceLikeProperties::from_state_id(world.get_block_state(&empty_pos).id).lit);
        assert!(empty_burning.is_dirty());

        // 3. Normal smelting cycle from input + fuel to output + XP.
        let smelt_pos = BlockPos::new(3, 64, 1);
        world.set_block_state(&smelt_pos, unlit_state, BlockFlags::empty());
        let smelting = FurnaceBlockEntity::new(smelt_pos);
        smelting.set_stack(0, ItemStack::new(1, &Item::DIAMOND_ORE));
        smelting.set_stack(1, ItemStack::new(1, &Item::COAL));
        smelting.tick(&world);
        assert!(smelting.is_burning());
        assert!(smelting.get_fuel_item().is_empty());
        assert_eq!(smelting.get_cooking_time_spent(), 1);
        assert!(FurnaceLikeProperties::from_state_id(world.get_block_state(&smelt_pos).id).lit);

        for _ in 0..199 {
            smelting.tick(&world);
        }
        assert!(smelting.get_input_item().is_empty());
        let output = smelting.get_output_item();
        assert_eq!(output.item.id, Item::DIAMOND.id);
        assert_eq!(output.item_count, 1);
        assert_eq!(smelting.get_cooking_time_spent(), 0);
        assert_eq!(
            smelting.extract_experience_from_recipes(&get_recipe_experience),
            1
        );
        world.level.shutdown().await;
        Ok(())
    }
}
