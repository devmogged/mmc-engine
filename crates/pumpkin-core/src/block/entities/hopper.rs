use crate::block::blocks::chests::chest_container;
use crate::block::blocks::composter::ComposterBlock;
use crate::block::entities::BlockEntity;
use crate::block::entities::decorated_pot::DecoratedPotBlockEntity;
use crate::block::{
    BlockBehaviour, HopperTransferArgs, ItemInputArgs, ItemOutputArgs, ItemOutputCandidatesArgs,
};
use crate::entity::EntityBase;
use crate::entity::item::ItemEntity;
use crate::plugin::api::events::inventory::hopper_inventory_search::HopperInventorySearchEvent;
use crate::plugin::api::events::inventory::inventory_move_item::InventoryMoveItemEvent;
use crate::plugin::api::events::inventory::inventory_pickup_item::InventoryPickupItemEvent;
use crate::world::World;
use pumpkin_data::block_properties::{
    BlockProperties, ChestLikeProperties, FacingHopper, HopperLikeProperties,
};
use pumpkin_data::entity::EntityType;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Block, BlockDirection, BlockId, BlockState, BlockStateId};
use pumpkin_inventory::{Clearable, Inventory};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use rand::RngExt;
use std::any::Any;
use std::array::from_fn;
use std::sync::atomic::Ordering;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64};
use std::sync::{Arc, OnceLock};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

/// Vanilla `Hopper.SUCK_AABB`: from the hopper's bowl up to the top of the block above.
const SUCK_AABB: BoundingBox = BoundingBox::new_array([0.0, 11.0 / 16.0, 0.0], [1.0, 2.0, 1.0]);
const TRANSFER_COOLDOWN_TAG: &str = "TransferCooldown";

/// A journaled entity inventory fallback for servers with additional container types.
#[derive(Clone, Copy)]
pub enum ActorTransferSource<'a> {
    Hopper(&'a HopperBlockEntity, bool),
    Dropper(
        &'a crate::block::entities::dropper::DropperBlockEntity,
        usize,
        &'a ItemStack,
    ),
    Minecart(&'a dyn crate::entity::EntityBase),
}

type ActorTransfer =
    fn(&Arc<World>, ActorTransferSource<'_>, BlockPos, BoundingBox) -> Option<bool>;

pub fn transfer_actor_inventory(
    world: &Arc<World>,
    source: ActorTransferSource<'_>,
    target: BlockPos,
    center: Vector3<f64>,
) -> Option<bool> {
    let offset = Vector3::new(0.5, 0.5, 0.5);
    ACTOR_TRANSFER.get()?(
        world,
        source,
        target,
        BoundingBox::new(center - offset, center + offset),
    )
}
static ACTOR_TRANSFER: OnceLock<ActorTransfer> = OnceLock::new();

pub fn install_actor_transfer(transfer: ActorTransfer) -> bool {
    ACTOR_TRANSFER.set(transfer).is_ok()
}

pub struct HopperBlockEntity {
    pub position: BlockPos,
    pub items: RwLock<[ItemStack; Self::INVENTORY_SIZE]>,
    pub dirty: AtomicBool,
    pub comparator_dirty: AtomicBool,
    pub cooldown_time: AtomicI32,
    pub ticked_game_time: AtomicI64,
    pub metadata: super::ContainerMetadata,
}

pub(crate) enum PushTarget<'a> {
    Container(Arc<dyn Inventory>),
    Content {
        world: &'a World,
        position: BlockPos,
        state: BlockStateId,
        behaviour: &'a dyn BlockBehaviour,
    },
}

impl PushTarget<'_> {
    fn can_offer(&self, face: BlockDirection, stack: &ItemStack) -> bool {
        match self {
            Self::Container(_) => true,
            Self::Content {
                world,
                position,
                state,
                behaviour,
            } => {
                behaviour.insert_item(ItemInputArgs {
                    world,
                    position: *position,
                    state: *state,
                    face,
                    stack: &stack.copy_with_count(1),
                    simulate: true,
                }) == 1
            }
        }
    }

    /// Some(false) means the registered journal rejected the move; the caller leaves both slots alone.
    pub(crate) fn journaled_insert(
        &self,
        source: BlockPos,
        slot: usize,
        item: &ItemStack,
        face: BlockDirection,
    ) -> Option<bool> {
        let Self::Content {
            world,
            position,
            state,
            behaviour,
        } = self
        else {
            return None;
        };
        behaviour.has_hopper_transfer(state.to_block()).then(|| {
            behaviour.transfer_hopper(HopperTransferArgs {
                world,
                hopper: source,
                hopper_entity: None,
                hopper_slot: slot,
                expected: item,
                item: &item.copy_with_count(1),
                position: *position,
                state: *state,
                face,
                output_slot: None,
            })
        })
    }

    pub(crate) fn insert_one(
        &self,
        source: &dyn Inventory,
        face: BlockDirection,
        stack: &ItemStack,
    ) -> bool {
        match self {
            Self::Container(container) => HopperBlockEntity::add_item(
                Some(source),
                container.as_ref(),
                stack.clone(),
                Some(face),
            )
            .is_empty(),
            Self::Content {
                world,
                position,
                state,
                behaviour,
            } => {
                behaviour.insert_item(ItemInputArgs {
                    world,
                    position: *position,
                    state: *state,
                    face,
                    stack,
                    simulate: false,
                }) == 1
            }
        }
    }
}

