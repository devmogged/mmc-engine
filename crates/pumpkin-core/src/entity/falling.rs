use crossbeam::atomic::AtomicCell;
use pumpkin_data::Block;
use pumpkin_data::BlockState;
use pumpkin_data::BlockStateId;
use pumpkin_data::damage::DamageType;
use pumpkin_data::entity::EntityType;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::world::WorldEvent;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::bedrock::client::CUpdateBlock;
use pumpkin_protocol::java::client::play::CBlockUpdate;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::resource_location::ToResourceLocation;
use pumpkin_world::block::BlockStateCodec;
use pumpkin_world::world::BlockFlags;
use std::sync::atomic::{AtomicBool, AtomicI32};
use std::sync::{Arc, Mutex, OnceLock, atomic::Ordering};

use crate::{
    block::{
        blocks::{falling::FallingBlock, speleothem},
        entities::block_entity_from_nbt,
        registry::can_replace_with_other_block,
    },
    entity::{Entity, EntityBase, living::LivingEntity, predicate::EntityPredicate},
    plugin::api::events::entity::entity_change_block::EntityChangeBlockEvent,
    server::Server,
    world::World,
};

/// Vanilla `Entity.getAirDrag`.
const AIR_DRAG: f64 = 0.98;
/// Vanilla `FallingBlockEntity.tick`: drop after this many ticks while outside the build height.
const TIME_OUT_OF_WORLD: i32 = 100;
/// Vanilla `FallingBlockEntity.tick`: drop after this many ticks while still falling.
const TIME_MAX: i32 = 600;

fn state_to_nbt(state_id: BlockStateId) -> NbtCompound {
    BlockStateCodec::state_to_nbt(state_id)
}

/// Vanilla falls back to sand when `BlockState` is missing or unknown.
fn state_from_nbt(nbt: &NbtCompound) -> BlockStateId {
    nbt.get_compound("BlockState")
        .and_then(BlockStateCodec::state_from_nbt)
        .unwrap_or(Block::SAND.default_state.id)
}

/// Exact landing proposed by a journaled falling entity. The host must
/// consume the actor and set the cell together before returning true.
pub struct ContentLanding<'a> {
    pub actor: &'a FallingEntity,
    pub source: BlockPos,
    pub position: BlockPos,
    pub expected: BlockStateId,
    pub state: BlockStateId,
    pub block_data: NbtCompound,
}

impl ContentLanding<'_> {
    /// Verify that the fenced actor record still carries this exact landing payload.
    #[must_use]
    pub fn matches_record(&self, record: &NbtCompound) -> bool {
        FallingEntity::is_journaled_content_record(record)
            && state_from_nbt(record) == self.actor.block_state_id.load()
            && record.get_compound("TileEntityData").is_some_and(|data| {
                content_source(self.state, data) == Some(self.source)
                    && relocate(data.clone(), self.position) == self.block_data
            })
    }
}

type ContentLandingHook = fn(&World, ContentLanding<'_>) -> bool;
static CONTENT_LANDING: OnceLock<ContentLandingHook> = OnceLock::new();

pub fn install_content_landing(hook: ContentLandingHook) -> bool {
    CONTENT_LANDING.set(hook).is_ok()
}

/// A stateless custom fall may transform its state or stack above its own
/// resident block. It cannot replace an unrelated occupied destination.
#[derive(Clone, Copy)]
pub struct StatelessLanding {
    pub state: BlockStateId,
    pub stack_above: bool,
}

/// Contact with a live loaded cell, or the exact resident replaced by a
/// successful ordinary landing. Returning true during flight consumes the actor.
pub struct StatelessFlight<'a> {
    pub actor: &'a FallingEntity,
    pub position: BlockPos,
    pub carried: BlockStateId,
    pub resident: BlockStateId,
    pub landed: bool,
}

type StatelessLandingHook =
    fn(&World, BlockPos, BlockStateId, BlockStateId) -> Option<StatelessLanding>;
