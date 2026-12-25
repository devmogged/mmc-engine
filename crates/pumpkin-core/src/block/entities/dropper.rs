use crate::block::entities::BlockEntity;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::{Clearable, Inventory, sync_write_items_to_nbt};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use rand::{RngExt, rng};
use std::any::Any;
use std::array::from_fn;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct DropperBlockEntity {
    pub position: BlockPos,
    pub items: RwLock<Option<Box<[ItemStack; Self::INVENTORY_SIZE]>>>,
    pub dirty: AtomicBool,
    pub comparator_dirty: AtomicBool,
    mounted: AtomicBool,
    pub metadata: super::ContainerMetadata,
}

impl BlockEntity for DropperBlockEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        super::write_native_private_inventory(&self.items, nbt);
        self.metadata.write_nbt(nbt);
    }

    fn try_inventory_checkpoint(
        &self,
        edit: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
        persist: &mut dyn FnMut(&NbtCompound, &NbtCompound) -> bool,
    ) -> bool {
        self.try_update_inventory(&mut |current, trial| {
            if !edit(current, trial) {
                return false;
            }
            let mut before = NbtCompound::new();
            self.write_identity(&mut before);
            self.metadata.write_nbt(&mut before);
            super::write_checkpoint_items(current, &mut before);
            let mut after = before.clone();
            super::write_checkpoint_items(trial, &mut after);
            persist(&before, &after)
        })
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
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
        Self {
            position,
            items: RwLock::new(items),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
            mounted: AtomicBool::new(false),
            metadata: super::ContainerMetadata::from_nbt(nbt),
        }
    }

    fn apply_item_components(&self, stack: &ItemStack) {
        self.metadata.apply_item_components(stack);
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

    fn collect_item_components(&self, stack: &mut ItemStack) {
        self.metadata.collect_name_only(stack);
    }

    fn collect_pick_item_components(&self, stack: &mut ItemStack) {
        self.metadata.collect_item_components(stack);
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(arr) = items.as_deref() {
            super::collect_container_items_from_slice(arr, stack);
        }
    }

    fn get_lock(&self) -> Option<pumpkin_data::data_component_impl::LockImpl> {
        self.metadata.get_lock()
    }

    fn get_custom_name(&self) -> Option<pumpkin_util::text::TextComponent> {
        self.metadata.get_custom_name()
    }

    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
        if self.mounted.load(Ordering::Acquire) {
            return None;
        }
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
        if let Ok(guard) = self.items.try_read()
            && let Some(arr) = guard.as_deref()
        {
            sync_write_items_to_nbt(arr, &mut nbt);
        }
        Some(nbt)
    }

    fn bedrock_block_actor_data(
        &self,
        _state_id: pumpkin_data::BlockStateId,
    ) -> Option<NbtCompound> {
        Some(crate::block::entities::bedrock::build_container_actor(
            "Dropper",
            self.position,
            None,
        ))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl DropperBlockEntity {
    pub const INVENTORY_SIZE: usize = 9;
    pub const ID: &'static str = "minecraft:dropper";

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            items: RwLock::new(None),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
            mounted: AtomicBool::new(false),
            metadata: super::ContainerMetadata::default(),
        }
    }

    pub(crate) fn try_reserve_mounted_capture(&self, expected: &NbtCompound) -> Option<()> {
        super::reserve_mounted_private_inventory(
            self,
            &self.items,
            &self.metadata,
            &self.mounted,
            expected,
        )
    }

    pub(crate) fn cancel_mounted_capture(&self) {
        self.mounted.store(false, Ordering::Release);
    }

    pub fn get_random_slot(&self) -> Option<(usize, ItemStack)> {
        let guard = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.mounted.load(Ordering::Acquire) {
            return None;
        }
        let items = guard.as_deref()?;
        let mut rng = rng();
        let mut count = 0usize;
        let mut chosen = None;
        for (i, stack) in items.iter().enumerate() {
            if !stack.is_empty() {
                count += 1;
                if rng.random_range(0..count) == 0 {
                    chosen = Some(i);
                }
            }
        }
        chosen.map(|i| (i, items[i].clone()))
    }
}

impl Inventory for DropperBlockEntity {
    fn size(&self) -> usize {
        Self::INVENTORY_SIZE
    }

    fn is_empty(&self) -> bool {
        let guard = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.mounted.load(Ordering::Acquire)
            || guard
                .as_deref()
                .is_none_or(|items| items.iter().all(ItemStack::is_empty))
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        let guard = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.mounted.load(Ordering::Acquire) {
            return ItemStack::EMPTY.clone();
        }
        guard
            .as_deref()
            .map_or_else(|| ItemStack::EMPTY.clone(), |items| items[slot].clone())
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        let mut guard = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.mounted.load(Ordering::Acquire) {
            return ItemStack::EMPTY.clone();
        }
        let removed = guard.as_deref_mut().map_or_else(
            || ItemStack::EMPTY.clone(),
            |items| std::mem::replace(&mut items[slot], ItemStack::EMPTY.clone()),
        );
        self.mark_dirty();
        removed
    }

    fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
        let mut guard = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.mounted.load(Ordering::Acquire) {
            return ItemStack::EMPTY.clone();
        }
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

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        let mut guard = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.mounted.load(Ordering::Acquire) {
            return;
        }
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

    fn update_stack(&self, slot: usize, update: &mut dyn FnMut(&mut ItemStack) -> bool) -> bool {
        pumpkin_inventory::update_lazy_locked_stack(&self.items, slot, &mut |stack| {
            !self.mounted.load(Ordering::Acquire) && update(stack)
        })
    }

    fn try_update_stack(
        &self,
        slot: usize,
        update: &mut dyn FnMut(&mut ItemStack) -> bool,
    ) -> bool {
        pumpkin_inventory::try_update_lazy_locked_stack(&self.items, slot, &mut |stack| {
            !self.mounted.load(Ordering::Acquire) && update(stack)
        })
    }

    fn try_update_inventory(
        &self,
        update: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
    ) -> bool {
        pumpkin_inventory::try_update_lazy_locked_inventory(&self.items, &mut |a, b| {
            !self.mounted.load(Ordering::Acquire) && update(a, b)
        })
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for DropperBlockEntity {
    fn clear(&self) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.mounted.load(Ordering::Acquire) {
            *items = None;
            self.mark_dirty();
        }
    }
}
