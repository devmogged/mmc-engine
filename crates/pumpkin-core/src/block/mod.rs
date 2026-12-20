use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{Block, BlockId, BlockState};

use pumpkin_data::BlockStateId;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::random::{RandomGenerator, get_seed, xoroshiro128::Xoroshiro};

use crate::entity::experience_orb::ExperienceOrbEntity;
use crate::entity::player::Player;
use crate::world::World;
use crate::world::loot::LootContextParameters;
use pumpkin_nbt::compound::NbtCompound;
use std::sync::{Arc, OnceLock};

pub mod blocks;
pub mod entities;
pub mod environmental_support;
pub mod fluid;
pub mod registry;
pub mod viewer;

use crate::block::registry::BlockActionResult;
use crate::entity::EntityBase;
use crate::server::Server;
use pumpkin_data::BlockDirection;
use pumpkin_data::block_rotation::{Mirror, Rotation};
use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::screen_handler::ScreenHandlerFactory;
use pumpkin_protocol::java::server::play::SUseItemOn;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::world::{BlockAccessor, BlockFlags};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathComputationType {
    Land,
    Water,
    Air,
}

pub trait BlockMetadata {
    fn ids() -> Box<[BlockId]>;
}

pub trait FluidMetadata {
    fn ids() -> Box<[u16]>;
}

pub(crate) fn stop_vertical_movement_after_fall(entity: &dyn EntityBase) {
    let entity = entity.get_entity();
    let mut velocity = entity.velocity.load();
    velocity.y = 0.0;
    entity.velocity.store(velocity);
}

pub(crate) fn bounce_entity_after_fall(entity: &dyn EntityBase, bounce_multiplier: f64) {
    let base_entity = entity.get_entity();
    let mut velocity = base_entity.velocity.load();

    if base_entity.is_sneaking() {
        velocity.y = 0.0;
    } else if velocity.y < 0.0 {
        let entity_factor = if entity.get_living_entity().is_some() {
            1.0
        } else {
            0.8
        };
        velocity.y = -velocity.y * bounce_multiplier * entity_factor;
    }

    base_entity.velocity.store(velocity);
}

/// An item offered to a content block by a hopper or dropper.
pub struct ItemInputArgs<'a> {
    pub world: &'a World,
    pub position: BlockPos,
    pub state: BlockStateId,
    pub face: BlockDirection,
    pub stack: &'a ItemStack,
    pub simulate: bool,
}

/// A hopper peeks at a content slot, then takes the approved item if it is still present.
pub struct ItemOutputArgs<'a> {
    pub world: &'a World,
    pub position: BlockPos,
    pub state: BlockStateId,
    pub face: BlockDirection,
    pub slot: u32,
    pub expected: Option<&'a ItemStack>,
}

/// A hopper enumerating occupied slots on a content block before peeking at them.
pub struct ItemOutputCandidatesArgs<'a> {
    pub world: &'a World,
    pub position: BlockPos,
    pub state: BlockStateId,
    pub face: BlockDirection,
}

/// One exact slot transfer between a native hopper or dropper and a content block.
pub struct HopperTransferArgs<'a> {
    pub world: &'a World,
    pub hopper: BlockPos,
    /// The live destination for a native hopper minecart pull.
    pub hopper_entity: Option<&'a dyn EntityBase>,
    pub hopper_slot: usize,
    pub expected: &'a ItemStack,
    pub item: &'a ItemStack,
    pub position: BlockPos,
    pub state: BlockStateId,
    pub face: BlockDirection,
    /// The content output slot for pulls. None denotes a push from the hopper.
    pub output_slot: Option<u32>,
}

pub trait BlockBehaviour: Send + Sync {
    fn has_hopper_transfer(&self, _block: &Block) -> bool {
        false
    }

    fn has_hopper_entity_transfer(&self, _block: &Block) -> bool {
        false
    }

    fn transfer_hopper(&self, _args: HopperTransferArgs<'_>) -> bool {
        false
    }

