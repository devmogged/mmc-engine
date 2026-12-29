use pumpkin_data::block_state::PistonBehavior;
use pumpkin_data::data_component_impl::ContainerImpl;
use pumpkin_data::item_stack::{ItemStack, fits_inside_container_items};
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use std::any::Any;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock, Weak};
use std::{array::from_fn, sync::Arc};

use crate::block::entities::BlockEntity;
use crate::block::viewer::{ViewerCountListener, ViewerCountTracker, ViewerCountTrackerExt};
use crate::entity::mob::shulker::ShulkerEntity;
use crate::world::{BlockFlags, World};
use crossbeam::atomic::AtomicCell;
use pumpkin_data::{FacingExt, block_properties::ShulkerBoxProperties};
use pumpkin_inventory::{Clearable, Inventory, sync_write_items_to_nbt};

#[derive(Clone, Copy, PartialEq, Eq)]
enum AnimationStatus {
    Closed,
    Opening,
    Opened,
    Closing,
}

pub struct ShulkerBoxBlockEntity {
    animation: AtomicCell<AnimationStatus>,
    progress: AtomicCell<f32>,
    pub position: BlockPos,
    pub items: RwLock<Option<Box<[ItemStack; Self::INVENTORY_SIZE]>>>,
    pub dirty: AtomicBool,
    pub comparator_dirty: AtomicBool,
    pub(crate) inventory_access: std::sync::atomic::AtomicU8,
    pub loot_table: super::loot_table::LootTableSlot,
    world: Mutex<Weak<World>>,

    // Viewer
    pub viewers: ViewerCountTracker,
    support_animation: AtomicSupportAnimation,
    pub metadata: super::ContainerMetadata,
}

/// Lock-free packed shulker support animation state:
/// bits 0..32 = `progress: f32` bits, bit 32 = `opening`, bit 33 = `closed`.
struct AtomicSupportAnimation(AtomicU64);

impl AtomicSupportAnimation {
    const OPENING_BIT: u64 = 1 << 32;
    const CLOSED_BIT: u64 = 1 << 33;

    const fn pack(progress: f32, opening: bool, closed: bool) -> u64 {
        (progress.to_bits() as u64)
            | (if opening { Self::OPENING_BIT } else { 0 })
            | (if closed { Self::CLOSED_BIT } else { 0 })
    }

    const fn new() -> Self {
        Self(AtomicU64::new(Self::pack(0.0, false, true)))
    }

    fn is_closed(&self) -> bool {
        (self.0.load(Ordering::Relaxed) & Self::CLOSED_BIT) != 0
    }

    fn event(&self, count: u8) {
        if count == 0 || count == 1 {
            let opening = count == 1;
            let _ = self
                .0
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |bits| {
                    let progress = f32::from_bits(bits as u32);
                    Some(Self::pack(progress, opening, false))
                });
        }
    }

    fn tick(&self) {
        let mut bits = self.0.load(Ordering::Relaxed);
        loop {
            if (bits & Self::CLOSED_BIT) != 0 {
                return;
            }
            let mut progress = f32::from_bits(bits as u32);
            let opening = (bits & Self::OPENING_BIT) != 0;
            let closed = if opening {
                progress = (progress + 0.1).min(1.0);
                false
            } else {
                progress = (progress - 0.1).max(0.0);
                progress == 0.0
            };
            let next = Self::pack(progress, opening, closed);
            match self
                .0
                .compare_exchange_weak(bits, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(actual) => bits = actual,
            }
        }
    }
}

impl BlockEntity for ShulkerBoxBlockEntity {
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
            world: Mutex::new(Weak::new()),
            animation: AtomicCell::new(AnimationStatus::Closed),
            progress: AtomicCell::new(0.0),
            viewers: ViewerCountTracker::new(),
            support_animation: AtomicSupportAnimation::new(),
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

    fn set_world(&self, world: Weak<World>) {
        *self
            .world
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = world;
    }

    fn needs_tick(&self) -> bool {
        self.is_comparator_dirty()
            || self.viewers.current.load(Ordering::Relaxed)
                != self.viewers.old.load(Ordering::Relaxed)
            || !self.support_animation.is_closed()
            || matches!(
                self.animation.load(),
                AnimationStatus::Opening | AnimationStatus::Closing
            )
    }

    fn tick(&self, world: &Arc<World>) {
        self.update_animation(world);
        self.viewers
            .update_viewer_count::<Self>(self, world, &self.position);
        self.support_animation.tick();
    }