type StatelessFlightHook = fn(&World, StatelessFlight<'_>) -> bool;

pub struct StatelessFallingHooks {
    pub placement: StatelessLandingHook,
    pub contact: StatelessFlightHook,
}

static STATELESS_FALLING: OnceLock<StatelessFallingHooks> = OnceLock::new();

pub fn install_stateless_falling(hooks: StatelessFallingHooks) -> bool {
    STATELESS_FALLING.set(hooks).is_ok()
}

fn content_source(state: BlockStateId, data: &NbtCompound) -> Option<BlockPos> {
    let kind = pumpkin_data::content::state(state.as_u32())?.entity?;
    if data.get_string("id") != Some(kind)
        || data.get("PumpkinCustomData").is_some()
        || data.get("BukkitValues").is_some()
    {
        return None;
    }
    Some(BlockPos::new(
        data.get_int("x")?,
        data.get_int("y")?,
        data.get_int("z")?,
    ))
}

fn relocate(mut data: NbtCompound, pos: BlockPos) -> NbtCompound {
    data.put_int("x", pos.0.x);
    data.put_int("y", pos.0.y);
    data.put_int("z", pos.0.z);
    data
}

#[derive(Clone, Copy)]
struct LandingSite {
    position: BlockPos,
    expected: BlockStateId,
    state: BlockStateId,
}

pub struct FallingEntity {
    entity: Entity,
    block_state_id: AtomicCell<BlockStateId>,
    time: AtomicI32,
    falls_upward: AtomicBool,
    /// Vanilla `FallingBlockEntity.dropItem`.
    drop_item: AtomicBool,
    /// Vanilla `FallingBlockEntity.cancelDrop`: land as nothing, neither block nor item.
    cancel_drop: AtomicBool,
    /// Vanilla `FallingBlockEntity.blockData`, NBT `TileEntityData`.
    block_data: Mutex<Option<NbtCompound>>,
    journaled_content: AtomicBool,
    pending_landing: AtomicCell<Option<LandingSite>>,
    hurt_entities: AtomicBool,
    fall_damage_per_distance: AtomicCell<f32>,
    fall_damage_max: AtomicI32,
}

impl FallingEntity {
    pub const fn new(mut entity: Entity, block_state_id: BlockStateId) -> Self {
        entity.blocks_building = true;
        Self {
            entity,
            block_state_id: AtomicCell::new(block_state_id),
            time: AtomicI32::new(0),
            falls_upward: AtomicBool::new(false),
            drop_item: AtomicBool::new(true),
            cancel_drop: AtomicBool::new(false),
            block_data: Mutex::new(None),
            journaled_content: AtomicBool::new(false),
            pending_landing: AtomicCell::new(None),
            hurt_entities: AtomicBool::new(false),
            fall_damage_per_distance: AtomicCell::new(0.0),
            fall_damage_max: AtomicI32::new(40),
        }
    }

    /// Vanilla `FallingBlockEntity.disableDrop`: land as nothing, neither block nor item.
    pub fn disable_drop(&self) {
        self.cancel_drop.store(true, Ordering::Relaxed);
    }

    /// Replaced the current Block and Spawns a new Falling one (synchronous)
    pub fn replace_spawn(
        world: &Arc<World>,
        position: BlockPos,
        block_state: BlockStateId,
    ) -> Option<Arc<Self>> {
        // Scaffolding can supply a recomputed falling state.
        let observed = world.get_block_state_id(&position);
        Self::replace_spawn_if(world, position, block_state, observed, false)
    }

    /// Transition an exact loaded, unsupported block into a native falling entity.
    /// Vanilla block entities and nonempty custom block entities are excluded:
    /// a falling block must not silently discard a machine's saved data.
    pub fn fall_exact(
        world: &Arc<World>,
        position: BlockPos,
        expected: BlockStateId,
    ) -> Option<Arc<Self>> {
        Self::fall_exact_in_direction(world, position, expected, false)
    }

    /// Transition an exact block toward the ceiling using native falling-block collision.
    pub fn fall_exact_upward(
        world: &Arc<World>,
        position: BlockPos,
        expected: BlockStateId,
    ) -> Option<Arc<Self>> {
        Self::fall_exact_in_direction(world, position, expected, true)
    }

    /// Start a registered stateless fall after the calling host applied the
    /// block's own support policy. Both cells must still match, and native
    /// protections and the exact source replacement remain authoritative.
    pub fn fall_selected(
        world: &Arc<World>,
        position: BlockPos,
        expected: BlockStateId,
        support: BlockStateId,
    ) -> Option<Arc<Self>> {
        let state = expected.to_state();
        if expected.is_vanilla()
            || state.is_air()
            || (state.is_liquid() && !state.is_waterlogged())
            || !world.is_in_build_limit(position)
            || world.get_block_state_id_if_loaded(&position) != Some(expected)
            || world.get_block_state_id_if_loaded(&position.down()) != Some(support)
        {
            return None;
        }
        Self::replace_spawn_if(world, position, expected, expected, false)
    }

    fn fall_exact_in_direction(
        world: &Arc<World>,
        position: BlockPos,
        expected: BlockStateId,
        falls_upward: bool,
    ) -> Option<Arc<Self>> {
        let state = expected.to_state();
        if state.is_air()
            || (state.is_liquid() && !state.is_waterlogged())
            || (state.has_block_entity() && expected.is_vanilla())
            || world.get_block_state_id_if_loaded(&position) != Some(expected)
        {
            return None;
        }
        let neighbor = if falls_upward {
            position.up()
        } else {
            position.down()
        };
        let adjacent = world.get_block_state_id_if_loaded(&neighbor)?;
        if !FallingBlock::can_fall_through(adjacent.to_state(), adjacent.to_block()) {
            return None;
        }
        Self::replace_spawn_if(world, position, expected, expected, falls_upward)
    }

    fn replace_spawn_if(
        world: &Arc<World>,
        position: BlockPos,
        block_state: BlockStateId,
        observed: BlockStateId,
        falls_upward: bool,
    ) -> Option<Arc<Self>> {
        let (falling, leftover) = Self::prepare_transition(world, position, block_state)?;

        // A stateless custom block may have either an empty storage wrapper
        // or a registered lazy wrapper that has never been materialized.
        // Neither permits discarding arbitrary persistent machine data.
        let absent_wrapper =
            if !block_state.is_vanilla() && block_state.to_state().has_block_entity() {
                let stored = world.get_block_entity(&position);
                if let Some(stored) = &stored {
                    let mut data = NbtCompound::new();
                    stored.write_nbt(&mut data);
                    if !data.child_tags.is_empty() {
                        return None;
                    }
                }
                stored.is_none()
            } else {
                false
            };

        // An event handler may have run long enough for another task to change the source block.
        if absent_wrapper {
            // A recomputed falling state is not proof about a missing source entity.
            if block_state != observed {
                return None;
            }
            world.replace_absent_lazy_falling_source(&position, observed, leftover)?;
        } else {
            world.set_block_state_if(&position, leftover, BlockFlags::NOTIFY_ALL, |current| {
                current == observed
            })?;
        }
        falling.falls_upward.store(falls_upward, Ordering::Relaxed);
        let falling = Arc::new(falling);
        world.spawn_entity_non_save(falling.clone());
        Some(falling)
    }

    fn prepare_transition(
        world: &Arc<World>,
        position: BlockPos,
        block_state: BlockStateId,
    ) -> Option<(Self, BlockStateId)> {
        let block = Block::from_state_id(block_state);
        // Vanilla copies the state with `WATERLOGGED` cleared onto the entity.
        // `None` means the state has no water to clear.
        let falling_state = block
            .set_waterlogged(block_state, false)
            .unwrap_or(block_state);
        // Vanilla `FallingBlockEntity.fall`: leave `state.getFluidState().createLegacyBlock()`.
        let leftover = if block.is_waterlogged(block_state) {
            Block::WATER.default_state.id
        } else {
            Block::AIR.default_state.id
        };

        let spawn_pos = position.0.to_f64().add_raw(0.5, 0.0, 0.5);
        let entity = Entity::new(world.clone(), spawn_pos, &EntityType::FALLING_BLOCK);
        if world.cancelled_by_plugin(|| {
            EntityChangeBlockEvent::new(
                entity.entity_id,
                position,
                Block::from_state_id(leftover).to_resource_location(),
            )
        }) {
            return None;
        }
        entity
            .data
            .store(falling_state.as_u32() as i32, Ordering::Relaxed);
        Some((Self::new(entity, falling_state), leftover))
    }

    /// Test support without loading chunks or inspecting block entity data.
    #[must_use]
    pub fn content_fall_is_unsupported(world: &World, position: BlockPos) -> bool {
        world.is_in_build_limit(position)
            && (position.0.y == world.min_y
                || world
                    .get_block_state_id_if_loaded(&position.down())
                    .is_some_and(|below| {
                        FallingBlock::can_fall_through(below.to_state(), below.to_block())
                    }))
    }

    /// Stage an unsupported custom block with its complete saved block entity.
    /// The caller must compare the exact source cell and durably publish the
    /// returned actor together with the source replacement.
    pub fn prepare_content_fall(
        world: &Arc<World>,
        position: BlockPos,
        state: BlockStateId,
        data: NbtCompound,
    ) -> Option<(Self, BlockStateId)> {
        if content_source(state, &data)? != position
            || !Self::content_fall_is_unsupported(world, position)
            || world.get_block_state_id_if_loaded(&position) != Some(state)
        {
            return None;
        }
        let (mut falling, leftover) = Self::prepare_transition(world, position, state)?;
        falling.drop_item = AtomicBool::new(false);
        falling.block_data = Mutex::new(Some(data));
        falling.journaled_content = AtomicBool::new(true);
        Some((falling, leftover))
    }

    /// Check the persisted record before it can enter the durable publication queue.
    #[must_use]
    pub fn is_journaled_content_record(record: &NbtCompound) -> bool {
        record.get_string("id") == Some("minecraft:falling_block")
            && record.get_bool("PumpkinJournaledContent") == Some(true)
            && record.get_bool("DropItem") == Some(false)
            && record.get_bool("CancelDrop") == Some(false)
            && record
                .get_compound("TileEntityData")
                .and_then(|data| content_source(state_from_nbt(record), data))
                .is_some()
    }

    /// The world runs this after releasing the shared entity tick fence.
    /// A journaled landing needs exclusive ownership of the actor record.
    pub(crate) fn finish_content_landing(&self) {
        if !self.journaled_content.load(Ordering::Relaxed) {
            return;
        }
        let Some(LandingSite {
            position,
            expected,
            state,
        }) = self.pending_landing.take()
        else {
            return;
        };
        let world = self.entity.world.load();
        if self.commit_content_landing(&world, position, expected, state) {
            self.send_landing_update(&world, position);
            self.entity.remove();
        }
    }

    fn send_landing_update(&self, world: &World, position: BlockPos) {
        // Send the block update before despawn to avoid a visible gap.
        let placed = world.get_block_state_id(&position);
        world.send_to_tracking_players_editioned(
            &self.entity,
            &CBlockUpdate::new(position, (placed.as_u32() as i32).into()),
            &CUpdateBlock::new(position, BlockState::to_be_network_id(placed)),
        );
    }

    fn commit_content_landing(
        &self,
        world: &World,
        position: BlockPos,
        expected: BlockStateId,
        state: BlockStateId,
    ) -> bool {
        let data = self
            .block_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some((data, source)) = data.and_then(|data| {
            let source = content_source(state, &data)?;
            Some((data, source))
        }) else {
            return false;
        };
        CONTENT_LANDING.get().is_some_and(|hook| {
            hook(
                world,
                ContentLanding {
                    actor: self,
                    source,
                    position,
                    expected,
                    state,
                    block_data: relocate(data, position),
                },
            )
        })
    }

    /// Vanilla merges `TileEntityData` over the landed block's block entity.
    fn apply_block_data(&self, world: &Arc<World>, pos: BlockPos) {
        let block_data = self
            .block_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(data) = block_data.as_ref() else {
            return;
        };
        let Some(block_entity) = world.get_block_entity(&pos) else {
            return;
        };
        let mut merged = NbtCompound::new();
        block_entity.write_internal(&mut merged);
        for (key, value) in &data.child_tags {
            // Position and id stay those of the landed block entity.
            if !matches!(key.as_ref(), "x" | "y" | "z" | "id") {
                merged.child_tags.insert(key.clone(), value.clone());
            }
        }
        if let Some(reloaded) = block_entity_from_nbt(&merged) {
            world.add_block_entity(reloaded);
        }
    }

    /// Apply landing or retain a journaled actor for its pending publication.
    #[expect(
        clippy::too_many_lines,
        reason = "Keep native veto, exact replacement, and journaled settlement in one ordered transition"
    )]
    fn finish_landing(
        &self,
        world: &Arc<World>,
        landing_pos: BlockPos,
        support_pos: BlockPos,
        falls_upward: bool,
    ) -> bool {
        let entity = &self.entity;
        entity.velocity.store(entity.velocity.load().multiply(
            0.7,
            if falls_upward { 0.5 } else { -0.5 },
            0.7,
        ));
        let (current_block, current_state) = world.get_block_and_state(&landing_pos);
        // Vanilla waits until a piston has finished moving a block through the landing cell.
        if falls_upward || current_block != &Block::MOVING_PISTON {
            let carried = self.block_state_id.load();
            let mut state_id = carried;
            let block = Block::from_state_id(carried);
            let hooks = self.stateless_hooks(carried, falls_upward);
            let placement = hooks
                .and_then(|hooks| (hooks.placement)(world, landing_pos, carried, current_state.id))
                .filter(|placement| placement.state.to_block().id == block.id);
            let (landing_pos, support_pos, current_block, current_state, replaces_own) =
                if let Some(placement) = placement {
                    state_id = placement.state;
                    if placement.stack_above && current_block.id == block.id {
                        let above = landing_pos.up();
                        let Some(resident) = world.get_block_state_id_if_loaded(&above) else {
                            self.drop_as_item(true);
                            entity.remove();
                            return true;
                        };
                        (
                            above,
                            landing_pos,
                            resident.to_block(),
                            resident.to_state(),
                            false,
                        )
                    } else {
                        (
                            landing_pos,
                            support_pos,
                            current_block,
                            current_state,
                            current_block.id == block.id,
                        )
                    }
                } else {
                    (
                        landing_pos,
                        support_pos,
                        current_block,
                        current_state,
                        false,
                    )
                };
            let (support_block, support_state) = world.get_block_and_state(&support_pos);
            let may_replace =
                replaces_own || can_replace_with_other_block(current_block, current_state);
            let would_continue_falling =
                FallingBlock::can_fall_through(support_state, support_block);
            let would_survive = world.block_registry.can_place_at(
                None,
                Some(world.as_ref()),
                world.as_ref(),
                None,
                block,
                state_id.to_state(),
                &landing_pos,
                None,
                None,
            ) && !would_continue_falling;
            if self.cancel_drop.load(Ordering::Relaxed) {
                // Vanilla `cancelDrop`: no block and no item, only `onBrokenAfterFall`.
                self.on_broken_after_fall(world, block, landing_pos);
            } else if may_replace && would_survive {
                if let Some(concrete) = FallingBlock::concrete_of(block)
                    && FallingBlock::should_solidify(world.as_ref(), &landing_pos)
                {
                    state_id = concrete.default_state.id;
                }
                let place_block = Block::from_state_id(state_id);
                // TODO: vanilla waterlogs only for source water (`Fluids.WATER`), this tag also matches flowing water.
                if place_block.is_waterloggable()
                    && world
                        .get_fluid(&landing_pos)
                        .has_tag(&tag::Fluid::MINECRAFT_WATER)
                    && placement.is_none()
                    && let Some(waterlogged) = place_block.set_waterlogged(state_id, true)
                {
                    state_id = waterlogged;
                }
                if !crate::block::registry::entity_block_placement_allowed(
                    world,
                    Some(self),
                    landing_pos,
                    state_id,
                ) || world.cancelled_by_plugin(|| {
                    EntityChangeBlockEvent::new(
                        entity.entity_id,
                        landing_pos,
                        Block::from_state_id(state_id).to_resource_location(),
                    )
                }) {
                    self.drop_as_item(true);
                } else if self.journaled_content.load(Ordering::Relaxed) {
                    self.pending_landing.store(Some(LandingSite {
                        position: landing_pos,
                        expected: current_state.id,
                        state: state_id,
                    }));
                    // If the checkpoint is busy, retry from rest next tick.
                    entity
                        .velocity
                        .store(pumpkin_util::math::vector3::Vector3::default());
                    return false;
                } else if world
                    .set_block_state_if(&landing_pos, state_id, BlockFlags::NOTIFY_ALL, |now| {
                        now == current_state.id
                    })
                    .is_none()
                {
                    // The destination changed while the event was running.
                    self.drop_as_item(true);
                } else {
                    self.apply_block_data(world, landing_pos);
                    self.on_land(world, Block::from_state_id(state_id), landing_pos);
                    if let Some(hooks) = hooks {
                        (hooks.contact)(
                            world,
                            StatelessFlight {
                                actor: self,
                                position: landing_pos,
                                carried,
                                resident: current_state.id,
                                landed: true,
                            },
                        );
                    }
                    self.send_landing_update(world, landing_pos);
                }
            } else {
                self.drop_as_item(true);
            }
            self.entity.remove();
        }
        true
    }

    fn stateless_hooks(
        &self,
        carried: BlockStateId,
        falls_upward: bool,
    ) -> Option<&'static StatelessFallingHooks> {
        if carried.is_vanilla() || falls_upward || self.journaled_content.load(Ordering::Relaxed) {
            return None;
        }
        STATELESS_FALLING.get()
    }

    fn drop_as_item(&self, broken: bool) {
        let world = self.entity.world.load();
        if self.journaled_content.load(Ordering::Relaxed)
            || !self.drop_item.load(Ordering::Relaxed)
            || !world.level_info.load().game_rules.entity_drops
        {
            return;
        }
        let block = Block::from_state_id(self.block_state_id.load());
        if broken {
            self.on_broken_after_fall(&world, block, self.entity.block_pos.load());
        }
        if let Some(item) = Item::from_id(block.item_id) {
            self.entity.spawn_at_location(ItemStack::new(1, item));
        }
    }

    pub fn set_hurts_entities(&self, damage_per_distance: f32, max_damage: i32) {
        self.hurt_entities.store(true, Ordering::Relaxed);
        self.fall_damage_per_distance.store(damage_per_distance);
        self.fall_damage_max.store(max_damage, Ordering::Relaxed);
    }

    fn on_broken_after_fall(&self, world: &World, block: &Block, pos: BlockPos) {
        let silent = self.entity.is_silent();
        if block.has_tag(&tag::Block::MINECRAFT_ANVIL) {
            if !silent {
                world.sync_world_event(WorldEvent::SoundAnvilBroken, pos, 0);
            }
        } else if block == &Block::SUSPICIOUS_SAND || block == &Block::SUSPICIOUS_GRAVEL {
            let center = self.entity.bounding_box.load().get_center();
            let center_pos = BlockPos::floored(center.x, center.y, center.z);
            let event = if silent {
                WorldEvent::ParticlesDestroyBlock
            } else {
                WorldEvent::ParticlesAndSoundDestroyBlock
            };
            world.sync_world_event(
                event,
                center_pos,
                i32::from(self.block_state_id.load().as_u16()),
            );
            world.emit_game_event(GameEvent::BlockDestroy.name(), center);
        } else if let Some(event) = speleothem::stalactite_landing_sound(block)
            && !silent
        {
            world.sync_world_event(event, pos, 0);
        }
    }

    fn on_land(&self, world: &World, block: &Block, pos: BlockPos) {
        if block.has_tag(&tag::Block::MINECRAFT_ANVIL) && !self.entity.is_silent() {
            world.sync_world_event(WorldEvent::SoundAnvilLand, pos, 0);
        }
    }
}