    /// Override the stack requested by pick-block. None uses normal block item
    /// resolution; an empty stack explicitly suppresses the pick.
    fn clone_item(
        &self,
        _world: &World,
        _position: BlockPos,
        _state: BlockStateId,
        _include_data: bool,
    ) -> Option<ItemStack> {
        None
    }

    /// Whether block use may run while sneaking with either hand occupied.
    fn allows_sneak_use(&self, _block: &Block) -> bool {
        false
    }

    fn has_item_input(&self, _block: &Block) -> bool {
        false
    }

    /// Returns the number of items accepted. Simulation leaves the target untouched.
    fn insert_item(&self, _args: ItemInputArgs<'_>) -> u8 {
        0
    }

    fn item_output_slots(&self, _block: &Block) -> u32 {
        0
    }

    /// Returns occupied slot IDs, or uses the fixed slot count when absent.
    fn item_output_candidates(&self, _args: ItemOutputCandidatesArgs<'_>) -> Option<Vec<u32>> {
        None
    }

    /// An empty expected stack is a read-only peek; otherwise take that exact item.
    fn extract_item(&self, _args: ItemOutputArgs<'_>) -> Option<ItemStack> {
        None
    }

    fn is_valid_bonemeal_target(&self, _args: BonemealArgs<'_>) -> bool {
        false
    }

    fn is_bonemeal_success(&self, _args: BonemealArgs<'_>) -> bool {
        true
    }

