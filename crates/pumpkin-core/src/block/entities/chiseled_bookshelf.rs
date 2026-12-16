use pumpkin_data::Block;
use pumpkin_data::block_properties::ChiseledBookshelfLikeProperties;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use std::any::Any;
use std::sync::RwLock;
use std::{
    array::from_fn,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI8, Ordering},
    },
};
use tracing::warn;

use crate::{
    block::entities::BlockEntity,
    world::{BlockFlags, World},
};
use pumpkin_inventory::{Clearable, Inventory, sync_write_items_to_nbt};

pub struct ChiseledBookshelfBlockEntity {
    pub position: BlockPos,
    world: std::sync::OnceLock<std::sync::Weak<World>>,
    pub items: RwLock<Option<Box<[ItemStack; Self::INVENTORY_SIZE]>>>,
    pub last_interacted_slot: AtomicI8,
    pub dirty: AtomicBool,
    pub comparator_dirty: AtomicBool,
}

const LAST_INTERACTED_SLOT: &str = "last_interacted_slot";

impl BlockEntity for ChiseledBookshelfBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut items = None;
        if nbt.get_list("Items").is_some_and(|list| !list.is_empty()) {
            let mut arr = Box::new(from_fn(|_| ItemStack::EMPTY.clone()));
            pumpkin_inventory::sync_read_items_from_nbt(nbt, &mut *arr);
            if arr.iter().any(|stack| !stack.is_empty()) {
                items = Some(arr);
            }
        }
        let bookshelf = Self {
            position,
            world: std::sync::OnceLock::new(),
            items: RwLock::new(items),
            last_interacted_slot: AtomicI8::new(-1),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
        };
        if let Some(slot) = nbt.get_int(LAST_INTERACTED_SLOT) {
            bookshelf
                .last_interacted_slot
                .store(slot as i8, Ordering::Relaxed);
        }

        bookshelf
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(arr) = items.as_deref() {
            sync_write_items_to_nbt(arr, nbt);
        } else {
            sync_write_items_to_nbt(&[], nbt);
        }
        nbt.put_int(
            LAST_INTERACTED_SLOT,
            i32::from(self.last_interacted_slot.load(Ordering::Relaxed)),
        );
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
        Some(self as Arc<dyn Inventory>)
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

    fn bedrock_block_actor_data(
        &self,
        _state_id: pumpkin_data::BlockStateId,
    ) -> Option<NbtCompound> {
        let items = self.items.try_read().ok()?;
        let empty = from_fn::<ItemStack, { Self::INVENTORY_SIZE }, _>(|_| ItemStack::EMPTY.clone());
        let slice = items
            .as_deref()
            .map_or(empty.as_slice(), |arr| arr.as_slice());
        Some(
            super::bedrock::BedrockBlockActorBuilder::new("ChiseledBookshelf", self.position)
                .put_list("Items", super::bedrock::build_bedrock_slot_items(slice))
                .put_int(
                    "LastInteractedSlot",
                    i32::from(self.last_interacted_slot.load(Ordering::Relaxed)),
                )
                .finish(),
        )
    }

    fn set_world(&self, world: std::sync::Weak<World>) {
        let _ = self.world.set(world);
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn apply_item_components(&self, stack: &ItemStack) {
        if stack
            .get_data_component::<pumpkin_data::data_component_impl::ContainerImpl>()
            .is_some_and(|c| !c.items.is_empty())
        {
            let mut items = self
                .items
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let arr = items.get_or_insert_with(|| Box::new(from_fn(|_| ItemStack::EMPTY.clone())));
            super::apply_container_items_to_slice(stack, &mut **arr);
        }
    }

    fn collect_pick_item_components(&self, stack: &mut ItemStack) {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(arr) = items.as_deref() {
            super::collect_container_items_from_slice(arr, stack);
        }
    }
}

impl ChiseledBookshelfBlockEntity {
    pub const INVENTORY_SIZE: usize = 6;
    pub const ID: &'static str = "minecraft:chiseled_bookshelf";

    #[must_use]
    pub const fn new(position: BlockPos) -> Self {
        Self {
            position,
            world: std::sync::OnceLock::new(),
            items: RwLock::new(None),
            last_interacted_slot: AtomicI8::new(-1),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
        }
    }

    fn sync_state_if_attached(&self, slot: usize) {
        let Some(world) = self.world.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let (block, state) = world.get_block_and_state(&self.position);
        if block != &Block::CHISELED_BOOKSHELF {
            return;
        }
        let mut properties = ChiseledBookshelfLikeProperties::from_state_id(state.id);
        {
            let guard = self
                .items
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(items) = guard.as_deref() {
                properties.slot_0_occupied = !items[0].is_empty();
                properties.slot_1_occupied = !items[1].is_empty();
                properties.slot_2_occupied = !items[2].is_empty();
                properties.slot_3_occupied = !items[3].is_empty();
                properties.slot_4_occupied = !items[4].is_empty();
                properties.slot_5_occupied = !items[5].is_empty();
            } else {
                properties.slot_0_occupied = false;
                properties.slot_1_occupied = false;
                properties.slot_2_occupied = false;
                properties.slot_3_occupied = false;
                properties.slot_4_occupied = false;
                properties.slot_5_occupied = false;
            }
        };
        self.last_interacted_slot
            .store(slot as i8, Ordering::Relaxed);
        world.set_block_state(
            &self.position,
            properties.to_state_id(&Block::CHISELED_BOOKSHELF),
            BlockFlags::NOTIFY_ALL,
        );
        world.emit_game_event(
            pumpkin_data::game_event::GameEvent::BlockChange.name(),
            self.position.to_centered_f64(),
        );
    }