#[must_use]
pub const fn to_direction(facing: FacingHopper) -> BlockDirection {
    match facing {
        FacingHopper::Down => BlockDirection::Down,
        FacingHopper::North => BlockDirection::North,
        FacingHopper::South => BlockDirection::South,
        FacingHopper::West => BlockDirection::West,
        FacingHopper::East => BlockDirection::East,
    }
}

#[must_use]
pub fn to_offset(facing: &FacingHopper) -> Vector3<i32> {
    to_direction(*facing).to_offset()
}

/// Properties of one state snapshot, `None` for any other block. `from_state_id` parses whatever
/// it is handed, so only the block id can reject a replacement state.
fn hopper_properties(block: BlockId, state_id: BlockStateId) -> Option<HopperLikeProperties> {
    (block == BlockId::HOPPER).then(|| HopperLikeProperties::from_state_id(state_id))
}

impl BlockEntity for HopperBlockEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put(
            TRANSFER_COOLDOWN_TAG,
            NbtTag::Int(self.cooldown_time.load(Ordering::Relaxed)),
        );
        self.write_inventory_nbt(nbt, true);
        self.metadata.write_nbt(nbt);
    }

    fn try_inventory_checkpoint(
        &self,
        edit: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
        persist: &mut dyn FnMut(&NbtCompound, &NbtCompound) -> bool,
    ) -> bool {
        let Ok(mut stacks) = self.items.try_write() else {
            return false;
        };
        let mut next = stacks.clone();
        if !edit(&*stacks, &mut next) {
            return false;
        }
        let cooldown = self.cooldown_time.load(Ordering::Relaxed);
        let next_cooldown = if cooldown <= Self::MOVE_ITEM_SPEED
            && stacks.iter().all(ItemStack::is_empty)
            && next.iter().any(|stack| !stack.is_empty())
        {
            Self::MOVE_ITEM_SPEED
        } else {
            cooldown
        };
        let mut before = NbtCompound::new();
        self.write_identity(&mut before);
        before.put_int("TransferCooldown", cooldown);
        self.metadata.write_nbt(&mut before);
        super::write_checkpoint_items(&*stacks, &mut before);
        let mut after = before.clone();
        after.put_int("TransferCooldown", next_cooldown);
        super::write_checkpoint_items(&next, &mut after);
        if !persist(&before, &after) {
            return false;
        }
        *stacks = next;
        self.cooldown_time.store(next_cooldown, Ordering::Relaxed);
        true
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut hopper = Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
            cooldown_time: AtomicI32::from(
                nbt.get_numeric_int(TRANSFER_COOLDOWN_TAG)
                    .unwrap_or(Self::NO_COOLDOWN_TIME),
            ),
            ticked_game_time: AtomicI64::new(0),
            metadata: super::ContainerMetadata::from_nbt(nbt),
        };

        pumpkin_inventory::sync_read_items_from_nbt(
            nbt,
            hopper
                .items
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );

        hopper
    }

    fn needs_tick(&self) -> bool {
        true
    }

    fn tick(&self, world: &Arc<World>) {
        self.ticked_game_time
            .store(world.get_world_age(), Ordering::Relaxed);
        // The block entity outlives its block by a tick when another Rayon worker replaces it,
        // so guard like `trial_spawner.rs::tick` does. One snapshot for id and state: a second
        // read could already be the replacement, and the pair would not belong together.
        let (block, state) = world.get_block_and_state(&self.position);
        let Some(properties) = hopper_properties(block.id, state.id) else {
            return;
        };
        // Vanilla `pushItemsTick`: atomic wrapping decrement floored at 0, move once it hits 0.
        let previous = self
            .cooldown_time
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                Some(current.wrapping_sub(1).max(0))
            })
            .unwrap_or_else(|current| current);
        if previous.wrapping_sub(1) <= 0 && properties.enabled {
            self.try_move_items(properties, world, |hopper| hopper.suck_in_items(world));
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

    fn bedrock_block_actor_data(
        &self,
        _state_id: pumpkin_data::BlockStateId,
    ) -> Option<NbtCompound> {
        Some(crate::block::entities::bedrock::build_container_actor(
            "Hopper",
            self.position,
            None,
        ))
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

    fn collect_item_components(&self, stack: &mut ItemStack) {
        self.metadata.collect_name_only(stack);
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

impl HopperBlockEntity {
    /// A journaled mod transfer checkpoints this ticking hopper, so it must
    /// run in the world's serial block-entity phase instead of on Rayon.
    pub(crate) fn has_journaled_content_endpoint(&self, world: &World) -> bool {
        let Some(state) = world.get_block_state_id_if_loaded(&self.position) else {
            return false;
        };
        let Some(properties) = hopper_properties(state.to_block().id, state) else {
            return false;
        };
        [
            self.position.up(),
            self.position.offset(to_offset(&properties.facing)),
        ]
        .iter()
        .any(|position| {
            let Some(state) = world.get_block_state_id_if_loaded(position) else {
                return false;
            };
            let block = state.to_block();
            block.id.as_u16() >= BlockId::COUNT
                && world
                    .block_registry
                    .get_pumpkin_block(block.id)
                    .is_some_and(|behaviour| behaviour.has_hopper_transfer(block))
        })
    }
    pub const INVENTORY_SIZE: usize = 5;
    pub const ID: &'static str = "minecraft:hopper";
    /// Vanilla `HopperBlockEntity.MOVE_ITEM_SPEED`.
    pub const MOVE_ITEM_SPEED: i32 = 8;
    /// Vanilla `HopperBlockEntity.NO_COOLDOWN_TIME`.
    const NO_COOLDOWN_TIME: i32 = -1;

    pub(crate) fn cooldown_changed(&self, saved: &NbtCompound) -> bool {
        self.cooldown_time.load(Ordering::Relaxed)
            != saved
                .get_numeric_int(TRANSFER_COOLDOWN_TAG)
                .unwrap_or(Self::NO_COOLDOWN_TIME)
    }

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            items: RwLock::new(from_fn(|_| ItemStack::EMPTY.clone())),
            dirty: AtomicBool::new(false),
            comparator_dirty: AtomicBool::new(false),
            cooldown_time: AtomicI32::new(Self::NO_COOLDOWN_TIME),
            ticked_game_time: AtomicI64::new(0),
            metadata: super::ContainerMetadata::default(),
        }
    }

    fn read_items(&self) -> RwLockReadGuard<'_, [ItemStack; Self::INVENTORY_SIZE]> {
        self.items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_items(&self) -> RwLockWriteGuard<'_, [ItemStack; Self::INVENTORY_SIZE]> {
        self.items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Vanilla `HopperBlockEntity.getContainerAt`: the container hoppers, droppers and crafters see.
    #[must_use]
    pub fn get_container_at(world: &Arc<World>, pos: &BlockPos) -> Option<Arc<dyn Inventory>> {
        Self::get_container_at_coords(
            world,
            pos,
            f64::from(pos.0.x) + 0.5,
            f64::from(pos.0.y) + 0.5,
            f64::from(pos.0.z) + 0.5,
        )
    }

    /// The block container at `pos`, else a random container entity around `x`, `y`, `z`.
    #[must_use]
    pub fn get_container_at_coords(
        world: &Arc<World>,
        pos: &BlockPos,
        x: f64,
        y: f64,
        z: f64,
    ) -> Option<Arc<dyn Inventory>> {
        Self::get_block_container(world, pos).or_else(|| Self::get_entity_container(world, x, y, z))
    }

    /// Vanilla `HopperBlockEntity.getBlockContainer`.
    #[must_use]
    pub fn get_block_container(world: &Arc<World>, pos: &BlockPos) -> Option<Arc<dyn Inventory>> {
        let (block, state) = world.get_block_and_state(pos);
        Self::block_container(world, pos, block, state)
    }

    pub(crate) fn push_target<'a>(world: &'a Arc<World>, pos: &BlockPos) -> Option<PushTarget<'a>> {
        let (block, state) = world.get_block_and_state(pos);
        if block.id.as_u16() >= BlockId::COUNT
            && let Some(behaviour) = world.block_registry.get_pumpkin_block(block.id)
            && behaviour.has_item_input(block)
        {
            return Some(PushTarget::Content {
                world,
                position: *pos,
                state: state.id,
                behaviour: behaviour.as_ref(),
            });
        }
        let center = pos.to_centered_f64();
        Self::block_container(world, pos, block, state)
            .or_else(|| Self::get_entity_container(world, center.x, center.y, center.z))
            .map(PushTarget::Container)
    }

    fn block_container(
        world: &Arc<World>,
        pos: &BlockPos,
        block: &Block,
        state: &BlockState,
    ) -> Option<Arc<dyn Inventory>> {
        // `WorldlyContainerHolder`: the composter has no block entity.
        if block == &Block::COMPOSTER {
            return Some(ComposterBlock::get_container(state.id, world, pos));
        }
        // Checked first like vanilla, a miss here skips the block entity lookup.
        if !state.has_block_entity() {
            return None;
        }
        let entity = world.get_block_entity(pos)?;
        if ChestLikeProperties::handles_block_id(block.id) {
            chest_container(world, block, pos, state.id, &entity)
        } else if let Ok(pot) = Arc::downcast::<DecoratedPotBlockEntity>(entity.clone()) {
            // Vanilla `DecoratedPotBlockEntity.getTheItem` unpacks before hopper slot access.
            if !DecoratedPotBlockEntity::unpack_loot_table(&pot, world) {
                return None;
            }
            pot.get_container()
        } else {
            // TODO vanilla `RandomizableContainerBlockEntity.getItem` unpacks barrels, shulker boxes,
            // dispensers, droppers, hoppers and crafters. Only chests unpack in `chest_container`.
            entity.get_container()
        }
    }

    /// Vanilla `HopperBlockEntity.getEntityContainer`: a random one of the container entities
    /// (chest boat, chest or hopper minecart) in the box around the point.
    fn get_entity_container(world: &World, x: f64, y: f64, z: f64) -> Option<Arc<dyn Inventory>> {
        let search_box = BoundingBox::new(
            Vector3::new(x - 0.5, y - 0.5, z - 0.5),
            Vector3::new(x + 0.5, y + 0.5, z + 0.5),
        );
        if !world.has_entities_in_box(&search_box) {
            return None;
        }
        let mut chosen: Option<Arc<dyn EntityBase>> = None;
        let mut count = 0usize;
        world.visit_entities_of_type_at_box(
            &search_box,
            |ty| {
                ty.id == EntityType::CHEST_MINECART.id
                    || ty.id == EntityType::HOPPER_MINECART.id
                    || crate::entity::vehicle::boat::is_chest_boat(ty)
            },
            |entity| {
                if entity.get_entity().is_alive() && entity.has_container_inventory() {
                    count += 1;
                    if count == 1 || rand::rng().random_range(0..count) == 0 {
                        chosen = Some(entity);
                    }
                }
                std::ops::ControlFlow::Continue(())
            },
        );
        chosen?.get_container_inventory()
    }

    /// Vanilla `getSlots`: a `WorldlyContainer` names the slots of a face, any other container
    /// offers all of its slots.
    fn slot_count(container: &dyn Inventory, direction: BlockDirection) -> usize {
        if container.is_sided() {
            container.get_slots_for_face(direction).len()
        } else {
            container.size()
        }
    }

    /// The `n`th slot of [`Self::slot_count`].
    fn slot_at(container: &dyn Inventory, direction: BlockDirection, n: usize) -> usize {
        if container.is_sided() {
            container.get_slots_for_face(direction)[n]
        } else {
            n
        }
    }

    /// Vanilla `isFullContainer`.
    fn is_full_container(container: &dyn Inventory, direction: BlockDirection) -> bool {
        if let Some(hopper) = container.as_any().downcast_ref::<Self>() {
            return hopper.inventory_full();
        }
        (0..Self::slot_count(container, direction)).all(|n| {
            let item = container.get_stack(Self::slot_at(container, direction, n));
            item.item_count >= item.get_max_stack_size()
        })
    }

    /// Vanilla `canPlaceItemInContainer`.
    fn can_place_item_in_container(
        container: &dyn Inventory,
        stack: &ItemStack,
        slot: usize,
        direction: Option<BlockDirection>,
    ) -> bool {
        container.is_valid_slot_for(slot, stack)
            && (!container.is_sided()
                || container.can_place_item_through_face(slot, stack, direction))
    }

    /// Vanilla `canTakeItemFromContainer`.
    fn can_take_item_from_container(
        into: &dyn Inventory,
        from: &dyn Inventory,
        stack: &ItemStack,
        slot: usize,
        direction: BlockDirection,
    ) -> bool {
        from.can_transfer_to(into, slot, stack)
            && (!from.is_sided() || from.can_take_item_through_face(slot, stack, direction))
    }

    /// Vanilla `suckInItems` from a container: the first slot of its bottom face that gives an item.
    ///
    /// `Err` is an item that could not go back into a full slot after a failed offer, the caller
    /// drops it so it is never lost.
    pub fn try_take_from_source(
        into: &dyn Inventory,
        source: &dyn Inventory,
    ) -> Result<bool, ItemStack> {
        let direction = BlockDirection::Down;
        for n in 0..Self::slot_count(source, direction) {
            let slot = Self::slot_at(source, direction, n);
            let item = source.get_stack(slot);
            if !item.is_empty()
                && Self::can_take_item_from_container(into, source, &item, slot, direction)
                && Self::transfer_one(source, slot, &item, into)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Takes one `approved` item out of `source` and offers it to `into`, restoring it on failure.
    fn transfer_one(
        source: &dyn Inventory,
        slot: usize,
        approved: &ItemStack,
        into: &dyn Inventory,
    ) -> Result<bool, ItemStack> {
        let Some(one_item) = Self::take_one(source, slot, approved) else {
            return Ok(false);
        };
        if Self::add_one_item(source, into, &one_item) {
            // Furnace XP stays stored: vanilla only pays it out to a player or on break.
            source.mark_dirty();
            return Ok(true);
        }
        Self::put_back(source, slot, one_item).map_or(Ok(false), Err)
    }

    /// Vanilla `tryMoveItems`: `pull` is the hopper's own `suckInItems` on its transfer tick, or
    /// one touching item entity from `entity_inside`.
    fn try_move_items(
        &self,
        state: HopperLikeProperties,
        world: &Arc<World>,
        pull: impl FnOnce(&Self) -> bool,
    ) {
        // Emptiness before the cooldown check, so a just inserted item isn't ejected this tick.
        let has_items = !self.is_empty();
        if self.cooldown_time.load(Ordering::Relaxed) <= 0 && state.enabled {
            let mut success = has_items && self.eject_items(world, state.facing);
            if !self.inventory_full() {
                success |= pull(self);
            }
            if success {
                // Vanilla `setCooldown(8)`: overrides a cooldown an insert set during this move.
                self.cooldown_time
                    .store(Self::MOVE_ITEM_SPEED, Ordering::Relaxed);
                self.mark_dirty();
            }
        }
    }

    fn inventory_full(&self) -> bool {
        self.read_items()
            .iter()
            .all(|item| !item.is_empty() && item.item_count == item.get_max_stack_size())
    }

    pub(crate) fn pull_content(
        into: &dyn Inventory,
        world: &Arc<World>,
        pos: BlockPos,
        destination: BlockPos,
        block: &Block,
        state: BlockStateId,
        hopper_entity: Option<&dyn crate::entity::EntityBase>,
    ) -> Option<bool> {
        if block.id.as_u16() < BlockId::COUNT {
            return None;
        }
        let behaviour = world.block_registry.get_pumpkin_block(block.id)?;
        let slots = behaviour.item_output_slots(block);
        if slots == 0 {
            return None;
        }
        let candidates = behaviour.item_output_candidates(ItemOutputCandidatesArgs {
            world,
            position: pos,
            state,
            face: BlockDirection::Down,
        });
        let journaled = if hopper_entity.is_some() {
            behaviour.has_hopper_entity_transfer(block)
        } else {
            behaviour.has_hopper_transfer(block)
        };
        let count = candidates.as_ref().map_or(slots as usize, Vec::len);
        for index in 0..count {
            let slot = candidates
                .as_ref()
                .map_or(index as u32, |slots| slots[index]);
            let args = |expected| ItemOutputArgs {
                world,
                position: pos,
                state,
                face: BlockDirection::Down,
                slot,
                expected,
            };
            let Some(item) = behaviour.extract_item(args(None)) else {
                continue;
            };
            if item.is_empty() || item.item_count != 1 {
                continue;
            }
            if world.cancelled_by_plugin(|| {
                InventoryMoveItemEvent::new(
                    world.clone(),
                    pos,
                    destination,
                    item.item.registry_key.to_string(),
                    1,
                )
            }) {
                continue;
            }
            // A hopper slot must fit the exact candidate before the source is mutated.
            let mut available = (0..into.size()).filter_map(|slot| {
                let dst = into.get_stack(slot);
                (Self::can_place_item_in_container(into, &item, slot, None)
                    && (dst.is_empty()
                        || (dst.are_items_and_components_equal(&item)
                            && dst.item_count < item.get_max_stack_size())))
                .then_some((slot, dst))
            });
            if journaled {
                if available.any(|(hopper_slot, expected)| {
                    behaviour.transfer_hopper(HopperTransferArgs {
                        world,
                        hopper: destination,
                        hopper_entity,
                        hopper_slot,
                        expected: &expected,
                        item: &item,
                        position: pos,
                        state,
                        face: BlockDirection::Down,
                        output_slot: Some(slot),
                    })
                }) {
                    return Some(true);
                }
                continue;
            }
            let fits = available.next().is_some();
            if !fits {
                continue;
            }
            let Some(taken) = behaviour.extract_item(args(Some(&item))) else {
                continue;
            };
            let leftover = Self::add_item(None, into, taken, None);
            if !leftover.is_empty() {
                // A concurrent insertion filled the hopper. Never void the extracted item.
                let center = pos.to_centered_f64();
                world.scatter_stack(center.x, center.y, center.z, leftover);
            }
            return Some(true);
        }
        Some(false)
    }

    #[allow(clippy::too_many_lines)]
    fn suck_in_items(&self, world: &Arc<World>) -> bool {
        let pos_up = &self.position.up();
        if world.cancelled_by_plugin(|| HopperInventorySearchEvent::new(self.position, *pos_up)) {
            return false;
        }

        let (block, state) = world.get_block_and_state(pos_up);
        if let Some(pulled) =
            Self::pull_content(self, world, *pos_up, self.position, block, state.id, None)
        {
            return pulled;
        }
        let center = pos_up.to_centered_f64();
        let suck_box = SUCK_AABB.at_pos(self.position);
        let block_container = Self::block_container(world, pos_up, block, state);
        let has_entities_in_suck =
            block_container.is_none() && world.has_entities_in_box(&suck_box);
        if let Some(container) = block_container.or_else(|| {
            has_entities_in_suck
                .then(|| Self::get_entity_container(world, center.x, center.y, center.z))
                .flatten()
        }) {
            // An empty container has nothing to take, skip reading every slot.
            if container.is_empty() {
                return false;
            }
            let direction = BlockDirection::Down;
            for n in 0..Self::slot_count(container.as_ref(), direction) {
                let i = Self::slot_at(container.as_ref(), direction, n);
                let item = container.get_stack(i);
                if item.is_empty()
                    || !Self::can_take_item_from_container(
                        self,
                        container.as_ref(),
                        &item,
                        i,
                        direction,
                    )
                {
                    continue;
                }
                if world.cancelled_by_plugin(|| {
                    InventoryMoveItemEvent::new(
                        world.clone(),
                        *pos_up,
                        self.position,
                        item.item.registry_key.to_string(),
                        1,
                    )
                }) {
                    continue;
                }
                // Again after the event: a handler may have filled this hopper, and taking a
                // record that can't fit would stop the song for nothing.
                if !Self::can_take_item_from_container(
                    self,
                    container.as_ref(),
                    &item,
                    i,
                    direction,
                ) {
                    continue;
                }
                match Self::transfer_one(container.as_ref(), i, &item, self) {
                    Ok(true) => return true,
                    Ok(false) => {}
                    Err(leftover) => {
                        // Concurrent insert filled the slot, drop the item, never void it.
                        let pos = pos_up.to_centered_f64();
                        world.scatter_stack(pos.x, pos.y, pos.z, leftover);
                    }
                }
            }
            return false;
        }
        if !has_entities_in_suck {
            return false;
        }
        if let Some(moved) = transfer_actor_inventory(
            world,
            ActorTransferSource::Hopper(self, false),
            *pos_up,
            center,
        ) {
            return moved;
        }
        if !state.is_full_cube() || block.has_tag(&tag::Block::MINECRAFT_DOES_NOT_BLOCK_HOPPERS) {
            let entities =
                world.get_entities_of_type_at_box(&suck_box, |ty| ty.id == EntityType::ITEM.id);
            for entity_base in entities {
                if let Some(item_entity) = entity_base.get_item_entity()
                    && self.pull_item_entity(world, item_entity)
                {
                    return true;
                }
            }
        }
        false
    }

    /// Vanilla `HopperBlockEntity.entityInside`: an item entity in the suck box is pulled in at
    /// once, through the same cooldown as the hopper's own transfer tick.
    pub fn entity_inside(&self, world: &Arc<World>, entity: &dyn EntityBase) {
        let Some(item_entity) = entity.get_item_entity() else {
            return;
        };
        let is_empty = item_entity
            .get_item_stack()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        if is_empty
            || !item_entity
                .get_entity()
                .bounding_box
                .load()
                .intersects(&SUCK_AABB.at_pos(self.position))
        {
            return;
        }
        let (block, state) = world.get_block_and_state(&self.position);
        if let Some(properties) = hopper_properties(block.id, state.id) {
            self.try_move_items(properties, world, |hopper| {
                hopper.pull_item_entity(world, item_entity)
            });
        }
    }

    /// One item entity into this hopper, unless it's empty or a plugin cancels the pickup.
    fn pull_item_entity(&self, world: &Arc<World>, item_entity: &ItemEntity) -> bool {
        let (is_empty, item_id) = {
            let stack = item_entity
                .get_item_stack()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (stack.is_empty(), stack.item.registry_key)
        };
        !is_empty
            && !world.cancelled_by_plugin(|| {
                InventoryPickupItemEvent::new(
                    self.position,
                    item_entity.get_entity().entity_id,
                    item_id.to_string(),
                )
            })
            && Self::pickup_item_entity(self, item_entity)
    }

    /// Vanilla `removeItem(slot, 1)`. `None` when the slot no longer holds `approved`.
    /// Taken before the offer, holding the source lock would deadlock two facing hoppers.
    pub(crate) fn take_one(
        container: &dyn Inventory,
        slot: usize,
        approved: &ItemStack,
    ) -> Option<ItemStack> {
        let mut one_item = None;
        container.update_stack(slot, &mut |current| {
            if current.is_empty() || !current.are_items_and_components_equal(approved) {
                return false;
            }
            one_item = Some(current.split(1));
            true
        });
        // Like vanilla (MC-175090) the composter empties on the take, even if the insert then fails.
        if one_item.is_some() {
            container.mark_dirty();
        }
        one_item
    }

    /// Undoes [`Self::take_one`] under the slot lock, returns the item if the slot has no room.
    pub(crate) fn put_back(
        container: &dyn Inventory,
        slot: usize,
        item: ItemStack,
    ) -> Option<ItemStack> {
        let mut item = Some(item);
        container.update_stack(slot, &mut |current| {
            let Some(one_item) = item.take() else {
                return false;
            };
            if current.is_empty() {
                *current = one_item;
                return true;
            }
            if current.are_items_and_components_equal(&one_item)
                && current.item_count < current.get_max_stack_size()
            {
                current.increment(1);
                return true;
            }
            item = Some(one_item);
            false
        });
        container.mark_dirty();
        item
    }

    /// `facing` comes from the live block state, the block entity keeps no copy that could go stale.
    fn eject_items(&self, world: &Arc<World>, facing: FacingHopper) -> bool {
        let direction = to_direction(facing);
        let opposite_dir = direction.opposite();
        let target_pos = self.position.offset(direction.to_offset());
        let Some(target) = Self::push_target(world, &target_pos) else {
            let target_center = target_pos.to_centered_f64();
            let offset = Vector3::new(0.5, 0.5, 0.5);
            if !world.has_entities_in_box(&BoundingBox::new(
                target_center - offset,
                target_center + offset,
            )) {
                return false;
            }
            return transfer_actor_inventory(
                world,
                ActorTransferSource::Hopper(self, true),
                target_pos,
                target_center,
            )
            .unwrap_or(false);
        };
        if let PushTarget::Container(container) = &target
            && Self::is_full_container(container.as_ref(), opposite_dir)
        {
            return false;
        }
        for slot in 0..Self::INVENTORY_SIZE {
            let item = self.get_stack(slot);
            if item.is_empty() || !target.can_offer(opposite_dir, &item) {
                continue;
            }
            if world.cancelled_by_plugin(|| {
                InventoryMoveItemEvent::new(
                    world.clone(),
                    self.position,
                    target_pos,
                    item.item.registry_key.to_string(),
                    1,
                )
            }) {
                continue;
            }
            if let Some(committed) =
                target.journaled_insert(self.position, slot, &item, opposite_dir)
            {
                if committed {
                    return true;
                }
                continue;
            }
            // Vanilla `ejectItems`: remove the item before offering it to the target, restore it on failure.
            let Some(one_item) = Self::take_one(self, slot, &item) else {
                continue;
            };
            if target.insert_one(self, opposite_dir, &one_item) {
                return true;
            }
            if let Some(leftover) = Self::put_back(self, slot, one_item) {
                // Slot is someone else's now and full -> drop as an item entity, never void.
                let pos = self.position.to_centered_f64();
                world.scatter_stack(pos.x, pos.y, pos.z, leftover);
            }
        }
        false
    }

    pub fn add_one_item(from: &dyn Inventory, to: &dyn Inventory, item: &ItemStack) -> bool {
        Self::add_item(Some(from), to, item.copy_with_count(1), None).is_empty()
    }

    /// Moves a whole item stack of an item entity into `into`, true once all of it moved.
    pub fn pickup_item_entity(into: &dyn Inventory, item_entity: &ItemEntity) -> bool {
        item_entity.insert_into(|stack| Self::add_item(None, into, stack, None))
    }

    /// Vanilla `HopperBlockEntity.addItem(from, container, stack, direction)`: returns what did
    /// not fit. A `WorldlyContainer` only offers the slots of the face `direction` names.
    pub fn add_item(
        from: Option<&dyn Inventory>,
        to: &dyn Inventory,
        mut stack: ItemStack,
        direction: Option<BlockDirection>,
    ) -> ItemStack {
        let face = direction.filter(|_| to.is_sided());
        let count = face.map_or_else(|| to.size(), |face| Self::slot_count(to, face));
        for n in 0..count {
            if stack.is_empty() {
                break;
            }
            let slot = face.map_or(n, |face| Self::slot_at(to, face, n));
            Self::try_move_in_item(from, to, &mut stack, slot, direction);
        }
        stack
    }

    /// Vanilla `HopperBlockEntity.tryMoveInItem`.
    fn try_move_in_item(
        from: Option<&dyn Inventory>,
        to: &dyn Inventory,
        stack: &mut ItemStack,
        slot: usize,
        direction: Option<BlockDirection>,
    ) {
        if !Self::can_place_item_in_container(to, stack, slot, direction) {
            return;
        }
        // Vanilla `wasEmpty` only matters for a hopper target. Read under the same lock as the
        // insert and the cooldown, so two sources filling one empty hopper can't both see it empty.
        if let Some(hopper) = to.as_any().downcast_ref::<Self>() {
            let mut items = hopper.write_items();
            let was_empty = items.iter().all(ItemStack::is_empty);
            let Some(dst) = items.get_mut(slot) else {
                return;
            };
            if !Self::merge_into_slot(dst, stack, hopper.get_max_count_per_stack()) {
                return;
            }
            if was_empty {
                hopper.set_cooldown_after_insert(from);
            }
        } else if !to.update_stack(slot, &mut |dst| {
            Self::merge_into_slot(dst, stack, to.get_max_count_per_stack())
        }) {
            // One lock for read and write: a parallel write would otherwise be overwritten by a stale copy.
            return;
        }
        to.mark_dirty();
    }

    /// Vanilla `tryMoveInItem` into this hopper while it was empty, from a source that isn't a hopper.
    pub fn set_cooldown_after_outside_insert(&self) {
        let _items = self
            .items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.set_cooldown_after_insert(None);
    }

    /// The cooldown half of vanilla `tryMoveInItem`, for a hopper that was empty. Called under its
    /// items lock, see `try_move_items`.
    fn set_cooldown_after_insert(&self, from: Option<&dyn Inventory>) {
        // A hopper that already ticked skips one tick, one that hasn't counts it down: both move together.
        let cooldown = match from.and_then(|from| from.as_any().downcast_ref::<Self>()) {
            Some(from_hopper)
                if self.ticked_game_time.load(Ordering::Relaxed)
                    >= from_hopper.ticked_game_time.load(Ordering::Relaxed) =>
            {
                Self::MOVE_ITEM_SPEED - 1
            }
            _ => Self::MOVE_ITEM_SPEED,
        };
        // Vanilla `isOnCustomCooldown`: a cooldown above `MOVE_ITEM_SPEED` is kept.
        let _ = self
            .cooldown_time
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current <= Self::MOVE_ITEM_SPEED).then_some(cooldown)
            });
    }

    /// The slot half of vanilla `tryMoveInItem`. Returns whether anything moved.
    ///
    /// An empty slot takes at most `max_count` items, what the container allows per slot. Vanilla
    /// `setItem` would cut the excess off, here it stays in `stack`.
    fn merge_into_slot(dst: &mut ItemStack, stack: &mut ItemStack, max_count: u8) -> bool {
        if dst.is_empty() {
            *dst = if stack.item_count > max_count {
                stack.split(max_count)
            } else {
                std::mem::replace(stack, ItemStack::EMPTY.clone())
            };
            return true;
        }
        if !dst.are_items_and_components_equal(stack) {
            return false;
        }
        let moved = stack
            .item_count
            .min(stack.get_max_stack_size().saturating_sub(dst.item_count));
        stack.decrement(moved);
        dst.increment(moved);
        moved > 0
    }
}