    fn perform_bonemeal(&self, _args: BonemealArgs<'_>) {}

    fn normal_use(&self, _args: NormalUseArgs<'_>) -> BlockActionResult {
        BlockActionResult::Pass
    }

    fn get_screen_handler_factory(
        &self,
        _args: GetScreenHandlerFactoryArgs<'_>,
    ) -> Option<Box<dyn ScreenHandlerFactory>> {
        None
    }

    fn use_with_item(&self, _args: UseWithItemArgs<'_>) -> BlockActionResult {
        BlockActionResult::PassToDefaultBlockAction
    }

    fn on_entity_collision(&self, _args: OnEntityCollisionArgs<'_>) {}

    fn on_projectile_hit(&self, _args: OnProjectileHitArgs<'_>) {}

    /// Called when an entity is standing on / walking over the top face of this block.
    fn on_entity_step(&self, _args: OnEntityStepArgs<'_>) {}

    fn should_drop_items_on_explosion(&self) -> bool {
        true
    }

    /// Called before loot callbacks on destructive explosions. A block can commit
    /// its own removal here if teardown depends on the outgoing block entity.
    fn remove_on_explosion(
        &self,
        _args: &ExplodeArgs<'_>,
        _state: BlockStateId,
    ) -> ExplosionRemoval {
        ExplosionRemoval::Default
    }

    fn explode(&self, _args: ExplodeArgs<'_>) {}

    /// Handles the block event, which is an event specific to a block with an integer ID and data.
    ///
    /// returns whether the event was handled successfully
    fn on_synced_block_event(&self, _args: OnSyncedBlockEventArgs<'_>) -> bool {
        false
    }

    /// getPlacementState in source code
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        args.block.default_state.id
    }

    fn random_tick(&self, _args: RandomTickArgs<'_>) {}

    /// Ordered dispatch for an enabled custom state sampled by the chunk scheduler.
    fn random_tick_sampled(&self, args: RandomTickArgs<'_>, _state: BlockStateId) {
        self.random_tick(args);
    }

    fn can_place_at(&self, _args: CanPlaceAtArgs<'_>) -> bool {
        true
    }

    fn can_update_at(&self, _args: CanUpdateAtArgs<'_>) -> bool {
        false
    }

    /// Whether the block item extends a run of matching scaffolding.
    fn extends_scaffolding(&self, _block: &Block) -> bool {
        false
    }

    /// onBlockAdded in source code
    fn placed(&self, _args: PlacedArgs<'_>) {}

    fn player_placed(&self, _args: PlayerPlacedArgs<'_>) {}

    fn on_landed_upon(&self, args: OnLandedUponArgs<'_>) {
        let reduced_fall_distance =
            args.fall_distance * f64::from(1.0 - args.block.fall_distance_reduction);
        args.entity
            .cause_fall_damage(args.entity, reduced_fall_distance, 1.0);
    }

    /// Vanilla `bounceOn`: after an entity bounced off this block. The bounce itself comes from
    /// the block's `bounce_restitution`.
    fn bounce_on(&self, _args: BounceOnArgs<'_>) {}

    /// Vanilla `getBlockBounciness` before scaling: how much of a landing's speed bounces back.
    /// `living` tells living entities from the rest (vanilla scales the latter by 0.8).
    fn bounce_restitution(&self, block: &Block, _living: bool) -> f32 {
        block.bounce_restitution
    }

    /// Vanilla `PistonStructureResolver.isSticky`: pulls its neighbours along when moved.
    fn is_sticky(&self) -> bool {
        false
    }

    /// This block's side of vanilla `PistonStructureResolver.canStickToEachOther`.
    fn can_stick_to(&self, _other: &Block) -> bool {
        true
    }

    /// Vanilla `PistonMovingBlockEntity.moveCollidedEntities`: launches the entities a piston
    /// pushes it into.
    fn launches_entities_when_moved(&self) -> bool {
        false
    }

    /// Vanilla `PistonMovingBlockEntity.isStickyForEntities`: drags the entities on top along.
    fn is_sticky_for_entities(&self) -> bool {
        false
    }

    /// Called when a player starts digging this block, except in creative.
    fn attack(&self, _args: AttackArgs<'_>) {}

    fn broken(&self, _args: BrokenArgs<'_>) {}

    /// Vanilla `Block.playerWillDestroy`: a player is about to break this block, after the break
    /// was accepted and before drops and removal.
    fn player_will_destroy(&self, _args: PlayerWillDestroyArgs<'_>) {}

    fn on_neighbor_update(&self, _args: OnNeighborUpdateArgs<'_>) {}

    /// Called if a block state is replaced or it replaces another state
    fn prepare(&self, _args: PrepareArgs<'_>) {}

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        args.state_id
    }

    fn on_scheduled_tick(&self, _args: OnScheduledTickArgs<'_>) {}

    /// Native callbacks may mutate the world outside the scheduled block's chunk.
    fn needs_serial_scheduled_tick(&self, _block: &Block) -> bool {
        false
    }

    /// Applies an AI open or close request to a registered custom door.
    fn set_door_open(&self, _world: &Arc<World>, _pos: &BlockPos, _block: &Block, _open: bool) {}

    fn on_state_replaced(&self, _args: OnStateReplacedArgs<'_>) {}

    // --- Redstone/Comparator Methods ---

    /// Sides where redstone connects to
    fn emits_redstone_power(&self, _args: EmitsRedstonePowerArgs<'_>) -> bool {
        false
    }

    /// Weak redstone power, aka. block that should be powered needs to be directly next to the source block
    fn get_weak_redstone_power(&self, _args: GetRedstonePowerArgs<'_>) -> u8 {
        0
    }

    /// Strong redstone power. this can power a block that then gives power
    fn get_strong_redstone_power(&self, _args: GetRedstonePowerArgs<'_>) -> u8 {
        0
    }

    fn get_comparator_output(&self, _args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        None
    }

    fn get_inside_collision_shape(&self, _args: GetInsideCollisionShapeArgs<'_>) -> BoundingBox {
        BoundingBox::full_block()
    }

    fn mirror(&self, block: &Block, state_id: BlockStateId, mirror: Mirror) -> &'static BlockState {
        block.mirror(state_id, mirror)
    }

    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: Rotation,
    ) -> &'static BlockState {
        block.rotate(state_id, rotation)
    }

    fn is_pathfindable(&self, state: &BlockState, computation_type: PathComputationType) -> bool {
        match computation_type {
            PathComputationType::Water => pumpkin_data::fluid::Fluid::of_block_state(state.id)
                .has_tag(&tag::Fluid::MINECRAFT_WATER),
            PathComputationType::Land | PathComputationType::Air => !state.is_full_cube(),
        }
    }
}

#[derive(Clone, Copy)]
pub struct BonemealArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub state_id: BlockStateId,
}

pub struct NormalUseArgs<'a> {
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub player: &'a Arc<Player>,
    pub hit: &'a BlockHitResult<'a>,
}

#[derive(Clone, Copy)]
pub struct GetScreenHandlerFactoryArgs<'a> {
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub player: &'a Arc<Player>,
}

pub struct UseWithItemArgs<'a> {
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub player: &'a Arc<Player>,
    pub hit: &'a BlockHitResult<'a>,
    pub item_stack: &'a mut ItemStack,
    pub equipment_slot: &'a EquipmentSlot,
}

pub struct BlockHitResult<'a> {
    pub face: &'a BlockDirection,
    pub cursor_pos: &'a Vector3<f32>,
}

impl BlockHitResult<'_> {
    /// Vanilla `SelectableSlotContainer.getHitSlot`.
    #[must_use]
    pub fn get_hit_slot(
        &self,
        block_facing: pumpkin_data::block_properties::HorizontalFacing,
        rows: usize,
        columns: usize,
    ) -> Option<usize> {
        use pumpkin_data::block_properties::HorizontalFacing;

        let hit_direction = self.face.to_horizontal_facing()?;
        if block_facing != hit_direction {
            return None;
        }
        let (rel_x, rel_y) = match hit_direction {
            HorizontalFacing::North => (1.0 - self.cursor_pos.x, self.cursor_pos.y),
            HorizontalFacing::South => (self.cursor_pos.x, self.cursor_pos.y),
            HorizontalFacing::West => (self.cursor_pos.z, self.cursor_pos.y),
            HorizontalFacing::East => (1.0 - self.cursor_pos.z, self.cursor_pos.y),
        };
        let row = Self::selectable_slot_section(1.0 - rel_y, rows);
        let column = Self::selectable_slot_section(rel_x, columns);
        Some(column + row * columns)
    }

    fn selectable_slot_section(relative_coordinate: f32, max_sections: usize) -> usize {
        let targeted_pixel = relative_coordinate * 16.0;
        let section_size = 16.0 / (max_sections as f32);
        ((targeted_pixel / section_size).floor() as isize).clamp(0, max_sections as isize - 1)
            as usize
    }
}

pub struct OnEntityCollisionArgs<'a> {
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub entity: &'a dyn EntityBase,
}

pub struct OnProjectileHitArgs<'a> {
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub projectile: &'a dyn EntityBase,
    pub hit_pos: &'a Vector3<f64>,
}

pub struct OnEntityStepArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub entity: &'a dyn EntityBase,
}

pub enum ExplosionRemoval {
    /// Let the explosion remove the block after computing its drops.
    Default,
    /// The original block is gone. Keep its drops and any replacement.
    Removed,
    /// The original block changed before removal. Discard its drops.
    Skip,
}

pub struct ExplodeArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub explosion: &'a crate::world::Explosion<'a>,
}

pub struct OnSyncedBlockEventArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub r#type: u8,
    pub data: u8,
}

