use pumpkin_data::block_properties::{BarrelLikeProperties, BlockProperties};
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::{Block, FacingExt, item_stack::ItemStack};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::random::xoroshiro128::Xoroshiro;
use pumpkin_util::random::{RandomImpl, get_seed};
use std::any::Any;
use std::sync::{Mutex, RwLock, Weak};
use std::{
    array::from_fn,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::block::viewer::{ViewerCountListener, ViewerCountTracker, ViewerCountTrackerExt};
use crate::world::{BlockFlags, World};
use pumpkin_inventory::{Clearable, Inventory, sync_write_items_to_nbt};

use super::BlockEntity;

pub struct BarrelBlockEntity {
    pub position: BlockPos,
    pub items: RwLock<Option<Box<[ItemStack; Self::INVENTORY_SIZE]>>>,
    pub dirty: AtomicBool,
    pub comparator_dirty: AtomicBool,
    pub(crate) inventory_access: std::sync::atomic::AtomicU8,
    pub loot_table: super::loot_table::LootTableSlot,

    // Viewer
    viewers: ViewerCountTracker,
    // Closing a vanilla barrel must update its OPEN blockstate before an
    // immediate save/stop, not wait for a subsequent block-entity tick.
    // Holding this lock also serializes viewer transitions with immediate closes.
    viewer_world: Mutex<Weak<World>>,
    pub metadata: super::ContainerMetadata,
}

impl BlockEntity for BarrelBlockEntity {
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
        let loot_table = super::loot_table::LootTableSlot::from_nbt(nbt);
        let mut items = None;
        if !loot_table.has_loot_table()
            && nbt.get_list("Items").is_some_and(|list| !list.is_empty())
        {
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
            inventory_access: std::sync::atomic::AtomicU8::new(0),
            loot_table,
            viewers: ViewerCountTracker::new(),
            viewer_world: Mutex::new(Weak::new()),
            metadata: super::ContainerMetadata::from_nbt(nbt),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        if !self.loot_table.write_nbt(nbt) {
            self.write_inventory_nbt(nbt, true);
        }
        self.metadata.write_nbt(nbt);
    }

    fn loot_table_key(&self) -> Option<String> {
        self.loot_table.key()
    }

    fn has_loot_table(&self) -> bool {
        self.loot_table.has_loot_table()
    }

    fn unpack_loot_table_with(&self, generate: &mut dyn FnMut(String, i64) -> Vec<ItemStack>) {
        if crate::world::loot::unpack_loot_into_lazy_slots(&self.loot_table, &self.items, generate)
            .is_some()
        {
            self.mark_dirty();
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

    fn needs_tick(&self) -> bool {
        self.is_comparator_dirty()
            || self.viewers.current.load(Ordering::Relaxed)
                != self.viewers.old.load(Ordering::Relaxed)
    }

    fn tick(&self, world: &Arc<World>) {
        if self.inventory_access.load(Ordering::Acquire) == 2 {
            return;
        }
        // Serialize viewer transitions with immediate inventory closes. A
        // tick must never finish its OPEN callback after a CLOSE callback.
        let mut viewer_world = self
            .viewer_world
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *viewer_world = Arc::downgrade(world);
        self.viewers
            .update_viewer_count::<Self>(self, world, &self.position);
    }

    fn set_world(&self, world: Weak<World>) {
        *self
            .viewer_world
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = world;
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
        if self.has_loot_table() {
            let world = self
                .viewer_world
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .upgrade()?;
            let entity: Arc<dyn BlockEntity> = self.clone();
            if !crate::block::blocks::chests::unpack_loot_table(&world, &entity, None) {
                return None;
            }
        }
        match self
            .inventory_access
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) | Err(1) => Some(self),
            Err(_) => None,
        }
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
            "Barrel",
            self.position,
            None,
        ))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl BarrelBlockEntity {
    // Caller holds the world cell and BE-tick fences and proved this is the
    // only live indexed inventory. Protect the actual slots while reading the
    // complete image and retiring otherwise-stale inventory access.
    pub(crate) fn try_reserve_mounted_capture(&self, expected: &NbtCompound) -> Option<u8> {
        let slots = self.items.try_write().ok()?;
        if self.viewers.get_viewer_count() != 0 || self.has_loot_table() {
            return None;
        }
        let mut exact = NbtCompound::new();
        self.write_identity(&mut exact);
        if let Some(items) = slots.as_deref() {
            sync_write_items_to_nbt(items, &mut exact);
        }
        if exact.get("Items").is_none() {
            exact.put_list("Items", Vec::new());
        }
        self.metadata.write_nbt(&mut exact);
        if &exact != expected || exact.get("lock").is_some() {
            return None;
        }
        let access = self.inventory_access.load(Ordering::Acquire);
        if access > 1 {
            return None;
        }
        self.inventory_access
            .compare_exchange(access, 2, Ordering::AcqRel, Ordering::Acquire)
            .ok()
    }
}

impl ViewerCountListener for BarrelBlockEntity {
    fn on_container_open(&self, world: &Arc<World>, _position: &BlockPos) {
        self.play_sound(world, Sound::BlockBarrelOpen);
        self.set_open(world, true);
    }

    fn on_container_close(&self, world: &Arc<World>, _position: &BlockPos) {
        self.play_sound(world, Sound::BlockBarrelClose);
        self.set_open(world, false);
    }
}

impl BarrelBlockEntity {
    pub const INVENTORY_SIZE: usize = 27;
    pub const ID: &'static str = "minecraft:barrel";

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            items: RwLock::new(None),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
            inventory_access: std::sync::atomic::AtomicU8::new(0),
            loot_table: super::loot_table::LootTableSlot::new(),
            viewers: ViewerCountTracker::new(),
            viewer_world: Mutex::new(Weak::new()),
            metadata: super::ContainerMetadata::default(),
        }
    }

    fn set_open(&self, world: &Arc<World>, open: bool) {
        let (block, state) = world.get_block_and_state(&self.position);
        if !BarrelLikeProperties::handles_block_id(block.id) {
            return;
        }
        let mut properties = BarrelLikeProperties::from_state_id(state.id);
        properties.open = open;
        world.set_block_state(
            &self.position,
            properties.to_state_id(&Block::BARREL),
            BlockFlags::NOTIFY_ALL,
        );
    }

    fn play_sound(&self, world: &Arc<World>, sound: Sound) {
        let mut rng = Xoroshiro::from_seed(get_seed());

        let (block, state) = world.get_block_and_state(&self.position);
        if !BarrelLikeProperties::handles_block_id(block.id) {
            return;
        }
        let properties = BarrelLikeProperties::from_state_id(state.id);
        let direction = properties.facing.to_block_direction().to_offset();
        let position = Vector3::new(
            self.position.0.x as f64 + 0.5 + direction.x as f64 / 2.0,
            self.position.0.y as f64 + 0.5 + direction.y as f64 / 2.0,
            self.position.0.z as f64 + 0.5 + direction.z as f64 / 2.0,
        );
        world.play_sound_fine(
            sound,
            SoundCategory::Blocks,
            &position,
            0.5,
            rng.next_f32() * 0.1 + 0.9,
        );
    }
}

