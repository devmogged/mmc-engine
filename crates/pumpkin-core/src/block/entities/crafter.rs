use crate::block::entities::BlockEntity;
use crate::world::World;
use pumpkin_data::block_properties::CrafterLikeProperties;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::crafting::recipes::RecipeInputInventory;
use pumpkin_inventory::{
    Clearable, Inventory, PropertyDelegate, sync_read_items_from_nbt, sync_write_items_to_nbt,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockFlags;
use std::any::Any;
use std::array::from_fn;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

pub struct CrafterBlockEntity {
    pub position: BlockPos,
    pub items: RwLock<[ItemStack; Self::INVENTORY_SIZE]>,
    pub disabled_slots: RwLock<[bool; Self::INVENTORY_SIZE]>,
    pub crafting_ticks_remaining: AtomicI32,
    pub triggered: AtomicBool,
    pub dirty: AtomicBool,
    pub comparator_dirty: AtomicBool,
    pub metadata: super::ContainerMetadata,
    /// Serializes machine craft planning with other machine activations.
    /// External hopper and screen mutations must eventually use this same
    /// gate before it can be treated as a full inventory transaction lock.
    pub craft_transaction: std::sync::Mutex<()>,
    /// The selected machine recipe is scoped to this block entity and kept
    /// across ordinary chunk save/reloads. Never store an ordinal alone:
    /// resolve and verify the identity, ingredients and output on activation.
    pub selected_recipe: RwLock<Option<String>>,
}

impl BlockEntity for CrafterBlockEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sync_write_items_to_nbt(items.as_slice(), nbt);
        let disabled = self
            .disabled_slots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let selected = self
            .selected_recipe
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.write_machine_state(nbt, &disabled, selected.as_deref());
    }

    fn try_inventory_checkpoint(
        &self,
        edit: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
        persist: &mut dyn FnMut(&NbtCompound, &NbtCompound) -> bool,
    ) -> bool {
        let Ok(_craft) = self.craft_transaction.try_lock() else {
            return false;
        };
        let Ok(mut items) = self.items.try_write() else {
            return false;
        };
        let mut next = items.clone();
        if !edit(&*items, &mut next) {
            return false;
        }
        // Slot validation may read the disabled mask. set_slot_state takes the
        // items lock first, so the mask cannot change while we stage the edit.
        let (Ok(disabled), Ok(selected)) = (
            self.disabled_slots.try_read(),
            self.selected_recipe.try_read(),
        ) else {
            return false;
        };
        if disabled
            .iter()
            .zip(&next)
            .any(|(&disabled, item)| disabled && !item.is_empty())
        {
            return false;
        }
        let mut before = NbtCompound::new();
        self.write_identity(&mut before);
        self.write_machine_state(&mut before, &disabled, selected.as_deref());
        // Crafter saves omit Items when empty, including after the last extraction.
        let mut after = before.clone();
        sync_write_items_to_nbt(items.as_slice(), &mut before);
        sync_write_items_to_nbt(&next, &mut after);
        if !persist(&before, &after) {
            return false;
        }
        *items = next;
        self.mark_dirty();
        true
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut crafter = Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            disabled_slots: RwLock::new([false; Self::INVENTORY_SIZE]),
            crafting_ticks_remaining: AtomicI32::new(
                nbt.get_int("crafting_ticks_remaining").unwrap_or(0),
            ),
            triggered: AtomicBool::new(
                nbt.get_int("triggered")
                    .map_or_else(|| nbt.get_bool("triggered").unwrap_or(false), |t| t != 0),
            ),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
            metadata: super::ContainerMetadata::from_nbt(nbt),
            craft_transaction: std::sync::Mutex::new(()),
            selected_recipe: RwLock::new(
                nbt.get_string("moddedmc:selected_crafter_recipe")
                    .map(str::to_owned),
            ),
        };

        sync_read_items_from_nbt(
            nbt,
            crafter
                .items
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );

        if let Some(NbtTag::IntArray(disabled)) = nbt.get("disabled_slots") {
            let disabled_array = crafter
                .disabled_slots
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for &idx in disabled {
                if (0..Self::INVENTORY_SIZE as i32).contains(&idx) {
                    disabled_array[idx as usize] = true;
                }
            }
        }

        crafter
    }

    fn needs_tick(&self) -> bool {
        self.crafting_ticks_remaining.load(Ordering::Relaxed) > 0 || self.is_comparator_dirty()
    }

    fn tick(&self, world: &Arc<World>) {
        let remaining = self.crafting_ticks_remaining.load(Ordering::Relaxed);
        if remaining > 0 {
            let next = remaining - 1;
            self.crafting_ticks_remaining.store(next, Ordering::Relaxed);
            if next == 0 {
                let state = world.get_block_state(&self.position);
                let mut props = CrafterLikeProperties::from_state_id(state.id);
                if props.crafting {
                    props.crafting = false;
                    world.set_block_state(
                        &self.position,
                        props.to_state_id(state.id.to_block()),
                        BlockFlags::NOTIFY_ALL,
                    );
                }
            }
        }
    }

    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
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

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        if let Ok(items) = self.items.try_read() {
            sync_write_items_to_nbt(items.as_slice(), &mut nbt);
        }
        nbt.put_int(
            "crafting_ticks_remaining",
            self.crafting_ticks_remaining.load(Ordering::Relaxed),
        );
        nbt.put_int(
            "triggered",
            i32::from(self.triggered.load(Ordering::Relaxed)),
        );
        if let Ok(disabled) = self.disabled_slots.try_read() {
            let disabled_vec: Vec<i32> = disabled
                .iter()
                .enumerate()
                .filter_map(|(i, &d)| d.then_some(i as i32))
                .collect();
            nbt.put("disabled_slots", NbtTag::IntArray(disabled_vec));
        }
        Some(nbt)
    }

    fn bedrock_block_actor_data(
        &self,
        _state_id: pumpkin_data::BlockStateId,
    ) -> Option<NbtCompound> {
        let disabled = self.disabled_slots.try_read().ok()?;
        let mut mask = 0u16;
        for (i, &is_disabled) in disabled.iter().enumerate() {
            if is_disabled {
                mask |= 1 << i;
            }
        }
        Some(
            super::bedrock::BedrockBlockActorBuilder::new("Crafter", self.position)
                .put_short("disabled_slots", mask as i16)
                .put_int(
                    "crafting_ticks_remaining",
                    self.crafting_ticks_remaining.load(Ordering::Relaxed),
                )
                .finish(),
        )
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn apply_item_components(&self, stack: &ItemStack) {
        self.metadata.apply_item_components(stack);
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        super::apply_container_items_to_slice(stack, &mut *items);
    }

    fn collect_pick_item_components(&self, stack: &mut ItemStack) {
        self.metadata.collect_item_components(stack);
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        super::collect_container_items_from_slice(&*items, stack);
    }

    fn get_lock(&self) -> Option<pumpkin_data::data_component_impl::LockImpl> {
        self.metadata.get_lock()
    }

    fn get_custom_name(&self) -> Option<pumpkin_util::text::TextComponent> {
        self.metadata.get_custom_name()
    }
}