pub struct OnPlaceArgs<'a> {
    pub server: &'a Server,
    pub world: &'a World,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub direction: BlockDirection,
    pub player: &'a Player,
    pub replacing: BlockIsReplacing,
    pub use_item_on: &'a SUseItemOn,
}

pub struct RandomTickArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
}

pub struct CanPlaceAtArgs<'a> {
    pub server: Option<&'a Server>,
    pub world: Option<&'a World>,
    pub block_accessor: &'a dyn BlockAccessor,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub direction: Option<BlockDirection>,
    pub player: Option<&'a Player>,
    pub use_item_on: Option<&'a SUseItemOn>,
}

pub struct CanUpdateAtArgs<'a> {
    pub world: &'a World,
    pub block: &'a Block,
    pub state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub direction: BlockDirection,
    pub player: &'a Player,
    pub use_item_on: &'a SUseItemOn,
}

pub struct PlacedArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state_id: BlockStateId,
    pub old_state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub notify: bool,
}

pub struct PlayerPlacedArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub direction: BlockDirection,
    pub player: &'a Player,
}

pub struct OnLandedUponArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: BlockPos,
    pub state_id: BlockStateId,
    pub fall_distance: f64,
    pub entity: &'a dyn EntityBase,
}

pub struct BounceOnArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub entity: &'a dyn EntityBase,
    pub fall_distance: f64,
}