impl EntityBase for FallingEntity {
    fn can_hit(&self) -> bool {
        !self.get_entity().is_removed()
    }

    fn tick(&self, caller: &dyn EntityBase, _server: &Server) {
        let entity = &self.entity;
        let carried = self.block_state_id.load();
        if carried == BlockStateId::AIR {
            entity.remove();
            return;
        }
        // `Time` comes from NBT; wraps like vanilla's `time++` instead of overflowing.
        let time = self.time.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let falls_upward = self.falls_upward.load(Ordering::Relaxed);
        if let Some(hooks) = self.stateless_hooks(carried, falls_upward) {
            let world = entity.world.load();
            let position = entity.block_pos.load();
            if let Some(resident) = world.get_block_state_id_if_loaded(&position)
                && (hooks.contact)(
                    &world,
                    StatelessFlight {
                        actor: self,
                        position,
                        carried,
                        resident,
                        landed: false,
                    },
                )
            {
                entity.remove();
                return;
            }
        }
        let mut velo = entity.velocity.load();
        velo.y += if falls_upward {
            self.get_gravity()
        } else {
            -self.get_gravity()
        };

        entity.velocity.store(velo);

        // TODO: vanilla treats concrete powder in water as still falling (`isStuckInWater`, plus a source-fluid clip above speed 1).
        entity.move_entity(caller, velo);
        entity.apply_effects_from_blocks(caller);
        let world = entity.world.load();
        let landing_pos = entity.block_pos.load();
        let support_pos = if falls_upward {
            landing_pos.up()
        } else {
            landing_pos.down()
        };
        let reached_support = if falls_upward {
            world
                .get_block_state_id_if_loaded(&support_pos)
                .is_some_and(|state| {
                    state
                        .to_state()
                        .get_block_collision_shapes()
                        .next()
                        .is_some()
                })
        } else {
            entity.on_ground.load(Ordering::Relaxed)
        };
        if reached_support {
            if !self.finish_landing(&world, landing_pos, support_pos, falls_upward) {
                return;
            }
        } else {
            let out_of_world =
                landing_pos.0.y <= world.get_bottom_y() || landing_pos.0.y > world.get_top_y();
            if (time > TIME_OUT_OF_WORLD && out_of_world) || time > TIME_MAX {
                self.drop_as_item(false);
                self.entity.remove();
            }
        }

        entity.velocity.store(
            entity
                .velocity
                .load()
                .multiply(AIR_DRAG, AIR_DRAG, AIR_DRAG),
        );
    }