impl CrafterBlockEntity {
    fn write_machine_state(
        &self,
        nbt: &mut NbtCompound,
        disabled: &[bool; Self::INVENTORY_SIZE],
        selected: Option<&str>,
    ) {
        nbt.put_int(
            "crafting_ticks_remaining",
            self.crafting_ticks_remaining.load(Ordering::Relaxed),
        );
        nbt.put_int(
            "triggered",
            i32::from(self.triggered.load(Ordering::Relaxed)),
        );

        let disabled_vec: Vec<i32> = disabled
            .iter()
            .enumerate()
            .filter_map(|(i, &d)| d.then_some(i as i32))
            .collect();
        nbt.put("disabled_slots", NbtTag::IntArray(disabled_vec));
        if let Some(recipe) = selected {
            nbt.put_string("moddedmc:selected_crafter_recipe", recipe.to_owned());
        }
        self.metadata.write_nbt(nbt);
    }

    pub const INVENTORY_SIZE: usize = 9;
    pub const SLOT_DISABLED: i32 = 1;
    pub const SLOT_ENABLED: i32 = 0;
    pub const DATA_TRIGGERED: i32 = 9;
    pub const NUM_DATA: i32 = 10;
    pub const ID: &'static str = "minecraft:crafter";

    /// Consumes one item from every occupied slot only if the complete grid
    /// still matches the snapshot used to resolve the recipe. Holding the
    /// shared inventory write lock prevents hopper/menu mutations between
    /// validating and consuming inputs; a failed comparison changes nothing.
    pub fn consume_matching_ingredients(
        &self,
        expected: &[ItemStack; Self::INVENTORY_SIZE],
    ) -> bool {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if items
            .iter()
            .zip(expected.iter())
            .any(|(current, original)| {
                current.item_count != original.item_count
                    || !current.are_items_and_components_equal(original)
            })
        {
            return false;
        }
        for item in items.iter_mut() {
            if !item.is_empty() {
                item.decrement(1);
            }
        }
        self.mark_dirty();
        true
    }