pub struct AttackArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub player: &'a Arc<Player>,
}

pub struct PlayerWillDestroyArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub state: &'a BlockState,
    pub player: &'a Arc<Player>,
}

pub struct BrokenArgs<'a> {
    pub block: &'a Block,
    pub player: &'a Arc<Player>,
    pub position: &'a BlockPos,
    pub server: &'a Server,
    pub world: &'a Arc<World>,
    pub state: &'a BlockState,
}

pub struct OnNeighborUpdateArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
    pub source_block: &'a Block,
    pub notify: bool,
}

pub struct PrepareArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub flags: BlockFlags,
}

pub struct GetStateForNeighborUpdateArgs<'a> {
    pub world: &'a World,
    pub block: &'a Block,
    pub state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub direction: BlockDirection,
    pub neighbor_position: &'a BlockPos,
    pub neighbor_state_id: BlockStateId,
}

pub struct OnScheduledTickArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub position: &'a BlockPos,
}

pub struct OnStateReplacedArgs<'a> {
    pub world: &'a Arc<World>,
    pub block: &'a Block,
    pub old_state_id: BlockStateId,
    pub position: &'a BlockPos,
    pub moved: bool,
    /// The flags of the change that removed the block.
    pub flags: BlockFlags,
}

pub struct EmitsRedstonePowerArgs<'a> {
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub direction: BlockDirection,
}

pub struct GetRedstonePowerArgs<'a> {
    pub world: &'a World,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    pub direction: BlockDirection,
}

pub struct GetComparatorOutputArgs<'a> {
    pub world: &'a World,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
    /// Face of this block that the reading comparator sits against.
    pub direction: BlockDirection,
}

pub struct GetInsideCollisionShapeArgs<'a> {
    pub world: &'a World,
    pub block: &'a Block,
    pub state: &'a BlockState,
    pub position: &'a BlockPos,
}

#[derive(Clone)]
pub struct BlockEvent {
    pub pos: BlockPos,
    pub r#type: u8,
    pub data: u8,
}

pub type BlockLootTransform =
    fn(&World, BlockPos, BlockStateId, Option<&NbtCompound>, Vec<ItemStack>) -> Vec<ItemStack>;

static BLOCK_LOOT_TRANSFORM: OnceLock<BlockLootTransform> = OnceLock::new();

/// Install a synchronous transform of fully rolled native block drops.
pub fn install_block_loot_transform(transform: BlockLootTransform) -> bool {
    BLOCK_LOOT_TRANSFORM.set(transform).is_ok()
}

/// A selector and interceptor for committed player mining with a live tool.
pub type PlayerMinedLoot =
    fn(&World, &Player, BlockPos, BlockStateId, &ItemStack, &mut [ItemStack]);
type PlayerMinedLootFilter = fn(&ItemStack) -> bool;
static PLAYER_MINED_LOOT: OnceLock<(PlayerMinedLootFilter, PlayerMinedLoot)> = OnceLock::new();

pub fn install_player_mined_loot(
    accepts: PlayerMinedLootFilter,
    intercept: PlayerMinedLoot,
) -> bool {
    PLAYER_MINED_LOOT.set((accepts, intercept)).is_ok()
}