    fn cause_fall_damage_from(
        &self,
        _caller: &dyn EntityBase,
        fall_distance: f64,
        _damage_modifier: f32,
        _damage_type: DamageType,
    ) -> bool {
        if !self.hurt_entities.load(Ordering::Relaxed) {
            return false;
        }
        let fall_distance = (fall_distance - 1.0).ceil() as i32;
        if fall_distance < 0 {
            return false;
        }

        let block = Block::from_state_id(self.block_state_id.load());
        let damage_type = if block.has_tag(&tag::Block::MINECRAFT_SPELEOTHEMS) {
            DamageType::FALLING_STALACTITE
        } else {
            DamageType::FALLING_BLOCK
        };
        let damage = ((fall_distance as f32 * self.fall_damage_per_distance.load()).floor())
            .min(self.fall_damage_max.load(Ordering::Relaxed) as f32);
        let world = self.entity.world.load();
        let bounds = self.entity.bounding_box.load();
        world.visit_entities_of_type_at_box(
            &bounds,
            crate::entity::is_living_entity_type,
            |target| {
                let target_entity = target.get_entity();
                if target_entity.entity_id != self.entity.entity_id
                    && EntityPredicate::ExceptCreativeOrSpectator.test(target_entity)
                    && EntityPredicate::ValidLivingEntity.test(target_entity)
                {
                    target.damage_with_context(
                        target.as_ref(),
                        damage,
                        damage_type,
                        None,
                        Some(self),
                        Some(self),
                    );
                }
                std::ops::ControlFlow::Continue(())
            },
        );
        false
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_compound("BlockState", state_to_nbt(self.block_state_id.load()));
        nbt.put_int("Time", self.time.load(Ordering::Relaxed));
        if self.falls_upward.load(Ordering::Relaxed) {
            nbt.put_float("fallDirection", 1.0);
        }
        nbt.put_bool("DropItem", self.drop_item.load(Ordering::Relaxed));
        nbt.put_bool("HurtEntities", self.hurt_entities.load(Ordering::Relaxed));
        nbt.put_float("FallHurtAmount", self.fall_damage_per_distance.load());
        nbt.put_int("FallHurtMax", self.fall_damage_max.load(Ordering::Relaxed));
        nbt.put_bool("CancelDrop", self.cancel_drop.load(Ordering::Relaxed));
        if self.journaled_content.load(Ordering::Relaxed) {
            nbt.put_bool("PumpkinJournaledContent", true);
        }
        if let Some(data) = self
            .block_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            nbt.put_compound("TileEntityData", data.clone());
        }
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        let state_id = state_from_nbt(nbt);
        self.block_state_id.store(state_id);
        self.falls_upward.store(
            nbt.get_float("fallDirection")
                .is_some_and(|direction| direction > 0.0),
            Ordering::Relaxed,
        );
        self.journaled_content.store(
            nbt.get_bool("PumpkinJournaledContent").unwrap_or(false),
            Ordering::Relaxed,
        );
        self.entity
            .data
            .store(state_id.as_u32() as i32, Ordering::Relaxed);
        self.time
            .store(nbt.get_numeric_int("Time").unwrap_or(0), Ordering::Relaxed);
        let default_hurt_entities =
            Block::from_state_id(state_id).has_tag(&tag::Block::MINECRAFT_ANVIL);
        self.hurt_entities.store(
            nbt.get_bool("HurtEntities")
                .unwrap_or(default_hurt_entities),
            Ordering::Relaxed,
        );
        self.fall_damage_per_distance
            .store(nbt.get_numeric_float("FallHurtAmount").unwrap_or(0.0));
        self.fall_damage_max.store(
            nbt.get_numeric_int("FallHurtMax").unwrap_or(40),
            Ordering::Relaxed,
        );
        self.drop_item
            .store(nbt.get_bool("DropItem").unwrap_or(true), Ordering::Relaxed);
        self.cancel_drop.store(
            nbt.get_bool("CancelDrop").unwrap_or(false),
            Ordering::Relaxed,
        );
        *self
            .block_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            nbt.get_compound("TileEntityData").cloned();
    }

    fn init_data_tracker(&self) {
        let source = if self.journaled_content.load(Ordering::Relaxed) {
            self.block_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(|data| content_source(self.block_state_id.load(), data))
        } else {
            None
        };
        self.entity.set_synced_data(
            pumpkin_data::tracked_data::falling_block::START_POS,
            source.unwrap_or_else(|| self.entity.block_pos.load()),
        );
    }

    fn get_entity(&self) -> &Entity {
        &self.entity
    }

    fn get_living_entity(&self) -> Option<&LivingEntity> {
        None
    }
    fn damage(&self, _caller: &dyn EntityBase, _amount: f32, _damage_type: DamageType) -> bool {
        false
    }

    fn get_gravity(&self) -> f64 {
        0.04
    }

    fn entity_bedrock_spawn_metadata(
        &self,
    ) -> Option<pumpkin_protocol::bedrock::client::set_actor_data::SyncedActorDataList> {
        let mut meta =
            pumpkin_protocol::bedrock::client::set_actor_data::SyncedActorDataList::new();
        let runtime_id = BlockState::to_be_network_id(self.block_state_id.load());
        meta.set(
            pumpkin_protocol::bedrock::client::set_actor_data::entity_data_key::VARIANT,
            pumpkin_protocol::bedrock::client::set_actor_data::MetadataValue::Int(
                runtime_id as i32,
            ),
        );
        Some(meta)
    }

    fn bedrock_y_offset(&self) -> f64 {
        0.49
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }
}