    /// Snapshot all nine slots under one lock. Reading each slot separately
    /// can mix hopper or GUI edits from different moments during recipe matching.
    #[must_use]
    pub fn ingredient_snapshot(&self) -> [ItemStack; Self::INVENTORY_SIZE] {
        self.items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            disabled_slots: RwLock::new([false; Self::INVENTORY_SIZE]),
            crafting_ticks_remaining: AtomicI32::new(0),
            triggered: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
            metadata: super::ContainerMetadata::default(),
            craft_transaction: std::sync::Mutex::new(()),
            selected_recipe: RwLock::new(None),
        }
    }

    #[must_use]
    pub fn is_slot_disabled(&self, slot: usize) -> bool {
        if slot < Self::INVENTORY_SIZE {
            self.disabled_slots
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)[slot]
        } else {
            false
        }
    }

    pub fn set_slot_state(&self, slot: usize, enabled: bool) {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot < Self::INVENTORY_SIZE && items[slot].is_empty() {
            let mut disabled = self
                .disabled_slots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            disabled[slot] = !enabled;
            self.mark_dirty();
        }
    }

    #[must_use]
    pub fn slot_can_be_disabled(&self, slot: usize) -> bool {
        slot < Self::INVENTORY_SIZE
            && self
                .items
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)[slot]
                .is_empty()
    }

    pub fn set_triggered(&self, triggered: bool) {
        self.triggered.store(triggered, Ordering::Relaxed);
    }

    #[must_use]
    pub fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::Relaxed)
    }

    pub fn set_crafting_ticks_remaining(&self, ticks: i32) {
        self.crafting_ticks_remaining
            .store(ticks, Ordering::Relaxed);
    }

    #[must_use]
    pub fn selected_recipe(&self) -> Option<String> {
        self.selected_recipe
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_selected_recipe(&self, recipe: Option<String>) {
        *self
            .selected_recipe
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = recipe;
        self.mark_dirty();
    }

    #[must_use]
    pub fn get_redstone_signal(&self) -> u8 {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let disabled = self
            .disabled_slots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut count = 0;
        for i in 0..Self::INVENTORY_SIZE {
            if !items[i].is_empty() || disabled[i] {
                count += 1;
            }
        }
        count
    }
}

impl RecipeInputInventory for CrafterBlockEntity {
    fn get_width(&self) -> usize {
        3
    }

    fn get_height(&self) -> usize {
        3
    }
}

impl Inventory for CrafterBlockEntity {
    fn size(&self) -> usize {
        Self::INVENTORY_SIZE
    }

    fn is_empty(&self) -> bool {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.iter().all(ItemStack::is_empty)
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
        self.disabled_slots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[slot] = false;
        items[slot] = stack;
        self.mark_dirty();
    }

    fn update_stack(&self, slot: usize, update: &mut dyn FnMut(&mut ItemStack) -> bool) -> bool {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(current) = items.get_mut(slot) else {
            return false;
        };
        let mut trial = current.clone();
        if !update(&mut trial) {
            return false;
        }
        self.disabled_slots
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[slot] = false;
        *current = trial;
        self.mark_dirty();
        true
    }

    fn try_update_inventory(
        &self,
        update: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
    ) -> bool {
        let Ok(_craft) = self.craft_transaction.try_lock() else {
            return false;
        };
        let committed =
            pumpkin_inventory::try_update_locked_inventory(&self.items, &mut |before, after| {
                if !update(before, after) {
                    return false;
                }
                let changed_slots =
                    before
                        .iter()
                        .zip(after.iter())
                        .enumerate()
                        .filter_map(|(slot, (old, new))| {
                            (!(old.is_empty() && new.is_empty())
                                && (old.item_count != new.item_count
                                    || !old.are_items_and_components_equal(new)))
                            .then_some(slot)
                        });
                let mut disabled = self
                    .disabled_slots
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for slot in changed_slots {
                    disabled[slot] = false;
                }
                true
            });
        if committed {
            self.mark_dirty();
        }
        committed
    }

    fn is_valid_slot_for_inventory(
        &self,
        slot: usize,
        _stack: &ItemStack,
        items: &[ItemStack],
    ) -> bool {
        if slot >= Self::INVENTORY_SIZE || self.is_slot_disabled(slot) {
            return false;
        }
        let existing = &items[slot];
        let count = existing.item_count;
        if count >= existing.get_max_stack_size() {
            return false;
        }
        if existing.is_empty() {
            return true;
        }
        let disabled = self
            .disabled_slots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for other_slot in (slot + 1)..Self::INVENTORY_SIZE {
            if !disabled[other_slot] {
                let other = &items[other_slot];
                if other.is_empty()
                    || (other.item_count < count && other.are_items_and_components_equal(existing))
                {
                    return false;
                }
            }
        }
        true
    }