pub(crate) fn player_mined_loot_hook(tool: &ItemStack) -> Option<PlayerMinedLoot> {
    let (accepts, intercept) = PLAYER_MINED_LOOT.get()?;
    accepts(tool).then_some(*intercept)
}

pub(crate) struct BlockLootPreimage {
    state: BlockStateId,
    entity: Option<NbtCompound>,
}

impl BlockLootPreimage {
    pub(crate) fn capture(world: &World, pos: &BlockPos, state: BlockStateId) -> Option<Self> {
        if BLOCK_LOOT_TRANSFORM.get().is_none()
            || (!state.is_vanilla() && state.to_block().block_entity_type == u16::MAX)
        {
            return None;
        }
        let entity = if state.to_block().block_entity_type == u16::MAX {
            None
        } else {
            world.get_block_entity_nbt(pos)
        };
        Some(Self { state, entity })
    }
}

/// Rolls the block's loot table and fires `BlockDropItemEvent`, without spawning anything.
pub fn collect_loot(
    world: &Arc<World>,
    block: &Block,
    pos: &BlockPos,
    params: &LootContextParameters,
) -> Vec<ItemStack> {
    let preimage = BlockLootPreimage::capture(
        world,
        pos,
        params
            .block_state
            .map_or_else(|| world.get_block_state_id(pos), |state| state.id),
    );
    collect_loot_with_preimage(world, block, pos, params, preimage)
}

pub(crate) fn collect_loot_with_preimage(
    world: &Arc<World>,
    block: &Block,
    pos: &BlockPos,
    params: &LootContextParameters,
    preimage: Option<BlockLootPreimage>,
) -> Vec<ItemStack> {
    let items = roll_loot(world, block, pos, params);
    if let Some(preimage) = preimage
        && let Some(transform) = BLOCK_LOOT_TRANSFORM.get()
        && !items.is_empty()
    {
        return transform(world, *pos, preimage.state, preimage.entity.as_ref(), items);
    }
    items
}

pub(crate) fn roll_loot(
    world: &Arc<World>,
    block: &Block,
    pos: &BlockPos,
    params: &LootContextParameters,
) -> Vec<ItemStack> {
    let Some(loot_table) = block.loot_table.and_then(|key| world.get_loot_table(key)) else {
        return pumpkin_data::content::item(block.item_id)
            .filter(|entry| entry.block.is_some_and(|owner| owner.id == block.id))
            .map_or_else(Vec::new, |entry| vec![ItemStack::new(1, entry.item)]);
    };
    // TODO: vanilla rolls from the loot table's `random_sequence`, which is seeded per world.
    let seed: i64 = rand::random();
    let params = LootContextParameters {
        world: Some(world),
        tool: Some(
            params
                .tool
                .clone()
                .unwrap_or_else(|| ItemStack::EMPTY.clone()),
        ),
        ..params.clone()
    };
    crate::world::loot::generate_loot_from_handle(&loot_table, seed, &params)
}

pub(crate) fn finish_loot(
    world: &Arc<World>,
    block: &Block,
    pos: &BlockPos,
    items: Vec<ItemStack>,
) -> Vec<ItemStack> {
    if items.is_empty() {
        return items;
    }

    let mut event = crate::plugin::block::block_drop_item::BlockDropItemEvent {
        block_pos: *pos,
        world: world.clone(),
        player: None,
        items,
        cancelled: false,
    };
    if let Some(server) = world.server.upgrade() {
        event = server.plugin_manager.fire_blocking(&server, event);
    }
    if event.cancelled {
        return Vec::new();
    }

    let block_entity = world.get_block_entity(pos);
    let mut items = event.items;
    if let Some(block_entity) = &block_entity {
        for stack in &mut items {
            if Block::from_item_id(stack.item.id) == Some(block) {
                block_entity.collect_item_components(stack);
            }
        }
    }
    items
}