    fn on_block_replaced(self: Arc<Self>, _world: &Arc<World>, _position: &BlockPos) {
        // Shulker boxes retain items when broken
    }

    fn get_inventory(self: Arc<Self>) -> Option<Arc<dyn Inventory>> {
        if self.has_loot_table() {
            let world = self
                .world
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

    fn collect_item_components(&self, stack: &mut ItemStack) {
        self.metadata.collect_item_components(stack);
        let items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(arr) = items.as_deref() {
            let contents: Vec<(u8, ItemStack)> = arr
                .iter()
                .enumerate()
                .filter(|(_, item)| !item.is_empty())
                .map(|(slot, item)| (slot as u8, item.clone()))
                .collect();

            if !contents.is_empty() {
                stack.set_data_component(ContainerImpl { items: contents });
            }
        }
    }

    fn apply_item_components(&self, stack: &ItemStack) {
        self.metadata.apply_item_components(stack);
        if let Some(container) = stack.get_data_component::<ContainerImpl>()
            && !container.items.is_empty()
        {
            let mut items = self
                .items
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let arr = items.get_or_insert_with(|| Box::new(from_fn(|_| ItemStack::EMPTY.clone())));

            for (slot, item) in &container.items {
                if let Some(target) = arr.get_mut(*slot as usize) {
                    *target = item.clone();
                }
            }
        }
        self.mark_dirty();
    }

    fn get_lock(&self) -> Option<pumpkin_data::data_component_impl::LockImpl> {
        self.metadata.get_lock()
    }

    fn get_custom_name(&self) -> Option<pumpkin_util::text::TextComponent> {
        self.metadata.get_custom_name()
    }

    fn drops_for_creative_player(&self) -> bool {
        !self.is_empty()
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
        if let Ok(items) = self.items.try_read()
            && let Some(arr) = items.as_deref()
        {
            sync_write_items_to_nbt(arr.as_slice(), &mut nbt);
        }
        Some(nbt)
    }

    fn bedrock_block_actor_data(
        &self,
        state_id: pumpkin_data::BlockStateId,
    ) -> Option<NbtCompound> {
        let facing =
            match pumpkin_data::block_properties::ShulkerBoxProperties::from_state_id(state_id)
                .facing
            {
                pumpkin_data::block_properties::Facing::Down => 0,
                pumpkin_data::block_properties::Facing::Up => 1,
                pumpkin_data::block_properties::Facing::North => 2,
                pumpkin_data::block_properties::Facing::South => 3,
                pumpkin_data::block_properties::Facing::West => 4,
                pumpkin_data::block_properties::Facing::East => 5,
            };
        Some(build_shulker_box_actor(self.position, facing, None))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ViewerCountListener for ShulkerBoxBlockEntity {
    fn on_container_open(&self, world: &Arc<World>, position: &BlockPos) {
        Self::play_sound(world, position, 1);
        // TODO: this.world.emitGameEvent(player, GameEvent.CONTAINER_OPEN, this.pos);
    }

    fn on_container_close(&self, world: &Arc<World>, position: &BlockPos) {
        Self::play_sound(world, position, 0);
        // TODO: this.world.emitGameEvent(player, GameEvent.CONTAINER_CLOSE, this.pos);
    }

    fn on_viewer_count_update(&self, world: &Arc<World>, position: &BlockPos, old: u16, new: u16) {
        // Viewer changes are batched per tick. Both sides need the first open event.
        let block = world.get_block(position);
        if old == 0 && new > 1 {
            world.add_synced_block_event(*position, block, Self::OPEN_ANIMATION_EVENT_TYPE, 1);
        }
        let count = u8::try_from(new).unwrap_or(u8::MAX);
        world.add_synced_block_event(*position, block, Self::OPEN_ANIMATION_EVENT_TYPE, count);
    }
}

impl ShulkerBoxBlockEntity {
    pub const INVENTORY_SIZE: usize = 27;
    pub const OPEN_ANIMATION_EVENT_TYPE: u8 = 1;
    pub const ID: &'static str = "minecraft:shulker_box";

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            items: RwLock::new(None),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
            inventory_access: std::sync::atomic::AtomicU8::new(0),
            loot_table: super::loot_table::LootTableSlot::new(),
            world: Mutex::new(Weak::new()),
            animation: AtomicCell::new(AnimationStatus::Closed),
            progress: AtomicCell::new(0.0),
            viewers: ViewerCountTracker::new(),
            support_animation: AtomicSupportAnimation::new(),
            metadata: super::ContainerMetadata::default(),
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.animation.load() == AnimationStatus::Closed
    }

    pub(crate) fn trigger_event(&self, viewers: u8) {
        match viewers {
            0 => self.animation.store(AnimationStatus::Closing),
            1 => self.animation.store(AnimationStatus::Opening),
            _ => {}
        }
    }

    fn update_animation(&self, world: &Arc<World>) {
        const STEP: f32 = 0.1;
        const PUSH_MARGIN: f64 = 0.01;
        let opening = match self.animation.load() {
            AnimationStatus::Opening => true,
            AnimationStatus::Closing => false,
            _ => return,
        };
        let old = self.progress.load();
        let progress = if opening {
            (old + STEP).min(1.0)
        } else {
            (old - STEP).max(0.0)
        };
        self.progress.store(progress);
        let finished = if opening {
            progress == 1.0
        } else {
            progress == 0.0
        };
        if finished {
            self.animation.store(if opening {
                AnimationStatus::Opened
            } else {
                AnimationStatus::Closed
            });
        }
        let (block, state) = world.get_block_and_state(&self.position);
        if !block
            .id
            .has_tag(pumpkin_data::tag::Block::MINECRAFT_SHULKER_BOXES)
        {
            return;
        }
        if finished || (opening && old == 0.0) || (!opening && old == 1.0) {
            world
                .block_registry
                .update_neighbors(world, &self.position, BlockFlags::NOTIFY_ALL);
            world.update_neighbors_at(&self.position, block, None);
        }
        if opening {
            let direction = ShulkerBoxProperties::from_state_id(state.id)
                .facing
                .to_block_direction();
            // Vanilla sweeps the full progress delta even though the lid extends only half a block.
            let area =
                ShulkerEntity::progress_aabb(1.0, direction, old, progress, self.position.to_f64());
            let size = area.max - area.min;
            let motion = direction.to_offset().to_f64().multiply(
                size.x + PUSH_MARGIN,
                size.y + PUSH_MARGIN,
                size.z + PUSH_MARGIN,
            );
            world.visit_all_at_box(&area, |other| {
                if other.is_spectator() || other.piston_push_reaction() == PistonBehavior::Ignore {
                    return std::ops::ControlFlow::Continue(());
                }
                if let Some(shulker) = other.cast_any().downcast_ref::<ShulkerEntity>() {
                    shulker.teleport_somewhere();
                } else {
                    other.move_by_shulker(other.as_ref(), motion);
                }
                std::ops::ControlFlow::Continue(())
            });
        }
    }

    pub fn update_viewers(&self, world: &Arc<World>) {
        let viewer_count = self.viewers.current.load(Ordering::Relaxed);
        Self::play_sound(world, &self.position, i32::from(viewer_count));
    }

    /// Server-side support geometry changes at the opening event and only returns
    /// to a full cube after the closing animation finishes.
    pub fn support_animation_event(&self, count: u8) {
        self.support_animation.event(count);
    }

    #[must_use]
    pub fn is_closed_for_support(&self) -> bool {
        self.support_animation.is_closed()
    }

    fn play_sound(world: &World, position: &BlockPos, viewer_count: i32) {
        let sound = if viewer_count > 0 {
            Sound::BlockShulkerBoxOpen
        } else {
            Sound::BlockShulkerBoxClose
        };

        world.play_sound(sound, SoundCategory::Blocks, &position.to_f64());
    }
}

const SHULKER_SLOTS: [usize; ShulkerBoxBlockEntity::INVENTORY_SIZE] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26,
];

impl Inventory for ShulkerBoxBlockEntity {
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

    fn is_valid_slot_for(&self, _slot: usize, stack: &ItemStack) -> bool {
        fits_inside_container_items(stack.item)
    }

    fn is_sided(&self) -> bool {
        true
    }

    fn get_slots_for_face(&self, _direction: pumpkin_data::BlockDirection) -> &'static [usize] {
        &SHULKER_SLOTS
    }

    fn on_open(&self) {
        self.viewers.open_container();
    }

    fn on_close(&self) {
        self.viewers.close_container();
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for ShulkerBoxBlockEntity {
    fn clear(&self) {
        let mut items = self
            .items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *items = None;
        self.mark_dirty();
    }
}

/// Builds the Bedrock block-actor NBT for shulker boxes.
#[must_use]
pub fn build_shulker_box_actor(
    position: BlockPos,
    facing: u8,
    custom_name: Option<&str>,
) -> NbtCompound {
    super::bedrock::BedrockBlockActorBuilder::new("ShulkerBox", position)
        .movable(false)
        .custom_name(custom_name)
        .put_byte("facing", facing as i8)
        .finish()
}