    pub fn update_state(
        &self,
        mut properties: ChiseledBookshelfLikeProperties,
        world: &Arc<World>,
        slot: usize,
    ) {
        if (0..Self::INVENTORY_SIZE).contains(&slot) {
            self.last_interacted_slot
                .store(slot as i8, Ordering::Relaxed);
            self.mark_dirty();

            let occupied = self
                .items
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_deref()
                .is_some_and(|items| !items[slot].is_empty());
            match slot {
                0 => properties.slot_0_occupied = occupied,
                1 => properties.slot_1_occupied = occupied,
                2 => properties.slot_2_occupied = occupied,
                3 => properties.slot_3_occupied = occupied,
                4 => properties.slot_4_occupied = occupied,
                5 => properties.slot_5_occupied = occupied,
                _ => {}
            }

            world.set_block_state(
                &self.position,
                properties.to_state_id(&Block::CHISELED_BOOKSHELF),
                BlockFlags::NOTIFY_ALL,
            );
            world.emit_game_event(
                pumpkin_data::game_event::GameEvent::BlockChange.name(),
                self.position.to_centered_f64(),
            );
            if let Some(be) = world.get_block_entity(&self.position) {
                world.update_block_entity(&be);
            }
        } else {
            warn!(
                "Invalid interacted slot: {} for chiseled bookshelf at position {:?}",
                slot, self.position
            );
        }
    }

    pub fn set_book(&self, slot: usize, stack: ItemStack) {
        let mut guard = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stack.is_empty() {
            if let Some(items) = guard.as_deref_mut() {
                items[slot] = stack;
            }
        } else {
            let items =
                guard.get_or_insert_with(|| Box::new(from_fn(|_| ItemStack::EMPTY.clone())));
            items[slot] = stack;
        }
        self.mark_dirty();
    }

    pub fn remove_book(&self, slot: usize, amount: u8) -> ItemStack {
        let mut guard = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let res = guard.as_deref_mut().map_or_else(
            || ItemStack::EMPTY.clone(),
            |items| {
                if !items[slot].is_empty() && amount > 0 {
                    items[slot].split(amount)
                } else {
                    ItemStack::EMPTY.clone()
                }
            },
        );
        self.mark_dirty();
        res
    }
}

impl Inventory for ChiseledBookshelfBlockEntity {
    fn size(&self) -> usize {
        Self::INVENTORY_SIZE
    }

    fn is_empty(&self) -> bool {
        let guard = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .as_deref()
            .is_none_or(|items| items.iter().all(ItemStack::is_empty))
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        let guard = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .as_deref()
            .map_or_else(|| ItemStack::EMPTY.clone(), |items| items[slot].clone())
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        let removed = {
            let mut guard = self
                .items
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.as_deref_mut().map_or_else(
                || ItemStack::EMPTY.clone(),
                |items| std::mem::replace(&mut items[slot], ItemStack::EMPTY.clone()),
            )
        };
        if !removed.is_empty() {
            self.sync_state_if_attached(slot);
        }
        self.mark_dirty();
        removed
    }

    fn remove_stack_specific(&self, slot: usize, _amount: u8) -> ItemStack {
        self.remove_stack(slot)
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        use pumpkin_data::tag::Taggable;
        if stack
            .item
            .has_tag(&pumpkin_data::tag::Item::MINECRAFT_BOOKSHELF_BOOKS)
        {
            let mut guard = self
                .items
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let items =
                guard.get_or_insert_with(|| Box::new(from_fn(|_| ItemStack::EMPTY.clone())));
            items[slot] = stack;
            drop(guard);
            self.sync_state_if_attached(slot);
            self.mark_dirty();
        } else if stack.is_empty() {
            self.remove_stack(slot);
        }
    }

    fn get_max_count_per_stack(&self) -> u8 {
        1
    }

    fn is_valid_slot_for(&self, slot: usize, stack: &ItemStack) -> bool {
        use pumpkin_data::tag::Taggable;
        slot < Self::INVENTORY_SIZE
            && stack
                .item
                .has_tag(&pumpkin_data::tag::Item::MINECRAFT_BOOKSHELF_BOOKS)
            && self.get_stack(slot).is_empty()
    }

    fn can_transfer_to(
        &self,
        hopper_inventory: &dyn Inventory,
        _slot: usize,
        stack: &ItemStack,
    ) -> bool {
        (0..hopper_inventory.size()).any(|i| {
            let dst = hopper_inventory.get_stack(i);
            dst.is_empty()
                || (dst.are_items_and_components_equal(stack)
                    && dst.item_count.saturating_add(stack.item_count)
                        <= hopper_inventory
                            .get_max_count_per_stack()
                            .min(dst.get_max_stack_size()))
        })
    }

    fn update_stack(&self, slot: usize, update: &mut dyn FnMut(&mut ItemStack) -> bool) -> bool {
        let changed = pumpkin_inventory::update_lazy_locked_stack(&self.items, slot, update);
        // The lock is released, like `set_stack` the block state follows the slot.
        if changed {
            self.sync_state_if_attached(slot);
        }
        changed
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for ChiseledBookshelfBlockEntity {
    fn clear(&self) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *items = None;
        self.mark_dirty();
    }
}