impl Inventory for HopperBlockEntity {
    fn size(&self) -> usize {
        Self::INVENTORY_SIZE
    }

    fn is_empty(&self) -> bool {
        let items = self.read_items();
        items.iter().all(ItemStack::is_empty)
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        let items = self.read_items();
        items
            .get(slot)
            .cloned()
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        let mut items = self.write_items();
        let Some(slot_item) = items.get_mut(slot) else {
            return ItemStack::EMPTY.clone();
        };
        let removed = std::mem::replace(slot_item, ItemStack::EMPTY.clone());
        self.mark_dirty();
        removed
    }

    fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
        let mut items = self.write_items();
        let Some(slot_item) = items.get_mut(slot) else {
            return ItemStack::EMPTY.clone();
        };
        let res = if !slot_item.is_empty() && amount > 0 {
            slot_item.split(amount)
        } else {
            ItemStack::EMPTY.clone()
        };
        self.mark_dirty();
        res
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        let mut items = self.write_items();
        if let Some(slot_item) = items.get_mut(slot) {
            *slot_item = stack;
            self.mark_dirty();
        }
    }

    fn update_stack(&self, slot: usize, update: &mut dyn FnMut(&mut ItemStack) -> bool) -> bool {
        pumpkin_inventory::update_locked_stack(&self.items, slot, update)
    }

    fn try_update_stack(
        &self,
        slot: usize,
        update: &mut dyn FnMut(&mut ItemStack) -> bool,
    ) -> bool {
        pumpkin_inventory::try_update_locked_stack(&self.items, slot, update)
    }

    fn try_update_inventory(
        &self,
        update: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
    ) -> bool {
        pumpkin_inventory::try_update_locked_inventory(&self.items, update)
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
        self.comparator_dirty.store(true, Ordering::Relaxed);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for HopperBlockEntity {
    fn clear(&self) {
        let mut items = self.write_items();
        items.fill_with(|| ItemStack::EMPTY.clone());
        self.mark_dirty();
    }
}