pub fn drop_loot(
    world: &Arc<World>,
    block: &Block,
    pos: &BlockPos,
    experience: bool,
    params: &LootContextParameters,
) {
    let preimage = BlockLootPreimage::capture(
        world,
        pos,
        params
            .block_state
            .map_or_else(|| world.get_block_state_id(pos), |state| state.id),
    );
    drop_loot_with_preimage(world, block, pos, experience, params, preimage, None);
}

pub(crate) fn drop_loot_with_preimage(
    world: &Arc<World>,
    block: &Block,
    pos: &BlockPos,
    experience: bool,
    params: &LootContextParameters,
    preimage: Option<BlockLootPreimage>,
    player: Option<&Player>,
) {
    let mut loot = collect_loot_with_preimage(world, block, pos, params, preimage);
    if let Some(player) = player
        && let Some(tool) = &params.tool
    {
        loot = crate::entity::player::mining_overflow::capture(player, tool, loot);
    }
    for stack in loot {
        world.drop_stack(pos, stack);
    }

    if experience {
        drop_block_experience(world, block, pos, params.tool.as_ref());
    }
}

/// Drops loot rolled before the block was removed.
pub(crate) fn drop_rolled_loot(
    world: &Arc<World>,
    block: &Block,
    pos: &BlockPos,
    experience: bool,
    params: &LootContextParameters,
    items: Vec<ItemStack>,
) {
    for stack in finish_loot(world, block, pos, items) {
        world.drop_stack(pos, stack);
    }
    if experience {
        drop_block_experience(world, block, pos, params.tool.as_ref());
    }
}

pub(crate) fn drop_block_experience(
    world: &Arc<World>,
    block: &Block,
    pos: &BlockPos,
    tool: Option<&ItemStack>,
) {
    let has_silk_touch = tool.is_some_and(|tool| {
        pumpkin_data::Enchantment::from_name("silk_touch")
            .is_some_and(|e| tool.get_enchantment_level(e) > 0)
    });

    if !has_silk_touch && let Some(experience) = &block.experience {
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));
        let amount = experience.experience.get(&mut random);
        if amount > 0 {
            let mut event = crate::plugin::block::block_exp::BlockExpEvent {
                block_pos: *pos,
                world: world.clone(),
                exp: amount,
            };
            if let Some(server) = world.server.upgrade() {
                event = server.plugin_manager.fire_blocking(&server, event);
            }
            if event.exp > 0 {
                ExperienceOrbEntity::spawn(world, pos.to_f64(), event.exp as u32);
            }
        }
    }
}

pub fn calc_block_breaking(player: &Player, state: &BlockState, block: &'static Block) -> f32 {
    let hardness = block.hardness;
    #[expect(clippy::float_cmp)]
    if hardness == -1.0 {
        // unbreakable
        return 0.0;
    }
    let i = if player.can_harvest(state, block) {
        30.0
    } else {
        100.0
    };

    player.get_mining_speed(block) / hardness / i
}

#[derive(PartialEq, Eq, Debug)]
pub enum BlockIsReplacing {
    Itself(BlockStateId),
    Water(u8),
    Other,
    None,
}

impl BlockIsReplacing {
    #[must_use]
    /// Returns true if the block was a water source block.
    pub const fn water_source(&self) -> bool {
        match self {
            // Level 0 means the water is a source block
            Self::Water(level) => *level == 0,
            _ => false,
        }
    }
}

/// Vanilla `Block.isExceptionForConnection`.
#[must_use]
pub fn is_exception_for_connection(block: &Block) -> bool {
    block.has_tag(&tag::Block::MINECRAFT_LEAVES)
        || block == &Block::BARRIER
        || block == &Block::CARVED_PUMPKIN
        || block == &Block::JACK_O_LANTERN
        || block == &Block::MELON
        || block == &Block::PUMPKIN
        || block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES)
}