    /// Vanilla `CrafterBlockEntity.canPlaceItem`: hoppers spread items, a slot only takes more while
    /// no later slot is empty or holds fewer of the same item.
    fn is_valid_slot_for(&self, slot: usize, _stack: &ItemStack) -> bool {
        if slot >= Self::INVENTORY_SIZE || self.is_slot_disabled(slot) {
            return false;
        }
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let existing = &items[slot];
        let count = existing.item_count;
        if count >= existing.get_max_stack_size() {
            return false;
        }
        if existing.is_empty() {
            return true;
        }
        let disabled = self
            .disabled_slots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for other_slot in (slot + 1)..Self::INVENTORY_SIZE {
            if !disabled[other_slot] {
                let other = &items[other_slot];
                if other.is_empty()
                    || (other.item_count < count && other.are_items_and_components_equal(existing))
                {
                    return false;
                }
            }
        }
        true
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for CrafterBlockEntity {
    fn clear(&self) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.fill_with(|| ItemStack::EMPTY.clone());
        self.mark_dirty();
    }
}

impl PropertyDelegate for CrafterBlockEntity {
    fn get_property(&self, index: i32) -> i32 {
        if index == Self::DATA_TRIGGERED {
            i32::from(self.is_triggered())
        } else if (0..Self::INVENTORY_SIZE as i32).contains(&index) {
            if self.is_slot_disabled(index as usize) {
                Self::SLOT_DISABLED
            } else {
                Self::SLOT_ENABLED
            }
        } else {
            0
        }
    }

    fn set_property(&self, index: i32, value: i32) {
        if index == Self::DATA_TRIGGERED {
            self.set_triggered(value != 0);
        } else if (0..Self::INVENTORY_SIZE as i32).contains(&index) {
            self.set_slot_state(index as usize, value == Self::SLOT_ENABLED);
        }
    }

    fn get_properties_size(&self) -> i32 {
        Self::NUM_DATA
    }
}

#[cfg(test)]
mod checkpoint_tests {
    use super::{BlockEntity, BlockPos, CrafterBlockEntity, ItemStack, NbtCompound};
    use pumpkin_data::item::Item;

    #[test]
    fn crafter_checkpoint_preserves_the_machine_and_rejects_an_uncommitted_edit() {
        let pos = BlockPos::new(3, 77, -4);
        let crafter = CrafterBlockEntity::new(pos);
        crafter.set_slot_state(2, false);
        crafter.set_selected_recipe(Some("example:shape".to_owned()));
        crafter.set_crafting_ticks_remaining(4);
        crafter.set_triggered(true);
        let mut saved = NbtCompound::new();
        crafter.write_internal(&mut saved);

        let mut insert = |_: &[ItemStack], next: &mut [ItemStack]| {
            next[1] = ItemStack::new(1, &Item::OAK_PLANKS);
            true
        };
        assert!(!crafter.try_inventory_checkpoint(&mut insert, &mut |_, _| false));
        assert!(crafter.ingredient_snapshot()[1].is_empty());
        assert!(!crafter.try_inventory_checkpoint(
            &mut |_, next| {
                next[2] = ItemStack::new(1, &Item::OAK_PLANKS);
                true
            },
            &mut |_, _| true,
        ));
        let mut recorded = NbtCompound::new();
        assert!(
            crafter.try_inventory_checkpoint(&mut insert, &mut |before, after| {
                assert_eq!(*before, saved);
                recorded = after.clone();
                true
            })
        );
        let mut live = NbtCompound::new();
        crafter.write_internal(&mut live);
        assert_eq!(recorded, live);
        let restored = CrafterBlockEntity::from_nbt(&recorded, pos);
        assert!(restored.is_slot_disabled(2));
        assert_eq!(restored.selected_recipe().as_deref(), Some("example:shape"));
        assert_eq!(
            restored.ingredient_snapshot()[1].item.id,
            Item::OAK_PLANKS.id
        );
        assert!(restored.try_inventory_checkpoint(
            &mut |_, next| {
                next[1] = ItemStack::EMPTY.clone();
                true
            },
            &mut |before, after| *before == recorded && *after == saved,
        ));
    }
}