impl Inventory for BarrelBlockEntity {
    fn size(&self) -> usize {
        Self::INVENTORY_SIZE
    }

    fn is_empty(&self) -> bool {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items
            .as_deref()
            .is_none_or(|arr| arr.iter().all(ItemStack::is_empty))
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items
            .as_deref()
            .map_or_else(|| ItemStack::EMPTY.clone(), |arr| arr[slot].clone())
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = items.as_deref_mut().map_or_else(
            || ItemStack::EMPTY.clone(),
            |arr| std::mem::replace(&mut arr[slot], ItemStack::EMPTY.clone()),
        );
        self.mark_dirty();
        removed
    }

    fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let res = items.as_deref_mut().map_or_else(
            || ItemStack::EMPTY.clone(),
            |arr| {
                if !arr[slot].is_empty() && amount > 0 {
                    arr[slot].split(amount)
                } else {
                    ItemStack::EMPTY.clone()
                }
            },
        );
        self.mark_dirty();
        res
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(arr) = items.as_deref_mut() {
            arr[slot] = stack;
        } else if !stack.is_empty() {
            let mut arr = Box::new(from_fn(|_| ItemStack::EMPTY.clone()));
            arr[slot] = stack;
            *items = Some(arr);
        }
        self.mark_dirty();
    }

    fn update_stack(&self, slot: usize, update: &mut dyn FnMut(&mut ItemStack) -> bool) -> bool {
        pumpkin_inventory::update_lazy_locked_stack(&self.items, slot, update)
    }

    fn try_update_stack(
        &self,
        slot: usize,
        update: &mut dyn FnMut(&mut ItemStack) -> bool,
    ) -> bool {
        pumpkin_inventory::try_update_lazy_locked_stack(&self.items, slot, update)
    }

    fn try_update_inventory(
        &self,
        update: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
    ) -> bool {
        pumpkin_inventory::try_update_lazy_locked_inventory(&self.items, update)
    }

    fn on_open(&self) {
        self.viewers.open_container();
    }

    fn on_close(&self) {
        let viewer_world = self
            .viewer_world
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.viewers.close_container();
        let world = viewer_world.upgrade();
        if let Some(world) = world {
            self.viewers
                .update_viewer_count::<Self>(self, &world, &self.position);
            // The last viewer can close before the next tick or after tick
            // publication. Reconcile the actual blockstate, not merely the
            // cached transition counter, before returning to the packet loop.
            if self.viewers.get_viewer_count() == 0 {
                self.set_open(&world, false);
            }
        }
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for BarrelBlockEntity {
    fn clear(&self) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *items = None;
        self.mark_dirty();
    }
}