/// Vanilla `Block.canSupportCenter`.
#[must_use]
pub fn can_support_center(
    block_accessor: &dyn BlockAccessor,
    pos: &BlockPos,
    direction: BlockDirection,
) -> bool {
    let (block, state) = block_accessor.get_block_and_state(pos);
    if direction == BlockDirection::Down
        && block.has_tag(&tag::Block::MINECRAFT_UNSTABLE_BOTTOM_CENTER)
    {
        return false;
    }
    state.is_center_solid(direction)
}

/// Vanilla `AbstractContainerMenu.getRedstoneSignalFromBlockEntity`: read a block
/// entity's own inventory as a comparator would.
#[must_use]
pub fn container_comparator_output(args: &GetComparatorOutputArgs<'_>) -> Option<u8> {
    let inventory = args
        .world
        .get_block_entity(args.position)?
        .get_inventory()?;
    Some(calculate_comparator_output(inventory.as_ref()))
}

pub fn calculate_comparator_output(inventory: &dyn pumpkin_inventory::Inventory) -> u8 {
    let size = inventory.size();
    if size == 0 {
        return 0;
    }
    let mut fill_sum = 0.0;
    let mut non_empty_count = 0;
    for i in 0..size {
        let stack = inventory.get_stack(i);
        if !stack.is_empty() {
            let max_stack = stack.get_max_stack_size() as f32;
            let count = stack.item_count as f32;
            fill_sum += count / max_stack;
            non_empty_count += 1;
        }
    }
    if non_empty_count == 0 {
        return 0;
    }
    let percentage = fill_sum / (size as f32);
    let output = 1.0 + percentage * 14.0;
    output.floor() as u8
}

pub fn push_entities_up(
    world: &World,
    old_state: &BlockState,
    new_state: &BlockState,
    pos: &BlockPos,
) {
    // Shapes.join(old, new, ONLY_SECOND). Block shapes are boxes, so an old box under a new
    // box's whole footprint only raises that box's floor.
    let origin = pos.0.to_f64();
    let added: Vec<BoundingBox> = new_state
        .get_block_collision_shapes()
        .filter_map(|mut shape| {
            for old in old_state.get_block_collision_shapes() {
                if old.min.x <= shape.min.x
                    && old.max.x >= shape.max.x
                    && old.min.z <= shape.min.z
                    && old.max.z >= shape.max.z
                    && old.min.y <= shape.min.y
                    && old.max.y > shape.min.y
                {
                    shape.min.y = old.max.y;
                }
            }
            (shape.max.y > shape.min.y).then(|| shape.shift(origin))
        })
        .collect();
    let Some(bounds) = added.iter().copied().reduce(|a, b| {
        BoundingBox::new(
            Vector3::new(
                a.min.x.min(b.min.x),
                a.min.y.min(b.min.y),
                a.min.z.min(b.min.z),
            ),
            Vector3::new(
                a.max.x.max(b.max.x),
                a.max.y.max(b.max.y),
                a.max.z.max(b.max.z),
            ),
        )
    }) else {
        return;
    };

    let entities = world.get_entities_at_box(&bounds).into_iter().chain(
        world
            .get_players_at_box(&bounds)
            .into_iter()
            .map(|player| player as Arc<dyn EntityBase>),
    );
    for entity in entities {
        let raised = entity
            .get_entity()
            .bounding_box
            .load()
            .shift(Vector3::new(0.0, 1.0, 0.0));
        let offset = added
            .iter()
            .filter(|shape| {
                shape.min.x < raised.max.x
                    && shape.max.x > raised.min.x
                    && shape.min.z < raised.max.z
                    && shape.max.z > raised.min.z
                    && shape.max.y <= raised.min.y
            })
            .map(|shape| shape.max.y - raised.min.y)
            .fold(-1.0f64, f64::max);
        let target = entity.get_entity().pos.load() + Vector3::new(0.0, 1.0 + offset, 0.0);
        let entity_world = entity.get_entity().world.load_full();
        entity.teleport(target, None, None, entity_world);
    }
}
