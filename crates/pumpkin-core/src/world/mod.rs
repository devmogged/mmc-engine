use crate::block::entities::piston::PistonBlockEntity;
use crate::block::entities::{BlockEntity, block_entity_from_nbt, has_unsaved_changes};
use crate::world::redstone::moving_blocks::MovingBlocks;
use crossbeam::channel::Receiver;
use dashmap::{DashMap, DashSet};
use pumpkin_data::chunk::Biome;
use pumpkin_data::item::{BedrockItem, BedrockItemVersion};
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_data::poi_type::PoiType;
use pumpkin_protocol::bedrock::client::item_registry::{CItemRegistry, ItemData};
use pumpkin_protocol::bedrock::client::level_event::{CLevelEvent, LevelEvent};
use pumpkin_protocol::bedrock::client::{
    CBiomeDefinitionList, CJigsawStructureData, CVoxelShapes, block_actor_data::CBlockActorData,
};
#[cfg(feature = "bedrock")]
use pumpkin_protocol::bedrock::network_item::NetworkItemDescriptor;
use pumpkin_protocol::codec::data_component::data_to_proto_sound;
use pumpkin_world::generation::generator::WorldGenerator;
use pumpkin_world::generation::proto_chunk::GenerationCache;
use pumpkin_world::poi::{PoiStorage, SectionPos};
use rayon::prelude::*;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::{collections::HashMap, sync::atomic::Ordering};
use tracing::{debug, error, info, trace, warn};

#[cfg(test)]
thread_local! {
    pub(crate) static DISCARD_LEASH_CONTENTION: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> = const {
        std::cell::Cell::new(None)
    };
}

mod active_chunks;
mod block_checkpoint;
mod block_support;
pub mod brightness;
mod passenger_checkpoint;
pub(crate) mod sleeping_entities;
pub use block_checkpoint::{
    BlockCellChange, BlockCellCheckpoint, BlockCellSnapshot, BlockEntityTickCheckpoint,
};
pub use passenger_checkpoint::RootEntityCheckpoint;
pub mod chunker;
pub mod container_conversion;
mod entity_index;
mod entity_tree_checkpoint;
pub(crate) use entity_index::EntityIndex;
pub use entity_index::EntityStore;
pub use entity_tree_checkpoint::{EntityTreeArrival, EntityTreeSettlement, EntityTreeSlot};
pub mod cat_spawner;
pub mod entity_islands;
pub mod explosion;
pub mod game_event;
mod hand_drop;
pub use hand_drop::HandDrop;
pub mod generation_cache;
pub mod loaded_volume;
pub mod loot;
pub mod map;
mod native_block_entity;
mod neighbor_updater;

/// Live and dormant chunk positions for a saved entity UUID.
pub type EntityUuidLocations = (Vec<Vector2<i32>>, Vec<Vector2<i32>>);

pub(crate) struct DimensionTransferTree {
    nodes: Vec<(Arc<dyn EntityBase>, Option<i32>)>,
    pub(crate) players: Vec<Arc<Player>>,
}

pub(crate) struct DimensionTransferArrival {
    pub(crate) players: Vec<Arc<Player>>,
    pub(crate) unwatched: Vec<Vector2<i32>>,
}
pub mod patrol_spawner;
pub mod phantom_spawner;
mod player_spawn;
pub mod poi_scan;
pub mod portal;
pub mod raid;
pub mod random_sequences;
pub mod redstone;
pub mod sleep;
pub mod sleep_status;
pub mod stopwatches;
pub mod time;
pub(crate) mod vibration;
pub mod village_siege;
pub mod wandering_trader_spawner;

use crate::block::RandomTickArgs;
use crate::world::chunker::is_within_chebyshev_distance;
use crate::{block::BlockEvent, entity::item::ItemEntity};
use crate::{
    block::{
        registry::BlockRegistry,
        {OnNeighborUpdateArgs, OnScheduledTickArgs},
    },
    command::client_suggestions,
    entity::{
        Entity, EntityBase, RemovalReason,
        player::Player,
        r#type::{load_entity_from_nbt, load_static_entity_from_nbt, self_and_passengers},
    },
    error::PumpkinError,
    net::{ClientPlatform, bedrock::BedrockClient, java::JavaClient},
    plugin::{
        block::block_break::BlockBreakEvent,
        player::{
            player_change_world::PlayerChangeWorldEvent, player_join::PlayerJoinEvent,
            player_leave::PlayerLeaveEvent, player_respawn::PlayerRespawnEvent,
        },
    },
    server::Server,
};
use active_chunks::{ActiveChunkTracker, ActivePlayerArea};
use arc_swap::ArcSwap;
use border::Worldborder;
use bytes::BufMut;
pub use explosion::{
    BlockInteraction, DefaultExplosionDamageCalculator, Explosion, ExplosionDamageCalculator,
    ExplosionInteraction, SimpleExplosionDamageCalculator,
};
use pumpkin_config::BasicConfiguration;
use pumpkin_data::block_properties::{blocks_movement, is_air};
use pumpkin_data::block_rotation::{Mirror, Rotation};
use pumpkin_data::data_component_impl::EquipmentSlot;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::entity::MobCategory;
use pumpkin_data::fluid::FluidState;
use pumpkin_data::game_rules::{GameRule, GameRuleValue};
use pumpkin_data::{
    Block, BlockStateId,
    entity::{EntityStatus, EntityType},
    fluid::Fluid,
    item_stack::ItemStack,
    particle::Particle,
    sound::{Sound, SoundCategory},
    world::{RAW, WorldEvent},
};
use pumpkin_data::{BlockDirection, BlockState, HorizontalFacingExt, translation};
use pumpkin_inventory::screen_handler::InventoryPlayer;
use pumpkin_inventory::{Clearable, Inventory};
use pumpkin_nbt::{compound::NbtCompound, nbt_compress::read_gzip_compound_tag, tag::NbtTag};
use pumpkin_protocol::bedrock::client::set_actor_data::{
    CCreakingPropertySchema, CSetActorData, PropertySyncData,
};
use pumpkin_protocol::bedrock::client::start_game::{
    BlockProperty, CStartGame, ServerTelemetryData,
};
use pumpkin_protocol::java::client::play::{
    CBlockUpdate, CDisguisedChatMessage, CExplosion, CRespawn, CSetBlockDestroyStage, CWorldEvent,
    PlayerSpawnData,
};
use pumpkin_protocol::java::client::play::{
    CPlayerSpawnPosition, CRecipeBookSettings, CSystemChatMessage,
};
use pumpkin_protocol::java::client::play::{CSetEntityMetadata, Metadata};
use pumpkin_protocol::{
    BClientPacket, ClientPacket, IdOr, SoundEvent,
    bedrock::{
        client::{
            block_event::CBlockEvent as CBedrockBlockEvent,
            common::BuildPlatform,
            creative_content::{
                CCreativeContent, CreativeGroupInfoPayload, CreativeItemEntryPayload,
            },
            level_sound_event::CLevelSoundEvent,
            player_list::{CPlayerList, PlayerListEntry, Skin},
            remove_actor::CRemoveActor,
            start_game::{Experiments, GamePublishSetting, LevelSettings},
            update_attributes::{AttributeData, CUpdateAttributes},
        },
        server::{
            actor_event::{ActorEventID, SActorEvent},
            text::SText,
        },
    },
    codec::{var_int::VarInt, var_long::VarLong, var_uint::VarUInt, var_ulong::VarULong},
    java::{
        self,
        client::play::{
            CBlockEntityData, CDamageEvent, CEntityStatus, CGameEvent, CLogin, CMultiBlockUpdate,
            CPlayerInfoUpdate, CRemoveEntities, CRemovePlayerInfo, CSetSelectedSlot, CSoundEffect,
            GameEvent, InitChat, PlayerAction, PlayerInfoFlags,
        },
        server::play::SChatMessage,
    },
};
use pumpkin_protocol::{
    codec::item_stack_seralizer::ItemStackSerializer,
    java::client::play::{
        CBlockEvent, CParticle, CRemoveMobEffect, CSetEquipment, CUpdateMobEffect,
    },
};
use pumpkin_util::resource_location::ResourceLocation;
use pumpkin_util::text::{TextComponent, color::NamedColor};
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_util::{
    Difficulty,
    math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3},
};
use pumpkin_util::{
    math::{position::chunk_section_from_pos, vector2::Vector2},
    random::{RandomImpl, get_seed, legacy_rand::LegacyRand, xoroshiro128::Xoroshiro},
};
use pumpkin_world::world::{GetBlockError, WorldPortalExt};
use pumpkin_world::{
    CURRENT_BEDROCK_MC_VERSION, biome,
    chunk::{io::Dirtiable, palette::bedrock_water_state},
};
use pumpkin_world::{chunk::ChunkData, chunk_system::ChunkPos, world::BlockAccessor};
use pumpkin_world::{
    level::{ChunkSaveHook, Level},
    tick::{TickPriority, order},
};
pub use pumpkin_world::{world::BlockFlags, world_info::LevelData};
use rand::seq::{IndexedRandom, SliceRandom};
use rand::{RngExt, rng};
use scoreboard::Scoreboard;
use time::LevelTime;

pub mod block_placer;
pub mod border;
pub mod bossbar;
#[cfg(test)]
mod creaking_tests;
pub mod custom_bossbar;
pub mod dragon_fight;
pub mod end_podium;
pub mod entity_tracker;
pub mod environment;
#[cfg(test)]
mod late_peaceful_tests;
pub mod natural_spawner;
mod player_touch;
#[cfg(test)]
mod tnt_bench;
pub(crate) use player_touch::pickup_area;
pub mod scoreboard;
pub mod weather;

pub use environment::EnvironmentAttributes;
pub use pumpkin_data::environment_attribute::{Activity, MoonPhase};

use crate::plugin::api::events::{Cancellable, Payload};
use crate::world::natural_spawner::{SpawnState, spawn_for_chunk};
use crate::world::player_touch::{pickup_body, touch_entities};
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_data::effect::StatusEffect;
use pumpkin_world::chunk::ChunkHeightmapType::{self, MotionBlocking, WorldSurface};
use uuid::Uuid;
use weather::Weather;

pub(crate) const MAX_LIGHT_LEVEL: u8 = 15;
#[cfg(feature = "gametest")]
pub(crate) const POI_TYPE_TEST_INSTANCE: &str = "minecraft:test_instance";
const LIGHTNING_ROD_SEARCH_RADIUS: i32 = 128;
const LEVEL_EVENT_RADIUS_SQ: f64 = 64.0 * 64.0;
/// How far from a player a global world event is placed at most, in blocks.
const GLOBAL_EVENT_DISTANCE: f64 = 32.0;
pub const MOON_BRIGHTNESS_PER_PHASE: [f32; 8] = [1.0, 0.75, 0.5, 0.25, 0.0, 0.25, 0.5, 0.75];

const fn bedrock_dimension_id(dimension: &Dimension) -> i32 {
    match dimension.minecraft_name.as_bytes() {
        b"minecraft:the_nether" => 1,
        b"minecraft:the_end" => 2,
        _ => 0,
    }
}

fn bedrock_chest_block_actor(state_id: BlockStateId, position: BlockPos) -> Option<NbtCompound> {
    crate::block::entities::chest_like_block_entity::build_chest_actor(position, state_id, None)
}

const UNSENT_BLOCK_SHARDS: usize = 32;

type SectionBlockUpdates = (Vec<(BlockPos, BlockStateId)>, bool);

struct UnsentBlockChanges {
    has_any: std::sync::atomic::AtomicBool,
    shards: [std::sync::Mutex<FxHashMap<BlockPos, (BlockStateId, bool)>>; UNSENT_BLOCK_SHARDS],
}

impl UnsentBlockChanges {
    fn new() -> Self {
        Self {
            has_any: std::sync::atomic::AtomicBool::new(false),
            shards: std::array::from_fn(|_| std::sync::Mutex::new(FxHashMap::default())),
        }
    }

    #[inline]
    const fn shard_index(pos: &BlockPos) -> usize {
        (((pos.0.x >> 4).wrapping_mul(31) ^ (pos.0.z >> 4)) as usize) & (UNSENT_BLOCK_SHARDS - 1)
    }

    #[inline]
    fn insert(&self, pos: BlockPos, state_id: BlockStateId, logical: bool) {
        self.shards[Self::shard_index(&pos)]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(pos)
            .and_modify(|(state, had_logical)| {
                *state = state_id;
                *had_logical |= logical;
            })
            .or_insert((state_id, logical));
        self.has_any.store(true, Ordering::Release);
    }

    fn insert_batch(&self, changes: &[(BlockPos, BlockStateId)]) {
        if changes.is_empty() {
            return;
        }
        for &(pos, state_id) in changes {
            self.shards[Self::shard_index(&pos)]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(pos)
                .and_modify(|(state, had_logical)| {
                    *state = state_id;
                    *had_logical = true;
                })
                .or_insert((state_id, true));
        }
        self.has_any.store(true, Ordering::Release);
    }

    fn drain_into_sections(&self) -> FxHashMap<Vector3<i32>, SectionBlockUpdates> {
        let mut by_section: FxHashMap<Vector3<i32>, SectionBlockUpdates> = FxHashMap::default();
        if !self.has_any.swap(false, Ordering::AcqRel) {
            return by_section;
        }
        for shard in &self.shards {
            let drained = {
                let mut guard = shard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.is_empty() {
                    continue;
                }
                std::mem::take(&mut *guard)
            };
            for (position, (block_state_id, logical)) in drained {
                let chunk_section = chunk_section_from_pos(&position);
                let entry = by_section
                    .entry(chunk_section)
                    .or_insert_with(|| (Vec::new(), false));
                entry.0.push((position, block_state_id));
                entry.1 |= logical;
            }
        }
        by_section
    }
}

const CHUNK_LOOKUP_SLOTS: usize = 128;

struct ChunkLookupCache {
    world_ptr: usize,
    depth: u32,
    occupied: u128,
    slots: [Option<(Vector2<i32>, pumpkin_world::level::SyncChunk)>; CHUNK_LOOKUP_SLOTS],
}

impl ChunkLookupCache {
    const fn new() -> Self {
        Self {
            world_ptr: 0,
            depth: 0,
            occupied: 0,
            slots: [const { None }; CHUNK_LOOKUP_SLOTS],
        }
    }

    #[inline]
    const fn slot_index(pos: Vector2<i32>) -> usize {
        // Maps any 8x16 chunk window (128x256 blocks) collision-free into 128 slots.
        (((pos.x & 7) << 4) | (pos.y & 15)) as usize
    }

    fn clear_slots(&mut self) {
        let mut mask = self.occupied;
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            self.slots[idx] = None;
        }
        self.occupied = 0;
    }
}

thread_local! {
    static CHUNK_LOOKUP_CACHE: std::cell::RefCell<ChunkLookupCache> =
        const { std::cell::RefCell::new(ChunkLookupCache::new()) };
}

struct ChunkLookupCacheGuard {
    prev_world: usize,
    prev_depth: u32,
}

impl Drop for ChunkLookupCacheGuard {
    fn drop(&mut self) {
        let _ = CHUNK_LOOKUP_CACHE.try_with(|cell| {
            let mut cache = cell.borrow_mut();
            cache.depth = self.prev_depth;
            cache.world_ptr = self.prev_world;
            if cache.depth == 0 {
                cache.clear_slots();
            }
        });
    }
}

struct WatchedSectionsGuard<'a>(&'a World);

impl Drop for WatchedSectionsGuard<'_> {
    fn drop(&mut self) {
        self.0
            .watched_sections_active
            .store(false, Ordering::Release);
    }
}

/// Partitions position-keyed work items into spatially independent chunk islands
/// separated by at least 3 chunks (> 48 blocks) so unrelated circuits run in
/// parallel without chunk-lock contention while preserving exact Vanilla order
/// within every connected circuit. Returns `None` when all items belong to a
/// single island (run serially with zero Rayon overhead).
fn partition_positions_into_islands(
    len: usize,
    pos_of: impl Fn(usize) -> BlockPos,
) -> Option<Vec<Vec<usize>>> {
    let mut chunk_ids: FxHashMap<(i32, i32), usize> = FxHashMap::default();
    let mut chunk_coords: Vec<(i32, i32)> = Vec::new();
    let mut item_chunk: Vec<usize> = Vec::with_capacity(len);

    for i in 0..len {
        let pos = pos_of(i);
        let key = (pos.0.x >> 4, pos.0.z >> 4);
        let id = *chunk_ids.entry(key).or_insert_with(|| {
            let next = chunk_coords.len();
            chunk_coords.push(key);
            next
        });
        item_chunk.push(id);
    }

    let n_chunks = chunk_coords.len();
    if n_chunks <= 1 {
        return None;
    }

    let mut parent: Vec<usize> = (0..n_chunks).collect();
    let find = |parent: &mut [usize], mut x: usize| {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    };

    for (id, &(cx, cz)) in chunk_coords.iter().enumerate() {
        for dx in -2..=2 {
            for dz in -2..=2 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                if let Some(&other) = chunk_ids.get(&(cx + dx, cz + dz)) {
                    let ra = find(&mut parent, id);
                    let rb = find(&mut parent, other);
                    if ra != rb {
                        parent[rb] = ra;
                    }
                }
            }
        }
    }

    let mut root_to_island: FxHashMap<usize, usize> = FxHashMap::default();
    let mut chunk_island = vec![0usize; n_chunks];
    for (id, slot) in chunk_island.iter_mut().enumerate() {
        let root = find(&mut parent, id);
        let next_island = root_to_island.len();
        *slot = *root_to_island.entry(root).or_insert(next_island);
    }

    let n_islands = root_to_island.len();
    if n_islands <= 1 {
        return None;
    }

    let mut islands: Vec<Vec<usize>> = (0..n_islands).map(|_| Vec::new()).collect();
    for (idx, &chunk_id) in item_chunk.iter().enumerate() {
        islands[chunk_island[chunk_id]].push(idx);
    }
    islands.sort_by_key(|island| std::cmp::Reverse(island.len()));
    Some(islands)
}

/// The blocks that ask `World::will_block_tick_this_tick`; the others skip its bookkeeping.
fn checks_pending_tick(block: &Block) -> bool {
    block == &Block::REPEATER
        || block == &Block::COMPARATOR
        || block == &Block::REDSTONE_TORCH
        || block == &Block::REDSTONE_WALL_TORCH
}

fn partition_block_tick_islands(
    ticks: &[pumpkin_world::tick::OrderedTick<&Block>],
) -> Option<Vec<Vec<usize>>> {
    partition_positions_into_islands(ticks.len(), |i| ticks[i].position)
}

enum EntityTickPlan {
    Serial,
    AllIsolated,
    Full(entity_islands::Islands),
    Split {
        isolated: Vec<usize>,
        active_indices: Vec<usize>,
        active_islands: Option<entity_islands::Islands>,
    },
}

/// An embedder may record completed native ticks without scanning loaded entities.
pub type NativeEntityTickObserver = fn(&dyn EntityBase);

static NATIVE_ENTITY_TICK_OBSERVER: OnceLock<NativeEntityTickObserver> = OnceLock::new();

/// Install the process-wide observer. It may run on an isolated worker: record
/// the interested entity only and perform gameplay later on the serial tick.
pub fn set_native_entity_tick_observer(observer: NativeEntityTickObserver) -> bool {
    NATIVE_ENTITY_TICK_OBSERVER.set(observer).is_ok()
}

fn observe_native_entity_tick(entity: &dyn EntityBase) {
    if let Some(observer) = NATIVE_ENTITY_TICK_OBSERVER.get() {
        observer(entity);
    }
}

fn tick_entity_isolated(entity: &dyn EntityBase, server: &Server) {
    entity.get_entity().tick_count.fetch_add(1, Relaxed);
    entity.tick_isolated(entity, server);
    observe_native_entity_tick(entity);
}

fn tick_entity(entity: &dyn EntityBase, server: &Server) {
    let base = entity.get_entity();
    let mutation = base.checkpoint_mutation();
    base.tick_count.fetch_add(1, Relaxed);
    // Vanilla `rideTick`: a rider starts its tick without motion.
    if base.has_vehicle() {
        base.velocity.store(Vector3::default());
    }
    entity.tick(entity, server);
    drop(mutation);
    // A journaled suction transfer needs an exclusive fence on the live cart.
    if base.entity_type.id == EntityType::HOPPER_MINECART.id
        && !base.is_removed()
        && let Some(cart) = entity
            .cast_any()
            .downcast_ref::<crate::entity::vehicle::minecart::AbstractMinecart>()
    {
        cart.tick_hopper_inventory();
    }
    crate::entity::private_container::tick(entity, server.tick_count.load(Relaxed));
    observe_native_entity_tick(entity);
}

fn tick_passengers(vehicle: &dyn EntityBase, ticking: &FxHashSet<i32>, server: &Server) {
    let base = vehicle.get_entity();
    for passenger in base.passenger_snapshot() {
        let rider = passenger.get_entity();
        if rider.is_removed()
            || rider
                .get_vehicle()
                .is_none_or(|current| current.get_entity().entity_id != base.entity_id)
        {
            continue;
        }
        if passenger.get_player().is_some() {
            // Players already ran their gameplay tick in the player phase.
            crate::entity::position_rider(vehicle, passenger.as_ref());
        } else {
            let active = ticking.contains(&rider.entity_id);
            if active {
                tick_entity(passenger.as_ref(), server);
                if rider.is_removed() {
                    continue;
                }
            }
            crate::entity::ride_tick(passenger.as_ref());
            if !active {
                // Keep positioning inactive riders without ticking their subtree.
                crate::entity::ride_tick_riders(passenger.as_ref());
                continue;
            }
        }
        tick_passengers(passenger.as_ref(), ticking, server);
    }
}

use ringmap::RingSet;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};

impl PumpkinError for GetBlockError {
    fn is_kick(&self) -> bool {
        false
    }

    fn severity(&self) -> tracing::Level {
        tracing::Level::WARN
    }

    fn client_kick_reason(&self) -> Option<String> {
        None
    }
}

type NavMobEntry = ([f64; 4], Option<Weak<dyn EntityBase>>);
type NavMobSnapshotEntry = ([f64; 4], Weak<dyn EntityBase>);

/// Read-mostly lock around [`portal::PortalPoiStorage`].
///
/// Exposes `.lock()` and `.try_lock()` (exclusive write access) for compatibility with
/// callers that mutate or load regions, while `.read()` lets parallel entity islands
/// query loaded POI regions concurrently.
pub struct PoiLock(std::sync::RwLock<portal::PortalPoiStorage>);

impl PoiLock {
    #[must_use]
    pub const fn new(storage: portal::PortalPoiStorage) -> Self {
        Self(std::sync::RwLock::new(storage))
    }

    pub fn lock(
        &self,
    ) -> std::sync::LockResult<std::sync::RwLockWriteGuard<'_, portal::PortalPoiStorage>> {
        self.0.write()
    }

    pub fn try_lock(
        &self,
    ) -> std::sync::TryLockResult<std::sync::RwLockWriteGuard<'_, portal::PortalPoiStorage>> {
        self.0.try_write()
    }

    pub fn read(
        &self,
    ) -> std::sync::LockResult<std::sync::RwLockReadGuard<'_, portal::PortalPoiStorage>> {
        self.0.read()
    }
}

struct EntityTickSnapshotGuard<'a> {
    world: &'a World,
}

impl Drop for EntityTickSnapshotGuard<'_> {
    fn drop(&mut self) {
        self.world
            .tick_snapshot_active
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

type ActiveTickableBeList = Arc<[Arc<dyn BlockEntity>]>;
type ActiveTickableBeCache = (u64, u64, ActiveTickableBeList, bool);

/// Represents a Minecraft world, containing entities, players, and the underlying level data.
///
/// Each dimension (Overworld, Nether, End) typically has its own `World`.
///
/// **Key Responsibilities:**
///
/// - Manages the `Level` instance for handling chunk-related operations.
/// - Stores and tracks active `Player` entities within the world.
/// - Provides a central hub for interacting with the world's entities and environment.
type ActiveLoadedChunkList = Arc<[(Vector2<i32>, Arc<ChunkData>)]>;

struct ActiveLoadedChunksCache {
    active_chunks_gen: u64,
    loaded_chunks_gen: u64,
    pos_to_idx: FxHashMap<Vector2<i32>, usize>,
    loaded_vec: Vec<(Vector2<i32>, Arc<ChunkData>)>,
    chunks_set: FxHashSet<Vector2<i32>>,
    chunks_dirty: bool,
    loaded_dirty: bool,
    chunks: Arc<FxHashSet<Vector2<i32>>>,
    loaded: ActiveLoadedChunkList,
}

impl ActiveLoadedChunksCache {
    fn insert(&mut self, pos: Vector2<i32>, chunk: Arc<ChunkData>) -> bool {
        if self.pos_to_idx.contains_key(&pos) {
            return false;
        }
        let idx = self.loaded_vec.len();
        self.loaded_vec.push((pos, chunk));
        self.pos_to_idx.insert(pos, idx);
        self.chunks_set.insert(pos);
        true
    }

    fn remove(&mut self, pos: Vector2<i32>) -> bool {
        let Some(idx) = self.pos_to_idx.remove(&pos) else {
            return false;
        };
        self.chunks_set.remove(&pos);
        self.loaded_vec.swap_remove(idx);
        if let Some((moved_pos, _)) = self.loaded_vec.get(idx) {
            self.pos_to_idx.insert(*moved_pos, idx);
        }
        true
    }
}

use crate::plugin::api::events::player::player_teleport::TeleportCause;

struct PendingPortalTeleport {
    entity_id: i32,
    cause: TeleportCause,
    transition: portal::TeleportTransition,
    chunks: portal::PortalChunks,
}

/// The player's transfer can outlive the vehicle's portal lookup. Keep the
/// vehicle and its seat resident through the destination's next mount tick.
pub(crate) struct PendingMount {
    vehicle_id: i32,
    player_uuid: Uuid,
    vehicle_chunk: ChunkLoadTicket,
    _seat_chunk: Option<ChunkLoadTicket>,
}

/// Only the primary mining action fires player mining callbacks. Distant
/// abilities carry their own tool and have no client-predicted break.
#[derive(Clone, Copy)]
enum BlockBreakAction<'a> {
    Indirect,
    Mining,
    Ability(&'a ItemStack),
}

pub struct World {
    /// Represents the World's Unique Identifier
    pub uuid: Uuid,
    /// The underlying level, responsible for chunk management and terrain generation.
    pub level: Arc<Level>,
    pub level_info: Arc<ArcSwap<LevelData>>,
    pub(crate) metadata_save: Arc<std::sync::Mutex<()>>,
    /// A map of active players within the world, keyed by their unique UUID.
    pub players: ArcSwap<Vec<Arc<Player>>>,
    /// Players watching the end credits after leaving this world through the End's exit
    /// portal. Like vanilla `removePlayerImmediately` they are out of the level (not
    /// ticked, tracked or counted here) but still online, so the server finds them.
    pub players_in_credits: ArcSwap<Vec<Arc<Player>>>,
    /// Active non-player entities in insertion order.
    pub entities: EntityStore,
    pub(crate) gameplay_random: std::sync::Mutex<LegacyRand>,
    // Ordinary block mutations take shared ownership. The journal adapter
    // only tries exclusive ownership, so nested vanilla callbacks never
    // wait behind a queued writer while holding a shared guard.
    block_checkpoint_gate: RwLock<()>,
    block_entity_tick_gate: std::sync::Mutex<()>,
    large_explosions: explosion::ExplosionQueue,
    multipart_entities: DashMap<i32, Weak<dyn EntityBase>, FxBuildHasher>,
    has_multipart_entities: std::sync::atomic::AtomicBool,
    pub(crate) entity_index: Arc<EntityIndex>,
    island_schedule: std::sync::Mutex<entity_islands::Schedule>,
    /// The world's scoreboard, used for tracking scores, objectives, and display information.
    pub scoreboard: Arc<std::sync::Mutex<Scoreboard>>,
    /// Lock-free flag mirroring `!scoreboard.teams.is_empty()` so `EntityBase::get_team()`
    /// skips the scoreboard mutex when no teams exist.
    pub(crate) scoreboard_has_teams: Arc<std::sync::atomic::AtomicBool>,
    /// The world's worldborder, defining the playable area and controlling its expansion or contraction.
    pub worldborder: std::sync::Mutex<Worldborder>,
    /// The world's time, including counting ticks for weather, time cycles, and statistics.
    pub level_time: std::sync::Mutex<LevelTime>,
    /// The type of dimension the world is in.
    pub dimension: Dimension,
    pub sea_level: i32,
    pub min_y: i32,
    /// The world's weather, including rain and thunder levels.
    pub weather: std::sync::Mutex<Weather>,
    sleep_status: std::sync::Mutex<sleep_status::SleepStatus>,
    /// Block Behaviour
    pub block_registry: Arc<BlockRegistry>,
    pub server: Weak<Server>,
    plugin_event_flags: std::sync::OnceLock<Arc<std::sync::atomic::AtomicU32>>,
    /// Vanilla's `ObjectLinkedOpenHashSet<BlockEventData>`: FIFO, and an event equal to one
    /// still waiting is not queued twice.
    synced_block_event_queue: std::sync::Mutex<RingSet<BlockEvent, FxBuildHasher>>,
    handling_tick: std::sync::atomic::AtomicBool,
    /// Block ticks drained for the current tick that have not yet run (vanilla `LevelTicks.toRunThisTickSet`).
    pending_block_ticks_this_tick: DashSet<(BlockPos, pumpkin_data::BlockId)>,
    /// A map of unsent block changes, keyed by block position.
    unsent_block_changes: UnsentBlockChanges,
    /// Light sources and occluders whose vanilla carrier cannot reproduce their lighting.
    native_light_changes: std::sync::Mutex<FxHashSet<Vector2<i32>>>,
    /// Persisted vanilla POI storage for portals, test controllers, and other block POIs.
    pub portal_poi: PoiLock,
    /// Cached `(world_age, time_of_day, has_raids)` during the entity tick phase so parallel
    /// islands do not contend on `level_time` or `raids`.
    tick_snapshot_active: std::sync::atomic::AtomicBool,
    tick_world_age_snapshot: std::sync::atomic::AtomicI64,
    tick_time_of_day_snapshot: std::sync::atomic::AtomicI64,
    tick_has_raids_snapshot: std::sync::atomic::AtomicBool,
    poi_chunk_receiver: std::sync::Mutex<Receiver<(ChunkPos, Weak<ChunkData>)>>,
    /// Villager job sites and their current owners.
    pub wandering_trader_spawner: wandering_trader_spawner::WanderingTraderSpawner,
    pub patrol_spawner: patrol_spawner::PatrolSpawner,
    pub phantom_spawner: phantom_spawner::PhantomSpawner,
    pub cat_spawner: cat_spawner::CatSpawner,
    pub village_siege: village_siege::VillageSiege,
    /// Active raids in this world.
    pub raids: std::sync::Mutex<raid::Raids>,
    raid_snapshot_gate: std::sync::Mutex<()>,
    raid_events: crossbeam::queue::SegQueue<raid::RaidEvent>,
    loaded_raid_members: crossbeam::queue::SegQueue<Weak<dyn EntityBase>>,
    /// Serializes `World::tick`'s `std::mem::take` window against `save_dimension_data` snapshots,
    /// `activate_entity_chunk` raider restoration, and active raid chunk retention.
    pub(crate) raids_tick_lock: std::sync::Mutex<()>,
    /// Serializes `save_dimension_data` snapshot capture and disk replacement so concurrent saves
    /// cannot rename an older snapshot over a newer one.
    dimension_data_save_lock: tokio::sync::Mutex<()>,
    /// End Dragon fight manager (only present in `THE_END` dimension).
    pub dragon_fight: Option<std::sync::Mutex<dragon_fight::DragonFight>>,
    pub spawn_state: ArcSwap<SpawnState>,
    natural_spawn_chunk_cache: std::sync::Mutex<NaturalSpawnChunkCache>,
    pub active_chunks: RwLock<Arc<FxHashSet<Vector2<i32>>>>,
    active_loaded_chunks_cache: std::sync::Mutex<ActiveLoadedChunksCache>,
    pub(crate) navigation_change_sequence: std::sync::atomic::AtomicU64,
    /// Spatial bounds `[mid_x, mid_y, mid_z, radius_sq]` for mobs with an active path.
    navigating_mobs_map: DashMap<i32, NavMobEntry, FxBuildHasher>,
    navigating_mobs_dirty: std::sync::atomic::AtomicBool,
    navigating_mobs_snapshot: ArcSwap<Vec<NavMobSnapshotEntry>>,
    /// Live entities that implement game-event listeners (e.g., Wardens, Allays).
    game_event_listener_ids: dashmap::DashSet<i32, FxBuildHasher>,
    pub(super) has_game_event_listeners: std::sync::atomic::AtomicBool,
    /// Keep checking saved snapshots after the last live listener unloads.
    /// The live count alone cannot detect a sensor waiting for promotion.
    pub(super) has_seen_block_game_event_listener: std::sync::atomic::AtomicBool,
    /// Number of live entities in this world that may return `is_collidable(..) == true`
    /// (boats, shulkers, happy ghasts, cushions). When 0, entity collision queries skip the index.
    pub(crate) collidable_entity_count: std::sync::atomic::AtomicUsize,
    /// Per-`EntityType::id` counts of live entities in this world so target/avoid/pickup queries
    /// can skip spatial scans when the queried type is absent.
    entity_type_counts: Box<[std::sync::atomic::AtomicUsize]>,
    /// Lock-free snapshot of non-simulated players' watched sections and bedrock presence
    /// active during parallel tick phases so workers never contend on `AtomicCell<Cylindrical>`.
    watched_sections_active: std::sync::atomic::AtomicBool,
    watched_sections_snapshot: ArcSwap<(
        Vec<pumpkin_world::cylindrical_chunk_iterator::Cylindrical>,
        bool,
    )>,
    pub(crate) block_change_gen: std::sync::atomic::AtomicU64,
    /// Per-3D-section striped block-change counters so underground or distant block updates
    /// do not wake resting items, XP orbs, or sleeping entities in unaffected Y sections.
    section_block_change_gens: Box<[std::sync::atomic::AtomicU64; 4096]>,
    pub(crate) sleep_tick: std::sync::atomic::AtomicU64,
    pub(crate) entity_wake_gen: std::sync::atomic::AtomicU64,
    /// Indices into the current `entities` snapshot for sleeping entities woken via `wake_from_sleep`.
    pub(crate) woken_sleep_indices: std::sync::Mutex<Vec<u32>>,
    pub(crate) active_chunks_gen: std::sync::atomic::AtomicU64,
    sleeping_scheduler: std::sync::Mutex<sleeping_entities::SleepingEntityScheduler>,
    /// Entities spawned by ticking entities, with their sequential order.
    tick_spawns: std::sync::Mutex<Vec<(u64, i32)>>,
    active_chunk_tracker: std::sync::Mutex<ActiveChunkTracker>,
    pending_forced_entity_chunks: std::sync::Mutex<FxHashSet<Vector2<i32>>>,
    pending_raid_entity_chunks: std::sync::Mutex<FxHashSet<Vector2<i32>>>,
    pub forced_chunks: std::sync::Mutex<FxHashSet<Vector2<i32>>>,
    forced_chunks_dirty: std::sync::atomic::AtomicBool,
    /// Temporary ticking leases, separate from persistent `/forceload` chunks.
    pub(crate) game_test_forced_chunks: std::sync::Mutex<FxHashMap<Vector2<i32>, usize>>,
    /// Block entities indexed by chunk, so ticking only visits the currently
    /// active chunks instead of scanning every loaded block entity each tick.
    pub block_entities:
        DashMap<Vector2<i32>, FxHashMap<BlockPos, Arc<dyn BlockEntity>>, FxBuildHasher>,
    /// Subset of `block_entities` whose `may_tick()` is true, avoiding per-tick scans over
    /// non-ticking `ContentBlockEntity` instances placed by mods.
    pub(crate) tickable_block_entities:
        DashMap<Vector2<i32>, FxHashMap<BlockPos, Arc<dyn BlockEntity>>, FxBuildHasher>,
    /// Bumped whenever `tickable_block_entities` is mutated.
    tickable_be_gen: std::sync::atomic::AtomicU64,
    /// Cached active-chunk tickable block entities `(active_chunks_gen, tickable_be_gen, list, has_moving_block)`.
    active_tickable_be_cache: std::sync::Mutex<ActiveTickableBeCache>,
    /// Moving blocks, for their tick order and collisions.
    pub(crate) moving_blocks: redstone::moving_blocks::MovingBlocks,
    /// Only loaded block entities that have a real native world listener.
    block_game_event_listeners:
        DashMap<Vector2<i32>, FxHashMap<BlockPos, Arc<dyn BlockEntity>>, FxBuildHasher>,
    block_game_event_listener_count: std::sync::atomic::AtomicUsize,
    pending_block_entity_migrations: crossbeam::queue::SegQueue<Vector2<i32>>,
    pending_portal_teleports: crossbeam::queue::SegQueue<PendingPortalTeleport>,
    pending_mounts: crossbeam::queue::SegQueue<PendingMount>,
    wet_vein_retries: crossbeam::queue::SegQueue<ChunkPos>,
    /// Persistent custom data for the world (matching Bukkit's `PersistentDataHolder`)
    pub custom_data: std::sync::Mutex<NbtCompound>,
    /// Persistent custom data for block entities at specific positions
    pub custom_block_entity_data: DashMap<BlockPos, NbtCompound, FxBuildHasher>,
    native_block_entity_identities:
        DashMap<BlockPos, native_block_entity::LiveIdentity, FxBuildHasher>,
    pub(crate) encoded_chunk_cache:
        DashMap<Vector2<i32>, crate::net::chunk_sender::EncodedChunk, FxBuildHasher>,
    pub(crate) encoded_chunk_cache_dirty: std::sync::atomic::AtomicBool,
    entities_removed_since_trim: std::sync::atomic::AtomicUsize,
    /// Entity tracker responsible for tracking entity visibility and sending delta/status packets to watchers.
    pub entity_tracker: entity_tracker::EntityTracker,
    /// Per-world count of live mobs whose `cached_job_site` points at each `GlobalPos`.
    /// Enables O(1) early-out in `PoiCompetitorScan` when no other villager shares the site.
    pub(crate) job_site_claimants:
        DashMap<crate::entity::ai::brain::memory::GlobalPos, u32, FxBuildHasher>,
}

#[derive(Clone, Copy)]
pub(crate) enum BlockBreakingProgress {
    Start { stage: i32, speed: f32 },
    Update { stage: i32, speed: Option<f32> },
    Stop,
}

impl PartialEq for World {
    fn eq(&self, other: &Self) -> bool {
        self.uuid == other.uuid
    }
}

impl Eq for World {}

/// Runs after an entity joins a world, spawned or loaded with its chunk.
pub type EntityAddedHook = fn(&World, &Arc<dyn EntityBase>);

static ENTITY_ADDED: std::sync::OnceLock<EntityAddedHook> = std::sync::OnceLock::new();

type BlockCollisionResult = (Vec<BoundingBox>, Vec<(usize, BlockPos)>);

/// Optional native collision override for an entity moving through a custom state.
pub type EntityCollisionShape =
    fn(&World, BlockPos, BlockStateId, &dyn EntityBase) -> Option<Vec<BoundingBox>>;
static ENTITY_COLLISION_SHAPE: std::sync::OnceLock<EntityCollisionShape> =
    std::sync::OnceLock::new();

pub fn install_entity_collision_shape(hook: EntityCollisionShape) -> bool {
    ENTITY_COLLISION_SHAPE.set(hook).is_ok()
}

/// Plan a replacement for an unpublished item. Returning None keeps the drop.
pub type ItemSpawnReplacement = fn(&ItemEntity) -> Option<Arc<dyn EntityBase>>;
static ITEM_SPAWN_REPLACEMENT: std::sync::OnceLock<ItemSpawnReplacement> =
    std::sync::OnceLock::new();

pub fn install_item_spawn_replacement(hook: ItemSpawnReplacement) -> bool {
    ITEM_SPAWN_REPLACEMENT.set(hook).is_ok()
}

/// A marked entity record is not live while its external transaction owns it.
pub const DURABLE_ENTITY_MARKER: &str = "PumpkinPendingPublication";

/// A host-created passive native marker containing exactly one named owned payload.
pub const DURABLE_OWNED_MARKER_KEY: &str = "PumpkinOwnedMarkerPublicationKey";

/// Tests whether a fresh, bounded passive native marker is eligible for replay.
///
/// The Host authenticates the namespace and constructs the entire native record
/// containing named saved geometry; never treat supplied generic entity NBT as
/// an output.
#[must_use]
pub fn is_durable_owned_marker_record(record: &NbtCompound) -> bool {
    let Some(key) = record.get_string(DURABLE_OWNED_MARKER_KEY) else {
        return false;
    };
    let Some((namespace, path)) = key.split_once(':') else {
        return false;
    };
    if record.get_string("id") != Some("minecraft:marker")
        || record.get_bool(DURABLE_ENTITY_MARKER) != Some(true)
        || record.get("Passengers").is_some()
        || key.len() > 64
        || namespace.is_empty()
        || path.is_empty()
        || !namespace.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-' | b'.')
        })
        || !path.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-' | b'.' | b'/')
        })
    {
        return false;
    }
    record.get_compound("data").is_some_and(|data| {
        data.child_tags.len() == 1
            && data.get_compound(key).is_some_and(|payload| {
                pumpkin_nbt::Nbt::from(payload.clone())
                    .write_canonical()
                    .len()
                    <= 64 * 1024
            })
    })
}

// Ordinary airborne drops and Armor Stands resume their real saved motion.
// Keep the historical settled-drop reconnect treatment, and do not broaden
// this to other native types, riders or a malformed saved velocity.
fn resumes_ordinary_airborne_motion(
    record: &NbtCompound,
    entity_type: &EntityType,
    on_ground: bool,
    has_vehicle: bool,
) -> bool {
    !on_ground
        && !has_vehicle
        && (entity_type == &EntityType::ARMOR_STAND || entity_type == &EntityType::ITEM)
        && record.get_bool("OnGround") == Some(false)
        && record.get("Passengers").is_none()
        && record.get_list("Motion").is_some_and(|motion| {
            motion.len() == 3
                && motion.iter().all(|value| {
                    matches!(value, NbtTag::Double(speed) if speed.is_finite() && speed.abs() <= crate::entity::MAX_LOADED_MOTION)
                })
        })
}

/// Only lease-controlled native types with exact reloadable motion are admitted.
#[must_use]
pub fn is_durable_controlled_projectile(record: &NbtCompound) -> bool {
    matches!(
        record.get_string("id"),
        Some("minecraft:arrow" | "minecraft:snowball" | "minecraft:fireball")
    ) && record.get_bool("PumpkinControlledProjectile") == Some(true)
        && record.get_bool("NoGravity") == Some(true)
        && record.get("Passengers").is_none()
        && record.get_list("Motion").is_some_and(|motion| {
            motion.len() == 3
                && motion.iter().all(|value| {
                    matches!(value, NbtTag::Double(speed) if speed.abs() <= crate::entity::MAX_LOADED_MOTION)
                })
        })
}
/// Native projectile types that can be launched from their default factory
/// and reloaded without a live target or player attachment.
#[must_use]
pub fn journaled_projectile_type(id: &str) -> Option<&'static EntityType> {
    let name = id.strip_prefix("minecraft:")?;
    match name {
        "arrow" | "spectral_arrow" | "trident" | "snowball" | "egg" | "ender_pearl"
        | "experience_bottle" | "llama_spit" | "fireball" | "small_fireball"
        | "dragon_fireball" | "wither_skull" | "wind_charge" | "breeze_wind_charge"
        | "firework_rocket" => EntityType::from_name(name).filter(|ty| ty.saveable),
        _ => None,
    }
}

#[must_use]
pub fn is_durable_native_projectile(record: &NbtCompound) -> bool {
    record.get_string("id").and_then(journaled_projectile_type).is_some()
        && record.get_bool("PumpkinControlledProjectile") != Some(true)
        && record.get("PumpkinControlledLaunchBatch").is_none()
        && record.get("PumpkinControlledLaunchOrder").is_none()
        && record.get("Passengers").is_none()
        && record.get_uuid("Owner").is_some_and(|owner| !owner.is_nil())
        && record.get_list("Motion").is_some_and(|motion| {
            motion.len() == 3
                && motion.iter().all(|value| {
                    matches!(value, NbtTag::Double(speed) if speed.abs() <= crate::entity::MAX_LOADED_MOTION)
                })
        })
}

type DurableEntityPending = fn(&World, Uuid) -> bool;
static DURABLE_ENTITY_PENDING: std::sync::OnceLock<DurableEntityPending> =
    std::sync::OnceLock::new();

pub fn install_durable_entity_pending_hook(hook: DurableEntityPending) -> bool {
    DURABLE_ENTITY_PENDING.set(hook).is_ok()
}

/// Embedders can reserve a custom state for journal-only transitions.
/// The predicate must be pure: it runs under the chunk section lock.
type ProtectedCell = fn(BlockStateId) -> bool;
type ProtectedBreak = fn(&World, BlockPos, BlockStateId) -> bool;
static PROTECTED_CELL: std::sync::OnceLock<(ProtectedCell, ProtectedBreak)> =
    std::sync::OnceLock::new();

pub fn install_protected_cell_hook(protected: ProtectedCell, break_cell: ProtectedBreak) -> bool {
    PROTECTED_CELL.set((protected, break_cell)).is_ok()
}

/// A registered owner may settle a completed mining attempt outside the
/// world mutation gate, including a denial made by its own permission hook.
pub struct PlayerBreakRequest<'a> {
    pub world: &'a World,
    pub player: &'a Player,
    pub position: BlockPos,
    pub state: BlockStateId,
    pub allowed: bool,
    pub drop: bool,
}

impl PlayerBreakRequest<'_> {
    /// Roll the real clicked shell inside an already authorized mining decision,
    /// never a synthetic tool or an arbitrary position. XP and interception
    /// need native post-commit handling and are outside this ground-only path.
    #[must_use]
    pub fn collect_ordinary_ground_loot(&self, tool: &ItemStack) -> Option<Vec<ItemStack>> {
        let world = self.player.world();
        if !self.allowed
            || !std::ptr::eq(self.world, world.as_ref())
            || self.state.is_vanilla()
            || world.get_block_state_id_if_loaded(&self.position) != Some(self.state)
            || self.state.to_block().experience.is_some()
            || crate::block::player_mined_loot_hook(tool).is_some()
            || crate::entity::player::mining_overflow::captures_mined_drops(tool)
        {
            return None;
        }
        let held = self.player.inventory().held_item();
        if held.uid != tool.uid
            || held.item.id != tool.item.id
            || held.item_count != tool.item_count
            || !held.are_items_and_components_equal(tool)
        {
            return None;
        }
        if !self.drop || !world.level_info.load().game_rules.block_drops {
            return Some(Vec::new());
        }
        let params = loot::LootContextParameters {
            world: Some(&world),
            tool: (!tool.is_empty()).then(|| tool.clone()),
            block_state: Some(self.state.to_state()),
            position: Some(self.position.to_f64()),
            killed_by_player: Some(true),
            ..Default::default()
        };
        Some(crate::block::collect_loot(
            &world,
            self.state.to_block(),
            &self.position,
            &params,
        ))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlayerBreakOutcome {
    Pass,
    Broken,
    Denied,
}

type PlayerBreakHook = fn(&PlayerBreakRequest<'_>) -> PlayerBreakOutcome;
type PlayerBreakFilter = fn(BlockStateId) -> bool;
static PLAYER_BREAK_HOOK: std::sync::OnceLock<(PlayerBreakFilter, PlayerBreakHook)> =
    std::sync::OnceLock::new();

pub fn install_player_break_hook(filter: PlayerBreakFilter, hook: PlayerBreakHook) -> bool {
    PLAYER_BREAK_HOOK.set((filter, hook)).is_ok()
}

/// An opt-in custom block destruction decision. Unlike protected cells, this
/// does not reserve ordinary state writes or placement for journal operations.
pub struct NonPlayerBreakRequest<'a> {
    pub world: &'a Arc<World>,
    pub position: BlockPos,
    pub state: BlockStateId,
    pub drop_items: bool,
    pub explosion: bool,
    pub loot: loot::LootContextParameters<'a>,
}

impl NonPlayerBreakRequest<'_> {
    /// Roll native loot for an exact loaded member of the same structure,
    /// using the original destruction context, without spawning anything.
    #[must_use]
    pub fn collect_drops_at(
        &self,
        pos: BlockPos,
        expected: BlockStateId,
    ) -> Option<Vec<ItemStack>> {
        if self.world.get_block_state_id_if_loaded(&pos) != Some(expected) {
            return None;
        }
        if !self.drop_items {
            return Some(Vec::new());
        }
        let params = loot::LootContextParameters {
            block_state: Some(BlockState::from_id(expected)),
            position: Some(if self.explosion {
                pos.to_centered_f64()
            } else {
                pos.to_f64()
            }),
            ..self.loot.clone()
        };
        Some(crate::block::collect_loot(
            self.world,
            Block::from_state_id(expected),
            &pos,
            &params,
        ))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NonPlayerBreakOutcome {
    Pass,
    Broken,
    Denied,
}

type NonPlayerBreakHook = fn(&NonPlayerBreakRequest<'_>) -> NonPlayerBreakOutcome;
static NON_PLAYER_BREAK_HOOK: std::sync::OnceLock<(PlayerBreakFilter, NonPlayerBreakHook)> =
    std::sync::OnceLock::new();

pub fn install_non_player_break_hook(filter: PlayerBreakFilter, hook: NonPlayerBreakHook) -> bool {
    NON_PLAYER_BREAK_HOOK.set((filter, hook)).is_ok()
}

pub fn has_non_player_break_hook(state: BlockStateId) -> bool {
    !state.is_vanilla()
        && NON_PLAYER_BREAK_HOOK
            .get()
            .is_some_and(|(filter, _)| filter(state))
}

fn dispatch_non_player_break(request: &NonPlayerBreakRequest<'_>) -> NonPlayerBreakOutcome {
    NON_PLAYER_BREAK_HOOK
        .get()
        .map_or(NonPlayerBreakOutcome::Pass, |(_, hook)| hook(request))
}

type ProtectedBreakWithContext =
    fn(&World, BlockPos, BlockStateId, Option<&Arc<Player>>, bool) -> bool;
static PROTECTED_BREAK_CONTEXT: std::sync::OnceLock<ProtectedBreakWithContext> =
    std::sync::OnceLock::new();

/// Install protection for break handlers that need the caller and native drop policy.
pub fn install_protected_break_context(hook: ProtectedBreakWithContext) -> bool {
    PROTECTED_BREAK_CONTEXT.set(hook).is_ok()
}

fn dispatch_protected_break(
    world: &Arc<World>,
    pos: BlockPos,
    state: BlockStateId,
    player: Option<&Arc<Player>>,
    drop_items: bool,
) -> bool {
    PROTECTED_BREAK_CONTEXT.get().map_or_else(
        || {
            PROTECTED_CELL
                .get()
                .is_some_and(|(_, callback)| callback(world, pos, state))
        },
        |callback| callback(world, pos, state, player, drop_items),
    )
}

pub fn is_protected_cell(state: BlockStateId) -> bool {
    PROTECTED_CELL
        .get()
        .is_some_and(|(protected, _)| protected(state))
}

fn ordinary_cell_write_allowed(before: BlockStateId, after: BlockStateId) -> bool {
    before == after || (!is_protected_cell(before) && !is_protected_cell(after))
}

/// Set the hook the embedder runs for every entity that joins a world. Only the first call
/// installs it.
pub fn install_entity_added_hook(hook: EntityAddedHook) -> bool {
    ENTITY_ADDED.set(hook).is_ok()
}

/// Creates an embedder-defined entity from its structure template tag. The tag already
/// contains the world-space position and rotation. Return None to use the normal loader.
pub type StructureEntityLoader = fn(&Arc<World>, &NbtCompound) -> Option<Arc<dyn EntityBase>>;

static STRUCTURE_ENTITY_LOADER: std::sync::OnceLock<StructureEntityLoader> =
    std::sync::OnceLock::new();

/// Installs the structure entity loader before worlds are opened. Only the first call succeeds.
pub fn install_structure_entity_loader(loader: StructureEntityLoader) -> bool {
    STRUCTURE_ENTITY_LOADER.set(loader).is_ok()
}

pub(crate) enum BlockEntityLookup {
    Unloaded,
    Loaded(Option<Arc<dyn BlockEntity>>),
}

impl World {
    /// Java-compatible gameplay random stream, seeded once per world.
    pub fn next_gameplay_int(&self, bound: i32) -> Option<i32> {
        (bound > 0).then(|| {
            self.gameplay_random
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .next_bounded_i32(bound)
        })
    }

    pub fn next_gameplay_double(&self) -> f64 {
        self.gameplay_random
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .next_f64()
    }

    /// Draw a standard normal value from the same world gameplay random stream.
    pub fn next_gameplay_gaussian(&self) -> f64 {
        self.gameplay_random
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .next_gaussian()
    }

    pub fn next_gameplay_float(&self) -> f32 {
        self.gameplay_random
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .next_f32()
    }

    const TAB_LIST_ADD_FLAGS: u8 = PlayerInfoFlags::ADD_PLAYER.bits()
        | PlayerInfoFlags::UPDATE_LISTED.bits()
        | PlayerInfoFlags::UPDATE_GAME_MODE.bits()
        | PlayerInfoFlags::UPDATE_LATENCY.bits()
        | PlayerInfoFlags::UPDATE_DISPLAY_NAME.bits()
        | PlayerInfoFlags::UPDATE_LIST_PRIORITY.bits()
        | PlayerInfoFlags::UPDATE_HAT.bits();

    #[must_use]
    pub fn is_flat(&self) -> bool {
        // Vanilla ServerLevel.isFlat uses the Overworld generator for every dimension.
        let overworld_id = Dimension::OVERWORLD.minecraft_name;
        if let Some(server) = self.server.upgrade()
            && let Some(overworld) = server
                .worlds
                .load()
                .iter()
                .find(|world| world.dimension.minecraft_name == overworld_id)
        {
            return matches!(
                overworld.level.world_gen().as_ref(),
                WorldGenerator::Flat(_)
            );
        }
        if self.dimension.minecraft_name == overworld_id {
            return matches!(self.level.world_gen().as_ref(), WorldGenerator::Flat(_));
        }
        self.level_info
            .load()
            .world_gen_settings
            .dimensions
            .get(overworld_id)
            .is_some_and(|dimension| dimension.generator.generator_type == "minecraft:flat")
    }

    pub async fn get_block_state_id_async(&self, position: &BlockPos) -> BlockStateId {
        if !self.is_in_build_limit(*position) {
            return Block::AIR.default_state.id;
        }

        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.level
            .get_or_fetch_chunk(chunk_coordinate, |chunk| {
                chunk
                    .section
                    .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
                    .unwrap_or(Block::AIR.default_state.id)
            })
            .await
    }

    pub async fn get_block_state_async(&self, position: &BlockPos) -> &'static BlockState {
        let id = self.get_block_state_id_async(position).await;
        BlockState::from_id(id)
    }

    pub async fn get_heightmap_height_async(
        &self,
        height_map: ChunkHeightmapType,
        x: i32,
        z: i32,
    ) -> i32 {
        let chunk_pos = Vector2::new(x >> 4, z >> 4);
        self.level
            .get_or_fetch_chunk(chunk_pos, |chunk| {
                chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(height_map, x, z, self.min_y)
            })
            .await
    }

    #[must_use]
    pub fn load(
        level: Arc<Level>,
        level_info: Arc<ArcSwap<LevelData>>,
        dimension: Dimension,
        block_registry: Arc<BlockRegistry>,
        server: Weak<Server>,
    ) -> Arc<Self> {
        let world =
            Self::load_before_activation(level, level_info, dimension, block_registry, server);
        world.activate_saved_force_tickets();
        world
    }

    fn scoreboard_for_world(
        level: &Level,
        server: &Weak<Server>,
    ) -> Arc<std::sync::Mutex<Scoreboard>> {
        server
            .upgrade()
            .filter(|server| level.level_folder.root_folder == server.basic_config.get_world_path())
            .map_or_else(
                || Arc::new(std::sync::Mutex::new(Scoreboard::default())),
                |server| server.scoreboard.clone(),
            )
    }

    fn level_time_from_save(data: &LevelData, dimension: &Dimension) -> LevelTime {
        let day_time = if dimension.minecraft_name == Dimension::OVERWORLD.minecraft_name {
            data.day_time
        } else {
            0
        };
        let mut time = LevelTime::new();
        time.load_from(day_time, data.game_time);
        time
    }

    fn read_custom_data(level: &Level) -> NbtCompound {
        let custom_data_path = level
            .level_folder
            .root_folder
            .join("pumpkin_custom_data.nbt");
        if let Ok(bytes) = std::fs::read(&custom_data_path)
            && let Ok(nbt) = pumpkin_nbt::Nbt::read_unnamed(
                &mut pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut std::io::Cursor::new(
                    bytes,
                )),
            )
        {
            nbt.root_tag
        } else {
            NbtCompound::new()
        }
    }

    /// Construct the world without activating persisted force-load tickets.
    /// Startup recovery must finish before any saved chunk can become live.
    #[expect(clippy::too_many_lines, reason = "world struct field initialization")]
    pub(crate) fn load_before_activation(
        level: Arc<Level>,
        level_info: Arc<ArcSwap<LevelData>>,
        dimension: Dimension,
        block_registry: Arc<BlockRegistry>,
        server: Weak<Server>,
    ) -> Arc<Self> {
        let generation_settings = level.noise_settings;
        let sea_level = level.sea_level;

        // POI regions are loaded from disk when queried.
        let portal_poi = portal::PortalPoiStorage::new(level.level_folder.poi_folder.clone());
        let poi_chunk_receiver = level.chunk_listener.add_global_chunk_listener();
        let dragon_fight = dragon_fight::DragonFight::for_dimension(&level, &dimension);

        let custom_data = Self::read_custom_data(&level);

        if let Some(server_arc) = server.upgrade() {
            let _ = level.rt_handle.set(server_arc.runtime.clone());
        }

        let forced_chunks: FxHashSet<_> =
            pumpkin_world::world_info::data_files::read_forced_chunks(
                &level.level_folder.dim_folder,
            )
            .into_iter()
            .collect();
        let scoreboard = Self::scoreboard_for_world(&level, &server);
        let scoreboard_has_teams = scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .has_teams_flag();
        let level_time = Self::level_time_from_save(&level_info.load(), &dimension);
        let world = Arc::new(Self {
            raids: std::sync::Mutex::new(raid::Raids::read(&level.level_folder.dim_folder)),
            large_explosions: explosion::ExplosionQueue::open(&level.level_folder.dim_folder),
            uuid: Uuid::new_v4(),
            gameplay_random: std::sync::Mutex::new(LegacyRand::from_seed(level.seed.0)),
            level,
            level_info,
            metadata_save: Arc::default(),
            players_in_credits: ArcSwap::new(Arc::new(Vec::new())),
            handling_tick: std::sync::atomic::AtomicBool::new(false),
            pending_block_ticks_this_tick: DashSet::new(),
            raids_tick_lock: std::sync::Mutex::new(()),
            dimension_data_save_lock: tokio::sync::Mutex::new(()),
            players: ArcSwap::new(Arc::new(Vec::new())),
            entities: EntityStore::new(),
            block_checkpoint_gate: RwLock::new(()),
            block_entity_tick_gate: std::sync::Mutex::new(()),
            multipart_entities: DashMap::with_hasher_and_shard_amount(FxBuildHasher, 4),
            has_multipart_entities: std::sync::atomic::AtomicBool::new(false),
            entity_index: Arc::default(),
            island_schedule: std::sync::Mutex::default(),
            scoreboard,
            scoreboard_has_teams,
            worldborder: std::sync::Mutex::new(Worldborder::new(
                0.0,
                0.0,
                5.999_996_8E7,
                0,
                5,
                300,
            )),
            level_time: std::sync::Mutex::new(level_time),
            dimension,
            weather: std::sync::Mutex::new(Weather::new()),
            sleep_status: std::sync::Mutex::new(sleep_status::SleepStatus::default()),
            block_registry,
            sea_level,
            min_y: i32::from(generation_settings.shape.min_y),
            synced_block_event_queue: std::sync::Mutex::new(RingSet::default()),
            unsent_block_changes: UnsentBlockChanges::new(),
            native_light_changes: std::sync::Mutex::new(FxHashSet::default()),
            portal_poi: PoiLock::new(portal_poi),
            tick_snapshot_active: std::sync::atomic::AtomicBool::new(false),
            tick_world_age_snapshot: std::sync::atomic::AtomicI64::new(0),
            tick_time_of_day_snapshot: std::sync::atomic::AtomicI64::new(0),
            tick_has_raids_snapshot: std::sync::atomic::AtomicBool::new(false),
            poi_chunk_receiver: std::sync::Mutex::new(poi_chunk_receiver),
            wandering_trader_spawner: wandering_trader_spawner::WanderingTraderSpawner::default(),
            patrol_spawner: patrol_spawner::PatrolSpawner::default(),
            phantom_spawner: phantom_spawner::PhantomSpawner::default(),
            cat_spawner: cat_spawner::CatSpawner::default(),
            village_siege: village_siege::VillageSiege::default(),
            raid_snapshot_gate: std::sync::Mutex::default(),
            raid_events: crossbeam::queue::SegQueue::new(),
            loaded_raid_members: crossbeam::queue::SegQueue::new(),
            dragon_fight,
            spawn_state: ArcSwap::new(Arc::new(SpawnState::empty())),
            natural_spawn_chunk_cache: std::sync::Mutex::new(NaturalSpawnChunkCache::default()),
            active_chunks: RwLock::new(Arc::default()),
            active_loaded_chunks_cache: std::sync::Mutex::new(ActiveLoadedChunksCache {
                active_chunks_gen: u64::MAX,
                loaded_chunks_gen: u64::MAX,
                pos_to_idx: FxHashMap::default(),
                loaded_vec: Vec::new(),
                chunks_set: FxHashSet::default(),
                chunks_dirty: false,
                loaded_dirty: false,
                chunks: Arc::default(),
                loaded: Arc::from([]),
            }),
            navigation_change_sequence: std::sync::atomic::AtomicU64::new(0),
            navigating_mobs_map: DashMap::with_hasher(FxBuildHasher),
            navigating_mobs_dirty: std::sync::atomic::AtomicBool::new(false),
            navigating_mobs_snapshot: ArcSwap::from_pointee(Vec::new()),
            game_event_listener_ids: dashmap::DashSet::with_hasher(FxBuildHasher),
            has_game_event_listeners: std::sync::atomic::AtomicBool::new(false),
            has_seen_block_game_event_listener: std::sync::atomic::AtomicBool::new(false),
            collidable_entity_count: std::sync::atomic::AtomicUsize::new(0),
            entity_type_counts: (0..256)
                .map(|_| std::sync::atomic::AtomicUsize::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            watched_sections_active: std::sync::atomic::AtomicBool::new(false),
            watched_sections_snapshot: ArcSwap::from_pointee((Vec::new(), false)),
            block_change_gen: std::sync::atomic::AtomicU64::new(0),
            section_block_change_gens: Box::new(std::array::from_fn(|_| {
                std::sync::atomic::AtomicU64::new(0)
            })),
            sleep_tick: std::sync::atomic::AtomicU64::new(0),
            entity_wake_gen: std::sync::atomic::AtomicU64::new(0),
            woken_sleep_indices: std::sync::Mutex::new(Vec::new()),
            active_chunks_gen: std::sync::atomic::AtomicU64::new(0),
            sleeping_scheduler: std::sync::Mutex::new(
                sleeping_entities::SleepingEntityScheduler::new(),
            ),
            tick_spawns: std::sync::Mutex::new(Vec::new()),
            active_chunk_tracker: std::sync::Mutex::new(ActiveChunkTracker::default()),
            pending_forced_entity_chunks: std::sync::Mutex::new(FxHashSet::default()),
            pending_raid_entity_chunks: std::sync::Mutex::new(FxHashSet::default()),
            forced_chunks: std::sync::Mutex::new(forced_chunks),
            forced_chunks_dirty: std::sync::atomic::AtomicBool::new(true),
            game_test_forced_chunks: std::sync::Mutex::new(FxHashMap::default()),
            server,
            plugin_event_flags: std::sync::OnceLock::new(),
            block_entities: DashMap::with_hasher(FxBuildHasher),
            tickable_block_entities: DashMap::with_hasher(FxBuildHasher),
            tickable_be_gen: std::sync::atomic::AtomicU64::new(0),
            active_tickable_be_cache: std::sync::Mutex::new((
                u64::MAX,
                u64::MAX,
                Arc::from(Vec::new()),
                false,
            )),
            moving_blocks: redstone::moving_blocks::MovingBlocks::default(),
            block_game_event_listeners: DashMap::with_hasher(FxBuildHasher),
            block_game_event_listener_count: std::sync::atomic::AtomicUsize::new(0),
            pending_block_entity_migrations: crossbeam::queue::SegQueue::new(),
            pending_portal_teleports: crossbeam::queue::SegQueue::new(),
            pending_mounts: crossbeam::queue::SegQueue::new(),
            wet_vein_retries: crossbeam::queue::SegQueue::new(),
            custom_data: std::sync::Mutex::new(custom_data),
            custom_block_entity_data: DashMap::with_hasher(FxBuildHasher),
            native_block_entity_identities: DashMap::with_hasher(FxBuildHasher),
            encoded_chunk_cache: DashMap::with_hasher(FxBuildHasher),
            encoded_chunk_cache_dirty: std::sync::atomic::AtomicBool::new(false),
            entities_removed_since_trim: std::sync::atomic::AtomicUsize::new(0),
            entity_tracker: entity_tracker::EntityTracker::new(),
            job_site_claimants: DashMap::with_hasher_and_shard_amount(FxBuildHasher, 4),
        });
        let weak = Arc::downgrade(&world);
        world.level.before_chunk_unload(move |chunk| {
            if let Some(world) = weak.upgrade() {
                world.snapshot_block_entities_inner(chunk, true);
            }
        });
        world
    }

    /// Retain a full chunk until the returned ticket is dropped.
    pub fn chunk_load_ticket(
        self: &Arc<Self>,
        pos: Vector2<i32>,
        ticking: bool,
    ) -> ChunkLoadTicket {
        if ticking {
            self.acquire_ticking_chunk(pos);
        } else {
            let mut loading = self
                .level
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loading.add_ticket(
                pos,
                pumpkin_world::chunk_system::ChunkLoading::FULL_CHUNK_LEVEL,
            );
            loading.send_change();
        }
        ChunkLoadTicket {
            world: self.clone(),
            pos,
            ticking,
        }
    }

    #[inline]
    pub(crate) fn mark_forced_chunks_dirty(&self) {
        self.forced_chunks_dirty.store(true, Ordering::Release);
    }

    pub(crate) fn acquire_ticking_chunk(&self, pos: Vector2<i32>) {
        let mut leases = self
            .game_test_forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = leases.entry(pos).or_default();
        if *count == 0 {
            let mut loading = self
                .level
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loading.add_force_ticket(pos);
            loading.send_change();
            self.mark_forced_chunks_dirty();
        }
        *count += 1;
    }

    pub(crate) fn release_ticking_chunk(&self, pos: Vector2<i32>) {
        let mut leases = self
            .game_test_forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(count) = leases.get_mut(&pos) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            leases.remove(&pos);
            let mut loading = self
                .level
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loading.remove_force_ticket(pos);
            loading.send_change();
            self.mark_forced_chunks_dirty();
        }
    }

    pub(crate) fn activate_saved_force_tickets(&self) {
        let forced_chunks = self
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut chunk_loading = self
            .level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &pos in forced_chunks.iter() {
            chunk_loading.add_force_ticket(pos);
        }
        chunk_loading.send_change();
    }

    fn finish_sculk_veins(self: &Arc<Self>, loaded: &FxHashSet<ChunkPos>) {
        if loaded.is_empty() && self.wet_vein_retries.is_empty() {
            return;
        }
        let Some(water) = self.block_registry.get_pumpkin_fluid(Fluid::WATER.id) else {
            return;
        };
        let mut owners = FxHashSet::default();
        // Drain before processing, so a competing writer costs at most one retry per tick.
        while let Some(owner) = self.wet_vein_retries.pop() {
            owners.insert(owner);
        }
        for pos in loaded {
            for x in pos.x - 1..=pos.x + 1 {
                for z in pos.y - 1..=pos.y + 1 {
                    owners.insert(ChunkPos::new(x, z));
                }
            }
        }
        for owner in owners {
            if let Some(chunk) = self.level.read_chunk_sync(&owner, Arc::clone) {
                self.finish_chunk_veins(&chunk, |pos| {
                    water.on_scheduled_tick(self, &Fluid::WATER, &pos);
                });
            }
        }
    }

    fn finish_chunk_veins(self: &Arc<Self>, chunk: &Arc<ChunkData>, tick_water: impl Fn(BlockPos)) {
        use pumpkin_world::generation::feature::features::sculk::vein::VeinRules;

        // Skip the common case without a reservation. The tick and /forceload
        // can both consume load notices, so only copy the queue under reservation.
        let data = || {
            chunk
                .custom_data()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if !data().child_tags.contains_key(VeinRules::PENDING_VEINS) {
            return;
        }
        let Some(_owner) = self.level.reserve_vein_owner(chunk) else {
            // Another flow may be using this owner as its outlet.
            self.wet_vein_retries.push(ChunkPos::new(chunk.x, chunk.z));
            return;
        };
        let (mut pending, mut ticked) = {
            let data = data();
            let Some(pending) = data.get_long_array(VeinRules::PENDING_VEINS) else {
                return;
            };
            (
                pending.to_vec(),
                data.get_long_array(Self::TICKED_VEINS)
                    .unwrap_or_default()
                    .as_chunks::<2>()
                    .0
                    .to_vec(),
            )
        };
        let previous_ticks = ticked.len();
        let mut completed = 0;
        for &packed in &pending {
            let pos = BlockPos::from_i64(packed);
            if pos.chunk_position() == ChunkPos::new(chunk.x, chunk.z)
                && self.is_in_build_limit(pos)
                && !self.finish_wet_vein(chunk, pos, &mut ticked, &tick_water)
            {
                // Later fluid ticks can change the faces this entry still needs to check.
                break;
            }
            ticked.retain(|&[mark, _]| mark != packed);
            completed += 1;
        }
        if completed != 0 || previous_ticks != ticked.len() {
            pending.drain(..completed);
            let mut data = data();
            for (key, positions) in [
                (VeinRules::PENDING_VEINS, pending),
                (Self::TICKED_VEINS, ticked.into_flattened()),
            ] {
                if positions.is_empty() {
                    data.child_tags.remove(key);
                } else {
                    data.put(key, NbtTag::LongArray(positions));
                }
            }
            chunk.mark_dirty(true);
        }
    }

    // Pairs of position and original face mask when a nested break left water.
    // Zero means no residual water to remove. Never persist registry ordinals.
    const TICKED_VEINS: &str = "pumpkin:sculk_vein_fluid_ticked";

    fn tick_vein_water(
        self: &Arc<Self>,
        pos: BlockPos,
        initial: BlockStateId,
        region: &[(ChunkPos, Arc<ChunkData>)],
        ticked: &mut Vec<[i64; 2]>,
        tick_water: &impl Fn(BlockPos),
    ) -> Option<i64> {
        use pumpkin_world::generation::feature::features::sculk::vein::VeinRules;
        if let Some(&[_, faces]) = ticked.iter().find(|mark| mark[0] == pos.as_long()) {
            return Some(faces);
        }
        // An outlet can be in a different chunk. Keep the loaded fluid search
        // area published until the callback has written its chosen outlets.
        let mut neighbors = Vec::new();
        for (key, chunk) in region {
            if *key != pos.chunk_position() {
                neighbors.push(self.level.reserve_vein_owner(chunk)?);
            }
        }
        tick_water(pos);
        let current = self.get_block_state_id_if_loaded(&pos);
        if current == Some(initial) {
            // Java ticks liquid blocks after their fluid. For sculk growth,
            // the neighbor shape pass schedules water without changing the block.
            if initial == Block::WATER.default_state.id {
                if let Some(handler) = self.block_registry.get_pumpkin_block(Block::WATER.id) {
                    handler.on_scheduled_tick(OnScheduledTickArgs {
                        world: self,
                        block: &Block::WATER,
                        position: &pos,
                    });
                }
            } else if initial.to_block_id() != Block::SCULK_VEIN.id {
                self.update_from_neighbor_shapes(initial, &pos);
            }
        }
        drop(neighbors);
        let faces = if initial.to_block_id() == Block::SCULK_VEIN.id
            && current == Some(Block::WATER.default_state.id)
        {
            BlockDirection::all()
                .into_iter()
                .filter(|&face| VeinRules::has_face(initial, face))
                .fold(0i64, |mask, face| mask | (1 << face.to_index()))
        } else {
            0
        };
        ticked.push([pos.as_long(), faces]);
        Some(faces)
    }

    fn loaded_vein_region(
        &self,
        owner: &Arc<ChunkData>,
        pos: BlockPos,
    ) -> Option<Vec<(ChunkPos, Arc<ChunkData>)>> {
        // The fluid search reaches slope_find_distance + 1. Include the
        // neighbors of its outlets for nested shape updates.
        let reach = i32::from(
            Fluid::WATER
                .flow_in(self.dimension.fast_lava)
                .slope_find_distance,
        ) + 2;
        let mut region = Vec::with_capacity(4);
        for x in (pos.0.x - reach) >> 4..=(pos.0.x + reach) >> 4 {
            for z in (pos.0.z - reach) >> 4..=(pos.0.z + reach) >> 4 {
                let key = ChunkPos::new(x, z);
                let chunk = self.level.read_chunk_sync(&key, Arc::clone)?;
                if key == pos.chunk_position() && !Arc::ptr_eq(&chunk, owner) {
                    return None;
                }
                region.push((key, chunk));
            }
        }
        Some(region)
    }

    fn finish_wet_vein(
        self: &Arc<Self>,
        owner: &Arc<ChunkData>,
        pos: BlockPos,
        ticked: &mut Vec<[i64; 2]>,
        tick_water: &impl Fn(BlockPos),
    ) -> bool {
        use pumpkin_world::generation::feature::features::sculk::vein::VeinRules;

        let Some(initial) = self.get_block_state_id_if_loaded(&pos) else {
            return false;
        };
        let source = Block::WATER.default_state.id;
        let wet = |state: BlockStateId| {
            state.to_block_id() == Block::SCULK_VEIN.id && state.is_waterlogged()
        };
        if !VeinRules::needs_water_tick(initial) {
            return true;
        }
        let Some(region) = self.loaded_vein_region(owner, pos) else {
            return false;
        };
        let still_loaded = || {
            region.iter().all(|(key, chunk)| {
                self.level
                    .read_chunk_sync(key, |current| Arc::ptr_eq(chunk, current))
                    == Some(true)
            })
        };
        let Some(residual) = self.tick_vein_water(pos, initial, &region, ticked, tick_water) else {
            self.wet_vein_retries.push(pos.chunk_position());
            return false;
        };
        if !still_loaded() {
            return false;
        }
        let Some(current) = self.get_block_state_id_if_loaded(&pos) else {
            return false;
        };
        // Nested flow can already have removed a subset of the original
        // faces. Never restore one, or replace a new block placed by a callback.
        let supported = |face: BlockDirection| {
            let support = pos.offset(face.to_offset());
            self.get_block_state_id_if_loaded(&support)
                .is_some_and(|id| VeinRules::supports_face(id.to_state(), face))
        };
        let updated = if current == source && residual != 0 {
            if BlockDirection::all()
                .into_iter()
                .any(|face| residual & (1 << face.to_index()) != 0 && supported(face))
            {
                return still_loaded();
            }
            BlockStateId::AIR
        } else if wet(current)
            && wet(initial)
            && BlockDirection::all().into_iter().all(|face| {
                !VeinRules::has_face(current, face) || VeinRules::has_face(initial, face)
            })
        {
            VeinRules::supported_state(current, supported)
        } else {
            return true;
        };
        if !still_loaded() {
            return false;
        }
        // This chunk may already be visible outside simulation distance.
        if updated != current
            && self
                .set_block_state_if(
                    &pos,
                    updated,
                    BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
                    |observed| observed == current,
                )
                .is_none()
        {
            self.wet_vein_retries.push(pos.chunk_position());
            return false;
        }
        if !still_loaded() {
            return false;
        }
        if updated != BlockStateId::AIR && self.get_block_state_id_if_loaded(&pos) == Some(updated)
        {
            let flow = Fluid::WATER.flow_in(self.dimension.fast_lava);
            self.schedule_fluid_tick(&Fluid::WATER, pos, flow.tick_delay, TickPriority::Normal);
        }
        true
    }
    #[expect(
        clippy::too_many_lines,
        reason = "active chunk tracking combines players and force tickets"
    )]
    pub fn update_active_chunks(self: &Arc<Self>) {
        let sim_dist = self.server.upgrade().map_or(16, |s| {
            s.advanced_config.networking.java.simulation_distance.get()
        }) as i32;
        let players = self.players.load();
        let dragon_arena_center = self.dragon_fight.as_ref().and_then(|fight| {
            fight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .active_arena_center()
        });
        let forced_len = self
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        let game_test_len = self
            .game_test_forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        let mut tracker = self
            .active_chunk_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let forced_changed = self.forced_chunks_dirty.swap(false, Ordering::AcqRel)
            || forced_len != tracker.last_forced_len
            || game_test_len != tracker.last_game_test_len
            || dragon_arena_center != tracker.dragon_arena_center;

        let mut newly_active = Vec::new();
        let mut migrations = Vec::new();
        let mut loaded_for_poi = FxHashSet::default();

        let level_info = self.level_info.load();
        let spectators_generate_chunks = level_info.game_rules.spectators_generate_chunks;
        let spawn_mobs = level_info.game_rules.spawn_mobs;

        let mut active_player_count = 0usize;
        let mut players_changed = false;
        for player in players.iter() {
            if player.is_spectator() && !spectators_generate_chunks {
                continue;
            }
            active_player_count += 1;
            let id = player.gameprofile.id;
            let area = ActivePlayerArea {
                center: player.get_entity().chunk_pos.load(),
                simulation_distance: sim_dist,
            };
            if tracker.players.get(&id) != Some(&area) {
                players_changed = true;
                break;
            }
        }
        if active_player_count != tracker.players.len() {
            players_changed = true;
        }

        if !players_changed
            && !forced_changed
            && !self.level.has_loaded_chunk_changes()
            && self.pending_block_entity_migrations.is_empty()
            && self.wet_vein_retries.is_empty()
        {
            if spawn_mobs && active_player_count > 0 {
                let spawnable_chunks = if let Some(cached) = tracker.cached_spawnable_chunks {
                    drop(tracker);
                    cached
                } else {
                    let count = self.count_natural_spawn_chunks(
                        players
                            .iter()
                            .filter(|player| spectators_generate_chunks || !player.is_spectator())
                            .map(|player| player.get_entity().chunk_pos.load()),
                    );
                    tracker.cached_spawnable_chunks = Some(count);
                    drop(tracker);
                    count
                };
                if spawnable_chunks > 0 {
                    self.spawn_state.store(Arc::new(SpawnState::new(
                        spawnable_chunks,
                        &self.entities,
                        self,
                    )));
                    return;
                }
            } else {
                drop(tracker);
            }
            if self.spawn_state.load().spawnable_chunk_count() != 0 {
                self.spawn_state.store(Arc::new(SpawnState::empty()));
            }
            return;
        }
        tracker.cached_spawnable_chunks = None;

        if players_changed || forced_changed {
            let mut active_chunks = self
                .active_chunks
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if players_changed {
                let mut current_players = FxHashSet::default();
                for player in players.iter() {
                    if player.is_spectator() && !spectators_generate_chunks {
                        continue;
                    }
                    let id = player.gameprofile.id;
                    current_players.insert(id);
                    let area = ActivePlayerArea {
                        center: player.get_entity().chunk_pos.load(),
                        simulation_distance: sim_dist,
                    };
                    if tracker.players.get(&id) != Some(&area) {
                        self.active_chunks_gen.fetch_add(1, Relaxed);
                        tracker.update_player(
                            id,
                            area,
                            Arc::make_mut(&mut active_chunks),
                            &mut newly_active,
                        );
                    }
                }
                if tracker.players.len() != current_players.len() {
                    let removed_players: Vec<_> = tracker
                        .players
                        .keys()
                        .filter(|id| !current_players.contains(id))
                        .copied()
                        .collect();
                    for id in removed_players {
                        self.active_chunks_gen.fetch_add(1, Relaxed);
                        tracker.remove_player(id, Arc::make_mut(&mut active_chunks));
                    }
                }
            }
            if forced_changed {
                let mut forced_chunks = self
                    .forced_chunks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                tracker.last_forced_len = forced_chunks.len();
                let leases = self
                    .game_test_forced_chunks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                tracker.last_game_test_len = leases.len();
                forced_chunks.extend(leases.keys().copied());
                drop(leases);
                tracker.dragon_arena_center = dragon_arena_center;
                if let Some(center) = dragon_arena_center {
                    forced_chunks.extend(
                        pumpkin_data::chunk_view_lut::get_chebyshev_square(
                            dragon_fight::ARENA_TICKET_LEVEL as u8,
                        )
                        .iter()
                        .map(|&(dx, dz)| center.add_raw(i32::from(dx), i32::from(dz))),
                    );
                }
                self.active_chunks_gen.fetch_add(1, Relaxed);
                tracker.sync_forced_chunks(
                    &forced_chunks,
                    Arc::make_mut(&mut active_chunks),
                    &mut newly_active,
                );
            }
        }
        let active_chunks = self
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        for pos in newly_active {
            loaded_for_poi.insert(pos);
            if self.level.is_chunk_loaded(&pos) && tracker.loaded_active_chunks.insert(pos) {
                migrations.push(pos);
            }
        }
        let mut content_chunk_changes = Vec::new();
        let observes_content_chunks = crate::block::entities::content::observes_chunks();
        for change in self.level.loaded_chunk_changes() {
            match change {
                pumpkin_world::level::LoadedChunkChange::Loaded(pos) => {
                    if observes_content_chunks {
                        content_chunk_changes.push((pos, true));
                    }
                    if self
                        .level
                        .read_chunk_sync(&pos, |chunk| chunk.has_pending_post_processing())
                        .unwrap_or(false)
                    {
                        tracker.pending_post_processing.insert(pos);
                    }
                    loaded_for_poi.insert(pos);
                    if active_chunks.contains(&pos)
                        && self.level.is_chunk_loaded(&pos)
                        && tracker.loaded_active_chunks.insert(pos)
                    {
                        migrations.push(pos);
                    }
                    if !tracker.deferred_block_entity_migrations.is_empty() {
                        for dx in -2..=2 {
                            for dz in -2..=2 {
                                let neighbor = Vector2::new(pos.x + dx, pos.y + dz);
                                if tracker.deferred_block_entity_migrations.remove(&neighbor)
                                    && active_chunks.contains(&neighbor)
                                    && self.level.is_chunk_loaded(&neighbor)
                                {
                                    migrations.push(neighbor);
                                }
                            }
                        }
                    }
                }
                pumpkin_world::level::LoadedChunkChange::Unloaded(pos) => {
                    // Even when it is loaded again: the replacement chunk needs its own migration.
                    tracker.loaded_active_chunks.remove(&pos);
                    if !self.level.is_chunk_loaded(&pos) {
                        tracker.deferred_block_entity_migrations.remove(&pos);
                        if tracker.is_forced(pos) {
                            tracker.unloaded_forced_entity_chunks.insert(pos);
                        }
                        if observes_content_chunks {
                            content_chunk_changes.push((pos, false));
                        }
                    }
                }
            }
        }
        let mut pending_migrations = FxHashSet::default();
        let activated = migrations.len();
        while let Some(pos) = self.pending_block_entity_migrations.pop() {
            pending_migrations.insert(pos);
        }
        for pos in pending_migrations {
            tracker.deferred_block_entity_migrations.remove(&pos);
            if active_chunks.contains(&pos) && self.level.is_chunk_loaded(&pos) {
                migrations.push(pos);
            }
        }
        let mut hearts_to_recover = migrations[..activated]
            .iter()
            .copied()
            .filter(|pos| !tracker.pending_post_processing.contains(pos))
            .collect::<Vec<_>>();
        migrations.retain(|pos| !tracker.pending_post_processing.contains(pos));
        tracker.prepare_post_processing(&self.level);
        let ready = self.ready_post_processing(&mut tracker);
        hearts_to_recover.extend(
            ready
                .iter()
                .copied()
                .filter(|pos| active_chunks.contains(pos)),
        );
        migrations.extend(
            ready
                .iter()
                .copied()
                .filter(|pos| active_chunks.contains(pos)),
        );
        let mut forced_to_spawn = Vec::new();
        if !tracker.unloaded_forced_entity_chunks.is_empty() {
            tracker.unloaded_forced_entity_chunks.retain(|&pos| {
                if !self.level.is_chunk_loaded(&pos) {
                    return true;
                }
                if self
                    .level
                    .read_entity_chunk_sync(&pos, |chunk| chunk.live.load(Ordering::Acquire))
                    .unwrap_or(false)
                {
                    return false;
                }
                forced_to_spawn.push(pos);
                true
            });
        }
        drop(active_chunks);
        drop(tracker);
        if ready.len() >= 16 {
            let mut buckets: [Vec<Vector2<i32>>; 9] = std::array::from_fn(|_| Vec::new());
            for pos in ready {
                let bucket = (pos.x.rem_euclid(3) * 3 + pos.y.rem_euclid(3)) as usize;
                buckets[bucket].push(pos);
            }
            for bucket in &buckets {
                if bucket.is_empty() {
                    continue;
                }
                if bucket.len() >= 4 {
                    bucket.par_iter().for_each_init(
                        || {
                            (
                                self.enter_block_mutation_batch(),
                                self.enter_chunk_lookup_cache(),
                            )
                        },
                        |_guards, &pos| self.post_process_generation(pos),
                    );
                } else {
                    let _mutation_batch = self.enter_block_mutation_batch();
                    let _chunk_cache = self.enter_chunk_lookup_cache();
                    for &pos in bucket {
                        self.post_process_generation(pos);
                    }
                }
            }
        } else if !ready.is_empty() {
            let _mutation_batch = self.enter_block_mutation_batch();
            let _chunk_cache = self.enter_chunk_lookup_cache();
            for pos in ready {
                self.post_process_generation(pos);
            }
        }
        let spawnable_chunks = if spawn_mobs {
            self.count_natural_spawn_chunks(
                players
                    .iter()
                    .filter(|player| spectators_generate_chunks || !player.is_spectator())
                    .map(|player| player.get_entity().chunk_pos.load()),
            )
        } else {
            0
        };
        // A newly loaded neighbor can unblock a pending sculk vein outside simulation distance.
        self.finish_sculk_veins(&loaded_for_poi);
        #[cfg(feature = "gametest")]
        for pos in loaded_for_poi {
            self.index_test_instance_pois(pos);
        }
        #[cfg(not(feature = "gametest"))]
        let _ = loaded_for_poi;
        for (pos, loaded) in content_chunk_changes {
            crate::block::entities::content::notify_chunk(self, pos, loaded);
        }
        for pos in hearts_to_recover {
            self.recover_creaking_hearts(pos);
        }
        if !migrations.is_empty() {
            let _chunk_cache = self.enter_chunk_lookup_cache();
            let mut newly_deferred = Vec::new();
            for pos in migrations {
                if self.migrate_pending_block_entities(pos) {
                    newly_deferred.push(pos);
                }
            }
            if !newly_deferred.is_empty() {
                let mut tracker = self
                    .active_chunk_tracker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                tracker
                    .deferred_block_entity_migrations
                    .extend(newly_deferred);
            }
        }

        for pos in forced_to_spawn {
            let mut pending = self
                .pending_forced_entity_chunks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !pending.insert(pos) {
                continue;
            }
            drop(pending);
            let world = self.clone();
            if self
                .level
                .spawn_task(async move {
                    let chunk = world.level.get_entity_chunk(pos).await;
                    let still_forced = world
                        .forced_chunks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .contains(&pos)
                        || world
                            .game_test_forced_chunks
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .contains_key(&pos)
                        || world.dragon_fight.as_ref().is_some_and(|fight| {
                            fight
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .keeps_chunk_active(pos)
                        });
                    if still_forced {
                        world.activate_entity_chunk(&chunk).await;
                    }
                    world
                        .pending_forced_entity_chunks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&pos);
                })
                .is_none()
            {
                self.pending_forced_entity_chunks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&pos);
            }
        }

        if spawn_mobs && spawnable_chunks > 0 {
            self.spawn_state.store(Arc::new(SpawnState::new(
                spawnable_chunks,
                &self.entities,
                self,
            )));
        } else if self.spawn_state.load().spawnable_chunk_count() != 0 {
            self.spawn_state.store(Arc::new(SpawnState::empty()));
        }
    }

    fn ready_post_processing(
        &self,
        tracker: &mut active_chunks::ActiveChunkTracker,
    ) -> Vec<Vector2<i32>> {
        let mut ready = Vec::new();
        tracker.pending_post_processing.retain(|pos| {
            if !self.level.is_chunk_loaded(pos) {
                return false;
            }
            let x = pos.x << 4;
            let z = pos.y << 4;
            if self.has_chunks_at(x - 16, z - 16, x + 16, z + 16) {
                ready.push(*pos);
                return false;
            }
            true
        });
        ready
    }

    fn post_process_generation(self: &Arc<Self>, chunk_pos: Vector2<i32>) {
        let Some(chunk) = self.level.read_chunk_sync(&chunk_pos, Arc::clone) else {
            return;
        };
        let Some(pp_lock) = chunk.post_processing_if_init() else {
            return;
        };
        let updates = pp_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if updates.is_empty() {
            return;
        }

        // Deterministic generation post-processing replays identically if an untouched
        // chunk is regenerated later, so it should not flip `modified_since_gen`.
        let was_unmodified = !chunk.is_modified_since_gen();

        // Vanilla uses UPDATE_INVISIBLE | UPDATE_KNOWN_SHAPE | UPDATE_SKIP_BLOCK_ENTITY_SIDEEFFECTS.
        let flags =
            BlockFlags::UPDATE_KNOWN_SHAPE | BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK;
        for pos in updates.positions(chunk_pos.x, chunk_pos.y, chunk.section.min_y) {
            let state = self.get_block_state_id(&pos);
            let fluid = Fluid::of_block_state(state);
            if fluid.id != Fluid::EMPTY.id
                && let Some(behavior) = self.block_registry.get_pumpkin_fluid(fluid.id)
            {
                behavior.on_scheduled_tick(self, fluid, &pos);
            }

            let block = state.to_block();
            if block == &Block::WATER {
                crate::block::blocks::bubble_column::post_process_water(self, pos, state);
            } else if block != &Block::LAVA
                && self.block_registry.get_pumpkin_block(block.id).is_some()
            {
                let shaped = self.update_from_neighbor_shapes(state, &pos);
                if shaped != state {
                    self.set_block_state(&pos, shaped, flags);
                }
            }
        }
        *pp_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            pumpkin_world::chunk::post_processing::PostProcessing::default();
        chunk
            .dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if was_unmodified {
            chunk
                .modified_since_gen
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn process_poi_chunks(&self) {
        let mut chunks = Vec::new();
        if let Ok(receiver) = self.poi_chunk_receiver.try_lock() {
            for _ in 0..poi_scan::MAX_CHUNKS_PER_TICK {
                let Ok((_, chunk)) = receiver.try_recv() else {
                    break;
                };
                if let Some(chunk) = chunk.upgrade() {
                    chunks.push(chunk);
                }
            }
        }
        if chunks.is_empty() {
            return;
        }
        let scanned: Vec<_> = chunks
            .iter()
            .map(|chunk| {
                (
                    chunk.x,
                    chunk.z,
                    poi_scan::collect_non_empty_chunk_sections(chunk),
                )
            })
            .collect();
        let mut storage = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (chunk_x, chunk_z, non_empty_sections) in scanned {
            storage.refresh_chunk_sections(chunk_x, chunk_z, &non_empty_sections);
        }
    }

    fn count_natural_spawn_chunks(&self, player_chunks: impl Iterator<Item = Vector2<i32>>) -> i32 {
        self.natural_spawn_chunk_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .count(player_chunks.collect())
    }

    pub fn get_lighting_config(&self) -> LightingEngineConfig {
        self.server
            .upgrade()
            .map(|s| s.advanced_config.world.lighting)
            .unwrap_or_default()
    }

    /// Get the world folder name (e.g., `world`, `world_nether`, `world_the_end`).
    /// Falls back to "world" if the name cannot be determined.
    pub fn get_world_name(&self) -> &str {
        self.level
            .level_folder
            .root_folder
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("world")
    }

    /// Returns the configured shared world spawn block position and rotation.
    #[must_use]
    pub fn get_spawn_location(&self) -> (BlockPos, f32, f32) {
        let level_info = self.level_info.load();
        (
            BlockPos::new(level_info.spawn_x, level_info.spawn_y, level_info.spawn_z),
            level_info.spawn_yaw,
            level_info.spawn_pitch,
        )
    }

    #[must_use]
    pub fn is_in_spawn_protection(&self, player: &Player, position: &BlockPos) -> bool {
        if self.dimension != Dimension::OVERWORLD {
            return false;
        }

        let Some(server) = self.server.upgrade() else {
            return false;
        };
        let radius = server.basic_config.spawn_protection;
        if radius == 0 {
            return false;
        }

        let spawn = self.get_spawn_location().0;
        let dx = spawn.0.x.abs_diff(position.0.x);
        let dz = spawn.0.z.abs_diff(position.0.z);
        if dx.max(dz) > radius {
            return false;
        }

        let operators = server
            .data
            .operator_config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !operators.ops.is_empty() && operators.get_entry(&player.gameprofile.id).is_none()
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        let result = self.save_for_shutdown().await;
        self.close_storage().await;
        result
    }

    pub(crate) async fn save_for_shutdown(&self) -> Result<(), String> {
        self.save_forced_chunks().await;
        // A disabled fight has no state to flush. Preserve its unreadable file on unload.
        self.write_dimension_data(true).await
    }

    pub(crate) async fn close_storage(&self) {
        let chunks: Vec<Vector2<i32>> = self
            .block_entities
            .iter()
            .map(|chunk_block_entities| *chunk_block_entities.key())
            .collect();
        for chunk_pos in chunks {
            self.save_block_entities(chunk_pos);
        }

        // Save block POIs to disk.
        let save_result = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save_all();
        if let Err(e) = save_result {
            error!("Failed to save POI: {e}");
        }

        self.level.shutdown().await;
        self.discard_closed_transfers();
        self.large_explosions.checkpoint_after_shutdown();
    }

    /// Writes `entities` into the saved data of the chunks they are in. A live chunk is
    /// rebuilt from scratch, so `snapshot_chunks` lists the live chunks that must be rewritten
    /// even when nothing is left in them; a chunk that never went live keeps its records.
    async fn save_entities_by_chunk(
        &self,
        entities: &[Arc<dyn EntityBase>],
        snapshot_chunks: impl IntoIterator<Item = Vector2<i32>>,
        unloading: bool,
    ) {
        let mut groups: FxHashMap<Vector2<i32>, (bool, Vec<NbtCompound>)> = FxHashMap::default();
        for entity in entities {
            let base_entity = entity.get_entity();
            if !entity.saves_with_chunk()
                || base_entity
                    .removal_reason
                    .load()
                    .is_some_and(|reason| !reason.should_save())
                || is_saved_as_passenger(entity.as_ref())
            {
                continue;
            }
            if base_entity.has_pending_sleep() {
                entity.catch_up_sleep(self.current_sleep_tick());
            }
            let mut nbt = NbtCompound::new();
            entity.write_nbt(&mut nbt);
            groups
                .entry(base_entity.chunk_pos.load())
                .or_default()
                .1
                .push(nbt);
        }
        for pos in snapshot_chunks {
            groups.entry(pos).or_default().0 = true;
        }

        for (pos, (was_live, records)) in groups {
            let chunk = if records.is_empty() {
                let Some(chunk) = self.level.get_entity_chunk_sync(&pos) else {
                    continue;
                };
                chunk
            } else {
                self.level.get_entity_chunk(pos).await
            };
            let mut data = chunk
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let live = chunk.live.load(Relaxed);
            if !live && records.is_empty() {
                continue;
            }
            // Activation during the snapshot can publish entities absent from this list.
            merge_entity_records(&mut data, live && was_live, records);
            chunk.mark_dirty(true);
            if unloading || !live {
                self.level.replace_dormant_entity_uuids(pos, &data);
                self.level.replace_active_entity_snapshot_uuids(pos, &[]);
            } else {
                self.level.replace_active_entity_snapshot_uuids(pos, &data);
            }
            if unloading {
                // The records are now authoritative, even while the chunk stays cached for I/O.
                chunk.live.store(false, Ordering::Release);
            }
        }
    }

    pub fn attach_level_hooks(self: &Arc<Self>) {
        let hook = Arc::downgrade(self) as Weak<dyn ChunkSaveHook>;
        self.level.chunk_save_hook.store(Arc::new(Some(hook)));
    }

    fn serialize_block_entity_nbt(&self, block_entity: &dyn BlockEntity) -> NbtCompound {
        // Clear dirty before reading live state so a concurrent mutation isn't lost.
        block_entity.clear_dirty();
        let mut nbt = NbtCompound::new();
        block_entity.write_internal(&mut nbt);
        if let Some(custom_data) = self
            .custom_block_entity_data
            .get(&block_entity.get_position())
            && !custom_data.is_empty()
        {
            nbt.put_compound("PumpkinCustomData", custom_data.clone());
        }
        nbt
    }

    fn write_block_entities_to_chunk(
        &self,
        chunk: &ChunkData,
        block_entities: &[impl AsRef<dyn BlockEntity>],
    ) {
        let chunk_pos = Vector2::new(chunk.x, chunk.z);
        loop {
            let revision = chunk.block_entity_snapshot_revision.load(Ordering::Acquire);
            let mut serialized: Vec<_> = block_entities
                .iter()
                .map(|entity| {
                    let entity = entity.as_ref();
                    (
                        entity.get_position(),
                        entity,
                        self.serialize_block_entity_nbt(entity),
                    )
                })
                .collect();
            let mut pending = chunk
                .pending_block_entities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // NBT takes live entity locks. Retry outside the pending map lock if another
            // writer published a snapshot while we were reading the live state.
            if chunk.block_entity_snapshot_revision.load(Ordering::Relaxed) != revision {
                continue;
            }
            let Some(live) = self.block_entities.get(&chunk_pos) else {
                return;
            };
            serialized.retain(|(pos, entity, _)| {
                live.get(pos)
                    .is_some_and(|current| std::ptr::addr_eq(current.as_ref(), *entity))
            });
            if serialized.is_empty() {
                return;
            }
            pending.extend(serialized.into_iter().map(|(pos, _, nbt)| (pos, nbt)));
            chunk
                .block_entity_snapshot_revision
                .fetch_add(1, Ordering::Release);
            chunk.mark_dirty(true);
            break;
        }
    }

    fn sync_block_entities_to_chunk(&self, chunk: &ChunkData, remove_from_world: bool) {
        let chunk_pos = Vector2::new(chunk.x, chunk.z);
        let block_entities: Vec<Arc<dyn BlockEntity>> = {
            let Some(chunk_block_entities) = self.block_entities.get(&chunk_pos) else {
                return;
            };
            chunk_block_entities.values().cloned().collect()
        };
        if block_entities.is_empty() {
            return;
        }

        let needs_sync = chunk.is_dirty() || {
            let pending = chunk
                .pending_block_entities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            block_entities.iter().any(|be| {
                let pos = be.get_position();
                pending.get(&pos).is_none_or(|saved| {
                    has_unsaved_changes(be.as_ref(), saved) || {
                        let saved_custom_data = saved
                            .get_compound("PumpkinCustomData")
                            .or_else(|| saved.get_compound("BukkitValues"))
                            .filter(|data| !data.is_empty());
                        let custom_data = self.custom_block_entity_data.get(&pos);
                        custom_data.as_deref().filter(|data| !data.is_empty()) != saved_custom_data
                    }
                })
            })
        };
        if needs_sync {
            self.write_block_entities_to_chunk(chunk, &block_entities);
        }
        if remove_from_world {
            if let Some(mut live) = self.block_entities.get_mut(&chunk_pos) {
                // A clean unload also makes saved listeners eligible for promotion again.
                chunk
                    .block_entity_snapshot_revision
                    .fetch_add(1, Ordering::Release);
                for entity in block_entities {
                    let pos = entity.get_position();
                    if live
                        .get(&pos)
                        .is_some_and(|current| Arc::ptr_eq(current, &entity))
                    {
                        live.remove(&pos);
                        if entity.game_event_listener().is_some() {
                            self.untrack_block_game_event_listener(chunk_pos, &pos);
                        }
                    }
                }
            }
            self.block_entities
                .remove_if(&chunk_pos, |_, entities| entities.is_empty());
        }
    }

    /// Serializes the live block entities of a chunk back into that chunk's block
    /// entity data. The live map is the source of truth while a chunk is loaded -
    /// `get_block_entity` takes the saved NBT out of the chunk when it wakes an
    /// entity up - so this has to run before the chunk is dropped, or everything
    /// the entity did since it was loaded is lost.
    fn save_block_entities(&self, chunk_pos: Vector2<i32>) {
        if let Some(chunk) = self.level.read_chunk_sync(&chunk_pos, Arc::clone) {
            self.snapshot_block_entities(&chunk);
        }
    }

    /// Copies live block entities into the pending NBT alongside the saved block states.
    fn snapshot_block_entities(&self, chunk: &ChunkData) {
        self.snapshot_block_entities_inner(chunk, false);
    }

    fn snapshot_block_entities_inner(&self, chunk: &ChunkData, before_eviction: bool) {
        let _mutation = self.block_mutation();
        let chunk_pos = Vector2::new(chunk.x, chunk.z);
        let Some(block_entities) = self
            .block_entities
            .get(&chunk_pos)
            .map(|chunk_block_entities| chunk_block_entities.values().cloned().collect::<Vec<_>>())
        else {
            return;
        };

        for block_entity in block_entities {
            if before_eviction
                && let Some(bed) = block_entity
                    .as_any()
                    .downcast_ref::<crate::block::entities::bed::BedBlockEntity>()
                && let Some(cells) = self.block_entities.get(&chunk_pos)
                && cells
                    .get(&bed.position)
                    .is_some_and(|current| Arc::ptr_eq(current, &block_entity))
                && bed.release_ordered_before_eviction(chunk)
            {
                self.bump_block_change_gen(&bed.position);
                chunk.mark_dirty(true);
            }
            self.persist_current_block_entity(chunk, &block_entity);
        }
    }

    /// Never publish a snapshot belonging to an already replaced live entity.
    /// Keep the pending record and live-map identity stable until serialization
    /// finishes; this is also the lock order used by custom entity CAS.
    fn persist_current_block_entity(
        &self,
        chunk: &ChunkData,
        entity: &Arc<dyn BlockEntity>,
    ) -> bool {
        let pos = entity.get_position();
        let mut pending = chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entities) = self.block_entities.get(&pos.chunk_position()) else {
            return false;
        };
        if !entities
            .get(&pos)
            .is_some_and(|current| Arc::ptr_eq(current, entity))
        {
            return false;
        }
        let mut saved = block_entity_nbt(entity.as_ref());
        self.copy_block_entity_metadata(&pos, &mut saved);
        pending.insert(pos, saved);
        chunk.mark_dirty(true);
        true
    }

    /// Broadcasts an entity status update / event to all players tracking the specified entity,
    /// and to the entity itself if it is a player.
    /// Matching Vanilla's `ServerLevel.broadcastEntityEvent(entity, event)`.
    pub fn broadcast_entity_event(
        &self,
        entity: &Entity,
        java_status: EntityStatus,
        bedrock_status: ActorEventID,
    ) {
        let je_packet = CEntityStatus::new(entity.entity_id, java_status as i8);
        if bedrock_status == ActorEventID::None {
            self.send_to_tracking_players_and_self(entity, &je_packet);
        } else {
            let be_packet = SActorEvent {
                target_runtime_id: VarULong(entity.entity_id as u64),
                event_id: bedrock_status,
                data: VarInt(0),
                fire_at_position: None,
            };
            self.send_to_tracking_players_and_self_editioned(entity, &je_packet, &be_packet);
        }
    }

    /// Broadcasts a damage event to all players tracking the specified entity,
    /// and to the entity itself if it is a player.
    /// Matching Vanilla's `ServerLevel.broadcastDamageEvent(entity, source)`.
    pub fn broadcast_damage_event(
        &self,
        entity: &Entity,
        damage_type_id: i32,
        source_entity_id: Option<i32>,
        cause_entity_id: Option<i32>,
        position: Option<Vector3<f64>>,
    ) {
        let je_packet = CDamageEvent::new(
            entity.entity_id.into(),
            damage_type_id.into(),
            cause_entity_id.map(Into::into),
            source_entity_id.map(Into::into),
            position,
        );
        self.send_to_tracking_players_and_self(entity, &je_packet);
    }

    /// Sends an entity status update to all players tracking the specified entity.
    pub fn send_entity_status(
        &self,
        entity: &Entity,
        java_status: EntityStatus,
        bedrock_status: ActorEventID,
    ) {
        self.broadcast_entity_event(entity, java_status, bedrock_status);
    }

    pub fn send_remove_mob_effect(&self, entity: &Entity, effect_type: &'static StatusEffect) {
        if crate::entity::effect::is_custom_effect(effect_type) {
            return;
        }
        let je_packet =
            CRemoveMobEffect::new(entity.entity_id.into(), VarInt(i32::from(effect_type.id)));

        let be_packet = pumpkin_protocol::bedrock::client::CMobEffect {
            target_runtime_id: VarULong(entity.entity_id as u64),
            event_id: pumpkin_protocol::bedrock::client::CMobEffect::EVENT_REMOVE,
            effect_id: VarInt(effect_type.to_bedrock_id()),
            effect_amplifier: VarInt(0),
            show_particles: false,
            effect_duration_ticks: VarInt(0),
            tick: VarULong(0),
            ambient: false,
        };
        self.send_to_tracking_players_and_self_editioned(entity, &je_packet, &be_packet);
    }

    // TODO: unused; use `effect::effect_update_packets` or remove it.
    pub fn send_add_mob_effect(&self, entity: &Entity, effect: &pumpkin_data::potion::Effect) {
        if crate::entity::effect::is_custom_effect(effect.effect_type) {
            return;
        }
        let mut flags: i8 = 0;
        if effect.ambient {
            flags |= 0x01;
        }
        if effect.show_particles {
            flags |= 0x02;
        }
        if effect.show_icon {
            flags |= 0x04;
        }

        let je_packet = CUpdateMobEffect::new(
            VarInt(entity.entity_id),
            VarInt(i32::from(effect.effect_type.id)),
            VarInt(i32::from(effect.amplifier)),
            VarInt(effect.duration),
            flags,
        );

        let be_packet = pumpkin_protocol::bedrock::client::CMobEffect {
            target_runtime_id: VarULong(entity.entity_id as u64),
            event_id: pumpkin_protocol::bedrock::client::CMobEffect::EVENT_ADD,
            effect_id: VarInt(effect.effect_type.to_bedrock_id()),
            effect_amplifier: VarInt(i32::from(effect.amplifier)),
            show_particles: effect.show_particles,
            effect_duration_ticks: VarInt(effect.duration),
            tick: VarULong(0),
            ambient: effect.ambient,
        };

        self.send_to_tracking_players_and_self_editioned(entity, &je_packet, &be_packet);
    }

    pub fn send_to_tracking_players<P: ClientPacket + Sync>(&self, entity: &Entity, packet: &P) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players(packet, self);
        }
    }

    pub fn send_to_tracking_players_bedrock<P: BClientPacket + Sync>(
        &self,
        entity: &Entity,
        packet: &P,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_bedrock(packet, self);
        }
    }

    pub fn send_to_tracking_players_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_editioned(je_packet, be_packet, self);
        }
    }

    pub fn send_to_tracking_players_and_self<P: ClientPacket + Sync>(
        &self,
        entity: &Entity,
        packet: &P,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_and_self(packet, self);
        }
    }

    pub fn send_to_tracking_players_and_self_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
    >(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_and_self_editioned(je_packet, be_packet, self);
        } else if let Some(player) = self.get_player_by_id(entity.entity_id) {
            player.try_enqueue_packet_editioned(je_packet, be_packet);
        }
    }

    pub fn send_to_tracking_players_filtered<P: ClientPacket + Sync, F: Fn(&Player) -> bool>(
        &self,
        entity: &Entity,
        packet: &P,
        filter: F,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_filtered(packet, self, filter);
        }
    }

    pub fn send_to_tracking_players_filtered_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
        F: Fn(&Player) -> bool,
    >(
        &self,
        entity: &Entity,
        je_packet: &J,
        be_packet: &B,
        filter: F,
    ) {
        if let Some(tracked) = self.entity_tracker.get_tracked_entity(entity.entity_id) {
            tracked.send_to_tracking_players_filtered_editioned(je_packet, be_packet, self, filter);
        }
    }

    #[must_use]
    pub fn is_tracked_by_any_player(&self, entity: &Entity) -> bool {
        self.entity_tracker
            .is_tracked_by_any_player(entity.entity_id)
    }

    pub fn set_difficulty(&self, difficulty: Difficulty) {
        self.level_info.rcu(|current_info| {
            let mut new_info = (**current_info).clone();
            new_info.difficulty = difficulty;
            new_info
        });
    }

    pub fn get_game_rule(&self, rule: &GameRule) -> GameRuleValue<i64, bool> {
        let level_info = self.level_info.load();
        match level_info.game_rules.get(rule) {
            GameRuleValue::Int(v) => GameRuleValue::Int(*v),
            GameRuleValue::Bool(v) => GameRuleValue::Bool(*v),
        }
    }

    /// Vanilla `GameRules.set`. Returns whether `value` was applied.
    pub fn set_game_rule(&self, rule: &GameRule, value: GameRuleValue<i64, bool>) -> bool {
        let current_info = self.level_info.load();
        if !current_info.is_game_rule_enabled(rule) {
            warn!("Tried to set invalid game rule '{rule}' to value '{value}'");
            return false;
        }
        let mut new_info = (**current_info).clone();
        match (new_info.game_rules.get_mut(rule), value) {
            (GameRuleValue::Int(target), GameRuleValue::Int(val)) => {
                if rule
                    .int_bounds()
                    .is_some_and(|(min, max)| !(i64::from(min)..=i64::from(max)).contains(&val))
                {
                    warn!("Game rule {rule} value {val} is out of range");
                    return false;
                }
                *target = val;
            }
            (GameRuleValue::Bool(target), GameRuleValue::Bool(val)) => {
                *target = val;
            }
            _ => return false,
        }
        let previous_info = self.level_info.swap(Arc::new(new_info));
        if *rule == GameRule::AdvanceTime {
            let level_time = self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            level_time.send_time(self);
        } else if *rule == GameRule::ImmediateRespawn {
            // MinecraftServer.onGameRuleChanged sends this to players in every dimension.
            let server = self.server.upgrade();
            self.publish_immediate_respawn(
                Some(previous_info.game_rules.immediate_respawn),
                |packet| {
                    if let Some(server) = &server {
                        server.broadcast_packet_all(packet);
                    } else {
                        self.broadcast_packet_all(packet);
                    }
                },
            );
        }
        true
    }

    fn publish_immediate_respawn(&self, mut previous: Option<bool>, send: impl Fn(&CGameEvent)) {
        loop {
            let immediate_respawn = self.level_info.load().game_rules.immediate_respawn;
            if previous == Some(immediate_respawn) {
                return;
            }
            send(&CGameEvent::new(
                GameEvent::EnabledRespawnScreen,
                if immediate_respawn { 1.0 } else { 0.0 },
            ));
            // Another writer can change the rule while packet observers run.
            previous = Some(immediate_respawn);
        }
    }

    pub(crate) fn sync_immediate_respawn(&self, player: &Player, previous: Option<bool>) {
        self.publish_immediate_respawn(previous, |packet| player.try_send_client_packet(packet));
    }

    /// Returns true while the world is between packet handling and the end of block events,
    /// matching vanilla `ServerLevel.isHandlingTick`.
    #[must_use]
    pub fn is_handling_tick(&self) -> bool {
        self.handling_tick.load(Ordering::Relaxed)
    }

    pub fn add_synced_block_event(&self, pos: BlockPos, block: &Block, r#type: u8, data: u8) {
        self.synced_block_event_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(BlockEvent {
                pos,
                block: block.id,
                r#type,
                data,
            });
    }

    fn enter_watched_sections_snapshot(&self) -> WatchedSectionsGuard<'_> {
        let players = self.players.load();
        let mut sections = Vec::with_capacity(players.len());
        let mut has_bedrock = false;
        for p in players.iter() {
            match p.client.as_ref() {
                ClientPlatform::Java(_) => sections.push(p.watched_section.load()),
                ClientPlatform::Bedrock(_) => {
                    has_bedrock = true;
                    sections.push(p.watched_section.load());
                }
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }
        self.watched_sections_snapshot
            .store(Arc::new((sections, has_bedrock)));
        self.watched_sections_active.store(true, Ordering::Release);
        WatchedSectionsGuard(self)
    }

    #[inline]
    fn has_watching_player(&self, chunk_pos: Vector2<i32>) -> bool {
        if self.watched_sections_active.load(Ordering::Acquire) {
            return self
                .watched_sections_snapshot
                .load()
                .0
                .iter()
                .any(|s| s.is_within_distance(chunk_pos.x, chunk_pos.y));
        }
        let players = self.players.load();
        players.iter().any(|p| {
            !matches!(p.client.as_ref(), ClientPlatform::SimulatedPlayer(_))
                && p.watched_section
                    .load()
                    .is_within_distance(chunk_pos.x, chunk_pos.y)
        })
    }

    #[inline]
    pub(crate) fn has_bedrock_players(&self) -> bool {
        if self.watched_sections_active.load(Ordering::Acquire) {
            return self.watched_sections_snapshot.load().1;
        }
        self.players
            .load()
            .iter()
            .any(|p| matches!(p.client.as_ref(), ClientPlatform::Bedrock(_)))
    }

    /// Vanilla `ServerLevel.runBlockEvents`.
    pub fn flush_synced_block_events(self: &Arc<Self>) {
        let mut to_reschedule = Vec::new();
        // Events queued by an event run in this same pass. The lock is only held to drain, so
        // handlers can queue new events.
        // shortcut: an event equal to one waiting in the drained batch is queued again, unlike
        // vanilla. Drain one at a time if that ever shows.
        loop {
            let mut events: Vec<BlockEvent> = std::mem::take(
                &mut *self
                    .synced_block_event_queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
            .into_iter()
            .collect();
            if events.is_empty() {
                break;
            }
            {
                let active_chunks = self
                    .active_chunks
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                events.retain(|event| {
                    let chunk_pos = event.pos.chunk_position();
                    let runs = active_chunks.contains(&chunk_pos)
                        && self.level.is_chunk_loaded(&chunk_pos);
                    if !runs {
                        to_reschedule.push(*event);
                    }
                    runs
                });
            };
            self.run_synced_block_events(&events);
        }
        if !to_reschedule.is_empty() {
            self.synced_block_event_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(to_reschedule);
        }
    }

    fn run_synced_block_events(self: &Arc<Self>, events: &[BlockEvent]) {
        let run_event = |event: &BlockEvent| {
            let block = self.get_block(&event.pos);
            if block.id != event.block
                || !self.block_registry.on_synced_block_event(
                    block,
                    self,
                    &event.pos,
                    event.r#type,
                    event.data,
                )
            {
                return;
            }
            let chunk_pos = event.pos.chunk_position();
            if !self.has_watching_player(chunk_pos) {
                return;
            }
            self.broadcast_to_chunk_editioned(
                chunk_pos,
                &CBlockEvent::new(
                    event.pos,
                    event.r#type,
                    event.data,
                    VarInt(event.block.as_u16() as i32),
                ),
                &CBedrockBlockEvent {
                    block_position: event.pos,
                    event_type: event.r#type.into(),
                    event_value: event.data.into(),
                },
            );
        };

        let dbg_timing = tracing::enabled!(tracing::Level::DEBUG);
        let t0 = dbg_timing.then(std::time::Instant::now);
        if events.len() > 8
            && let Some(islands) = partition_positions_into_islands(events.len(), |i| events[i].pos)
        {
            let t_part = t0.map(|t| t.elapsed());
            let island_count = islands.len();
            let _watch_guard = self.enter_watched_sections_snapshot();
            let base_order = self.level.reserve_entity_tick_orders(island_count);
            islands
                .par_iter()
                .with_max_len(1)
                .enumerate()
                .for_each(|(island_idx, island)| {
                    let _mutation_batch = self.enter_block_mutation_batch();
                    let _chunk_cache = self.enter_chunk_lookup_cache();
                    order::set_entity_order(Some(
                        base_order + island_idx as u64 * order::ORDERS_PER_ENTITY,
                    ));
                    for &idx in island {
                        run_event(&events[idx]);
                    }
                    order::set_entity_order(None);
                });
            if let (Some(t0), Some(t_part)) = (t0, t_part) {
                let total = t0.elapsed();
                if total.as_millis() >= 20 {
                    debug!(
                        "Slow flush_synced_block_events [{:?}]: {} events, part={:?} ({} isl), run={:?}",
                        total,
                        events.len(),
                        t_part,
                        island_count,
                        total.saturating_sub(t_part)
                    );
                }
            }
        } else {
            let _mutation_batch = self.enter_block_mutation_batch();
            let _chunk_cache = self.enter_chunk_lookup_cache();
            for event in events {
                run_event(event);
            }
        }
    }

    pub fn broadcast_java_clients<'a, P: ClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a JavaClient>,
    ) {
        let mut packet_data = None;
        for recipient in recipients {
            let data = match &packet_data {
                Some(data) => data,
                None => {
                    match JavaClient::serialize_packet_for_version(packet, CURRENT_MC_VERSION) {
                        Ok(data) => packet_data.insert(data),
                        Err(pumpkin_protocol::ser::WritingError::UnsupportedVersion(_)) => return,
                        Err(err) => {
                            error!(
                                "Failed to serialize packet {} for version {:?}: {}",
                                std::any::type_name::<P>(),
                                CURRENT_MC_VERSION,
                                err
                            );
                            return;
                        }
                    }
                }
            };
            recipient.try_enqueue_packet(data.clone());
        }
    }

    pub(crate) fn broadcast_java_players<'a, P: ClientPacket>(
        packet: &P,
        players: impl Iterator<Item = &'a Arc<Player>>,
    ) {
        Self::broadcast_java_clients(
            packet,
            players.filter_map(|player| match player.client.as_ref() {
                ClientPlatform::Java(java_client) => Some(java_client),
                ClientPlatform::Bedrock(_) | ClientPlatform::SimulatedPlayer(_) => None,
            }),
        );
    }

    fn broadcast_bedrock_grouped<'a, P: BClientPacket>(
        packet: &P,
        recipients: impl Iterator<Item = &'a Arc<BedrockClient>>,
    ) {
        for recipient in recipients {
            match recipient.serialize_packet(packet) {
                Ok(packet_data) => recipient.try_enqueue_packet(packet_data),
                Err(err) => {
                    error!(
                        "Failed to serialize bedrock packet {}: {}",
                        std::any::type_name::<P>(),
                        err
                    );
                }
            }
        }
    }

    /// Broadcasts a packet to all connected players within the world.
    /// Please avoid this as we want to replace it with `broadcast_editioned`
    ///
    /// Sends the specified packet to every player currently logged in to the world.
    ///
    /// **Note:** This function acquires a lock on the `current_players` map, ensuring thread safety.
    pub fn broadcast_packet_all<P: ClientPacket>(&self, packet: &P) {
        let players = self.players.load();
        Self::broadcast_java_players(packet, players.iter());
    }

    pub fn broadcast_bedrock_all<P: BClientPacket>(&self, packet: &P) {
        let players = self.players.load();
        Self::broadcast_bedrock_grouped(
            packet,
            players.iter().filter_map(|p| match p.client.as_ref() {
                ClientPlatform::Bedrock(be) => Some(be),
                ClientPlatform::Java(_) | ClientPlatform::SimulatedPlayer(_) => None,
            }),
        );
    }

    pub fn broadcast_system_message(&self, message: &TextComponent, overlay: bool) {
        let je_packet = CSystemChatMessage::new(message, overlay);
        let be_packet =
            Self::component_to_bedrock_text(message, pumpkin_util::translation::Locale::EnUs);
        self.broadcast_editioned(&je_packet, &be_packet);
    }

    pub(crate) fn component_to_bedrock_text(
        message: &TextComponent,
        locale: pumpkin_util::translation::Locale,
    ) -> SText<'static> {
        match &*message.0.content {
            pumpkin_util::text::TextContent::Translate {
                translate,
                bedrock_translate,
                with,
                ..
            } => {
                let key = bedrock_translate.as_deref().unwrap_or(translate.as_ref());
                if pumpkin_util::translation::has_bedrock_translation(key) {
                    let parameters = with
                        .iter()
                        .map(pumpkin_util::text::TextComponentBase::to_bedrock_string)
                        .collect();
                    SText::translation(message.0.to_bedrock_translation_message(key), parameters)
                } else {
                    SText::system_message(message.0.to_bedrock_legacy(locale))
                }
            }
            _ => SText::system_message(message.0.to_bedrock_legacy(locale)),
        }
    }

    pub fn broadcast_message(
        &self,
        message: &TextComponent,
        sender_name: &TextComponent,
        chat_type: u8,
        target_name: Option<&TextComponent>,
    ) {
        let be_packet = SText::new(message.clone().get_text(), sender_name.clone().get_text());
        let je_packet =
            CDisguisedChatMessage::new(message, (chat_type + 1).into(), sender_name, target_name);

        let players = self.players.load();
        let credits = self.players_in_credits.load();
        Self::broadcast_editioned_to(&je_packet, &be_packet, players.iter().chain(credits.iter()));
    }

    // This should replace broadcast_packet_all at some point
    pub fn broadcast_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        je_packet: &J,
        be_packet: &B,
    ) {
        Self::broadcast_editioned_to(je_packet, be_packet, self.players.load().iter());
    }

    pub(crate) fn broadcast_editioned_to<'a, J: ClientPacket, B: BClientPacket>(
        je_packet: &J,
        be_packet: &B,
        players: impl Iterator<Item = &'a Arc<Player>> + Clone,
    ) {
        Self::broadcast_java_players(je_packet, players.clone());
        Self::broadcast_bedrock_grouped(
            be_packet,
            players.filter_map(|player| player.client.bedrock()),
        );
    }

    pub fn broadcast_chat_message(
        &self,
        message: &crate::net::chat::PlayerChatMessage,
        is_filtered: impl Fn(&Player) -> bool,
        sender_player: Option<&Arc<Player>>,
        chat_type: VarInt,
        sender_name: &TextComponent,
        target_name: Option<&TextComponent>,
    ) {
        let players = self.players.load();
        let credits = self.players_in_credits.load();
        Self::send_chat_message_to(
            players.iter().chain(credits.iter()),
            message,
            is_filtered,
            sender_player,
            chat_type,
            sender_name,
            target_name,
        );
    }

    pub(crate) fn send_chat_message_to<'a>(
        players: impl Iterator<Item = &'a Arc<Player>>,
        message: &crate::net::chat::PlayerChatMessage,
        is_filtered: impl Fn(&Player) -> bool,
        sender_player: Option<&Arc<Player>>,
        chat_type: VarInt,
        sender_name: &TextComponent,
        target_name: Option<&TextComponent>,
    ) {
        let tracked = crate::net::chat::OutgoingChatMessage::create(message.clone());
        let mut was_fully_filtered = false;

        for player in players {
            let filtered = is_filtered(player);
            tracked.send_to_player(player, filtered, chat_type, sender_name, target_name);
            was_fully_filtered |= filtered && message.is_fully_filtered();
        }

        if was_fully_filtered && let Some(sender) = sender_player {
            let filter_notice =
                TextComponent::translate(pumpkin_data::translation::java::CHAT_FILTERED_FULL, [])
                    .color_named(pumpkin_util::text::color::NamedColor::Red)
                    .italic();
            sender.send_system_message(&filter_notice);
        }
    }

    pub fn broadcast_secure_player_chat(
        &self,
        sender: &Arc<Player>,
        chat_message: &SChatMessage<'_>,
        decorated_message: &TextComponent,
    ) {
        let messages_sent: i32 = sender
            .chat_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .messages_sent;
        let sender_last_seen = {
            let cache = sender
                .signature_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.last_seen.as_ref().to_vec()
        };

        let link = crate::net::chat::SignedMessageLink::new(
            messages_sent,
            sender.gameprofile.id,
            Uuid::nil(),
        );
        let signed_body = crate::net::chat::SignedMessageBody::new(
            chat_message.message.to_string(),
            chat_message.timestamp,
            chat_message.salt,
            sender_last_seen,
        );
        let player_chat_msg = crate::net::chat::PlayerChatMessage::new(
            link,
            chat_message.signature.map(std::convert::Into::into),
            signed_body,
            Some(decorated_message.clone()),
            crate::net::chat::FilterMask::PassThrough,
        );

        let sender_name = TextComponent::empty();
        if let Some(server) = self.server.upgrade() {
            server.broadcast_chat_message(
                &player_chat_msg,
                Player::is_text_filtering_enabled,
                Some(sender),
                (RAW + 1).into(),
                &sender_name,
                None,
            );
        } else {
            self.broadcast_chat_message(
                &player_chat_msg,
                Player::is_text_filtering_enabled,
                Some(sender),
                (RAW + 1).into(),
                &sender_name,
                None,
            );
        }

        sender
            .chat_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .messages_sent += 1;
    }

    pub fn broadcast_packet_except_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        except: &[uuid::Uuid],
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        Self::broadcast_java_players(
            je_packet,
            players
                .iter()
                .filter(|p| !except.contains(&p.gameprofile.id)),
        );
        Self::broadcast_bedrock_grouped(
            be_packet,
            players.iter().filter_map(|p| {
                if except.contains(&p.gameprofile.id) {
                    return None;
                }
                match p.client.as_ref() {
                    ClientPlatform::Bedrock(be_client) => Some(be_client),
                    ClientPlatform::Java(_) | ClientPlatform::SimulatedPlayer(_) => None,
                }
            }),
        );
    }

    /// Broadcasts the skin layers of a player, encoding the metadata for each Java client's own
    /// protocol version since the tracked data index differs between versions.
    fn broadcast_skin_parts<B: BClientPacket>(
        &self,
        except: &[uuid::Uuid],
        entity_id: i32,
        skin_parts: u8,
        be_packet: &B,
    ) {
        let players = self.players.load();
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();

        for p in players.iter() {
            if except.contains(&p.gameprofile.id) {
                continue;
            }
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }

        if !java_recipients.is_empty() {
            let version = CURRENT_MC_VERSION;
            let mut buf = Vec::new();
            for meta in [
                Metadata::new(
                    pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMISATION,
                    skin_parts,
                ),
                Metadata::new(
                    pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMIZATION_ID,
                    skin_parts,
                ),
            ] {
                let _ = meta.write(&mut buf, &version);
            }
            buf.put_u8(255);
            let packet = CSetEntityMetadata::new(entity_id.into(), buf.into());
            Self::broadcast_java_clients(&packet, java_recipients.into_iter());
        }

        Self::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }

    /// Broadcasts a packet to all connected players within the world, excluding the specified players.
    ///
    /// Sends the specified packet to every player currently logged in to the world, excluding the players listed in the `except` parameter.
    ///
    /// **Note:** This function acquires a lock on the `current_players` map, ensuring thread safety.
    pub fn broadcast_packet_except<P: ClientPacket>(&self, except: &[uuid::Uuid], packet: &P) {
        let players = self.players.load();
        Self::broadcast_java_players(
            packet,
            players
                .iter()
                .filter(|candidate| !except.contains(&candidate.gameprofile.id)),
        );
    }

    pub fn spawn_particle(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        particle: Particle,
    ) {
        // Vanilla `ServerLevel.sendParticles` (overrideLimiter = false): 32.0 block 3D radius.
        const PARTICLE_RADIUS_SQ: f64 = 32.0 * 32.0;
        let players = self.players.load();
        if !players
            .iter()
            .any(|p| p.position().squared_distance_to_vec(&position) <= PARTICLE_RADIUS_SQ)
        {
            return;
        }
        let packet = CParticle::new(
            false,
            false,
            position,
            offset,
            max_speed,
            particle_count,
            VarInt(particle as i32),
            &[],
        );
        let recipients = players
            .iter()
            .filter(|p| p.position().squared_distance_to_vec(&position) <= PARTICLE_RADIUS_SQ);
        Self::broadcast_java_players(&packet, recipients);
    }

    /// Spawns `minecraft:block` particles textured like the given block state.
    pub fn spawn_block_particle(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        state_id: BlockStateId,
    ) {
        // Vanilla `ServerLevel.sendParticles` (overrideLimiter = false): 32.0 block 3D radius.
        const PARTICLE_RADIUS_SQ: f64 = 32.0 * 32.0;
        let players = self.players.load();
        if !players
            .iter()
            .any(|p| p.position().squared_distance_to_vec(&position) <= PARTICLE_RADIUS_SQ)
        {
            return;
        }
        let mut data = Vec::new();
        if VarInt(i32::from(state_id.vanilla_view().as_u16()))
            .encode(&mut data)
            .is_err()
        {
            return;
        }
        let packet = CParticle::new(
            false,
            false,
            position,
            offset,
            max_speed,
            particle_count,
            (pumpkin_data::particle::Particle::Block.to_id() as i32).into(),
            &data,
        );
        let recipients = players
            .iter()
            .filter(|p| p.position().squared_distance_to_vec(&position) <= PARTICLE_RADIUS_SQ);
        Self::broadcast_java_players(&packet, recipients);
    }

    pub fn spawn_block_crumble(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        particle_count: i32,
        state: BlockStateId,
    ) {
        let mut data = Vec::new();
        if VarInt(i32::from(state.as_u16())).encode(&mut data).is_err() {
            return;
        }
        let packet = CParticle::new(
            false,
            false,
            position,
            offset,
            0.0,
            particle_count,
            VarInt(Particle::BlockCrumble.to_id() as i32),
            &data,
        );
        self.broadcast_particle_in_range(&packet);
    }

    pub fn spawn_trail_particle(
        &self,
        position: Vector3<f64>,
        target: Vector3<f64>,
        color: i32,
        duration: i32,
        force: bool,
    ) {
        let mut data = Vec::with_capacity(33);
        data.extend_from_slice(&target.x.to_be_bytes());
        data.extend_from_slice(&target.y.to_be_bytes());
        data.extend_from_slice(&target.z.to_be_bytes());
        data.extend_from_slice(&color.to_be_bytes());
        if VarInt(duration).encode(&mut data).is_err() {
            return;
        }
        let packet = CParticle::new(
            force,
            force,
            position,
            Vector3::new(0.0, 0.0, 0.0),
            0.0,
            1,
            VarInt(Particle::Trail.to_id() as i32),
            &data,
        );
        self.broadcast_particle_in_range(&packet);
    }

    fn broadcast_particle_in_range(&self, packet: &CParticle<'_>) {
        let radius: f64 = if packet.force_spawn { 512.0 } else { 32.0 };
        let players = self.players.load();
        Self::broadcast_java_players(
            packet,
            players.iter().filter(|player| {
                player
                    .get_entity()
                    .block_pos
                    .load()
                    .to_centered_f64()
                    .squared_distance_to_vec(&packet.position)
                    < radius.powi(2)
            }),
        );
    }

    /// Spawns `minecraft:item` particles textured like `stack`.
    pub fn spawn_item_particle(
        &self,
        position: Vector3<f64>,
        offset: Vector3<f32>,
        max_speed: f32,
        particle_count: i32,
        stack: &ItemStack,
    ) {
        // Vanilla `ServerLevel.sendParticles` (overrideLimiter = false): 32.0 block 3D radius.
        const PARTICLE_RADIUS_SQ: f64 = 32.0 * 32.0;
        let players = self.players.load();
        if !players
            .iter()
            .any(|p| p.position().squared_distance_to_vec(&position) <= PARTICLE_RADIUS_SQ)
        {
            return;
        }
        let mut data = Vec::new();
        if ItemStackSerializer::from(stack.clone())
            .write_template_with_version(&mut data, &CURRENT_MC_VERSION)
            .is_err()
        {
            return;
        }
        let packet = CParticle::new(
            false,
            false,
            position,
            offset,
            max_speed,
            particle_count,
            (pumpkin_data::particle::Particle::Item.to_id() as i32).into(),
            &data,
        );
        let recipients = players
            .iter()
            .filter(|p| p.position().squared_distance_to_vec(&position) <= PARTICLE_RADIUS_SQ);
        Self::broadcast_java_players(&packet, recipients);
    }

    pub fn play_sound(&self, sound: Sound, category: SoundCategory, position: &Vector3<f64>) {
        self.play_sound_raw(sound as u16, category, position, 1.0, 1.0);
    }

    pub fn play_sound_event(
        &self,
        sound: &pumpkin_data::data_component_impl::IdOr<
            pumpkin_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        self.play_sound_event_fine(sound, category, position, 1.0, 1.0);
    }

    pub fn play_sound_event_fine(
        &self,
        sound: &pumpkin_data::data_component_impl::IdOr<
            pumpkin_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = rng().random::<i64>();
        let packet = CSoundEffect::new(
            data_to_proto_sound(sound),
            category,
            position,
            volume,
            pitch,
            seed,
        );
        self.broadcast_packet_all(&packet);
    }

    pub fn play_sound_event_expect(
        &self,
        player: &Player,
        sound: &pumpkin_data::data_component_impl::IdOr<
            pumpkin_data::data_component_impl::SoundEvent,
        >,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        let seed = rng().random::<i64>();
        let packet = CSoundEffect::new(
            data_to_proto_sound(sound),
            category,
            position,
            1.0,
            1.0,
            seed,
        );
        self.broadcast_packet_except(&[player.gameprofile.id], &packet);
    }

    pub fn play_sound_fine(
        &self,
        sound: Sound,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        self.play_sound_raw(sound as u16, category, position, volume, pitch);
    }

    /// Plays a custom sound event by identifier for all players in range.
    pub fn play_custom_sound(
        &self,
        sound_name: &str,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = rand::random::<i64>();
        let packet = CSoundEffect::new(
            pumpkin_protocol::IdOr::Value(pumpkin_protocol::SoundEvent {
                sound_name: sound_name.into(),
                range: None,
            }),
            category,
            position,
            volume,
            pitch,
            seed,
        );
        // Vanilla `SoundEvent.getRange(volume)`: 16.0 * max(1.0, volume), 3D Euclidean radius.
        let radius = 16.0 * f64::from(volume.max(1.0));
        let radius_sq = radius * radius;
        let players = self.players.load();
        let recipients = players
            .iter()
            .filter(|p| p.position().squared_distance_to_vec(position) < radius_sq);
        Self::broadcast_java_players(&packet, recipients);
    }

    /// Spawns a cluster of particles in the world for all players in range.
    pub fn spawn_particles(
        &self,
        particle: pumpkin_data::particle::Particle,
        pos: Vector3<f64>,
        count: u32,
        offset: Vector3<f32>,
        max_speed: f32,
    ) {
        // Vanilla `ServerLevel.sendParticles` (overrideLimiter = false): 32.0 block 3D radius.
        const PARTICLE_RADIUS_SQ: f64 = 32.0 * 32.0;
        let packet = CParticle::new(
            false,
            false,
            pos,
            offset,
            max_speed,
            count as i32,
            (particle.to_id() as i32).into(),
            &[],
        );
        let players = self.players.load();
        let recipients = players
            .iter()
            .filter(|p| p.position().squared_distance_to_vec(&pos) <= PARTICLE_RADIUS_SQ);
        Self::broadcast_java_players(&packet, recipients);
    }

    /// Plays a Bedrock level sound for players close enough to hear it.
    pub fn play_bedrock_level_sound(
        &self,
        sound_id: &str,
        position: &Vector3<f64>,
        extra_data: i32,
    ) {
        self.broadcast_bedrock_level_sound(sound_id, position, extra_data, "");
    }

    /// Plays a Bedrock level sound that the client resolves from the actor's sound definitions.
    pub fn play_bedrock_actor_sound(
        &self,
        sound_id: &str,
        position: &Vector3<f64>,
        actor_identifier: &str,
    ) {
        self.broadcast_bedrock_level_sound(sound_id, position, -1, actor_identifier);
    }

    fn broadcast_bedrock_level_sound(
        &self,
        sound_id: &str,
        position: &Vector3<f64>,
        extra_data: i32,
        actor_identifier: &str,
    ) {
        let packet = CLevelSoundEvent {
            sound_event: sound_id.to_string(),
            position: Vector3::new(position.x as f32, position.y as f32, position.z as f32),
            data: VarInt(extra_data),
            actor_identifier: actor_identifier.to_string(),
            is_baby: false,
            is_global: false,
            actor_unique_id: 0,
            fire_at_position: None,
        };
        let chunk_pos = BlockPos::floored_v(*position).chunk_position();

        for player in self.players.load().iter() {
            if is_within_chebyshev_distance(chunk_pos, player.get_entity().chunk_pos.load(), 1)
                && let ClientPlatform::Bedrock(client) = player.client.as_ref()
                && let Ok(data) = client.serialize_packet(&packet)
            {
                client.try_enqueue_packet(data);
            }
        }
    }

    pub fn play_sound_expect(
        &self,
        player: &Player,
        sound: Sound,
        category: SoundCategory,
        position: &Vector3<f64>,
    ) {
        self.play_sound_raw_expect(player, sound as u16, category, position, 1.0, 1.0);
    }

    pub fn play_sound_raw(
        &self,
        sound_id: u16,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        self.play_sound_raw_with_seed(
            sound_id,
            category,
            position,
            volume,
            pitch,
            rand::rng().random::<i64>(),
        );
    }

    pub fn play_sound_raw_with_seed(
        &self,
        sound_id: u16,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
        seed: i64,
    ) {
        // Vanilla `SoundEvent.getRange(volume)`: 16.0 * max(1.0, volume), 3D Euclidean radius.
        let radius = 16.0 * f64::from(volume.max(1.0));
        let radius_sq = radius * radius;
        let audible_chunks = f64::from(volume.max(1.0)).ceil() as i32;
        let chunk_pos = BlockPos::floored_v(*position).chunk_position();
        if audible_chunks <= 2
            && self.watched_sections_active.load(Ordering::Acquire)
            && !self.has_watching_player(chunk_pos)
        {
            return;
        }
        let players = self.players.load();
        if players.is_empty() {
            return;
        }
        if !players
            .iter()
            .any(|p| p.position().squared_distance_to_vec(position) < radius_sq)
        {
            return;
        }

        let packet = CSoundEffect::new(IdOr::Id(sound_id), category, position, volume, pitch, seed);

        let recipients = players
            .iter()
            .filter(|p| p.position().squared_distance_to_vec(position) < radius_sq);

        Self::broadcast_java_players(&packet, recipients);
    }

    pub fn play_sound_raw_expect(
        &self,
        player: &Player,
        sound_id: u16,
        category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
    ) {
        let seed = rand::rng().random::<i64>();
        let packet = CSoundEffect::new(IdOr::Id(sound_id), category, position, volume, pitch, seed);

        // Vanilla `SoundEvent.getRange(volume)`: 16.0 * max(1.0, volume), 3D Euclidean radius.
        let radius = 16.0 * f64::from(volume.max(1.0));
        let radius_sq = radius * radius;
        let players = self.players.load();
        let recipients = players.iter().filter(|p| {
            // Skip the expected player
            if p.gameprofile.id == player.gameprofile.id {
                return false;
            }
            p.position().squared_distance_to_vec(position) < radius_sq
        });

        Self::broadcast_java_players(&packet, recipients);
    }

    pub(crate) fn play_block_toggle_sound(&self, sound: Sound, position: BlockPos) {
        let sample = self
            .gameplay_random
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .next_f32();
        self.play_sound_fine(
            sound,
            SoundCategory::Blocks,
            &position.to_centered_f64(),
            1.0,
            sample * 0.1 + 0.9,
        );
    }

    pub fn play_block_sound(&self, sound: Sound, category: SoundCategory, position: BlockPos) {
        let new_vec = Vector3::new(
            f64::from(position.0.x) + 0.5,
            f64::from(position.0.y) + 0.5,
            f64::from(position.0.z) + 0.5,
        );
        self.play_sound(sound, category, &new_vec);
    }

    pub fn play_block_sound_expect(
        &self,
        player: &Player,
        sound: Sound,
        category: SoundCategory,
        position: BlockPos,
    ) {
        let new_vec = Vector3::new(
            f64::from(position.0.x) + 0.5,
            f64::from(position.0.y) + 0.5,
            f64::from(position.0.z) + 0.5,
        );
        self.play_sound_expect(player, sound, category, &new_vec);
    }

    fn tick_raids(self: &Arc<Self>) {
        // Save must see the manager before or after a tick, including wave changes.
        let snapshot = self
            .raid_snapshot_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut raids = {
            let mut guard = self
                .raids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let raids = std::mem::take(&mut *guard);
            // Callbacks can create new raids while the tick owns the existing ones.
            guard.next_id = raids.next_id;
            raids
        };
        while let Some(member) = self.loaded_raid_members.pop() {
            if let Some(entity) = member.upgrade() {
                raids.restore_raider(entity.as_ref());
            }
        }
        raids.tick(self);
        {
            let _raids_tick = self
                .raids_tick_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut raids = {
                let mut guard = self
                    .raids
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                std::mem::take(&mut *guard)
            };
            raids.tick(self);
            {
                let mut guard = self
                    .raids
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for (id, raid) in guard.raid_map.drain() {
                    raids.raid_map.insert(id, raid);
                }
                raids.next_id = raids.next_id.max(guard.next_id);
                *guard = raids;
            }
        };
        drop(snapshot);
        raid::dispatch_events(self);
    }

    #[expect(clippy::too_many_lines)]
    pub fn tick(self: &Arc<Self>, server: &Arc<Server>) -> Vec<(BlockPos, BlockStateId)> {
        const ENCODED_CHUNK_CACHE_MAX_ENTRIES: usize = 512;
        const ENCODED_CHUNK_CACHE_PRUNE_INTERVAL: u64 = 40;
        let start = std::time::Instant::now();

        self.flush_block_updates();
        // Scan newly loaded chunks for POIs before the packets, so `/locate poi` finds them.
        self.process_poi_chunks();
        // Vanilla `processPacketsAndTick` handles every player's queued packets before the level
        // tick advances time and runs scheduled ticks, and so before any player ticks.
        let t_packets = std::time::Instant::now();
        let inbound_players = self.players.load();
        if inbound_players.len() <= 16 {
            for player in inbound_players.iter() {
                player.process_inbound_packets();
            }
        } else {
            inbound_players.par_iter().for_each(|player| {
                player.process_inbound_packets();
            });
        }
        let packet_elapsed = t_packets.elapsed();
        // Vanilla `ServerLevel.tick` is handling the tick from its start through `runBlockEvents`.
        self.handling_tick.store(true, Ordering::Relaxed);
        let t_active = std::time::Instant::now();
        self.update_active_chunks();
        let active_elapsed = t_active.elapsed();
        self.large_explosions.tick(self);
        self.tick_environment();
        self.tick_raids();

        // Fast-path completely empty dimensions (e.g. idle Nether/End with no players,
        // loaded chunks, entities, scheduled ticks, block entities, or active dragon fight).
        let dragon_fight_idle = self.dragon_fight.as_ref().is_none_or(|fight| {
            fight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .active_arena_center()
                .is_none()
        });
        if inbound_players.is_empty()
            && self.players.load().is_empty()
            && self.entities.is_empty()
            && self.level.loaded_chunk_count() == 0
            && self.tickable_block_entities.is_empty()
            && dragon_fight_idle
            && self.level.chunks_with_scheduled_ticks.is_empty()
        {
            self.handling_tick.store(false, Ordering::Relaxed);
            self.sleep_tick.fetch_add(1, Ordering::Release);
            return Vec::new();
        }

        let t_chunks = std::time::Instant::now();
        let content_random_ticks = self.tick_chunks();
        let chunk_elapsed = t_chunks.elapsed();

        // After player packets and scheduled ticks, before entities, like vanilla: a block
        // placed by a packet is already there when an event queued last tick runs.
        let t_events = std::time::Instant::now();
        self.flush_block_updates();
        self.flush_synced_block_events();
        self.handling_tick.store(false, Ordering::Relaxed);
        let events_elapsed = t_events.elapsed();

        let players = self.players.load();
        let player_count = players.len();

        let suppress_parallel_light = self.level.light_engine.suppress_parallel_flush();
        let t_players = std::time::Instant::now();
        if players.len() <= 16 {
            let _chunk_cache = self.enter_chunk_lookup_cache();
            for player in players.iter() {
                player.tick(server);
            }
        } else {
            players.par_iter().for_each_init(
                || self.enter_chunk_lookup_cache(),
                |_cache, player| {
                    player.tick(server);
                },
            );
        }
        if self.encoded_chunk_cache_dirty.load(Ordering::Acquire) {
            if player_count <= 1 {
                if self.encoded_chunk_cache_dirty.swap(false, Ordering::AcqRel) {
                    self.encoded_chunk_cache.clear();
                    if self.encoded_chunk_cache.capacity() > 64 {
                        self.encoded_chunk_cache.shrink_to_fit();
                    }
                }
            } else if self.encoded_chunk_cache.len() > ENCODED_CHUNK_CACHE_MAX_ENTRIES
                || self
                    .sleep_tick
                    .load(Ordering::Relaxed)
                    .is_multiple_of(ENCODED_CHUNK_CACHE_PRUNE_INTERVAL)
            {
                self.encoded_chunk_cache.retain(|_, cached| {
                    cached
                        .chunk_ref
                        .upgrade()
                        .is_some_and(|c| c.revision.load(Ordering::Acquire) == cached.revision)
                });
                if self.encoded_chunk_cache.len() > ENCODED_CHUNK_CACHE_MAX_ENTRIES {
                    self.encoded_chunk_cache.clear();
                }
                if self.encoded_chunk_cache.is_empty() {
                    self.encoded_chunk_cache_dirty
                        .store(false, Ordering::Release);
                    if !self.encoded_chunk_cache.is_empty() {
                        self.encoded_chunk_cache_dirty
                            .store(true, Ordering::Release);
                    } else if self.encoded_chunk_cache.capacity() > 64 {
                        self.encoded_chunk_cache.shrink_to_fit();
                    }
                }
            }
        }
        // Vanilla `ServerPlayer.pushEntities`: one player after another, not while frozen
        if server.tick_rate_manager.runs_normally() {
            for player in players.iter() {
                player.push_entities();
            }
        }
        // One player after another, before entities move, like vanilla `doTick` after the
        // level tick
        for player in players.iter() {
            touch_entities(self, player);
        }
        let player_elapsed = t_players.elapsed();

        self.drain_pending_portal_teleports();

        let entity_count = self.entities.len();
        let active_chunks: Arc<rustc_hash::FxHashSet<Vector2<i32>>> = Arc::clone(
            &self
                .active_chunks
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let active_loaded_chunks = self.active_loaded_chunks_set();

        let t_entities = std::time::Instant::now();
        let current_sleep_tick = self.current_sleep_tick();
        let has_minecart = {
            let info = self.level_info.load();
            // Rideable minecarts can board entities. Command block minecarts can
            // mount them or change difficulty during their turn.
            self.entity_type_count(&EntityType::MINECART) > 0
                || (info.game_rules.command_blocks_work
                    && self.entity_type_count(&EntityType::COMMAND_BLOCK_MINECART) > 0)
        };
        let allow_sleeping =
            !has_minecart && !entity_islands::plugins_observe_entity_ticks(&server.plugin_manager);
        let (tickable, idle_entities): sleeping_entities::PreparedEntityTick = {
            let mut scheduler = self
                .sleeping_scheduler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if allow_sleeping
                && scheduler.has_sleeping()
                && self.collidable_entity_count.load(Relaxed) != 0
            {
                self.wake_sleeping_near_collidables();
            }
            scheduler.prepare_tick(
                self,
                &active_loaded_chunks,
                &players,
                current_sleep_tick,
                allow_sleeping,
            )
        };
        // A hit can write resin at a distant heart even when the protector itself is idle.
        // Skip the store scan in worlds without Creakings.
        let mut passive_writes = Vec::new();
        let mut serial_mob = false;
        if self.entity_type_count(&EntityType::CREAKING) != 0 {
            let plugins = &server.plugin_manager;
            let observes_blocks = entity_islands::plugins_observe_passive_block_writes(plugins);
            for entity in self.entities.load().iter() {
                let base = entity.get_entity();
                if base.entity_type != &EntityType::CREAKING {
                    continue;
                }
                let Some(mob) = entity.get_mob() else {
                    continue;
                };
                let active = self.creaking_tick_active(mob, &active_loaded_chunks);
                let writes = mob.passive_block_writes();
                if (active || writes.is_some()) && mob.requires_serial_tick(plugins) {
                    serial_mob = true;
                }
                if let Some(writes) = writes {
                    serial_mob |= observes_blocks;
                    passive_writes.push((base.entity_id, writes));
                }
            }
        }
        let despawns_in_peaceful = |entity: &dyn EntityBase| {
            !entity.get_entity().entity_type.allowed_in_peaceful && entity.get_mob().is_some()
        };
        let needs_ordered_entity_ticks = if has_minecart || serial_mob {
            true
        } else if !tickable.is_empty() && self.level_info.load().difficulty == Difficulty::Peaceful
        {
            let check = |entity: &Arc<dyn EntityBase>| despawns_in_peaceful(entity.as_ref());
            if tickable.len() >= 32_768 {
                tickable.par_iter().any(check)
            } else {
                tickable.iter().any(check)
            }
        } else {
            false
        };
        // Discarding a mob can dismount riders and release a leash at a saved position.
        // Entities that can affect each other tick in list order; separate islands run in
        // parallel.
        let islands_config = &server.advanced_config.world.entity_islands;
        let plan_islands = !tickable.is_empty()
            && !needs_ordered_entity_ticks
            && !entity_islands::plugins_observe_entity_ticks(&server.plugin_manager)
            && self
                .island_schedule
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .should_plan(tickable.len());
        let tick_plan = if plan_islands && !tickable.is_empty() {
            let (mut isolated_indices, mut active_indices) = if tickable.len() >= 2_048 {
                let flags: Vec<bool> = tickable
                    .par_iter()
                    .with_min_len(512)
                    .map(|entity| entity.is_trivially_isolated())
                    .collect();
                let mut iso = Vec::with_capacity(flags.len());
                let mut act = Vec::new();
                for (i, is_iso) in flags.into_iter().enumerate() {
                    if is_iso {
                        iso.push(i);
                    } else {
                        act.push(i);
                    }
                }
                (iso, act)
            } else {
                let mut iso = Vec::with_capacity(tickable.len());
                let mut act = Vec::new();
                for (i, entity) in tickable.iter().enumerate() {
                    if entity.is_trivially_isolated() {
                        iso.push(i);
                    } else {
                        act.push(i);
                    }
                }
                (iso, act)
            };

            if passive_writes.is_empty() && active_indices.is_empty() {
                let parallel = self
                    .island_schedule
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record_plan(1);
                if parallel {
                    EntityTickPlan::AllIsolated
                } else {
                    EntityTickPlan::Serial
                }
            } else if passive_writes.is_empty()
                && isolated_indices.len() >= 128
                && active_indices.len() * 4 <= tickable.len()
            {
                let split_result = (|| {
                    let mut reports = Vec::with_capacity(active_indices.len());
                    let mut block_write_checks = Vec::with_capacity(active_indices.len());
                    {
                        let _chunk_cache = self.enter_chunk_lookup_cache();
                        let _contact_cache = entity_islands::ContactSectionCacheGuard::enter();
                        for &idx in &active_indices {
                            let entity = tickable[idx].as_ref();
                            let report = entity_islands::EntityReach::of(entity, islands_config);
                            let check = report.block_write_check(entity);
                            reports.push(report);
                            block_write_checks.push(check);
                        }
                    }
                    let (mut reaches, mut flags) =
                        entity_islands::resolve_with_flags(reports, islands_config)?;
                    if flags.has_block_writes {
                        let _chunk_cache = self.enter_chunk_lookup_cache();
                        let _contact_cache = entity_islands::ContactSectionCacheGuard::enter();
                        flags.has_block_writes = entity_islands::prune_block_writes(
                            self,
                            &mut reaches,
                            &block_write_checks,
                            &passive_writes,
                        )?;
                    }
                    let mut hazard_boxes = Vec::new();
                    let mut hazard_union: Option<BoundingBox> = None;
                    let mut push_hazard = |bb: BoundingBox| {
                        hazard_boxes.push(bb);
                        hazard_union = Some(hazard_union.map_or(bb, |u| BoundingBox {
                            min: Vector3::new(
                                u.min.x.min(bb.min.x),
                                u.min.y.min(bb.min.y),
                                u.min.z.min(bb.min.z),
                            ),
                            max: Vector3::new(
                                u.max.x.max(bb.max.x),
                                u.max.y.max(bb.max.y),
                                u.max.z.max(bb.max.z),
                            ),
                        }));
                    };
                    let mut linked_ids: FxHashSet<i32> = FxHashSet::default();
                    for reach in &reaches {
                        if reach.reads_entities {
                            push_hazard(reach.entities);
                        }
                        if let Some(bw) = reach.block_writes {
                            push_hazard(bw.expand(1.0, 2.0, 1.0));
                        }
                        if !reach.links.is_empty() {
                            linked_ids.extend(reach.links.iter().copied());
                        }
                    }
                    if hazard_union.is_some() || !linked_ids.is_empty() {
                        let hazard_grid = (hazard_boxes.len() > 8).then(|| {
                            let mut grid: rustc_hash::FxHashMap<(i32, i32), Vec<usize>> =
                                rustc_hash::FxHashMap::default();
                            for (hi, h) in hazard_boxes.iter().enumerate() {
                                let min_cx = (h.min.x.floor() as i32) >> 2;
                                let max_cx = (h.max.x.floor() as i32) >> 2;
                                let min_cz = (h.min.z.floor() as i32) >> 2;
                                let max_cz = (h.max.z.floor() as i32) >> 2;
                                for cx in min_cx..=max_cx {
                                    for cz in min_cz..=max_cz {
                                        grid.entry((cx, cz)).or_default().push(hi);
                                    }
                                }
                            }
                            grid
                        });
                        let mut disjoint = Vec::with_capacity(isolated_indices.len());
                        for idx in std::mem::take(&mut isolated_indices) {
                            let base = tickable[idx].get_entity();
                            let bb = base.bounding_box.load();
                            let is_linked =
                                !linked_ids.is_empty() && linked_ids.contains(&base.entity_id);
                            let hits_hazard = !is_linked
                                && hazard_union.is_some_and(|u| u.intersects(&bb))
                                && hazard_grid.as_ref().map_or_else(
                                    || hazard_boxes.iter().any(|h| h.intersects(&bb)),
                                    |grid| {
                                        let min_cx = (bb.min.x.floor() as i32) >> 2;
                                        let max_cx = (bb.max.x.floor() as i32) >> 2;
                                        let min_cz = (bb.min.z.floor() as i32) >> 2;
                                        let max_cz = (bb.max.z.floor() as i32) >> 2;
                                        for cx in min_cx..=max_cx {
                                            for cz in min_cz..=max_cz {
                                                if let Some(indices) = grid.get(&(cx, cz))
                                                    && indices
                                                        .iter()
                                                        .any(|&hi| hazard_boxes[hi].intersects(&bb))
                                                {
                                                    return true;
                                                }
                                            }
                                        }
                                        false
                                    },
                                );
                            if is_linked || hits_hazard {
                                active_indices.push(idx);
                                reaches.push(entity_islands::TickReach {
                                    body: bb,
                                    entities: bb,
                                    reads_entities: false,
                                    players: bb,
                                    block_reads: bb.expand(1.0, 1.0, 1.0),
                                    block_writes: None,
                                    global: false,
                                    links: Vec::new(),
                                });
                            } else {
                                disjoint.push(idx);
                            }
                        }
                        isolated_indices = disjoint;
                    }
                    let ids: Vec<i32> = if cfg!(debug_assertions)
                        || flags.has_links
                        || !passive_writes.is_empty()
                    {
                        active_indices
                            .iter()
                            .map(|&idx| tickable[idx].get_entity().entity_id)
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let player_bodies: Vec<_> = players
                        .iter()
                        .map(|player| (player.get_entity().entity_id, pickup_body(player).0))
                        .collect();
                    let mut active_islands = entity_islands::partition_reaches(
                        &ids,
                        &reaches,
                        &idle_entities,
                        &player_bodies,
                        flags,
                        &passive_writes,
                    )?;
                    active_islands.coalesce((rayon::current_num_threads() * 4).clamp(16, 128));
                    if active_islands.len() <= 512 {
                        active_islands.sort_by_len_desc();
                    }
                    Some(active_islands)
                })();
                let parallel = self
                    .island_schedule
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record_plan(
                        split_result
                            .as_ref()
                            .map_or(tickable.len(), entity_islands::Islands::max_island_len),
                    );
                split_result
                    .filter(|_| parallel)
                    .map_or(EntityTickPlan::Serial, |active_islands| {
                        EntityTickPlan::Split {
                            isolated: isolated_indices,
                            active_indices,
                            active_islands: Some(active_islands),
                        }
                    })
            } else {
                let islands = (|| {
                    let (reports, block_write_checks) = if tickable.len() >= 256 {
                        let chunk_pairs: Vec<(Vec<_>, Vec<_>)> = tickable
                            .par_chunks(128)
                            .map_init(
                                || {
                                    (
                                        self.enter_chunk_lookup_cache(),
                                        entity_islands::ContactSectionCacheGuard::enter(),
                                    )
                                },
                                |_guards, chunk| {
                                    let mut reps = Vec::with_capacity(chunk.len());
                                    let mut checks = Vec::with_capacity(chunk.len());
                                    for entity in chunk {
                                        let report = entity_islands::EntityReach::of(
                                            entity.as_ref(),
                                            islands_config,
                                        );
                                        let check = report.block_write_check(entity.as_ref());
                                        reps.push(report);
                                        checks.push(check);
                                    }
                                    (reps, checks)
                                },
                            )
                            .collect();
                        let mut reps = Vec::with_capacity(tickable.len());
                        let mut checks = Vec::with_capacity(tickable.len());
                        for (r, c) in chunk_pairs {
                            reps.extend(r);
                            checks.extend(c);
                        }
                        (reps, checks)
                    } else {
                        let _chunk_cache = self.enter_chunk_lookup_cache();
                        let _contact_cache = entity_islands::ContactSectionCacheGuard::enter();
                        let mut reps = Vec::with_capacity(tickable.len());
                        let mut checks = Vec::with_capacity(tickable.len());
                        for entity in &tickable {
                            let report =
                                entity_islands::EntityReach::of(entity.as_ref(), islands_config);
                            let check = report.block_write_check(entity.as_ref());
                            reps.push(report);
                            checks.push(check);
                        }
                        (reps, checks)
                    };
                    let (mut reaches, mut flags) =
                        entity_islands::resolve_with_flags(reports, islands_config)?;
                    if flags.has_block_writes {
                        let _chunk_cache = self.enter_chunk_lookup_cache();
                        let _contact_cache = entity_islands::ContactSectionCacheGuard::enter();
                        flags.has_block_writes = entity_islands::prune_block_writes(
                            self,
                            &mut reaches,
                            &block_write_checks,
                            &passive_writes,
                        )?;
                    }
                    let ids: Vec<i32> = if cfg!(debug_assertions)
                        || flags.has_links
                        || !passive_writes.is_empty()
                    {
                        if tickable.len() >= 32_768 {
                            tickable
                                .par_iter()
                                .map(|entity| entity.get_entity().entity_id)
                                .collect()
                        } else {
                            tickable
                                .iter()
                                .map(|entity| entity.get_entity().entity_id)
                                .collect()
                        }
                    } else {
                        Vec::new()
                    };
                    // Includes the vehicle, like the pickup area.
                    let player_bodies: Vec<_> = players
                        .iter()
                        .map(|player| (player.get_entity().entity_id, pickup_body(player).0))
                        .collect();
                    let mut islands = entity_islands::partition_reaches(
                        &ids,
                        &reaches,
                        &idle_entities,
                        &player_bodies,
                        flags,
                        &passive_writes,
                    )?;
                    islands.coalesce((rayon::current_num_threads() * 2).clamp(8, 32));
                    // Start the largest islands first when island count is small enough to matter.
                    if islands.len() <= 512 {
                        islands.sort_by_len_desc();
                    }
                    Some(islands)
                })();
                let parallel = self
                    .island_schedule
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record_plan(
                        islands
                            .as_ref()
                            .map_or(tickable.len(), entity_islands::Islands::max_island_len),
                    );
                islands
                    .filter(|_| parallel)
                    .map_or(EntityTickPlan::Serial, EntityTickPlan::Full)
            }
        } else {
            EntityTickPlan::Serial
        };
        let removal_batch = self.entity_tracker.enter_removal_batch();
        if !tickable.is_empty() {
            let first_order = self.level.reserve_entity_tick_orders(tickable.len());
            let set_turn_order = |index: usize| {
                order::set_entity_order(Some(
                    first_order + index as u64 * order::ORDERS_PER_ENTITY,
                ));
            };

            let discard_peaceful_mob = |index: usize| {
                // Use the mob's original turn order for spawns and scheduled block or fluid ticks.
                let entity = &tickable[index];
                set_turn_order(index);
                if self.discard_entity(entity.as_ref()) {
                    let base = entity.get_entity();
                    let _mutation = base.checkpoint_mutation();
                    // Java advances the tick count and handles the leash after discarding the mob.
                    base.tick_count.fetch_add(1, Relaxed);
                    base.tick_leash(entity.as_ref());
                    // Release the holder even when a plugin vetoes the lead drop.
                    base.remove_leash();
                }
            };
            let should_discard = |index: usize| {
                self.level_info.load().difficulty == Difficulty::Peaceful
                    && despawns_in_peaceful(tickable[index].as_ref())
            };
            let tick_snapshot = {
                let lt = self
                    .level_time
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.tick_world_age_snapshot.store(lt.world_age, Relaxed);
                self.tick_time_of_day_snapshot
                    .store(lt.time_of_day, Relaxed);
                drop(lt);
                let has_raids = !self
                    .raids
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .raid_map
                    .is_empty();
                self.tick_has_raids_snapshot.store(has_raids, Relaxed);
                self.tick_snapshot_active.store(true, Ordering::Release);
                EntityTickSnapshotGuard { world: self }
            };
            let run_islands_mapped =
                |islands: &entity_islands::Islands, index_map: Option<&[usize]>| {
                    // A late switch to Peaceful can require removals with unbounded effects.
                    // Skip the mob's turn. Other entities can still find, damage, or kill it
                    // before the serial discard runs.
                    let deferred = std::sync::Mutex::new(Vec::new());
                    let run_island = |island: &[usize]| {
                        let island_ticking = std::cell::OnceCell::new();
                        for &local_idx in island {
                            let index = index_map.map_or(local_idx, |m| m[local_idx]);
                            let entity = &tickable[index];
                            let base = entity.get_entity();
                            if base.is_removed() {
                                continue;
                            }
                            if should_discard(index) {
                                deferred
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .push(index);
                                continue;
                            }
                            // Vanilla still checks despawn at the rider's own slot. Its gameplay
                            // tick happens when its vehicle reaches the passenger tree in the same island.
                            if base.get_vehicle().is_some_and(|vehicle| {
                                let vehicle_can_tick_passengers =
                                    vehicle.get_player().is_none() || vehicle.is_passenger();
                                let vehicle = vehicle.get_entity();
                                vehicle_can_tick_passengers
                                    && !vehicle.is_removed()
                                    && vehicle.has_passenger(base.entity_id)
                            }) {
                                continue;
                            }
                            #[cfg(debug_assertions)]
                            entity_islands::enter(islands, base.entity_id);
                            set_turn_order(index);
                            tick_entity(entity.as_ref(), server);
                            if !base.is_removed() && base.has_passengers() {
                                let ticking = island_ticking.get_or_init(|| {
                                    island
                                        .iter()
                                        .map(|&i| {
                                            let real_i = index_map.map_or(i, |m| m[i]);
                                            tickable[real_i].get_entity().entity_id
                                        })
                                        .collect()
                                });
                                tick_passengers(entity.as_ref(), ticking, server);
                            }
                        }
                        order::set_entity_order(None);
                        #[cfg(debug_assertions)]
                        entity_islands::leave();
                    };
                    let island_count = islands.len();
                    if island_count <= 1 || tickable.len() < 16 {
                        let _cache = self.enter_chunk_lookup_cache();
                        for i in 0..island_count {
                            run_island(islands.island(i));
                        }
                    } else if island_count <= 256 {
                        (0..island_count)
                            .into_par_iter()
                            .with_max_len(1)
                            .for_each_init(
                                || self.enter_chunk_lookup_cache(),
                                |_cache, i| run_island(islands.island(i)),
                            );
                    } else {
                        (0..island_count).into_par_iter().for_each_init(
                            || self.enter_chunk_lookup_cache(),
                            |_cache, i| run_island(islands.island(i)),
                        );
                    }
                    let mut deferred = deferred
                        .into_inner()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    deferred.sort_unstable();
                    for index in deferred {
                        discard_peaceful_mob(index);
                    }
                };
            match tick_plan {
                EntityTickPlan::AllIsolated => {
                    let chunk_size =
                        (tickable.len() / (rayon::current_num_threads() * 2).clamp(4, 32)).max(256);
                    tickable
                        .par_chunks(chunk_size)
                        .enumerate()
                        .for_each(|(chunk_idx, chunk)| {
                            let base_index = chunk_idx * chunk_size;
                            for (offset, entity) in chunk.iter().enumerate() {
                                if entity.get_entity().is_removed() {
                                    continue;
                                }
                                set_turn_order(base_index + offset);
                                tick_entity_isolated(entity.as_ref(), server);
                            }
                            order::set_entity_order(None);
                        });
                }
                EntityTickPlan::Split {
                    isolated,
                    active_indices,
                    active_islands,
                } => {
                    if !isolated.is_empty() {
                        let chunk_size = (isolated.len()
                            / (rayon::current_num_threads() * 2).clamp(4, 32))
                        .max(256);
                        isolated.par_chunks(chunk_size).for_each(|chunk| {
                            for &index in chunk {
                                let entity = &tickable[index];
                                if entity.get_entity().is_removed() {
                                    continue;
                                }
                                set_turn_order(index);
                                tick_entity_isolated(entity.as_ref(), server);
                            }
                            order::set_entity_order(None);
                        });
                    }
                    if let Some(islands) = active_islands {
                        run_islands_mapped(&islands, Some(&active_indices));
                    }
                }
                EntityTickPlan::Full(islands) => {
                    run_islands_mapped(&islands, None);
                }
                EntityTickPlan::Serial => {
                    let _chunk_cache = self.enter_chunk_lookup_cache();
                    let ticking = std::cell::OnceCell::new();
                    for (index, entity) in tickable.iter().enumerate() {
                        let base = entity.get_entity();
                        if base.is_removed() {
                            continue;
                        }
                        if should_discard(index) {
                            discard_peaceful_mob(index);
                            continue;
                        }
                        // Vanilla still checks despawn at the rider's own slot. Its gameplay
                        // tick happens when its vehicle reaches the passenger tree.
                        if base.get_vehicle().is_some_and(|vehicle| {
                            // A plugin can mount an entity on a player. A root player runs in
                            // the player phase, so its passenger still needs a list turn.
                            let vehicle_can_tick_passengers =
                                vehicle.get_player().is_none() || vehicle.is_passenger();
                            let vehicle = vehicle.get_entity();
                            vehicle_can_tick_passengers
                                && !vehicle.is_removed()
                                && vehicle.has_passenger(base.entity_id)
                        }) {
                            continue;
                        }
                        set_turn_order(index);
                        tick_entity(entity.as_ref(), server);
                        if !base.is_removed() && base.has_passengers() {
                            let ticking = ticking.get_or_init(|| {
                                tickable
                                    .iter()
                                    .map(|entity| entity.get_entity().entity_id)
                                    .collect()
                            });
                            tick_passengers(entity.as_ref(), ticking, server);
                        }
                    }
                }
            }
            order::set_entity_order(None);
            drop(tick_snapshot);
            self.order_tick_spawns();
        }
        self.sleep_tick.fetch_add(1, Ordering::Release);
        // Native interaction callbacks may touch any entity or block. Run them in entity
        // order on the world thread after the independent islands have joined.
        if self.entity_type_count(&EntityType::FALLING_BLOCK) > 0
            || self.entity_type_count(&EntityType::INTERACTION) > 0
        {
            for entity in &tickable {
                if entity.get_entity().entity_type == &EntityType::FALLING_BLOCK
                    && let Some(falling) = entity
                        .cast_any()
                        .downcast_ref::<crate::entity::falling::FallingEntity>()
                {
                    falling.finish_content_landing();
                }
                crate::entity::interaction::tick_behavior(entity.as_ref());
            }
        }
        let entity_elapsed = t_entities.elapsed();

        // Flush batched `CRemoveEntities` packets before entity tracker updates.
        drop(removal_batch);
        // Like vanilla `sendChanges`: before the next tick's packets
        for player in players.iter() {
            player.send_velocity_changes();
        }
        self.entity_tracker.update_all(self);

        let t_be = std::time::Instant::now();
        let cached_be = if self.tickable_block_entities.is_empty() {
            None
        } else {
            // A checkpoint can retire the idle snapshot. Take the tick fence before
            // cloning it so a waiting tick cannot later use a removed inventory.
            let ticks = self
                .block_entity_tick_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ac_gen = self.active_chunks_gen.load(Ordering::Acquire);
            let be_gen = self.tickable_be_gen.load(Ordering::Acquire);
            let mut cache = self
                .active_tickable_be_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.0 != ac_gen || cache.1 != be_gen {
                let mut list = Vec::new();
                let mut has_moving = false;
                let be_chunks = self.tickable_block_entities.len();
                if be_chunks < active_chunks.len() {
                    for chunk_block_entities in &self.tickable_block_entities {
                        if active_chunks.contains(chunk_block_entities.key()) {
                            for be in chunk_block_entities.values() {
                                has_moving |= MovingBlocks::is_moving_block(be.as_ref());
                                list.push(Arc::clone(be));
                            }
                        }
                    }
                } else {
                    for chunk_pos in active_chunks.iter() {
                        if let Some(chunk_block_entities) =
                            self.tickable_block_entities.get(chunk_pos)
                        {
                            for be in chunk_block_entities.values() {
                                has_moving |= MovingBlocks::is_moving_block(be.as_ref());
                                list.push(Arc::clone(be));
                            }
                        }
                    }
                }
                cache.2 = Arc::from(list);
                cache.3 = has_moving;
                cache.0 = ac_gen;
                cache.1 = be_gen;
            }
            (!cache.2.is_empty()).then(|| (Arc::clone(&cache.2), cache.3, ticks))
        };
        let mut block_entity_count = 0usize;
        if let Some((snapshot, has_moving_be, block_entity_ticks)) = cached_be {
            let block_entities = snapshot.as_ref();
            let mut any_comparator_dirty = false;
            let mut any_dirty = false;
            let serial_hoppers: Vec<_> = {
                fn tick_be_chunk<'a>(
                    world: &Arc<World>,
                    chunk: &'a [Arc<dyn BlockEntity>],
                ) -> (Vec<&'a Arc<dyn BlockEntity>>, usize, bool, bool) {
                    let _mutation_batch = world.enter_block_mutation_batch();
                    let _chunk_cache = world.enter_chunk_lookup_cache();
                    let mut hoppers = Vec::new();
                    let mut ticked = 0usize;
                    let mut comp_dirty = false;
                    let mut dirty = false;
                    for be in chunk {
                        if !be.needs_tick() {
                            continue;
                        }
                        ticked += 1;
                        // Moving blocks and game event listeners tick serially below.
                        if MovingBlocks::is_moving_block(be.as_ref())
                            || be.game_event_listener().is_some()
                        {
                            continue;
                        }
                        if be
                            .as_any()
                            .downcast_ref::<crate::block::entities::hopper::HopperBlockEntity>()
                            .is_some_and(|hopper| hopper.has_journaled_content_endpoint(world))
                        {
                            hoppers.push(be);
                        } else {
                            be.tick(world);
                            comp_dirty |= be.is_comparator_dirty();
                            dirty |= be.is_dirty();
                        }
                    }
                    (hoppers, ticked, comp_dirty, dirty)
                }
                let _watch_guard = self.enter_watched_sections_snapshot();
                if block_entities.len() <= 256 {
                    let (hoppers, ticked, comp_dirty, dirty) = tick_be_chunk(self, block_entities);
                    block_entity_count = ticked;
                    any_comparator_dirty = comp_dirty;
                    any_dirty = dirty;
                    hoppers
                } else {
                    let parts: Vec<_> = block_entities
                        .par_chunks(64)
                        .map(|chunk| tick_be_chunk(self, chunk))
                        .collect();
                    let mut hoppers = Vec::new();
                    for (h, ticked, comp_dirty, dirty) in parts {
                        hoppers.extend(h);
                        block_entity_count += ticked;
                        any_comparator_dirty |= comp_dirty;
                        any_dirty |= dirty;
                    }
                    hoppers
                }
            };
            // A journaled hopper needs to checkpoint its own inventory. Run it
            // only after the parallel workers finish, still under the same fence.
            if !serial_hoppers.is_empty() {
                self.with_serial_block_entity_ticks(&block_entity_ticks, || {
                    for be in serial_hoppers {
                        be.tick(self);
                        any_comparator_dirty |= be.is_comparator_dirty();
                        any_dirty |= be.is_dirty();
                    }
                });
            }
            // Moving blocks push entities, so they tick one at a time like vanilla.
            if has_moving_be || !self.moving_blocks.is_empty() {
                let moving: Vec<_> = block_entities
                    .iter()
                    .filter(|be| be.needs_tick() && MovingBlocks::is_moving_block(be.as_ref()))
                    .collect();
                if self.moving_blocks.is_empty() {
                    for be in moving {
                        be.tick(self);
                        any_comparator_dirty |= be.is_comparator_dirty();
                        any_dirty |= be.is_dirty();
                    }
                } else {
                    self.moving_blocks.tick(self, moving);
                    any_comparator_dirty = true;
                    any_dirty = true;
                }
            }
            if self.block_game_event_listener_count.load(Ordering::Relaxed) != 0 {
                for be in block_entities {
                    if be.needs_tick() && be.game_event_listener().is_some() {
                        be.tick(self);
                        any_comparator_dirty |= be.is_comparator_dirty();
                        any_dirty |= be.is_dirty();
                    }
                }
            }
            drop(block_entity_ticks);
            // Drained after all ticks, so changes (hopper -> chest) land in the same tick.
            if any_comparator_dirty {
                self.flush_comparator_updates(block_entities);
            }
            if any_dirty {
                self.flush_dirty_block_entities(block_entities);
            }
        }
        if self.level.chunk_save_hook.load().is_none() {
            self.attach_level_hooks();
        }
        let block_entity_elapsed = t_be.elapsed();

        drop(suppress_parallel_light);
        let t_light = std::time::Instant::now();
        self.level.light_engine.flush_updates(&self.level);
        let light_elapsed = t_light.elapsed();

        self.level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send_change();

        if let Some(ref fight_mutex) = self.dragon_fight {
            dragon_fight::DragonFight::tick(fight_mutex, self);
        }

        let total_elapsed = start.elapsed();
        if total_elapsed.as_millis() > 50 {
            debug!(
                "Slow Tick [{}ms]: Events: {:?} | Packets: {:?} | Active: {:?} | Chunks: {:?} | Players({}): {:?} | Entities({}): {:?} | Block Entities({}): {:?} | Light: {:?}",
                total_elapsed.as_millis(),
                events_elapsed,
                packet_elapsed,
                active_elapsed,
                chunk_elapsed,
                player_count,
                player_elapsed,
                entity_count,
                entity_elapsed,
                block_entity_count,
                block_entity_elapsed,
                light_elapsed,
            );
        }
        content_random_ticks
    }

    #[inline]
    pub(crate) fn entity_may_be_collidable(entity: &dyn EntityBase) -> bool {
        entity.is_collidable(None) || entity.get_entity().entity_type == &EntityType::HAPPY_GHAST
    }

    #[inline]
    #[must_use]
    pub fn has_collidable_entity_near(&self, area: &BoundingBox) -> bool {
        self.collidable_entity_count.load(Relaxed) != 0
            && self
                .entity_index
                .has_collidable_in_box(&self.entities, area)
    }

    pub(crate) fn visit_collidables_at_box(
        &self,
        area: &BoundingBox,
        mut visit: impl FnMut(&Arc<dyn EntityBase>),
    ) {
        if self.collidable_entity_count.load(Relaxed) == 0 {
            return;
        }
        self.entity_index
            .visit_collidables_in_box(&self.entities, *area, |entity| {
                entity_islands::check_reached(entity.get_entity().entity_id);
                visit(&entity);
                std::ops::ControlFlow::Continue(())
            });
    }

    pub(crate) fn any_collidable_at_box(
        &self,
        area: &BoundingBox,
        mut predicate: impl FnMut(&Arc<dyn EntityBase>) -> bool,
    ) -> bool {
        if self.collidable_entity_count.load(Relaxed) == 0 {
            return false;
        }
        let mut found = false;
        self.entity_index
            .visit_collidables_in_box(&self.entities, *area, |entity| {
                entity_islands::check_reached(entity.get_entity().entity_id);
                if predicate(&entity) {
                    found = true;
                    std::ops::ControlFlow::Break(())
                } else {
                    std::ops::ControlFlow::Continue(())
                }
            });
        found
    }

    fn wake_sleeping_near_collidables(&self) {
        let boxes = self.entity_index.collidable_boxes(&self.entities);
        for bb in boxes {
            let wake_area = bb.expand(2.0, 2.0, 2.0);
            for entity in self.entity_index.query(&self.entities, wake_area) {
                let base = entity.get_entity();
                if base.is_sleeping() {
                    base.wake_from_sleep();
                }
            }
        }
    }

    #[inline]
    pub(crate) fn entity_type_count(&self, entity_type: &EntityType) -> usize {
        self.entity_type_counts
            .get(usize::from(entity_type.id))
            .map_or(usize::MAX, |c| c.load(Relaxed))
    }

    #[inline]
    fn inc_entity_type_count(&self, entity_type: &EntityType) {
        if let Some(slot) = self.entity_type_counts.get(usize::from(entity_type.id)) {
            slot.fetch_add(1, Relaxed);
        }
    }

    #[inline]
    fn dec_entity_type_count(&self, entity_type: &EntityType) {
        if let Some(slot) = self.entity_type_counts.get(usize::from(entity_type.id)) {
            let _ = slot.fetch_update(Relaxed, Relaxed, |c| Some(c.saturating_sub(1)));
        }
    }

    pub(crate) fn sync_navigating_mob(&self, entity_id: i32, bounds: Option<[f64; 4]>) {
        if let Some(new_bounds) = bounds {
            if let Some(mut entry) = self.navigating_mobs_map.get_mut(&entity_id) {
                let old = entry.0;
                let moved_sq = (old[0] - new_bounds[0]).powi(2)
                    + (old[1] - new_bounds[1]).powi(2)
                    + (old[2] - new_bounds[2]).powi(2);
                if moved_sq > 1.0 || (old[3] - new_bounds[3]).abs() > 4.0 {
                    entry.0 = new_bounds;
                    self.navigating_mobs_dirty.store(true, Ordering::Release);
                }
                return;
            }
            let weak = self.get_entity_by_id(entity_id).map(|e| Arc::downgrade(&e));
            self.navigating_mobs_map
                .insert(entity_id, (new_bounds, weak));
            self.navigating_mobs_dirty.store(true, Ordering::Release);
        } else if self.navigating_mobs_map.remove(&entity_id).is_some() {
            self.navigating_mobs_dirty.store(true, Ordering::Release);
        }
    }

    pub(crate) fn unregister_navigating_mob(&self, entity_id: i32) {
        if self.navigating_mobs_map.remove(&entity_id).is_some() {
            self.navigating_mobs_dirty.store(true, Ordering::Release);
        }
    }

    fn register_game_event_listener(&self, entity: &dyn EntityBase) {
        let has_listener = entity.get_mob().is_some_and(|mob| {
            let mut any = false;
            mob.for_each_game_event_listener(&mut |_| any = true);
            any
        });
        if has_listener {
            self.game_event_listener_ids
                .insert(entity.get_entity().entity_id);
            self.has_game_event_listeners.store(true, Ordering::Release);
        }
    }

    fn unregister_game_event_listener(&self, entity_id: i32) {
        if self.has_game_event_listeners.load(Ordering::Relaxed)
            && self.game_event_listener_ids.remove(&entity_id).is_some()
            && self.game_event_listener_ids.is_empty()
        {
            self.has_game_event_listeners
                .store(false, Ordering::Release);
        }
    }

    fn send_block_updated(
        &self,
        position: &BlockPos,
        old_state: BlockStateId,
        new_state: BlockStateId,
    ) {
        self.register_block_change_with_logical(
            *position,
            new_state,
            !old_state.is_vanilla() || !new_state.is_vanilla(),
        );
        // Extracted collision lists are canonical VoxelShape.toAabbs() geometry.
        if old_state.to_state().collision_shapes == new_state.to_state().collision_shapes {
            return;
        }
        if self.navigating_mobs_dirty.load(Ordering::Relaxed)
            && self.navigating_mobs_dirty.swap(false, Ordering::AcqRel)
        {
            let mut next = Vec::with_capacity(self.navigating_mobs_map.len());
            let mut stale = Vec::new();
            let mut needs_resolve = Vec::new();
            for entry in &self.navigating_mobs_map {
                let id = *entry.key();
                let bounds = entry.value().0;
                if let Some(weak) = &entry.value().1 {
                    if weak.strong_count() > 0 {
                        next.push((bounds, Weak::clone(weak)));
                    } else {
                        stale.push(id);
                    }
                } else {
                    needs_resolve.push((id, bounds));
                }
            }
            let mut resolved = Vec::new();
            let mut unresolved = false;
            for (id, bounds) in needs_resolve {
                if let Some(entity) = self.get_entity_by_id(id).or_else(|| {
                    self.entities
                        .load()
                        .iter()
                        .find(|e| e.get_entity().entity_id == id)
                        .cloned()
                }) {
                    let weak = Arc::downgrade(&entity);
                    next.push((bounds, Weak::clone(&weak)));
                    resolved.push((id, weak));
                } else {
                    unresolved = true;
                }
            }
            for (id, weak) in resolved {
                if let Some(mut entry) = self.navigating_mobs_map.get_mut(&id) {
                    entry.1 = Some(weak);
                }
            }
            for id in stale {
                self.navigating_mobs_map.remove(&id);
            }
            self.navigating_mobs_snapshot.store(Arc::new(next));
            if unresolved {
                self.navigating_mobs_dirty.store(true, Ordering::Release);
            }
        }
        let nav_mobs = self.navigating_mobs_snapshot.load();
        if nav_mobs.is_empty() {
            return;
        }
        let px = f64::from(position.0.x) + 0.5;
        let py = f64::from(position.0.y) + 0.5;
        let pz = f64::from(position.0.z) + 0.5;
        let mut ticking: Option<bool> = None;
        let mut sequence = None;
        for (bounds, weak_entity) in nav_mobs.iter() {
            let dx = px - bounds[0];
            let dy = py - bounds[1];
            let dz = pz - bounds[2];
            if dx * dx + dy * dy + dz * dz >= bounds[3] {
                continue;
            }
            let is_ticking = *ticking.get_or_insert_with(|| {
                let active = self
                    .active_chunks
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                active.contains(&position.chunk_position())
            });
            if !is_ticking {
                return;
            }
            if let Some(entity) = weak_entity.upgrade()
                && let Some(mob) = entity.get_mob()
            {
                let seq = *sequence.get_or_insert_with(|| {
                    self.navigation_change_sequence
                        .fetch_add(1, Ordering::AcqRel)
                        + 1
                });
                mob.get_mob_entity()
                    .on_navigation_block_changed(*position, self.uuid, seq);
            }
        }
    }

    pub fn register_block_change(&self, position: BlockPos, block_state_id: BlockStateId) {
        self.register_block_change_with_logical(position, block_state_id, true);
    }

    fn register_block_change_with_logical(
        &self,
        position: BlockPos,
        block_state_id: BlockStateId,
        logical: bool,
    ) {
        if !self.has_watching_player(position.chunk_position()) {
            return;
        }
        self.unsent_block_changes
            .insert(position, block_state_id, logical);
    }

    /// Queues block state changes for broadcast to nearby players.
    ///
    /// Call [`flush_block_updates`](Self::flush_block_updates) afterward to send the packets.
    pub fn queue_block_updates(&self, changes: &[(BlockPos, BlockStateId)]) {
        if self.players.load().is_empty() {
            return;
        }
        self.unsent_block_changes.insert_batch(changes);
    }

    #[expect(clippy::too_many_lines)]
    pub fn flush_block_updates(&self) {
        self.level.light_engine.flush_updates(&self.level);
        let block_state_updates_by_chunk_section = self.unsent_block_changes.drain_into_sections();
        if block_state_updates_by_chunk_section.is_empty() {
            return;
        }

        let players = self.players.load();
        if players.is_empty() {
            return;
        }
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();

        for (chunk_section, (updates, any_logical)) in block_state_updates_by_chunk_section {
            if updates.is_empty() {
                continue;
            }
            let chunk_pos = Vector2::new(chunk_section.x, chunk_section.z);
            java_recipients.clear();
            bedrock_recipients.clear();
            for p in players.iter() {
                if matches!(p.client.as_ref(), ClientPlatform::SimulatedPlayer(_)) {
                    continue;
                }
                if !p
                    .watched_section
                    .load()
                    .is_within_distance(chunk_pos.x, chunk_pos.y)
                {
                    continue;
                }
                let sent = {
                    let sender = p
                        .chunk_sender
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    sender.is_chunk_sent(&chunk_pos) && !sender.is_waiting_for_world_change()
                };
                if !sent {
                    continue;
                }
                match p.client.as_ref() {
                    ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                    ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
                    ClientPlatform::SimulatedPlayer(_) => {}
                }
            }
            if java_recipients.is_empty() && bedrock_recipients.is_empty() {
                continue;
            }

            if updates.len() == 1 {
                let (block_pos, block_state_id) = updates[0];
                if !java_recipients.is_empty() {
                    Self::broadcast_java_clients(
                        &CBlockUpdate::new(block_pos, (block_state_id.as_u32() as i32).into()),
                        java_recipients.iter().copied(),
                    );
                    if block_state_id.to_block().block_entity_type != u16::MAX
                        && let Some(block_entity) = self.get_block_entity(&block_pos)
                        && let Some(nbt) = block_entity.update_packet_nbt()
                    {
                        let bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed();
                        Self::broadcast_java_clients(
                            &CBlockEntityData::new(
                                block_pos,
                                VarInt(block_entity.get_id() as i32),
                                bytes.as_ref().into(),
                            ),
                            java_recipients.iter().copied(),
                        );
                    }
                }
                if !bedrock_recipients.is_empty() {
                    let be_block_id = BlockState::to_be_network_id(block_state_id);
                    let update_packet = pumpkin_protocol::bedrock::client::CUpdateBlock::new(
                        block_pos,
                        be_block_id,
                    );
                    let actor_packet = self
                        .bedrock_block_entity_data(block_state_id, block_pos)
                        .map(|data| CBlockActorData::new(block_pos, data));
                    for be_client in &bedrock_recipients {
                        if let Ok(data) = be_client.serialize_packet(&update_packet) {
                            be_client.try_enqueue_packet(data);
                        }
                        if let Some(actor_packet) = &actor_packet
                            && let Ok(data) = be_client.serialize_packet(actor_packet)
                        {
                            be_client.try_enqueue_packet(data);
                        }
                    }
                }
            } else {
                if !bedrock_recipients.is_empty() {
                    let mut bedrock_packets = Vec::with_capacity(updates.len());
                    for (block_pos, block_state_id) in &updates {
                        let be_block_id = BlockState::to_be_network_id(*block_state_id);
                        let update_packet = pumpkin_protocol::bedrock::client::CUpdateBlock::new(
                            *block_pos,
                            be_block_id,
                        );
                        let actor_packet = self
                            .bedrock_block_entity_data(*block_state_id, *block_pos)
                            .map(|data| CBlockActorData::new(*block_pos, data));
                        bedrock_packets.push((update_packet, actor_packet));
                    }

                    for be_client in &bedrock_recipients {
                        for (update_packet, actor_packet) in &bedrock_packets {
                            if let Ok(data) = be_client.serialize_packet(update_packet) {
                                be_client.try_enqueue_packet(data);
                            }
                            if let Some(actor_packet) = actor_packet
                                && let Ok(data) = be_client.serialize_packet(actor_packet)
                            {
                                be_client.try_enqueue_packet(data);
                            }
                        }
                    }
                }

                if !java_recipients.is_empty() {
                    Self::broadcast_java_clients(
                        &CMultiBlockUpdate::new(&updates),
                        java_recipients.iter().copied(),
                    );

                    for (block_pos, block_state_id) in &updates {
                        if block_state_id.to_block().block_entity_type != u16::MAX
                            && let Some(block_entity) = self.get_block_entity(block_pos)
                            && let Some(nbt) = block_entity.update_packet_nbt()
                        {
                            let bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed();
                            Self::broadcast_java_clients(
                                &CBlockEntityData::new(
                                    *block_pos,
                                    VarInt(block_entity.get_id() as i32),
                                    bytes.as_ref().into(),
                                ),
                                java_recipients.iter().copied(),
                            );
                        }
                    }
                }
            }

            // The vanilla update is queued first, followed by the logical identity.
            // Skip when every update in the section transitioned between vanilla states.
            if any_logical && !java_recipients.is_empty() {
                let mut logical_payload = None;
                for &client in &java_recipients {
                    if client.logical_shapes {
                        let data = logical_payload.get_or_insert_with(|| {
                            crate::net::java::logical_shapes::delta(chunk_section, &updates)
                        });
                        crate::net::java::logical_shapes::send(client, data);
                    }
                }
            }

            if !bedrock_recipients.is_empty() {
                let mut bedrock_water_packets = Vec::with_capacity(updates.len());
                for (block_pos, block_state_id) in &updates {
                    let water_state = bedrock_water_state(*block_state_id);
                    let packet = pumpkin_protocol::bedrock::client::CUpdateBlock::with_layer(
                        *block_pos,
                        BlockState::to_be_network_id(water_state),
                        1,
                    );
                    bedrock_water_packets.push(packet);
                }

                for client in &bedrock_recipients {
                    for packet in &bedrock_water_packets {
                        if let Ok(data) = client.serialize_packet(packet) {
                            client.try_enqueue_packet(data);
                        }
                    }
                }
            }
        }
    }

    fn wire_light_differs(state: &BlockState) -> bool {
        if state.id.is_vanilla() {
            return false;
        }
        let carrier = state.id.vanilla_view().to_state();
        state.luminance != carrier.luminance
            || state.opacity != carrier.opacity
            || state.can_occlude() != carrier.can_occlude()
            || state.is_solid_render() != carrier.is_solid_render()
    }

    /// Vanilla sends light only when an unloaded neighbor could affect the chunk's light.
    /// A client reconstructs strictly interior light changes from block-update packets unless
    /// a light change touched a face adjacent to an unloaded neighbor or involved a native
    /// block whose vanilla carrier has different optical properties.
    #[inline]
    fn needs_light_update(
        watched: &pumpkin_world::cylindrical_chunk_iterator::Cylindrical,
        sender: &crate::net::chunk_sender::ChunkSender,
        pos: Vector2<i32>,
        native_light: bool,
        border_faces: u8,
    ) -> bool {
        use pumpkin_world::chunk::LightUpdateSections;

        if !watched.is_within_distance(pos.x, pos.y)
            || sender.is_waiting_for_world_change()
            || !sender.is_chunk_ready(&pos)
        {
            return false;
        }
        if native_light {
            return true;
        }
        if border_faces == 0 {
            return false;
        }
        (-1..=1).any(|dx| {
            let x_face = match dx {
                -1 => LightUpdateSections::BORDER_NEG_X,
                1 => LightUpdateSections::BORDER_POS_X,
                _ => 0,
            };
            (-1..=1).any(|dz| {
                if dx == 0 && dz == 0 {
                    return false;
                }
                let z_face = match dz {
                    -1 => LightUpdateSections::BORDER_NEG_Z,
                    1 => LightUpdateSections::BORDER_POS_Z,
                    _ => 0,
                };
                (border_faces & (x_face | z_face)) != 0
                    && (!watched.is_within_distance(pos.x + dx, pos.y + dz)
                        || !sender.is_chunk_ready(&Vector2::new(pos.x + dx, pos.y + dz)))
            })
        })
    }

    /// Publish the final changed light sections after block changes and chunk batches.
    pub(crate) fn flush_light_updates(&self) {
        self.level.light_engine.flush_updates(&self.level);
        let native_changes = std::mem::take(
            &mut *self
                .native_light_changes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let players = self.players.load();
        while let Some(pos) = self.level.light_engine.pop_changed_chunk() {
            let Some((has_pending, border_faces)) = self.level.read_chunk_sync(&pos, |chunk| {
                let light = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (
                    !light.pending_updates.is_empty(),
                    light.pending_updates.border_faces(),
                )
            }) else {
                continue;
            };
            if !has_pending {
                continue;
            }
            // A level-15 source can also light the eight adjacent chunks.
            let native_light = !native_changes.is_empty()
                && (-1..=1).any(|dx| {
                    (-1..=1)
                        .any(|dz| native_changes.contains(&Vector2::new(pos.x + dx, pos.y + dz)))
                });
            let recipients: Vec<_> = if !native_light && border_faces == 0 {
                Vec::new()
            } else {
                players
                    .iter()
                    .filter_map(|player| {
                        let ClientPlatform::Java(client) = player.client.as_ref() else {
                            return None;
                        };
                        let watched = player.watched_section.load();
                        if !watched.is_within_distance(pos.x, pos.y) {
                            return None;
                        }
                        let sender = player
                            .chunk_sender
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        Self::needs_light_update(&watched, &sender, pos, native_light, border_faces)
                            .then_some(client)
                    })
                    .collect()
            };
            let packet = self
                .level
                .read_chunk_sync(&pos, |chunk| {
                    let mut light = chunk
                        .light_engine
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    light.compact_pending_sections();
                    let packet = (!light.pending_updates.is_empty() && !recipients.is_empty())
                        .then(|| {
                            pumpkin_protocol::java::client::play::CLightUpdate::new(
                                VarInt(pos.x),
                                VarInt(pos.y),
                                crate::net::java::chunk_data::light::changed_light_data(
                                    &light,
                                    &light.pending_updates,
                                ),
                            )
                        });
                    light.pending_updates.clear();
                    packet
                })
                .flatten();
            if let Some(packet) = packet {
                Self::broadcast_java_clients(&packet, recipients.into_iter());
            }
        }
    }

    pub fn tick_environment(self: &Arc<Self>) {
        let time_of_day = {
            let mut level_time = self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let advance_time = self.level_info.load().game_rules.advance_time;
            // Vanilla `ServerLevel.tickTime`. Periodic `CUpdateTime` is
            // `forceGameTimeSynchronization` in `Server::tick_worlds`, *before*
            // this increment.
            level_time.tick(advance_time);

            // Auto-save logic
            if level_time.world_age % 100 == 0 {
                self.level.should_unload.store(true, Relaxed);
                let mut cleaned_chunks = self.entity_chunks_to_clean();
                if !cleaned_chunks.is_empty() {
                    let world_clone = self.clone();
                    if let Some(server) = self.server.upgrade() {
                        server.spawn_task(async move {
                            world_clone.retain_active_raid_entity_chunks(&mut cleaned_chunks);
                            if !cleaned_chunks.is_empty() {
                                world_clone.remove_entities_in_chunks(&cleaned_chunks).await;
                                world_clone.level.clean_entity_chunks(&cleaned_chunks);
                            }
                        });
                    }
                }
                // If autosave is configured and this tick will trigger an autosave, don't double notify
                if self.level.autosave_ticks == 0 {
                    self.level.level_channel.notify();
                } else {
                    let autosave = self.level.autosave_ticks as i64;
                    if autosave == 0 || level_time.world_age % autosave != 0 {
                        self.level.level_channel.notify();
                    }
                }
            }
            if self.level.autosave_ticks > 0 && self.level.save_enabled.load(Relaxed) {
                let autosave = self.level.autosave_ticks as i64;
                if autosave > 0 && level_time.world_age % autosave == 0 {
                    self.level.should_save.store(true, Relaxed);
                    self.level.level_channel.notify();
                    if self.dragon_fight.is_some() {
                        let world = self.clone();
                        self.level.spawn_task(async move {
                            if let Err(error) = world.save_dimension_data(false).await {
                                error!("Failed to autosave dimension: {error}");
                            }
                        });
                    }
                }
            }
            level_time.time_of_day
        };

        let should_reset_weather = {
            let mut weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            weather.tick_weather(self);
            self.can_have_weather()
                && weather.should_advance_cycle(self)
                && (weather.raining || weather.thundering)
        };

        if !self.should_skip_night() {
            return;
        }
        let morning = time_of_day + 24000;
        let morning = morning - morning % 24000;
        if sleep::veto_night_skip(self, time_of_day, morning) {
            return;
        }
        let level_time = {
            let mut guard = self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.set_time(morning);
            guard.clone()
        };
        level_time.send_time(self);

        self.wake_up_all_players();

        if should_reset_weather {
            let mut weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            weather.reset_weather_cycle(self);
        }
        sleep::night_skipped(self, time_of_day, morning);
    }

    fn sync_active_loaded_chunks_cache(&self, cache: &mut ActiveLoadedChunksCache) {
        let active_chunks_gen = self.active_chunks_gen.load(Relaxed);
        let loaded_chunks_gen = self.level.loaded_chunks_gen.load(Ordering::Acquire);
        if cache.active_chunks_gen == active_chunks_gen
            && cache.loaded_chunks_gen == loaded_chunks_gen
        {
            return;
        }
        let active_chunks: Arc<FxHashSet<Vector2<i32>>> = Arc::clone(
            &self
                .active_chunks
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let changed = if cache.active_chunks_gen == u64::MAX {
            for _ in self.level.drain_loaded_chunk_deltas() {}
            cache.pos_to_idx.clear();
            cache.loaded_vec.clear();
            cache.chunks_set.clear();
            cache.loaded_vec.reserve(active_chunks.len());
            for &pos in active_chunks.iter() {
                if let Some(chunk) = self.level.loaded_chunks.get(&pos) {
                    cache.insert(pos, Arc::clone(chunk.value()));
                }
            }
            true
        } else {
            let mut changed = false;
            for delta in self.level.drain_loaded_chunk_deltas() {
                match delta {
                    pumpkin_world::level::LoadedChunkChange::Loaded(pos) => {
                        if active_chunks.contains(&pos)
                            && !cache.pos_to_idx.contains_key(&pos)
                            && let Some(chunk) = self.level.loaded_chunks.get(&pos)
                        {
                            changed |= cache.insert(pos, Arc::clone(chunk.value()));
                        }
                    }
                    pumpkin_world::level::LoadedChunkChange::Unloaded(pos) => {
                        if !self.level.is_chunk_loaded(&pos) {
                            changed |= cache.remove(pos);
                        }
                    }
                }
            }
            if cache.active_chunks_gen != active_chunks_gen {
                let mut i = 0;
                while i < cache.loaded_vec.len() {
                    let pos = cache.loaded_vec[i].0;
                    if active_chunks.contains(&pos) {
                        i += 1;
                    } else {
                        changed |= cache.remove(pos);
                    }
                }
                for &pos in active_chunks.iter() {
                    if !cache.pos_to_idx.contains_key(&pos)
                        && let Some(chunk) = self.level.loaded_chunks.get(&pos)
                    {
                        changed |= cache.insert(pos, Arc::clone(chunk.value()));
                    }
                }
            }
            changed
        };
        cache.active_chunks_gen = active_chunks_gen;
        cache.loaded_chunks_gen = loaded_chunks_gen;
        if changed {
            cache.chunks_dirty = true;
            cache.loaded_dirty = true;
        }
    }

    fn creaking_tick_active(
        &self,
        mob: &dyn crate::entity::mob::Mob,
        active: &FxHashSet<Vector2<i32>>,
    ) -> bool {
        let entity = mob.get_entity();
        let ticking = active.contains(&entity.chunk_pos.load());
        if !ticking && Arc::ptr_eq(&entity.world.load().level, &self.level) {
            mob.release_chunk_tickets();
        }
        ticking
    }

    fn active_loaded_chunks_set(&self) -> Arc<FxHashSet<Vector2<i32>>> {
        let mut cache = self
            .active_loaded_chunks_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.sync_active_loaded_chunks_cache(&mut cache);
        if cache.chunks_dirty {
            cache.chunks = Arc::new(cache.chunks_set.clone());
            cache.chunks_dirty = false;
        }
        Arc::clone(&cache.chunks)
    }

    fn active_loaded_chunks_list(&self) -> ActiveLoadedChunkList {
        let mut cache = self
            .active_loaded_chunks_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.sync_active_loaded_chunks_cache(&mut cache);
        if cache.loaded_dirty {
            cache.loaded = Arc::from(cache.loaded_vec.as_slice());
            cache.loaded_dirty = false;
        }
        Arc::clone(&cache.loaded)
    }

    #[expect(clippy::too_many_lines)]
    pub fn tick_chunks(self: &Arc<Self>) -> Vec<(BlockPos, BlockStateId)> {
        const PARALLEL_TICK_THRESHOLD: usize = 64;
        const PARALLEL_TICK_BATCH_SIZE: usize = 32;
        const INHABITED_TIME_BATCH_SIZE: usize = 32_768;
        let random_tick_speed = self.level_info.load().game_rules.random_tick_speed;

        let active_loaded = self.active_loaded_chunks_list();
        let dbg_timing = tracing::enabled!(tracing::Level::DEBUG);
        let t0 = dbg_timing.then(std::time::Instant::now);
        let tick_data = self
            .level
            .get_tick_data_for_chunks(&active_loaded, random_tick_speed);
        let t1 = dbg_timing.then(std::time::Instant::now);

        for tick in &tick_data.block_ticks {
            if checks_pending_tick(tick.value) {
                self.pending_block_ticks_this_tick
                    .insert((tick.position, tick.value.id));
            }
        }
        // Native callbacks need the scheduler's order relative to other block ticks.
        let run_one_block_tick = |scheduled_tick: &pumpkin_world::tick::OrderedTick<&Block>| {
            let pos = scheduled_tick.position;
            if checks_pending_tick(scheduled_tick.value) {
                self.pending_block_ticks_this_tick
                    .remove(&(pos, scheduled_tick.value.id));
            }
            let block = self.get_block(&pos);
            if block.id != scheduled_tick.value.id {
                return;
            }
            if let Some(pumpkin_block) = self.block_registry.get_pumpkin_block(block.id) {
                pumpkin_block.on_scheduled_tick(OnScheduledTickArgs {
                    world: self,
                    block,
                    position: &pos,
                });
            }
        };
        // Journaled transfers need the checkpoint gate exclusively. Keep their
        // scheduler order and let ordinary writes take their own mutation guards.
        let may_checkpoint = tick_data.block_ticks.iter().any(|tick| {
            tick.value.id == Block::DROPPER.id
                || tick.value.id == Block::DISPENSER.id
                || (tick.value.id.as_u16() >= pumpkin_data::BlockId::COUNT
                    && self
                        .block_registry
                        .get_pumpkin_block(tick.value.id)
                        .is_some_and(|behaviour| behaviour.needs_serial_scheduled_tick(tick.value)))
        });
        let mut t_part = std::time::Duration::ZERO;
        let mut island_count = 0usize;
        if may_checkpoint || tick_data.block_ticks.len() <= 64 {
            let _mutation_batch = (!may_checkpoint).then(|| self.enter_block_mutation_batch());
            let _chunk_cache = self.enter_chunk_lookup_cache();
            for scheduled_tick in &tick_data.block_ticks {
                run_one_block_tick(scheduled_tick);
            }
        } else if let Some(islands) = partition_block_tick_islands(&tick_data.block_ticks) {
            if let Some(t1) = t1 {
                t_part = t1.elapsed();
            }
            island_count = islands.len();
            let _watch_guard = self.enter_watched_sections_snapshot();
            let base_order = self.level.reserve_entity_tick_orders(islands.len());
            islands
                .par_iter()
                .with_max_len(1)
                .enumerate()
                .for_each(|(island_idx, island)| {
                    let _mutation_batch = self.enter_block_mutation_batch();
                    let _chunk_cache = self.enter_chunk_lookup_cache();
                    order::set_entity_order(Some(
                        base_order + island_idx as u64 * order::ORDERS_PER_ENTITY,
                    ));
                    for &idx in island {
                        run_one_block_tick(&tick_data.block_ticks[idx]);
                    }
                    order::set_entity_order(None);
                });
        } else {
            let _mutation_batch = self.enter_block_mutation_batch();
            let _chunk_cache = self.enter_chunk_lookup_cache();
            for scheduled_tick in &tick_data.block_ticks {
                run_one_block_tick(scheduled_tick);
            }
        }
        let t2 = dbg_timing.then(std::time::Instant::now);
        self.level.light_engine.flush_updates(&self.level);
        let t3 = dbg_timing.then(std::time::Instant::now);

        // 2. Fluid Ticks (skip Rayon dispatch for empty or small batches)
        let run_fluid_batch = |batch: &[pumpkin_world::tick::OrderedTick<&'static Fluid>]| {
            for scheduled_tick in batch {
                let pos = scheduled_tick.position;
                let fluid = self.get_fluid(&pos);
                if (fluid.id >= Fluid::VANILLA_COUNT
                    || scheduled_tick.value.id >= Fluid::VANILLA_COUNT)
                    && !fluid.matches_type(scheduled_tick.value)
                {
                    continue;
                }
                if let Some(pumpkin_fluid) = self.block_registry.get_pumpkin_fluid(fluid.id) {
                    pumpkin_fluid.on_scheduled_tick(self, fluid, &pos);
                }
            }
        };
        if tick_data.fluid_ticks.len() > PARALLEL_TICK_THRESHOLD {
            tick_data
                .fluid_ticks
                .par_chunks(PARALLEL_TICK_BATCH_SIZE)
                .for_each_init(
                    || {
                        (
                            self.enter_block_mutation_batch(),
                            self.enter_chunk_lookup_cache(),
                        )
                    },
                    |_guards, batch| run_fluid_batch(batch),
                );
        } else if !tick_data.fluid_ticks.is_empty() {
            let _mutation_batch = self.enter_block_mutation_batch();
            let _chunk_cache = self.enter_chunk_lookup_cache();
            run_fluid_batch(&tick_data.fluid_ticks);
        }

        // 3. Random Ticks (skip Rayon dispatch for empty or small batches)
        let run_random_batch = |batch: &[pumpkin_world::level::RandomTickSample]| {
            for scheduled_tick in batch {
                let pos = scheduled_tick.position;
                let (block, fluid) = match (scheduled_tick.tick_block, scheduled_tick.tick_fluid) {
                    (true, true) => {
                        let (b, f) = self.get_block_and_fluid(&pos);
                        (Some(b), Some(f))
                    }
                    (true, false) => (Some(self.get_block(&pos)), None),
                    (false, true) => (None, Some(self.get_fluid(&pos))),
                    (false, false) => (None, None),
                };

                if let Some(block) = block
                    && block.id.as_u16() < pumpkin_data::BlockId::COUNT
                    && let Some(pumpkin_block) = self.block_registry.get_pumpkin_block(block.id)
                {
                    pumpkin_block.random_tick(RandomTickArgs {
                        world: self,
                        block,
                        position: &pos,
                    });
                }

                if let Some(fluid) = fluid
                    && let Some(pumpkin_fluid) = self.block_registry.get_pumpkin_fluid(fluid.id)
                {
                    pumpkin_fluid.random_tick(fluid, self, &pos);
                }
            }
        };
        if tick_data.random_ticks.len() > PARALLEL_TICK_THRESHOLD {
            tick_data
                .random_ticks
                .par_chunks(PARALLEL_TICK_BATCH_SIZE)
                .for_each_init(
                    || {
                        (
                            self.enter_block_mutation_batch(),
                            self.enter_chunk_lookup_cache(),
                        )
                    },
                    |_guards, batch| run_random_batch(batch),
                );
        } else if !tick_data.random_ticks.is_empty() {
            let _mutation_batch = self.enter_block_mutation_batch();
            let _chunk_cache = self.enter_chunk_lookup_cache();
            run_random_batch(&tick_data.random_ticks);
        }

        natural_spawner::spawn_pending_generation(self);

        // 4. Calculate Spawn List (Sequential setup)
        let spawn_state = self.spawn_state.load();
        let (spawn_mobs, spawn_monsters, peaceful) = {
            let lock = self.level_info.load();
            (
                lock.game_rules.spawn_mobs,
                lock.game_rules.spawn_monsters,
                lock.difficulty == Difficulty::Peaceful,
            )
        };
        let spawn_enemies = !peaceful && spawn_monsters && spawn_mobs;
        let spawn_list = spawn_list_for_tick(self, &spawn_state, spawn_mobs, spawn_enemies);

        let mut tick_rng = rng();

        // 5. Chunk Weather (thunder, ice, snow, cauldron precipitation)
        let is_raining = self.is_raining();
        let is_thundering = is_raining && self.is_thundering();
        if random_tick_speed > 0 || is_thundering {
            use rand::SeedableRng;
            let samples = random_tick_speed.max(0);
            let water_state_id = Block::WATER.default_state.id;
            if active_loaded.len() >= 16_384 {
                use rayon::prelude::{IndexedParallelIterator, ParallelIterator, ParallelSlice};
                let seed_base = tick_rng.random::<u64>();
                let batches: Vec<(Vec<Vector2<i32>>, Vec<BlockPos>)> = active_loaded
                    .par_chunks(512)
                    .enumerate()
                    .map(|(batch_idx, slice)| {
                        let mut local_rng =
                            rand::rngs::SmallRng::seed_from_u64(seed_base.wrapping_add(
                                (batch_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15),
                            ));
                        let mut thunder = Vec::new();
                        let mut precip = Vec::new();
                        for (chunk_pos, chunk) in slice {
                            if is_thundering && local_rng.random_range(0..100_000) == 0 {
                                thunder.push(*chunk_pos);
                            }
                            let min_x = chunk_pos.x << 4;
                            let min_z = chunk_pos.y << 4;
                            for _ in 0..samples {
                                if local_rng.random_range(0..48) == 0 {
                                    let rand_val = local_rng.random::<i32>() >> 2;
                                    let lx = (rand_val & 15) as usize;
                                    let lz = ((rand_val >> 8) & 15) as usize;
                                    let x = min_x + lx as i32;
                                    let z = min_z + lz as i32;
                                    let top_y = chunk
                                        .heightmap
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .get(MotionBlocking, x, z, chunk.section.min_y)
                                        + 1;
                                    // When clear, `tick_precipitation_at` can only freeze still water
                                    // at `top_y - 1`; skip non-water columns in parallel.
                                    if is_raining
                                        || chunk.section.get_block_absolute_y(lx, top_y - 1, lz)
                                            == Some(water_state_id)
                                    {
                                        precip.push(BlockPos::new(x, top_y, z));
                                    }
                                }
                            }
                        }
                        (thunder, precip)
                    })
                    .collect();
                let any_work = batches.iter().any(|(t, p)| !t.is_empty() || !p.is_empty());
                if any_work {
                    let _chunk_cache = self.enter_chunk_lookup_cache();
                    for (thunder, precip) in batches {
                        for chunk_pos in thunder {
                            self.tick_thunder(chunk_pos);
                        }
                        for top_pos in precip {
                            self.tick_precipitation_at(top_pos);
                        }
                    }
                }
            } else {
                let mut local_rng = rand::rngs::SmallRng::seed_from_u64(tick_rng.random::<u64>());
                let mut thunder = Vec::new();
                let mut precip = Vec::new();
                for (chunk_pos, chunk) in active_loaded.iter() {
                    if is_thundering && local_rng.random_range(0..100_000) == 0 {
                        thunder.push(*chunk_pos);
                    }
                    let min_x = chunk_pos.x << 4;
                    let min_z = chunk_pos.y << 4;
                    for _ in 0..samples {
                        if local_rng.random_range(0..48) == 0 {
                            let rand_val = local_rng.random::<i32>() >> 2;
                            let lx = (rand_val & 15) as usize;
                            let lz = ((rand_val >> 8) & 15) as usize;
                            let x = min_x + lx as i32;
                            let z = min_z + lz as i32;
                            let top_y = chunk
                                .heightmap
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .get(MotionBlocking, x, z, chunk.section.min_y)
                                + 1;
                            if is_raining
                                || chunk.section.get_block_absolute_y(lx, top_y - 1, lz)
                                    == Some(water_state_id)
                            {
                                precip.push(BlockPos::new(x, top_y, z));
                            }
                        }
                    }
                }
                if !thunder.is_empty() || !precip.is_empty() {
                    let _chunk_cache = self.enter_chunk_lookup_cache();
                    for chunk_pos in thunder {
                        self.tick_thunder(chunk_pos);
                    }
                    for top_pos in precip {
                        self.tick_precipitation_at(top_pos);
                    }
                }
            }
        }

        // 6. Sequential Chunk Spawners (vanilla `tickSpawningChunks`)
        if !spawn_list.is_empty() {
            let _chunk_cache = self.enter_chunk_lookup_cache();
            let spawn_origin = natural_spawner::spawn_origin(self);
            let thundering = self.is_thundering();
            let border = natural_spawner::BorderBounds::from_world(self);
            let active_chunks = Arc::clone(
                &self
                    .active_chunks
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            if active_loaded.len() >= 128 {
                natural_spawner::spawn_for_chunks_parallel(
                    self,
                    &active_loaded,
                    &spawn_state,
                    &spawn_list,
                    thundering,
                    spawn_origin,
                    border,
                    &active_chunks,
                    &mut tick_rng,
                );
            } else {
                let mut spawn_order: Vec<usize> = (0..active_loaded.len()).collect();
                spawn_order.shuffle(&mut tick_rng);

                for idx in spawn_order {
                    let (pos, chunk) = &active_loaded[idx];
                    natural_spawner::spawn_for_chunk_fast(
                        self,
                        *pos,
                        chunk,
                        &spawn_state,
                        &spawn_list,
                        thundering,
                        spawn_origin,
                        border,
                        Some(&active_chunks),
                        &mut tick_rng,
                    );
                }
            }
        }

        if spawn_mobs && self.dimension == Dimension::OVERWORLD {
            self.phantom_spawner.tick(self, spawn_enemies);
            self.patrol_spawner.tick(self, spawn_enemies);
            self.cat_spawner.tick(self);
            self.village_siege.tick(self, spawn_enemies);
            self.wandering_trader_spawner.tick(self);
        }

        // Batch these cheap atomic increments without re-querying loaded_chunks.
        let t4 = dbg_timing.then(std::time::Instant::now);
        let active_chunks_len = active_loaded.len();
        if active_chunks_len <= INHABITED_TIME_BATCH_SIZE {
            for (_, chunk) in active_loaded.iter() {
                chunk.inhabited_time.fetch_add(1, Relaxed);
            }
        } else {
            active_loaded
                .par_iter()
                .with_min_len(INHABITED_TIME_BATCH_SIZE)
                .for_each(|(_, chunk)| {
                    chunk.inhabited_time.fetch_add(1, Relaxed);
                });
        }
        if let (Some(t0), Some(t1), Some(t2), Some(t3), Some(t4)) = (t0, t1, t2, t3, t4) {
            let total = t0.elapsed();
            if total.as_millis() >= 25 {
                debug!(
                    "Slow tick_chunks [{:?}]: get_tick_data={:?} ({} ticks), part={:?} ({} isl), run={:?}, light={:?}, inhabited={:?} ({} chunks)",
                    total,
                    t1.duration_since(t0),
                    tick_data.block_ticks.len(),
                    t_part,
                    island_count,
                    t2.duration_since(t1).saturating_sub(t_part),
                    t3.duration_since(t2),
                    t4.elapsed(),
                    active_chunks_len
                );
            }
        }
        tick_data.content_random_ticks
    }

    pub(crate) fn dispatch_content_random_ticks(
        self: &Arc<Self>,
        samples: Vec<(BlockPos, BlockStateId)>,
    ) {
        for (position, sampled) in samples {
            if self.get_block_state_id_if_loaded(&position) != Some(sampled) {
                continue;
            }
            let block = sampled.to_block();
            if let Some(behaviour) = self.block_registry.get_pumpkin_block(block.id) {
                behaviour.random_tick_sampled(
                    RandomTickArgs {
                        world: self,
                        block,
                        position: &position,
                    },
                    sampled,
                );
            }
        }
    }

    pub fn contains_any_liquid(&self, bounding_box: BoundingBox) -> bool {
        let min_x = bounding_box.min.x.floor() as i32;
        let max_x = bounding_box.max.x.ceil() as i32;
        let min_y = bounding_box.min.y.floor() as i32;
        let max_y = bounding_box.max.y.ceil() as i32;
        let min_z = bounding_box.min.z.floor() as i32;
        let max_z = bounding_box.max.z.ceil() as i32;

        for x in min_x..max_x {
            for y in min_y..max_y {
                for z in min_z..max_z {
                    let pos = BlockPos::new(x, y, z);
                    if self.get_fluid_and_fluid_state(&pos).0.id != Fluid::EMPTY.id {
                        return true;
                    }
                }
            }
        }

        false
    }

    // FlowingFluid.getFlow()
    pub fn get_fluid_velocity(
        &self,
        pos0: BlockPos,
        fluid0: &Fluid,
        state0: &FluidState,
    ) -> Vector3<f64> {
        self.get_fluid_velocity_with_state_id(pos0, None, fluid0, state0)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "single-chunk fast path alongside cross-chunk fallback for FlowingFluid.getFlow"
    )]
    pub(crate) fn get_fluid_velocity_with_state_id(
        &self,
        pos0: BlockPos,
        state0_id: Option<BlockStateId>,
        fluid0: &Fluid,
        state0: &FluidState,
    ) -> Vector3<f64> {
        // Fast single-chunk path when all 4 horizontal neighbors stay inside pos0's chunk.
        let lx = pos0.0.x & 15;
        let lz = pos0.0.z & 15;
        if !state0.falling && (1..=14).contains(&lx) && (1..=14).contains(&lz) {
            let chunk_pos = Vector2::new(pos0.0.x >> 4, pos0.0.z >> 4);
            let fast = self.with_cached_chunk(&chunk_pos, |chunk| {
                let rel_y = pos0.0.y - chunk.section.min_y;
                if rel_y < 1 {
                    return None;
                }
                let sections = chunk
                    .section
                    .block_sections
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let sec_idx = (rel_y as usize) >> 4;
                if sec_idx >= sections.len() {
                    return None;
                }
                let ry = (rel_y as usize) & 15;
                let rx = lx as usize;
                let rz = lz as usize;
                let sec = &sections[sec_idx];
                let n_states = [
                    (0i32, -1i32, sec.get(rx, ry, rz - 1)),
                    (0, 1, sec.get(rx, ry, rz + 1)),
                    (-1, 0, sec.get(rx - 1, ry, rz)),
                    (1, 0, sec.get(rx + 1, ry, rz)),
                ];
                if let Some(id0) = state0_id
                    && n_states[0].2 == id0
                    && n_states[1].2 == id0
                    && n_states[2].2 == id0
                    && n_states[3].2 == id0
                {
                    return Some(Vector3::default());
                }
                let down_rel_y = (rel_y - 1) as usize;
                let down_sec = &sections[down_rel_y >> 4];
                let down_ry = down_rel_y & 15;
                let mut velo = Vector3::default();
                for (ox, oz, n_id) in n_states {
                    if Some(n_id) == state0_id {
                        continue;
                    }
                    let (neighbor_fluid, neighbor_state) = Fluid::fluid_state_of(n_id);
                    if !neighbor_fluid.matches_type(fluid0) {
                        continue;
                    }
                    let mut amplitude = 0.0;
                    if neighbor_state.height == 0.0 {
                        let block_id = n_id.to_block_id();
                        let block_state = n_id.to_state();
                        if !blocks_movement(block_state, block_id) {
                            let down_id = down_sec.get(
                                (rx as i32 + ox) as usize,
                                down_ry,
                                (rz as i32 + oz) as usize,
                            );
                            let (down_fluid, down_state) = Fluid::fluid_state_of(down_id);
                            if down_fluid.matches_type(fluid0) && down_state.height > 0.0 {
                                amplitude = f64::from(state0.height)
                                    - (f64::from(down_state.height) - 0.888_888_9);
                            }
                        }
                    } else if neighbor_state.height > 0.0 {
                        amplitude = f64::from(state0.height) - f64::from(neighbor_state.height);
                    }
                    if amplitude != 0.0 {
                        velo.x += f64::from(ox) * amplitude;
                        velo.z += f64::from(oz) * amplitude;
                    }
                }
                Some(if velo.length_squared() == 0.0 {
                    velo
                } else {
                    velo.normalize()
                })
            });
            if let Some(Some(velo)) = fast {
                return velo;
            }
        }

        let mut velo = Vector3::default();

        for dir in BlockDirection::horizontal() {
            let offset = dir.to_offset();
            let pos = pos0.offset(offset);

            let (neighbor_fluid, neighbor_state) = self.get_fluid_and_fluid_state(&pos);

            if neighbor_fluid.matches_type(fluid0) {
                let mut neighbor_height = neighbor_state.height;
                let mut amplitude = 0.0;

                if neighbor_height == 0.0 {
                    let state_id = self.get_block_state_id(&pos);
                    let block_id = state_id.to_block_id();
                    let block_state = state_id.to_state();

                    let blocks_movement = blocks_movement(block_state, block_id);

                    if !blocks_movement {
                        let down_pos = pos.down();
                        let (down_fluid, down_state) = self.get_fluid_and_fluid_state(&down_pos);

                        if down_fluid.matches_type(fluid0) {
                            neighbor_height = down_state.height;
                            if neighbor_height > 0.0 {
                                amplitude = f64::from(state0.height)
                                    - (f64::from(neighbor_height) - 0.888_888_9);
                            }
                        }
                    }
                } else if neighbor_height > 0.0 {
                    amplitude = f64::from(state0.height) - f64::from(neighbor_height);
                }

                if amplitude != 0.0 {
                    velo.x += f64::from(offset.x) * amplitude;
                    velo.z += f64::from(offset.z) * amplitude;
                }
            }
        }

        if state0.falling {
            for dir in BlockDirection::horizontal() {
                let pos = pos0.offset(dir.to_offset());

                if self.is_solid_face(fluid0.id, pos, dir.to_block_direction())
                    || self.is_solid_face(fluid0.id, pos.up(), dir.to_block_direction())
                {
                    if velo.length_squared() != 0.0 {
                        velo = velo.normalize();
                    }

                    velo.y -= 6.0;
                    break;
                }
            }
        }

        if velo.length_squared() == 0.0 {
            velo
        } else {
            velo.normalize()
        }
    }

    // FlowingFluid.isSolidFace()
    fn is_solid_face(&self, fluid0_id: u16, pos: BlockPos, direction: BlockDirection) -> bool {
        let id = self.get_block_state_id(&pos);

        let fluid = Fluid::from_state_id(id).unwrap_or(&Fluid::EMPTY);

        if Fluid::same_fluid_type(fluid.id, fluid0_id) {
            return false;
        }

        if direction == BlockDirection::Up {
            return true;
        }

        let block = Block::from_state_id(id);
        let state = BlockState::from_id(id);

        // Doesn't count blue ice or packed ice

        if block == &Block::ICE || block == &Block::FROSTED_ICE {
            return false;
        }

        state.is_side_solid(direction)
    }

    pub fn check_outline<F>(
        bounding_box: &BoundingBox,
        pos: BlockPos,
        state: &BlockState,
        use_outline_shape: bool,
        mut using_outline_shape: F,
    ) -> bool
    where
        F: FnMut(&BoundingBox),
    {
        if state.outline_shapes.is_empty() {
            // Apparently we need this for air and moving pistons

            return true;
        }

        let mut inside = false;
        'shapes: for shape in state.get_block_outline_shapes_at(&pos) {
            let outline_shape = shape.at_pos(pos);

            if outline_shape.intersects(bounding_box) {
                inside = true;

                if !use_outline_shape {
                    break 'shapes;
                }

                using_outline_shape(&outline_shape);
            }
        }

        inside
    }

    pub fn check_collision<F>(
        bounding_box: &BoundingBox,
        pos: BlockPos,
        state: &BlockState,
        use_collision_shape: bool,
        mut on_collision: F,
    ) -> bool
    where
        F: FnMut(&BoundingBox),
    {
        if state.is_air() || !state.is_solid() {
            return false;
        }

        let mut shapes = state
            .get_block_collision_shapes_at(&pos)
            .map(|shape| shape.at_pos(pos));

        if use_collision_shape {
            let mut collided = false;
            for collision_shape in shapes {
                if collision_shape.intersects(bounding_box) {
                    collided = true;
                    // Convert to BB and trigger the callback
                    on_collision(&collision_shape);
                }
            }
            collided
        } else {
            shapes.any(|s| s.intersects(bounding_box))
        }
    }

    fn block_collision_search_boxes(
        bounding_box: &BoundingBox,
    ) -> (
        pumpkin_util::math::block_box::BlockBox,
        pumpkin_util::math::block_box::BlockBox,
    ) {
        use pumpkin_util::math::block_box::BlockBox;

        const VANILLA_SEARCH_BELOW: f64 = 0.50001;
        let vanilla = BlockBox {
            min: BlockPos::floored_v(bounding_box.min.add_raw(0.0, -VANILLA_SEARCH_BELOW, 0.0)).0,
            max: bounding_box.max_block_pos().0,
        };
        let [before, after] = pumpkin_data::content::collision_padding();
        if before == [0.0; 3] && after == [0.0; 3] {
            return (vanilla, vanilla);
        }
        (
            vanilla,
            BlockBox {
                min: BlockPos::floored_v(bounding_box.min.add_raw(
                    -before[0],
                    -before[1].max(VANILLA_SEARCH_BELOW),
                    -before[2],
                ))
                .0,
                max: BoundingBox::new(
                    bounding_box.min,
                    bounding_box.max.add_raw(after[0], after[1], after[2]),
                )
                .max_block_pos()
                .0,
            },
        )
    }

    // For adjusting movement
    pub fn get_block_collisions(
        &self,
        bounding_box: BoundingBox,
        entity: &dyn EntityBase,
    ) -> (Vec<BoundingBox>, Vec<(usize, BlockPos)>) {
        self.collect_block_collisions(bounding_box, entity, false, |_| false)
            .unwrap_or_default()
    }

    /// Gather movement shapes using the entity's context without reading unloaded terrain.
    pub fn loaded_block_collisions(
        &self,
        bounds: BoundingBox,
        entity: &dyn EntityBase,
        ignore: impl Fn(&Block) -> bool,
    ) -> Option<Vec<BoundingBox>> {
        if !std::ptr::eq(
            self,
            std::ptr::from_ref(&**entity.get_entity().world.load()),
        ) {
            return None;
        }
        self.loaded_scan_bounds(&bounds)?;
        self.collect_block_collisions(bounds, entity, true, ignore)
            .map(|(shapes, _)| shapes)
    }

    #[expect(
        clippy::type_complexity,
        reason = "outer Option signals unloaded chunk; inner Option signals multi-chunk or overflow fallback"
    )]
    pub(crate) fn scan_single_chunk_blocks<const N: usize>(
        &self,
        min: BlockPos,
        max: BlockPos,
        require_loaded: bool,
        skip: impl Fn(BlockStateId) -> bool,
    ) -> Option<Option<([(BlockPos, BlockStateId); N], usize)>> {
        if min.0.x > max.0.x || min.0.y > max.0.y || min.0.z > max.0.z {
            return Some(Some(([(BlockPos::ZERO, BlockStateId::default()); N], 0)));
        }
        let min_cx = min.0.x >> 4;
        let max_cx = max.0.x >> 4;
        let min_cz = min.0.z >> 4;
        let max_cz = max.0.z >> 4;
        if min_cx != max_cx || min_cz != max_cz {
            return Some(None);
        }

        let chunk_coord = Vector2::new(min_cx, min_cz);
        let min_rx = (min.0.x & 15) as usize;
        let max_rx = (max.0.x & 15) as usize;
        let min_rz = (min.0.z & 15) as usize;
        let max_rz = (max.0.z & 15) as usize;
        let mut out = [(BlockPos::ZERO, BlockStateId::default()); N];
        let mut count = 0usize;
        let mut overflow = false;

        let loaded = self.with_cached_chunk(&chunk_coord, |chunk| {
            let base_x = chunk_coord.x << 4;
            let base_z = chunk_coord.y << 4;
            chunk.section.visit_blocks_in_chunk_bounds(
                (min_rx, min.0.y, min_rz),
                (max_rx, max.0.y, max_rz),
                &skip,
                |rx, y, rz, state_id| {
                    if skip(state_id) {
                        return std::ops::ControlFlow::Continue(());
                    }
                    if count < N {
                        out[count] = (
                            BlockPos::new(
                                base_x + i32::try_from(rx).unwrap_or(0),
                                y,
                                base_z + i32::try_from(rz).unwrap_or(0),
                            ),
                            state_id,
                        );
                        count += 1;
                        std::ops::ControlFlow::Continue(())
                    } else {
                        overflow = true;
                        std::ops::ControlFlow::Break(())
                    }
                },
            );
        });

        if loaded.is_none() {
            return if require_loaded {
                None
            } else {
                Some(Some((out, 0)))
            };
        }
        if overflow {
            Some(None)
        } else {
            Some(Some((out, count)))
        }
    }

    fn visit_block_collisions(
        &self,
        bounding_box: BoundingBox,
        entity: &dyn EntityBase,
        require_loaded: bool,
        ignore: impl Fn(&Block) -> bool,
        mut on_shape: impl FnMut(BoundingBox) -> std::ops::ControlFlow<()>,
        mut on_pos: impl FnMut(usize, BlockPos),
    ) -> Option<()> {
        let mut shape_count = 0usize;
        let mut stopped = false;
        self.visit_still_block_collisions(
            bounding_box,
            entity,
            require_loaded,
            ignore,
            |shape| {
                shape_count += 1;
                let flow = on_shape(shape);
                stopped = flow.is_break();
                flow
            },
            &mut on_pos,
        )?;
        if stopped {
            return Some(());
        }
        // The shape of a moving block can leave its cell, so ask the moving blocks themselves.
        for pos in self.moving_blocks.near(&bounding_box) {
            let mut collided = false;
            for shape in self.moving_piston_collision_shapes(&pos) {
                let shape = shape.at_pos(pos);
                if shape.intersects(&bounding_box) {
                    collided = true;
                    shape_count += 1;
                    if on_shape(shape).is_break() {
                        return Some(());
                    }
                }
            }
            if collided {
                on_pos(shape_count, pos);
            }
        }
        Some(())
    }

    /// The collisions of every block but the moving ones.
    #[expect(
        clippy::too_many_lines,
        reason = "shared collision visitor across collect and short-circuiting emptiness checks"
    )]
    fn visit_still_block_collisions(
        &self,
        bounding_box: BoundingBox,
        entity: &dyn EntityBase,
        require_loaded: bool,
        ignore: impl Fn(&Block) -> bool,
        mut on_shape: impl FnMut(BoundingBox) -> std::ops::ControlFlow<()>,
        mut on_pos: impl FnMut(usize, BlockPos),
    ) -> Option<()> {
        let (vanilla, search) = Self::block_collision_search_boxes(&bounding_box);
        let expanded = search != vanilla;
        let bb_min_y = bounding_box.min_block_pos().0.y;
        let ignored = entity.ignored_block_collisions();
        let pass_through = entity.get_entity().pass_through_block.load();
        let mut shape_count = 0usize;

        if let Some((blocks, count)) = self.scan_single_chunk_blocks::<32>(
            BlockPos(search.min),
            BlockPos(search.max),
            require_loaded,
            |state_id| {
                state_id == Block::AIR.default_state.id || BlockState::from_id(state_id).is_air()
            },
        )? {
            for &(pos, state_id) in &blocks[..count] {
                if ignored.is_some_and(|(below, slope)| pos == below || slope == Some(pos)) {
                    continue;
                }
                if !self.is_in_build_limit(pos) {
                    continue;
                }
                // A full-cube vanilla block strictly below `bounding_box` has max Y <= `bounding_box.min.y`
                // and cannot overhang into the entity's box.
                if pos.0.y < bb_min_y
                    && state_id.is_vanilla()
                    && BlockState::from_id(state_id).is_full_cube()
                {
                    continue;
                }
                if expanded && state_id.is_vanilla() && !vanilla.contains_pos(&pos.0) {
                    continue;
                }

                let block = Block::from_state_id(state_id);
                if ignore(block) {
                    continue;
                }
                if pass_through == Some(block.id.as_u16()) {
                    continue;
                }

                let mut collided = false;
                if block == &Block::POWDER_SNOW {
                    if let Some(shape) =
                        crate::block::blocks::powder_snow::collision_shape_for_entity(entity, &pos)
                    {
                        let shape = shape.at_pos(pos);
                        if shape.intersects(&bounding_box) {
                            collided = true;
                            shape_count += 1;
                            if on_shape(shape).is_break() {
                                return Some(());
                            }
                        }
                    }
                } else if block == &Block::LAVA
                    || block == &Block::WATER
                    || pumpkin_data::content::fluid_at_state(state_id).is_some()
                {
                    if let Some(shape) =
                        Self::liquid_collision_shape_for_entity(entity, self, &pos, state_id)
                    {
                        let shape = shape.at_pos(pos);
                        if shape.intersects(&bounding_box) {
                            collided = true;
                            shape_count += 1;
                            if on_shape(shape).is_break() {
                                return Some(());
                            }
                        }
                    }
                } else if let Some(shapes) = (!state_id.is_vanilla())
                    .then(|| ENTITY_COLLISION_SHAPE.get())
                    .flatten()
                    .and_then(|hook| hook(self, pos, state_id, entity))
                {
                    for shape in shapes {
                        let shape = shape.at_pos(pos);
                        if shape.intersects(&bounding_box) {
                            collided = true;
                            shape_count += 1;
                            if on_shape(shape).is_break() {
                                return Some(());
                            }
                        }
                    }
                } else {
                    let state = BlockState::from_id(state_id);
                    for shape in state.get_block_collision_shapes() {
                        let shape = shape.at_pos(pos);
                        if shape.intersects(&bounding_box) {
                            collided = true;
                            shape_count += 1;
                            if on_shape(shape).is_break() {
                                return Some(());
                            }
                        }
                    }
                }

                if collided {
                    on_pos(shape_count, pos);
                }
            }
            return Some(());
        }

        let pos_iter = BlockPos::iterate(BlockPos(search.min), BlockPos(search.max));
        for pos in pos_iter {
            if ignored.is_some_and(|(below, slope)| pos == below || slope == Some(pos)) {
                continue;
            }
            if !self.is_in_build_limit(pos) {
                continue;
            }
            let state = if require_loaded {
                self.get_block_state_if_loaded(&pos)?
            } else {
                self.get_block_state(&pos)
            };

            if state.is_air() {
                continue;
            }
            if expanded && state.id.is_vanilla() && !vanilla.contains_pos(&pos.0) {
                continue;
            }

            let block = Block::from_state_id(state.id);
            if ignore(block) {
                continue;
            }
            if pass_through == Some(block.id.as_u16()) {
                continue;
            }

            if block == &Block::MOVING_PISTON {
                // Added by visit_block_collisions.
                continue;
            }
            let mut collided = false;
            if block == &Block::POWDER_SNOW {
                if let Some(shape) =
                    crate::block::blocks::powder_snow::collision_shape_for_entity(entity, &pos)
                {
                    let shape = shape.at_pos(pos);
                    if shape.intersects(&bounding_box) {
                        collided = true;
                        shape_count += 1;
                        if on_shape(shape).is_break() {
                            return Some(());
                        }
                    }
                }
            } else if block == &Block::LAVA
                || block == &Block::WATER
                || pumpkin_data::content::fluid_at_state(state.id).is_some()
            {
                if let Some(shape) =
                    Self::liquid_collision_shape_for_entity(entity, self, &pos, state.id)
                {
                    let shape = shape.at_pos(pos);
                    if shape.intersects(&bounding_box) {
                        collided = true;
                        shape_count += 1;
                        if on_shape(shape).is_break() {
                            return Some(());
                        }
                    }
                }
            } else if let Some(shapes) = (!state.id.is_vanilla())
                .then(|| ENTITY_COLLISION_SHAPE.get())
                .flatten()
                .and_then(|hook| hook(self, pos, state.id, entity))
            {
                for shape in shapes {
                    let shape = shape.at_pos(pos);
                    if shape.intersects(&bounding_box) {
                        collided = true;
                        shape_count += 1;
                        if on_shape(shape).is_break() {
                            return Some(());
                        }
                    }
                }
            } else if (!state.id.is_vanilla() || !state.collision_shapes.is_empty())
                && (state.id.is_vanilla()
                    || pumpkin_data::content::state(state.id.as_u32())
                        .and_then(|state| {
                            state
                                .outline_shape
                                .is_none()
                                .then_some(state.scaffolding)
                                .flatten()
                        })
                        .is_none_or(|props| {
                            // A permanent bottom scaffold always collides. The other
                            // states inherit scaffolding's standing and descending checks.
                            props.bottom
                                || (!entity.get_entity().is_sneaking()
                                    && entity.get_entity().pos.load().y
                                        > f64::from(pos.0.y) + 1.0 - 1.0e-5)
                        }))
            {
                for shape in state.get_block_collision_shapes_at(&pos) {
                    let shape = shape.at_pos(pos);
                    if shape.intersects(&bounding_box) {
                        collided = true;
                        shape_count += 1;
                        if on_shape(shape).is_break() {
                            return Some(());
                        }
                    }
                }
            }

            if collided {
                on_pos(shape_count, pos);
            }
        }

        Some(())
    }

    fn collect_block_collisions(
        &self,
        bounding_box: BoundingBox,
        entity: &dyn EntityBase,
        require_loaded: bool,
        ignore: impl Fn(&Block) -> bool,
    ) -> Option<BlockCollisionResult> {
        let mut collisions = Vec::new();
        let mut positions = Vec::new();
        self.visit_block_collisions(
            bounding_box,
            entity,
            require_loaded,
            ignore,
            |shape| {
                collisions.push(shape);
                std::ops::ControlFlow::Continue(())
            },
            |count, pos| positions.push((count, pos)),
        )?;
        Some((collisions, positions))
    }

    fn has_block_collision_for_entity(
        &self,
        bounding_box: BoundingBox,
        entity: &dyn EntityBase,
    ) -> bool {
        let mut found = false;
        let _ = self.visit_block_collisions(
            bounding_box,
            entity,
            false,
            |_| false,
            |_| {
                found = true;
                std::ops::ControlFlow::Break(())
            },
            |_, _| {},
        );
        found
    }

    fn liquid_collision_shape_for_entity(
        entity: &dyn EntityBase,
        world: &Self,
        position: &BlockPos,
        state_id: BlockStateId,
    ) -> Option<BoundingBox> {
        // LiquidBlock.getCollisionShape: only a source block (level 0) is stable.
        let (fluid, fluid_state) = pumpkin_data::fluid::Fluid::fluid_state_of(state_id);
        if !fluid_state.is_source {
            return None;
        }
        let mob = entity.get_mob()?;
        let shape = crate::entity::mob::liquid_collision_shape(mob)?;
        (entity.get_entity().is_above_shape(&shape, position)
            && crate::entity::mob::can_stand_on_fluid(mob, fluid)
            && !world.get_fluid(&position.up()).matches_type(fluid))
        .then_some(shape)
    }

    /// Vanilla `findFreePosition`: the point in `allowed_centers` closest to `preferred_center`
    /// where a box of `size` touches no block inside the world border.
    pub fn find_free_position(
        &self,
        source: &dyn EntityBase,
        allowed_centers: &BoundingBox,
        preferred_center: Vector3<f64>,
        size: Vector3<f64>,
    ) -> Option<Vector3<f64>> {
        let (collisions, _) =
            self.get_block_collisions(allowed_centers.expand(size.x, size.y, size.z), source);
        let mut free_spots = vec![*allowed_centers];
        {
            let border = self
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for shape in collisions {
                if !border.contains(shape.min.x, shape.min.z)
                    || !border.contains(shape.max.x - 1.0E-5, shape.max.z - 1.0E-5)
                {
                    continue;
                }
                let blocked = shape.expand(size.x / 2.0, size.y / 2.0, size.z / 2.0);
                free_spots = free_spots
                    .iter()
                    .flat_map(|spot| spot.subtract(&blocked))
                    .collect();
            }
        }
        free_spots
            .iter()
            .map(|spot| spot.closest_point_to(preferred_center))
            .min_by(|a, b| {
                (*a - preferred_center)
                    .length_squared()
                    .total_cmp(&(*b - preferred_center).length_squared())
            })
    }

    pub fn is_space_empty(&self, bounding_box: BoundingBox) -> bool {
        let min = bounding_box.min_block_pos();
        let max = bounding_box.max_block_pos();

        if let Some(Some((hits, count))) = self.scan_single_chunk_blocks::<32>(
            min,
            max,
            false,
            pumpkin_data::block_properties::is_air,
        ) {
            for &(pos, state_id) in &hits[..count] {
                let state = BlockState::from_id(state_id);
                if Self::check_collision(&bounding_box, pos, state, false, |_| ()) {
                    return false;
                }
            }
            return true;
        }

        for pos in BlockPos::iterate(min, max) {
            let state = self.get_block_state(&pos);
            if state.is_air() {
                continue;
            }
            let collided = Self::check_collision(&bounding_box, pos, state, false, |_| ());

            if collided {
                return false;
            }
        }
        true
    }

    /// Returns `true` when every block cell intersecting `bounding_box` is in a single loaded
    /// chunk and has an air state.
    pub(crate) fn is_box_pure_air(&self, bounding_box: BoundingBox) -> bool {
        let min = bounding_box.min_block_pos();
        let max = bounding_box.max_block_pos();
        matches!(
            self.scan_single_chunk_blocks::<1>(
                min,
                max,
                true,
                pumpkin_data::block_properties::is_air,
            ),
            Some(Some((_, 0)))
        )
    }

    /// Use the same contextual block geometry as movement for an entity's overlap check.
    pub(crate) fn is_space_empty_for_entity(
        &self,
        bounding_box: BoundingBox,
        entity: &dyn EntityBase,
    ) -> bool {
        if ENTITY_COLLISION_SHAPE.get().is_some() {
            !self.has_block_collision_for_entity(bounding_box, entity)
        } else {
            self.is_space_empty(bounding_box)
        }
    }

    /// Vanilla `CollisionGetter.noBlockCollision` for `bounding_box`.
    pub fn no_block_collision(&self, bounding_box: BoundingBox) -> bool {
        // Vanilla scans one block past the box so shapes that overhang their block are found.
        let min = bounding_box
            .min_block_pos()
            .offset(Vector3::new(-1, -1, -1));
        let max = bounding_box.max_block_pos().offset(Vector3::new(1, 1, 1));
        BlockPos::iterate(min, max).all(|position| {
            self.get_block_state(&position)
                .get_block_collision_shapes_at(&position)
                .all(|shape| !shape.at_pos(position).intersects(&bounding_box))
        })
    }

    /// No other entity that blocks building overlaps `entity`, ignoring its own vehicle group.
    pub fn is_unobstructed(&self, entity: &Entity) -> bool {
        let bounds = entity.bounding_box.load();
        let root_vehicle = entity.root_vehicle_id();
        let unobstructed = |other: &dyn EntityBase| {
            let other = other.get_entity();
            !other.is_alive() || !other.blocks_building || other.root_vehicle_id() == root_vehicle
        };
        let mut blocked = false;
        self.visit_entities_at_box(&bounds, |other| {
            if unobstructed(other.as_ref()) {
                std::ops::ControlFlow::Continue(())
            } else {
                blocked = true;
                std::ops::ControlFlow::Break(())
            }
        });
        if blocked {
            return false;
        }
        self.visit_players_at_box(&bounds, |player| {
            if player.is_spectator() || unobstructed(player.as_ref()) {
                std::ops::ControlFlow::Continue(())
            } else {
                blocked = true;
                std::ops::ControlFlow::Break(())
            }
        });
        !blocked
    }

    /// A living, non-spectator player is within `range` of `pos`; a negative range matches any.
    pub fn has_nearby_alive_player(&self, pos: Vector3<f64>, range: f64) -> bool {
        self.players.load().iter().any(|player| {
            !player.is_spectator()
                && player.get_entity().is_alive()
                && (range < 0.0
                    || player.get_entity().pos.load().squared_distance_to_vec(&pos) < range * range)
        })
    }

    pub(crate) fn loaded_and_entity_can_stand_on_face(
        &self,
        pos: &BlockPos,
        entity: &dyn EntityBase,
        face: BlockDirection,
    ) -> bool {
        let Some(state) = self.get_block_state_if_loaded(pos) else {
            return false;
        };
        if state.id.to_block() == &Block::POWDER_SNOW {
            crate::block::blocks::powder_snow::collision_shape_for_entity(entity, pos).is_some_and(
                |shape| BlockState::collision_shape_is_face_full(std::iter::once(shape), face),
            )
        } else {
            state.is_collision_face_full(face)
        }
    }

    pub fn no_collision(&self, source: &dyn EntityBase, bounding_box: BoundingBox) -> bool {
        (if source.get_entity().native_dimensions().is_some() {
            !self.has_block_collision_for_entity(bounding_box, source)
        } else {
            self.is_space_empty(bounding_box)
        }) && self.no_entity_collision(Some(source), bounding_box)
            && self.no_border_collision(source, bounding_box)
    }

    pub fn no_entity_collision(
        &self,
        source: Option<&dyn EntityBase>,
        bounding_box: BoundingBox,
    ) -> bool {
        if self.collidable_entity_count.load(Relaxed) == 0 {
            return true;
        }
        let average_size = ((bounding_box.max.x - bounding_box.min.x)
            + (bounding_box.max.y - bounding_box.min.y)
            + (bounding_box.max.z - bounding_box.min.z))
            / 3.0;
        if average_size < 1.0E-7 {
            return true;
        }

        let area = bounding_box.expand_all(1.0E-7);
        !self.any_collidable_at_box(&area, |entity| {
            let other = entity.get_entity();
            !entity.is_spectator()
                && source.is_none_or(|source| other.entity_id != source.get_entity().entity_id)
                && entity.is_collidable(source)
                && source
                    .is_none_or(|source| !source.get_entity().is_passenger_of_same_vehicle(other))
        })
    }

    pub fn no_border_collision(&self, source: &dyn EntityBase, bounding_box: BoundingBox) -> bool {
        let border = self
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !border.is_inside_close_to_border(source.get_entity(), &bounding_box)
            || border.collision_shape_contains(&bounding_box)
    }

    /// Vanilla's `BlockView.getDismountHeight()`.
    /// Returns the Y surface height for dismounting at the given block position,
    /// or `f64::NEG_INFINITY` if no valid surface exists.
    pub fn get_dismount_height(&self, pos: &BlockPos) -> f64 {
        let state = self.get_block_state(pos);
        let max_y = state
            .get_block_collision_shapes_at(pos)
            .map(|s| s.max.y)
            .fold(f64::NEG_INFINITY, f64::max);
        if max_y != f64::NEG_INFINITY {
            return max_y;
        }
        // No collision at pos â€” check block below
        let below = BlockPos(Vector3::new(pos.0.x, pos.0.y - 1, pos.0.z));
        let below_state = self.get_block_state(&below);
        let below_max_y = below_state
            .get_block_collision_shapes_at(&below)
            .map(|s| s.max.y)
            .fold(f64::NEG_INFINITY, f64::max);
        if below_max_y >= 1.0 {
            below_max_y - 1.0
        } else {
            f64::NEG_INFINITY
        }
    }

    pub fn tick_spawning_chunk(
        self: &Arc<Self>,
        chunk_pos: Vector2<i32>,
        chunk: &Arc<ChunkData>,
        spawn_list: &Vec<&'static MobCategory>,
        spawn_state: &Arc<SpawnState>,
    ) {
        if spawn_list.is_empty()
            || !self
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_chunk(chunk_pos.x, chunk_pos.y)
        {
            return;
        }
        spawn_for_chunk(
            self,
            chunk_pos,
            chunk,
            spawn_state,
            spawn_list,
            self.is_thundering(),
        );
    }

    pub fn tick_precipitation(self: &Arc<Self>, pos: BlockPos) {
        let top_pos = BlockPos::new(
            pos.0.x,
            self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1,
            pos.0.z,
        );
        self.tick_precipitation_at(top_pos);
    }

    fn tick_precipitation_at(self: &Arc<Self>, top_pos: BlockPos) {
        let below_pos = top_pos.down();
        let biome = self.get_biome(&top_pos);

        if self.should_freeze_at(biome, &below_pos) {
            crate::block::fluid::form_from_fluid(self, &below_pos, &Block::WATER, &Block::ICE);
        }

        if !self.is_raining() {
            return;
        }

        let max_snow_height = self
            .level_info
            .load()
            .game_rules
            .max_snow_accumulation_height;
        if max_snow_height > 0 && self.should_snow_at(biome, &top_pos) {
            let (top_block, top_state_id) = self.get_block_and_state_id(&top_pos);
            let next_snow_state = if top_block == &Block::SNOW {
                let mut props =
                    pumpkin_data::block_properties::SnowLikeProperties::from_state_id(top_state_id);
                let cap = max_snow_height.min(8) as u8;
                (props.layers < cap).then(|| {
                    props.layers += 1;
                    props.to_state_id(&Block::SNOW)
                })
            } else {
                Some(Block::SNOW.default_state.id)
            };
            if let Some(new_state_id) = next_snow_state {
                let event = crate::plugin::api::events::block::block_form::BlockFormEvent::new(
                    self.clone(),
                    top_pos,
                    &Block::SNOW,
                );
                if self.fire_block_event(&top_pos, top_block, event).is_some() {
                    self.set_block_state_if(&top_pos, new_state_id, BlockFlags::NOTIFY_ALL, |id| {
                        id == top_state_id
                    });
                }
            }
        }

        let below_biome = self.get_biome(&below_pos);
        if below_biome.weather.has_precipitation() {
            let is_rain = below_biome.weather.warm_enough_to_rain(
                below_pos.0.x,
                below_pos.0.y,
                below_pos.0.z,
                self.sea_level,
            );
            let (below_block, below_state_id) = self.get_block_and_state_id(&below_pos);
            if matches!(
                below_block.id,
                pumpkin_data::BlockId::CAULDRON
                    | pumpkin_data::BlockId::WATER_CAULDRON
                    | pumpkin_data::BlockId::POWDER_SNOW_CAULDRON
            ) {
                crate::block::blocks::cauldron::CauldronBlock::handle_precipitation(
                    self,
                    &below_pos,
                    below_block.id,
                    below_state_id,
                    is_rain,
                );
            }
        }
    }

    fn should_freeze_at(&self, biome: &pumpkin_data::biome::Biome, pos: &BlockPos) -> bool {
        if biome
            .weather
            .warm_enough_to_rain(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
        {
            return false;
        }
        let max_y = self.dimension.min_y + self.dimension.height;
        if pos.0.y < self.dimension.min_y || pos.0.y >= max_y {
            return false;
        }
        if self.get_block_light_level(pos).unwrap_or(0) >= 10 {
            return false;
        }
        if self.get_block_state_id(pos) != Block::WATER.default_state.id {
            return false;
        }
        let is_water = |neighbor: BlockPos| {
            !self.level.is_chunk_loaded(&neighbor.chunk_position())
                || pumpkin_data::tag::Taggable::has_tag(
                    self.get_fluid(&neighbor),
                    &pumpkin_data::tag::Fluid::MINECRAFT_WATER,
                )
        };
        !(is_water(pos.west())
            && is_water(pos.east())
            && is_water(pos.north())
            && is_water(pos.south()))
    }

    fn should_snow_at(&self, biome: &pumpkin_data::biome::Biome, pos: &BlockPos) -> bool {
        if !biome.weather.has_precipitation()
            || biome
                .weather
                .warm_enough_to_rain(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
        {
            return false;
        }
        let max_y = self.dimension.min_y + self.dimension.height;
        if pos.0.y < self.dimension.min_y || pos.0.y >= max_y {
            return false;
        }
        if self.get_block_light_level(pos).unwrap_or(0) >= 10 {
            return false;
        }
        let (block, state) = self.get_block_and_state(pos);
        (state.is_air() || block == &Block::SNOW)
            && crate::block::blocks::snow::can_place_at(self, pos)
    }

    fn tick_thunder(self: &Arc<Self>, chunk_pos: Vector2<i32>) {
        let rand_value = rng().random::<i32>() >> 2;
        let random_pos = BlockPos(Vector3::new(
            (chunk_pos.x << 4) + (rand_value & 15),
            (rand_value >> 16) & 15,
            (chunk_pos.y << 4) + ((rand_value >> 8) & 15),
        ));
        let pos = self.find_lightning_target_around(random_pos);
        if !self.is_raining_at(&pos) {
            return;
        }
        let difficulty = crate::entity::mob::equipment::RegionalDifficulty::at(self, pos.to_f64());
        let is_trap = self.level_info.load().game_rules.spawn_mobs
            && rng().random::<f64>() < f64::from(difficulty.effective_difficulty) * 0.01
            && !pumpkin_data::tag::Taggable::has_tag(
                self.get_block(&pos.down()),
                &pumpkin_data::tag::Block::MINECRAFT_LIGHTNING_RODS,
            );
        if is_trap {
            let horse = crate::entity::r#type::from_type(
                &EntityType::SKELETON_HORSE,
                Vector3::new(f64::from(pos.0.x), f64::from(pos.0.y), f64::from(pos.0.z)),
                self,
                uuid::Uuid::new_v4(),
            );
            if let Some(skeleton_horse) =
                horse
                    .cast_any()
                    .downcast_ref::<crate::entity::passive::skeleton_horse::SkeletonHorseEntity>()
            {
                skeleton_horse.set_trap(true);
                crate::entity::ageable::AgeableMob::set_age(skeleton_horse, 0);
            }
            self.spawn_entity(horse);
        }
        let bolt = crate::entity::r#type::from_type(
            &EntityType::LIGHTNING_BOLT,
            pos.to_f64().add_raw(0.5, 0.0, 0.5),
            self,
            uuid::Uuid::new_v4(),
        );
        if let Some(lightning) = bolt
            .cast_any()
            .downcast_ref::<crate::entity::lightning::LightningBoltEntity>()
        {
            lightning.set_visual_only(is_trap);
        }
        self.spawn_entity(bolt);
    }

    fn find_lightning_target_around(&self, pos: BlockPos) -> BlockPos {
        let mut center = BlockPos(Vector3::new(
            pos.0.x,
            self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1,
            pos.0.z,
        ));
        if let Some(rod) = self.find_lightning_rod(center) {
            return rod;
        }
        let max_y = self.dimension.min_y + self.dimension.height - 1;
        let search = BoundingBox::new(
            Vector3::new(
                f64::from(center.0.x),
                f64::from(center.0.y),
                f64::from(center.0.z),
            ),
            Vector3::new(
                f64::from(center.0.x + 1),
                f64::from(max_y + 2),
                f64::from(center.0.z + 1),
            ),
        )
        .expand(3.0, 3.0, 3.0);
        let mut targets: Vec<BlockPos> = Vec::new();
        self.visit_entities_of_type_at_box(
            &search,
            crate::entity::is_living_entity_type,
            |entity| {
                if entity.get_living_entity().is_some() {
                    let base = entity.get_entity();
                    let block_pos = base.block_pos.load();
                    if base.is_alive() && self.can_see_sky(&block_pos) {
                        targets.push(block_pos);
                    }
                }
                std::ops::ControlFlow::Continue(())
            },
        );
        self.visit_players_at_box(&search, |player| {
            let base = &player.living_entity.entity;
            let block_pos = base.block_pos.load();
            if base.is_alive() && self.can_see_sky(&block_pos) {
                targets.push(block_pos);
            }
            std::ops::ControlFlow::Continue(())
        });
        if !targets.is_empty() {
            return targets.swap_remove(rng().random_range(0..targets.len()));
        }
        if center.0.y == self.dimension.min_y - 1 {
            center = center.up_height(2);
        }
        center
    }

    pub fn sections_to_village(&self, section: SectionPos) -> i32 {
        let cached = {
            self.portal_poi
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_sections_to_village(section)
        };
        if let Some(dist) = cached {
            return dist;
        }
        self.portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sections_to_village(section)
    }

    /// Concurrent read-first lookup of a POI type at `pos`, upgrading to a write lock
    /// only when the region has not been loaded yet.
    #[must_use]
    pub fn poi_get_type(&self, pos: &BlockPos) -> Option<PoiType> {
        let cached = {
            self.portal_poi
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_get_type(pos)
        };
        if let Some(found) = cached {
            return found;
        }
        self.portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_type(pos)
    }

    /// Concurrent read-first POI radius query, upgrading to a write lock only when
    /// a covered region has not been loaded yet.
    #[must_use]
    pub fn poi_find_all_closest_first_with_type(
        &self,
        predicate: &dyn Fn(PoiType) -> bool,
        filter: &dyn Fn(BlockPos) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: pumpkin_world::poi::Occupancy,
    ) -> Vec<(PoiType, BlockPos)> {
        let cached = {
            self.portal_poi
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_find_all_closest_first_with_type(predicate, filter, center, radius, occupancy)
        };
        if let Some(found) = cached {
            return found;
        }
        self.portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .find_all_closest_first_with_type(predicate, filter, center, radius, occupancy)
    }

    /// Concurrent read-first POI range query.
    #[must_use]
    pub fn poi_get_records_in_range(
        &self,
        predicate: &dyn Fn(PoiType) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: pumpkin_world::poi::Occupancy,
    ) -> Vec<pumpkin_world::poi::PoiRecord> {
        let cached = {
            self.portal_poi
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .try_get_records_in_range(predicate, center, radius, occupancy)
        };
        if let Some(found) = cached {
            return found;
        }
        self.portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_records_in_range(predicate, center, radius, occupancy)
    }

    /// True if any raid is currently registered in this world (lock-free during entity ticks).
    #[must_use]
    pub fn has_active_raids(&self) -> bool {
        if self.tick_snapshot_active.load(Ordering::Acquire) {
            return self.tick_has_raids_snapshot.load(Relaxed);
        }
        !self
            .raids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .raid_map
            .is_empty()
    }

    pub fn is_close_to_village(&self, pos: &BlockPos, section_distance: i32) -> bool {
        section_distance <= PoiStorage::MAX_VILLAGE_DISTANCE
            && self.sections_to_village(SectionPos::of(pos)) <= section_distance
    }

    pub fn is_village(&self, pos: &BlockPos) -> bool {
        self.is_close_to_village(pos, 1)
    }

    fn find_lightning_rod(&self, center: BlockPos) -> Option<BlockPos> {
        let (rod, _) = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .find_closest_where(center, LIGHTNING_ROD_SEARCH_RADIUS, |poi_type, rod_pos| {
                PoiType::from_name(poi_type) == Some(PoiType::LightningRod)
                    && rod_pos.squared_distance(&center)
                        <= LIGHTNING_ROD_SEARCH_RADIUS * LIGHTNING_ROD_SEARCH_RADIUS
                    && rod_pos.0.y
                        == self.get_heightmap_height(WorldSurface, rod_pos.0.x, rod_pos.0.z)
            })?;
        Some(rod.up())
    }

    #[inline]
    #[must_use]
    pub(crate) const fn section_block_gen_stripe(packed_section_pos: i64) -> usize {
        let h = (packed_section_pos as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        ((h ^ (h >> 32)) as usize) & 4095
    }

    #[inline]
    #[must_use]
    pub(crate) fn section_block_change_gen(&self, packed_section_pos: i64) -> u64 {
        self.section_block_change_gens[Self::section_block_gen_stripe(packed_section_pos)]
            .load(Relaxed)
    }

    #[inline]
    #[must_use]
    pub(crate) fn section_block_change_gen_by_stripe(&self, stripe: usize) -> u64 {
        self.section_block_change_gens[stripe & 4095].load(Relaxed)
    }

    #[inline]
    pub(crate) fn bump_block_change_gen(&self, pos: &BlockPos) {
        self.block_change_gen.fetch_add(1, Ordering::Release);
        let min_cx = (pos.0.x - 1) >> 4;
        let max_cx = (pos.0.x + 1) >> 4;
        let min_sy = (pos.0.y - 1) >> 4;
        let max_sy = (pos.0.y + 1) >> 4;
        let min_cz = (pos.0.z - 1) >> 4;
        let max_cz = (pos.0.z + 1) >> 4;
        for cx in min_cx..=max_cx {
            for sy in min_sy..=max_sy {
                for cz in min_cz..=max_cz {
                    let packed = Entity::pack_section_pos(cx, sy, cz);
                    self.section_block_change_gens[Self::section_block_gen_stripe(packed)]
                        .fetch_add(1, Relaxed);
                }
            }
        }
    }

    pub(crate) fn current_sleep_tick(&self) -> u64 {
        self.sleep_tick.load(Ordering::Acquire)
    }

    pub fn get_world_age(&self) -> i64 {
        if self.tick_snapshot_active.load(Ordering::Acquire) {
            return self.tick_world_age_snapshot.load(Relaxed);
        }
        self.level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .world_age
    }

    pub fn get_time_of_day(&self) -> i64 {
        if self.tick_snapshot_active.load(Ordering::Acquire) {
            return self.tick_time_of_day_snapshot.load(Relaxed);
        }
        self.level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .time_of_day
    }

    /// Vanilla `MinecraftServer.forceGameTimeSynchronization`.
    ///
    /// Broadcasts current overworld `getGameTime()` with an empty clock map.
    /// Must run before [`crate::world::time::LevelTime::tick`]: the client
    /// already advanced to this number in `ClientLevel.tickTime()`. Sending the
    /// post-increment value, or a clock snapshot, makes `getGameTime()` hold
    /// for two client ticks, so `Entity.limitPistonMovement` does not reset
    /// `pistonDeltas` and clips the second honey/piston step at Â±0.51.
    pub fn force_game_time_synchronization(&self, server: &Server) {
        let level_time = self
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        level_time.send_game_time_sync(server);
    }

    pub fn set_time_of_day(&self, time: i64) {
        let level_time = {
            let mut guard = self
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.set_time(time);
            guard.clone()
        };
        level_time.send_time(self);
    }

    pub fn is_raining(&self) -> bool {
        self.weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .raining
    }

    pub fn is_raining_at(&self, pos: &BlockPos) -> bool {
        if !self.is_raining() {
            return false;
        }
        if self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1 > pos.0.y {
            return false;
        }
        self.can_see_sky(pos)
            && self
                .get_biome(pos)
                .weather
                .is_rain_at(pos.0.x, pos.0.y, pos.0.z, self.sea_level)
    }

    pub fn has_precipitation_at(&self, pos: &BlockPos) -> bool {
        if !self.is_raining() {
            return false;
        }
        if self.get_heightmap_height(MotionBlocking, pos.0.x, pos.0.z) + 1 > pos.0.y {
            return false;
        }
        self.can_see_sky(pos) && self.get_biome(pos).weather.has_precipitation()
    }

    /// Block check matches vanilla `ServerGamePacketListenerImpl.noBlocksAround` (inflated by
    /// `0.0625`, expanded `0.55` downward). The entity scan below the subject's feet stands in
    /// for vanilla's server-side `verticalCollisionBelow` on collidable entities (boats, shulkers,
    /// happy ghasts).
    #[must_use]
    pub fn no_blocks_around(&self, subject: &dyn EntityBase, bb: BoundingBox) -> bool {
        let inflated = bb.expand_all(0.0625);
        let check_box = BoundingBox::new(
            Vector3::new(inflated.min.x, inflated.min.y - 0.55, inflated.min.z),
            inflated.max,
        );
        let min = BlockPos::floored_v(check_box.min);
        let max = BlockPos::floored_v(check_box.max);
        if !self.has_chunks_at(min.0.x, min.0.z, max.0.x, max.0.z) {
            return false;
        }
        for pos in BlockPos::iterate(min, max) {
            if !self.get_block_state(&pos).is_air() {
                return false;
            }
        }
        let support_top = bb.min.y + 0.0625;
        let support_box = BoundingBox::new(
            Vector3::new(bb.min.x, check_box.min.y, bb.min.z),
            Vector3::new(bb.max.x, support_top, bb.max.z),
        );
        if self.collidable_entity_count.load(Relaxed) == 0 {
            return true;
        }
        let subject_id = subject.get_entity().entity_id;
        for other in self
            .entity_index
            .collidables_in_box(&self.entities, support_box)
        {
            if other.get_entity().entity_id != subject_id && other.is_collidable(Some(subject)) {
                let other_bb = other.get_entity().bounding_box.load();
                if other_bb.max.y <= support_top && other_bb.intersects(&support_box) {
                    return false;
                }
            }
        }
        true
    }

    pub fn set_raining(&self, raining: bool) {
        if let Some(server) = self.server.upgrade() {
            let world_arc = server.get_world_from_dimension(&self.dimension);
            let mut event =
                crate::plugin::api::events::world::weather_change::WeatherChangeEvent::new(
                    world_arc, raining,
                );
            event = server.plugin_manager.fire_blocking(&server, event);
            if event.cancelled {
                return;
            }
        }
        let mut weather = self
            .weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if weather.raining != raining {
            let thunder = weather.thundering;
            weather.set_weather_parameters(self, 0, 0, raining, thunder);
        }
    }

    pub fn is_thundering(&self) -> bool {
        self.weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .thundering
    }

    fn can_have_weather(&self) -> bool {
        self.dimension.has_skylight
            && !self.dimension.has_ceiling
            && self.dimension != Dimension::THE_END
    }

    /// Thunder only counts while it rains, in a dimension that has weather.
    pub fn is_thunderstorm(&self) -> bool {
        self.can_have_weather() && self.is_raining() && self.is_thundering()
    }

    pub fn set_thundering(&self, thundering: bool) {
        if let Some(server) = self.server.upgrade() {
            let world_arc = server.get_world_from_dimension(&self.dimension);
            let mut event =
                crate::plugin::api::events::world::weather_change::ThunderChangeEvent::new(
                    world_arc, thundering,
                );
            event = server.plugin_manager.fire_blocking(&server, event);
            if event.cancelled {
                return;
            }
        }
        let mut weather = self
            .weather
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if weather.thundering != thundering {
            let raining = weather.raining;
            weather.set_weather_parameters(self, 0, 0, raining, thundering);
        }
    }

    /// Returns the y to spawn at for the given column, keeping `spawn_y` in dimensions with a
    /// ceiling where the top block is the ceiling.
    fn spawn_y_at(&self, position: Vector2<i32>, spawn_y: i32) -> i32 {
        if self.dimension.has_ceiling {
            return spawn_y;
        }
        let top = self.get_top_block(position);
        if top > self.dimension.min_y {
            top + 1
        } else {
            spawn_y
        }
    }

    /// Gets the y position of the first non air block from the top down
    pub fn get_top_block(&self, position: Vector2<i32>) -> i32 {
        let chunk_pos = Vector2::new(position.x >> 4, position.y >> 4);
        let relative_x = (position.x & 15) as usize;
        let relative_z = (position.y & 15) as usize;

        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let height = chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(
                        ChunkHeightmapType::WorldSurface,
                        position.x,
                        position.y,
                        self.dimension.min_y,
                    );

                if height >= self.dimension.min_y {
                    return height;
                }

                for y in (self.dimension.min_y..self.dimension.min_y + self.dimension.height).rev()
                {
                    if let Some(block_id) = chunk
                        .section
                        .get_block_absolute_y(relative_x, y, relative_z)
                        && !is_air(block_id)
                    {
                        return y;
                    }
                }
                self.dimension.min_y
            })
            .unwrap_or(self.dimension.min_y)
    }

    pub fn get_heightmap_height(&self, height_map: ChunkHeightmapType, x: i32, z: i32) -> i32 {
        let chunk_pos = Vector2::new(x >> 4, z >> 4);
        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(height_map, x, z, self.min_y)
            })
            .unwrap_or(self.min_y)
    }

    #[allow(clippy::too_many_lines)]
    pub async fn spawn_bedrock_player(
        &self,
        base_config: &BasicConfiguration,
        player: Arc<Player>,
        server: &Arc<Server>,
    ) {
        static CREATIVE_CONTENT: std::sync::OnceLock<(
            Vec<CreativeGroupInfoPayload>,
            Vec<CreativeItemEntryPayload>,
        )> = std::sync::OnceLock::new();
        static DATA_DRIVEN_BLOCKS: std::sync::OnceLock<Vec<BlockProperty>> =
            std::sync::OnceLock::new();

        let level_info = server.level_info.load();
        let (rain_level, lightning_level) = {
            let weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (weather.rain_level, weather.thunder_level)
        };
        let runtime_id = player.entity_id() as u64;
        let (position, yaw, pitch) = if player.has_played_before.load(Ordering::Relaxed) {
            let position = player.position();
            let yaw = player.get_entity().yaw.load(); //info.spawn_angle;
            let pitch = player.get_entity().pitch.load();

            (position, yaw, pitch)
        } else {
            let spawn_position = Vector2::new(level_info.spawn_x, level_info.spawn_z);
            let chunk_pos = Vector2::new(level_info.spawn_x >> 4, level_info.spawn_z >> 4);
            self.level.get_or_fetch_chunk(chunk_pos, |_| ()).await;
            let pos_y = self.spawn_y_at(spawn_position, level_info.spawn_y);

            let position = Vector3::new(
                f64::from(level_info.spawn_x) + 0.5,
                f64::from(pos_y),
                f64::from(level_info.spawn_z) + 0.5,
            );
            (position, level_info.spawn_yaw, level_info.spawn_pitch)
        };

        // Keep the server-side transform aligned with the StartGame position. In
        // particular, this ensures an early disconnect persists the real spawn.
        player.living_entity.entity.set_pos(position);
        player.living_entity.entity.set_rotation(yaw, pitch);
        player.living_entity.entity.last_pos.store(position);

        // Todo make the data less spread
        let level_settings = LevelSettings {
            seed: self.level.seed.0,
            spawn_biome_type: 0,
            custom_biome_name: String::new(),
            dimension: VarInt(bedrock_dimension_id(&self.dimension)),
            generator_type: VarInt(1),
            world_gamemode: server
                .defaultgamemode
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .gamemode
                .into(),
            hardcore: base_config.hardcore,
            difficulty: VarInt(level_info.difficulty as i32),
            spawn_position: BlockPos::new(
                level_info.spawn_x,
                level_info.spawn_y,
                level_info.spawn_z,
            ),
            has_achievements_disabled: false,
            editor_world_type: VarInt(0),
            is_created_in_editor: false,
            is_exported_from_editor: false,
            editor_level_migration_version: 0,
            day_cycle_stop_time: VarInt(-1),
            education_edition_offer: VarUInt(0),
            has_education_features_enabled: false,
            education_product_id: String::new(),
            rain_level,
            lightning_level,
            has_confirmed_platform_locked_content: false,
            was_multiplayer_intended: true,
            was_lan_broadcasting_intended: true,
            xbox_live_broadcast_setting: GamePublishSetting::Public,
            platform_broadcast_setting: GamePublishSetting::Public,
            commands_enabled: level_info.allow_commands,
            is_texture_packs_required: false,
            rule_data: Vec::new(),
            experiments: Experiments {
                toggles: Vec::new(),
                experiments_ever_toggled: false,
            },
            bonus_chest: false,
            has_start_with_map_enabled: false,
            // TODO Bedrock permission level are different
            permission_level: 2,
            server_simulation_distance: server
                .advanced_config
                .networking
                .bedrock
                .simulation_distance
                .get()
                .into(),
            has_locked_behavior_pack: false,
            has_locked_resource_pack: false,
            is_from_locked_world_template: false,
            is_using_msa_gamertags_only: false,
            is_from_world_template: false,
            is_world_template_option_locked: false,
            is_only_spawning_v1_villagers: false,
            is_disabling_personas: false,
            is_disabling_custom_skins: false,
            emote_chat_muted: false,
            game_version: CURRENT_BEDROCK_MC_VERSION.into(),
            limited_world_width: 0,
            limited_world_height: 0,
            new_nether: true,
            edu_shared_uri_button_name: String::new(),
            edu_shared_uri_link_uri: String::new(),
            override_force_experimental_gameplay_has_value: false,
            chat_restriction_level: 0,
            disable_player_interactions: false,
            server_editor_connection_policy: VarInt(0),
            allow_anonymous_block_drops_in_editor_worlds: false,
        };
        drop(level_info);

        let Some(client) = player.client.bedrock() else {
            return;
        };

        let start_game = CStartGame {
            entity_id: VarLong(runtime_id as _),
            runtime_entity_id: VarULong(runtime_id),
            player_gamemode: player.gamemode.load().into(),
            // Bedrock represents the local player at eye height; Pumpkin stores feet position.
            position: Vector3::new(
                position.x as f32,
                position.y as f32 + player.get_entity().entity_type.eye_height,
                position.z as f32,
            ),
            pitch,
            yaw,
            level_settings,
            level_id: String::new(),
            level_name: "Pumpkin world".to_string(),
            premium_world_template_id: String::new(),
            is_trial: false,
            // Vanilla rewind window so a tick-tagged `SetActorMotion` can replay a jump
            rewind_history_size: VarInt(40),
            server_authoritative_block_breaking: true,
            current_level_time: self.get_world_age() as _,
            enchantment_seed: VarInt(0),
            block_properties: DATA_DRIVEN_BLOCKS
                .get_or_init(|| {
                    let data = include_bytes!("../../../../assets/bedrock/data_driven_blocks.nbt");
                    let mut blocks: Vec<_> = read_gzip_compound_tag(std::io::Cursor::new(data))
                        .into_iter()
                        .flatten()
                        .filter_map(|(name, tag)| match tag {
                            NbtTag::Compound(properties) => {
                                Some(BlockProperty::new(name, properties))
                            }
                            _ => None,
                        })
                        .collect();
                    blocks.sort_unstable_by(|a, b| a.name.cmp(&b.name));
                    blocks
                })
                .clone(),
            // TODO Make this unique
            multiplayer_correlation_id: Uuid::default().to_string(),
            enable_itemstack_net_manager: true,
            server_version: "Pumpkin Rust Server".to_string(),
            compound_id: 10,
            compound_len: VarUInt(0),
            compound_end: 0,
            block_registry_checksum: 0,
            world_template_id: Uuid::nil(),
            enable_clientside_generation: false,
            blocknetwork_ids_are_hashed: true,
            server_auth_sounds: true,
            server_join_information: None,
            telemetry: ServerTelemetryData {
                server_id: String::new(),
                scenario_id: String::new(),
                world_id: String::new(),
                owner_id: String::new(),
            },
        };
        client.send_packet(&CJigsawStructureData).await;
        client.send_packet(&CVoxelShapes).await;
        if let Ok(data) = client.serialize_packet(&start_game) {
            client.send_game_packet(data).await;
        }

        if let Ok(data) = client.serialize_packet(&CCreakingPropertySchema) {
            client.send_game_packet(data).await;
        }

        if let Ok(data) = client.serialize_packet(&CBiomeDefinitionList) {
            client.send_game_packet(data).await;
        }

        let item_registry = CItemRegistry {
            items: BedrockItem::ALL_BEDROCK_ITEMS
                .iter()
                .map(|b| ItemData {
                    item_name: b.registry_key.into(),
                    item_id: b.id,
                    is_component_based: b.component_based,
                    item_version: VarInt::from(match b.version {
                        BedrockItemVersion::Legacy => 0,
                        BedrockItemVersion::DataDriven => 1,
                        BedrockItemVersion::None => 2,
                    }),
                    component_data: b.definition_components.into(),
                })
                .collect::<Vec<_>>(),
        };
        if let Ok(data) = client.serialize_packet(&item_registry) {
            client.send_game_packet(data).await;
        }

        let (groups, entries) = CREATIVE_CONTENT.get_or_init(|| {
            #[cfg(not(feature = "bedrock"))]
            {
                (Vec::new(), Vec::new())
            }
            #[cfg(feature = "bedrock")]
            {
                let groups = pumpkin_data::bedrock_creative::CREATIVE_GROUPS
                    .iter()
                    .map(|g| {
                        let creative_category = match g.category {
                            1 => pumpkin_protocol::bedrock::client::creative_content::CreativeCategory::Construction,
                            2 => pumpkin_protocol::bedrock::client::creative_content::CreativeCategory::Nature,
                            3 => pumpkin_protocol::bedrock::client::creative_content::CreativeCategory::Equipment,
                            4 => pumpkin_protocol::bedrock::client::creative_content::CreativeCategory::Items,
                            5 => pumpkin_protocol::bedrock::client::creative_content::CreativeCategory::ItemCommandOnly,
                            _ => pumpkin_protocol::bedrock::client::creative_content::CreativeCategory::Undefined,
                        };
                        let icon_item = if g.icon_item_id != 0 {
                            NetworkItemDescriptor {
                                id: VarInt::from(g.icon_item_id),
                                stack_size: 1,
                                aux_value: VarUInt(g.icon_item_aux_value),
                                block_runtime_id: VarInt(0),
                                nbt_data: pumpkin_nbt::Nbt::default(),
                                place_on_blocks: Vec::new(),
                                destroy_blocks: Vec::new(),
                                shield_blocking_tick: 0,
                            }
                        } else {
                            NetworkItemDescriptor::default()
                        };

                        CreativeGroupInfoPayload {
                            creative_category,
                            name: g.name.to_string(),
                            group_icon_item: icon_item,
                        }
                    })
                    .collect::<Vec<_>>();

                let entries = pumpkin_data::bedrock_creative::CREATIVE_ENTRIES
                    .iter()
                    .enumerate()
                    .map(|(i, e)| CreativeItemEntryPayload {
                        id: VarUInt((i + 1) as u32),
                        item: NetworkItemDescriptor {
                            id: VarInt::from(e.item_id),
                            stack_size: 1,
                            aux_value: VarUInt(e.item_aux_value),
                            block_runtime_id: VarInt(0),
                            nbt_data: pumpkin_nbt::Nbt::default(),
                            place_on_blocks: Vec::new(),
                            destroy_blocks: Vec::new(),
                            shield_blocking_tick: 0,
                        },
                        group_index: VarUInt(e.group_index),
                    })
                    .collect::<Vec<_>>();

                (groups, entries)
            }
        });
        let creative_content = CCreativeContent { groups, entries };
        if let Ok(data) = client.serialize_packet(&creative_content) {
            client.send_game_packet(data).await;
        }

        let crafting_data = pumpkin_protocol::bedrock::client::CCraftingData {
            recipes: crate::net::bedrock::recipe::crafting_data(&server.recipe_manager),
            clean_recipes: true,
        };
        if let Ok(data) = client.serialize_packet(&crafting_data) {
            client.send_game_packet(data).await;
        }

        player.on_screen_handler_opened(&player.player_screen_handler);

        {
            let mut abilities = player
                .abilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            abilities.set_for_gamemode(player.gamemode.load());
        };

        let entity = &player.get_entity();
        let metadata = entity.bedrock_metadata();

        let actor_data = CSetActorData {
            target_runtime_id: VarULong(runtime_id),
            actor_data: metadata,
            synced_properties: PropertySyncData {
                int_entries_list: HashMap::new(),
                float_entries_list: HashMap::new(),
            },
            tick: VarULong(0),
        };
        if let Ok(data) = client.serialize_packet(&actor_data) {
            client.send_game_packet(data).await;
        }
        player.send_abilities_update();

        {
            let command_dispatcher = server.command_dispatcher.load();
            client_suggestions::send_bedrock_commands_packet(&player, server, &command_dispatcher);
        };

        client
            .enqueue_client_packet(&CUpdateAttributes {
                target_runtime_id: VarULong(runtime_id),
                attribute_list: vec![
                    AttributeData {
                        min_value: 0.0,
                        max_value: 3.402_823_5E38,
                        current_value: 0.1,
                        default_min_value: 0.0,
                        default_max_value: 3.402_823_5E38,
                        default_value: 0.1,
                        name: "minecraft:movement".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 3.402_823_5E38,
                        current_value: 0.02,
                        default_min_value: 0.0,
                        default_max_value: 3.402_823_5E38,
                        default_value: 0.02,
                        name: "minecraft:underwater_movement".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 1.0,
                        current_value: 0.08,
                        default_min_value: 0.0,
                        default_max_value: 1.0,
                        default_value: 0.08,
                        name: "minecraft:gravity".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 400.0,
                        current_value: 400.0,
                        default_min_value: 0.0,
                        default_max_value: 400.0,
                        default_value: 400.0,
                        name: "minecraft:air".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 20.0,
                        current_value: player.living_entity.health.load(),
                        default_min_value: 0.0,
                        default_max_value: 20.0,
                        default_value: 20.0,
                        name: "minecraft:health".to_string(),
                        modifiers: Vec::new(),
                    },
                    AttributeData {
                        min_value: 0.0,
                        max_value: 20.0,
                        current_value: player.hunger_manager.level.load().into(),
                        default_min_value: 0.0,
                        default_max_value: 20.0,
                        default_value: 20.0,
                        name: "minecraft:player.hunger".to_string(),
                        modifiers: Vec::new(),
                    },
                ],
                tick: VarULong(0),
            })
            .await;

        let gameprofile = &player.gameprofile;
        self.broadcast_new_player(&player, Some(gameprofile.id));

        // Vanilla `level.addNewPlayer`: in-range viewers get the spawn from the tracker.
        self.entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), self);

        self.send_player_equipment(&player);
        player
            .living_entity
            .send_current_equipment_attribute_modifiers(Some(player.inventory.held_item()));

        // Broadcast metadata to Java players so they can correctly interact with the new player
        let skin_parts = player.config.load().skin_parts;

        self.broadcast_skin_parts(
            &[gameprofile.id],
            runtime_id as i32,
            skin_parts,
            &actor_data,
        );

        let players = server.player_list();
        for existing in players.iter().filter(|p| {
            p.gameprofile.id != gameprofile.id && p.tab_list_listed.load(Ordering::Relaxed)
        }) {
            Self::enqueue_bedrock_player_list_entry(
                server,
                client,
                existing,
                &existing.bedrock_player_list(),
            );
        }
        // Actors come from the tracker, in range only.
        self.pair_new_player_with_tracked_entities(&player);
        player.has_played_before.store(true, Ordering::Relaxed);

        self.announce_player_join(&player, server).await;
    }

    /// Fires the join event after a player has entered this world.
    pub async fn announce_player_join(&self, player: &Arc<Player>, server: &Arc<Server>) {
        let msg_comp = TextComponent::translate_cross(
            translation::java::MULTIPLAYER_PLAYER_JOINED,
            translation::bedrock::MULTIPLAYER_PLAYER_JOINED,
            [TextComponent::text(player.gameprofile.name.clone())],
        )
        .color_named(NamedColor::Yellow);

        let mut event = PlayerJoinEvent::new(player.clone(), msg_comp);
        event = server.plugin_manager.fire(server, event).await;

        if !event.cancelled {
            server.broadcast_editioned(
                &CSystemChatMessage::new(&event.join_message, false),
                &Self::component_to_bedrock_text(
                    &event.join_message,
                    pumpkin_util::translation::Locale::EnUs,
                ),
            );
            info!("{}", event.join_message.to_pretty_console());
        }
        server.notify_update_if_op(player);
    }

    /// Queues Login before world ticks or broadcasts can see the player and returns the sent rule.
    pub(crate) fn queue_java_login(
        &self,
        client: &JavaClient,
        player: &Player,
        server: &Server,
    ) -> bool {
        let dimensions: Vec<ResourceLocation> = server
            .dimensions
            .iter()
            .map(|d| ResourceLocation::from(d.minecraft_name))
            .collect();
        let last_death_location = player
            .last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let immediate_respawn = self.level_info.load().game_rules.immediate_respawn;
        client.try_send_packet(&CLogin::new(
            player.entity_id(),
            server.basic_config.hardcore,
            &dimensions,
            server
                .advanced_config
                .networking
                .java
                .max_players
                .try_into()
                .unwrap_or(u16::MAX.into()),
            server
                .advanced_config
                .networking
                .java
                .view_distance
                .get()
                .into(), // TODO: view distance
            server
                .advanced_config
                .networking
                .java
                .simulation_distance
                .get()
                .into(), // TODO: sim view distance
            false,
            !immediate_respawn,
            false,
            PlayerSpawnData::new(
                self.dimension.clone(),
                biome::hash_seed(self.level.seed.0),
                player.gamemode.load() as u8,
                player
                    .previous_gamemode
                    .load()
                    .map_or(-1, |gamemode| gamemode as i8),
                false,
                self.is_flat(),
                last_death_location,
                VarInt(player.get_entity().portal_cooldown.load(Ordering::Relaxed) as i32),
                self.sea_level.into(),
            )
            .with_dimension_type_id(VarInt(self.level.dimension_type_id)),
            server.advanced_config.networking.java.online_mode,
            // Keep this true to avoid the report warning when joining.
            true,
        ));
        immediate_respawn
    }

    #[expect(clippy::too_many_lines)]
    pub async fn spawn_java_player(
        &self,
        base_config: &BasicConfiguration,
        player: &Arc<Player>,
        server: &Arc<Server>,
    ) {
        let Some(client) = player.client.java() else {
            return;
        };
        let entity_id = player.entity_id();
        let _gamemode = player.gamemode.load();
        debug!(
            "spawning player {}, entity id {}",
            player.gameprofile.name, entity_id
        );

        // tab list before `level.addNewPlayer`.
        // Java drops a player spawn whose info entry is missing and never retries,
        // so this must precede entity tracking and the first chunks.
        self.broadcast_new_player(player, None);

        let mut players = server.player_list();
        players.retain(|p| p.gameprofile.id != player.gameprofile.id);
        Self::enqueue_java_player_list_snapshot(
            server,
            client,
            &players,
            base_config.allow_chat_reports,
        );

        // Send the current ticking state to the new player so they are in sync.
        server.tick_rate_manager.update_joining_player(player).await;

        // Permissions
        player.send_permission_lvl_update();

        // Difficulty of the world
        player.send_difficulty_update();
        {
            let command_dispatcher = server.command_dispatcher.load();

            client_suggestions::send_c_commands_packet(player, server, &command_dispatcher);
        };
        if client.version.load() < JavaMinecraftVersion::V_1_20_2
            && client.version.load() >= JavaMinecraftVersion::V_1_13
        {
            let version = client.version.load();
            let mut tags = Vec::new();
            for &key in pumpkin_data::tag::RegistryKey::NETWORK_KEYS {
                if pumpkin_data::tag::get_registry_key_tags(version, key)
                    .is_some_and(|map| !map.is_empty())
                {
                    tags.push(key);
                }
            }
            let packet = pumpkin_protocol::java::client::play::CUpdateTagsPlay::new(&tags);
            client.send_packet(&packet).await;
        }

        let (position, yaw, pitch) = if player.has_played_before.load(Ordering::Relaxed) {
            let position = player.position();
            let yaw = player.get_entity().yaw.load(); //info.spawn_angle;
            let pitch = player.get_entity().pitch.load();

            (position, yaw, pitch)
        } else {
            let (origin, yaw, pitch) = {
                let info = self.level_info.load();
                (
                    BlockPos::new(info.spawn_x, info.spawn_y, info.spawn_z),
                    info.spawn_yaw,
                    info.spawn_pitch,
                )
            };
            (self.find_player_spawn(origin).await, yaw, pitch)
        };

        // Load chunks around the real spawn position before teleporting the client there.
        player.living_entity.entity.set_pos(position);
        player.living_entity.entity.set_rotation(yaw, pitch);
        player.living_entity.entity.last_pos.store(position);
        chunker::update_position(player);
        if !self.send_center_chunk(player).await {
            return;
        }

        debug!("Sending player teleport to {}", player.gameprofile.name);
        player.request_teleport(position, yaw, pitch);

        // Vanilla pairs after the teleport; range, watched section and chunk readiness need the spawn position.
        self.pair_new_player_with_tracked_entities(player);

        // Vanilla `level.addNewPlayer`: in-range viewers get the spawn from the tracker.
        self.entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), self);

        // Broadcast metadata to Java players so they can correctly interact with the new player
        let skin_parts = player.config.load().skin_parts;

        self.broadcast_skin_parts(
            &[player.gameprofile.id],
            entity_id,
            skin_parts,
            &CSetActorData {
                target_runtime_id: VarULong(entity_id as u64),
                actor_data: player.get_entity().bedrock_metadata(),
                synced_properties: PropertySyncData {
                    int_entries_list: HashMap::new(),
                    float_entries_list: HashMap::new(),
                },
                tick: VarULong(0),
            },
        );

        // Sync existing players' world-local entity data.
        let id = player.gameprofile.id;
        for existing_player in self
            .players
            .load()
            .iter()
            .filter(|c| c.gameprofile.id != id)
        {
            let config = existing_player.config.load();
            let mut buf = Vec::new();
            {
                let meta = Metadata::new(
                    pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMISATION,
                    config.skin_parts,
                );
                let _ = meta.write(&mut buf, &CURRENT_MC_VERSION);
            };
            {
                let meta = Metadata::new(
                    pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMIZATION_ID,
                    config.skin_parts,
                );
                let _ = meta.write(&mut buf, &CURRENT_MC_VERSION);
            };
            drop(config);
            // END
            buf.put_u8(255);
            client
                .enqueue_client_packet(&CSetEntityMetadata::new(
                    existing_player.get_entity().entity_id.into(),
                    buf.into(),
                ))
                .await;

            {
                let held_item = existing_player.inventory.held_item();
                let equipment_list = {
                    let mut equipment_list =
                        vec![(EquipmentSlot::MAIN_HAND.discriminant(), held_item.clone())];

                    let equipment_guard = existing_player
                        .inventory
                        .entity_equipment
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for (slot, item_stack) in &equipment_guard.equipment {
                        equipment_list.push((slot.discriminant(), item_stack.clone()));
                    }
                    equipment_list
                };

                let equipment: Vec<(i8, ItemStackSerializer)> = equipment_list
                    .iter()
                    .map(|(slot, stack)| (*slot, ItemStackSerializer::from(stack.clone())))
                    .collect();

                let je_packet = CSetEquipment::new(existing_player.entity_id().into(), equipment);

                let be_mob_equipment = pumpkin_protocol::bedrock::client::CMobEquipment {
                    target_runtime_id: (existing_player.entity_id() as u64).into(),
                    item: (&held_item).into(),
                    slot: 0,
                    selected_slot: 0,
                    container_id: 0,
                };

                player
                    .client
                    .enqueue_packet_editioned(&je_packet, &be_mob_equipment)
                    .await;
            }
        }
        player.send_client_information();

        player.send_abilities_update();

        // Sync selected slot
        player.enqueue_set_held_item_packet(&CSetSelectedSlot::new(
            player.get_inventory().get_selected_slot() as i8,
        ));

        if client.version.load() >= JavaMinecraftVersion::V_1_20_2 {
            // Start waiting for level chunks. Sets the "Loading Terrain" screen (Added in 1.20.2)
            debug!("Sending waiting chunks to {}", player.gameprofile.name);
            client
                .send_packet(&CGameEvent::new(GameEvent::StartWaitingChunks, 0.0))
                .await;
        }

        self.worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .init_client(client);

        // Sends initial time
        player.send_time(self);

        // Sends initial scoreboard state
        server.initialize_scoreboard(player);

        let (spawn_block_pos, yaw, pitch, spawn_dimension) = {
            let level_info_lock = self.level_info.load();
            (
                BlockPos::new(
                    level_info_lock.spawn_x,
                    level_info_lock.spawn_y,
                    level_info_lock.spawn_z,
                ),
                level_info_lock.spawn_yaw,
                level_info_lock.spawn_pitch,
                level_info_lock.spawn_dimension.clone(),
            )
        };

        client
            .send_packet(&CPlayerSpawnPosition::new(
                spawn_block_pos,
                yaw,
                pitch,
                spawn_dimension,
            ))
            .await;

        // Send initial weather state
        let (is_raining, rain_level, thunder_level) = {
            let weather = self
                .weather
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                weather.raining,
                weather.rain_level.clamp(0.0, 1.0),
                weather.thunder_level.clamp(0.0, 1.0),
            )
        };
        if is_raining {
            client
                .enqueue_client_packet(&CGameEvent::new(GameEvent::BeginRaining, 0.0))
                .await;

            client
                .enqueue_client_packet(&CGameEvent::new(GameEvent::RainLevelChange, rain_level))
                .await;
            client
                .enqueue_client_packet(&CGameEvent::new(
                    GameEvent::ThunderLevelChange,
                    thunder_level,
                ))
                .await;
        }

        let player_bossbars = server
            .bossbars
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_player_bars(&player.gameprofile.id)
            .map(|bars| bars.into_iter().cloned().collect::<Vec<_>>());
        if let Some(bossbars) = player_bossbars {
            for bossbar in &bossbars {
                player.send_bossbar(bossbar);
            }
        }

        player.has_played_before.store(true, Ordering::Relaxed);
        player.on_screen_handler_opened(&player.player_screen_handler);

        player.send_active_effects();
        player.breath_manager.send_air_supply(player);
        self.send_player_equipment(player);
        player
            .living_entity
            .send_current_equipment_attribute_modifiers(Some(player.inventory.held_item()));
        player.send_interaction_range_attributes();
        player.send_owner_attribute_snapshot();

        if let crate::net::ClientPlatform::Java(java_client) = player.client.as_ref()
            && server.advanced_config.recipe.send_recipes
            && java_client.version.load() >= JavaMinecraftVersion::V_1_21_2
        {
            if java_client.version.load() >= JavaMinecraftVersion::V_26_3
                && let Some(inputs) = server.recipe_manager.java_inputs()
                && let Ok(data) = java_client.serialize_packet(&inputs.packet())
            {
                java_client.send_packet_now(data).await;
            }
            let settings_packet = CRecipeBookSettings::default_closed();
            if let Ok(data) = java_client.serialize_packet(&settings_packet) {
                java_client.send_packet_now(data).await;
            }
            if let Some(packets) = server
                .recipe_manager
                .encoded_recipe_book_packets(true, java_client.version.load())
            {
                for data in packets.iter() {
                    java_client.send_packet_now(data.clone()).await;
                }
            }
        }
        self.announce_player_join(player, server).await;
    }

    fn send_player_equipment(&self, from: &Player) {
        let held_item = from.inventory.held_item();
        let mut equipment_list = vec![(EquipmentSlot::MAIN_HAND.discriminant(), held_item.clone())];

        let equipment_guard = from
            .inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (slot, item_stack) in &equipment_guard.equipment {
            equipment_list.push((slot.discriminant(), item_stack.clone()));
        }
        drop(equipment_guard);

        let equipment: Vec<(i8, ItemStackSerializer)> = equipment_list
            .iter()
            .map(|(slot, stack)| (*slot, ItemStackSerializer::from(stack.clone())))
            .collect();
        let je_packet = CSetEquipment::new(from.entity_id().into(), equipment);

        let be_mob_equipment = pumpkin_protocol::bedrock::client::CMobEquipment {
            target_runtime_id: (from.entity_id() as u64).into(),
            item: (&held_item).into(),
            slot: 0,
            selected_slot: 0,
            container_id: 0,
        };
        let be_offhand_equipment = pumpkin_protocol::bedrock::client::CMobEquipment {
            target_runtime_id: (from.entity_id() as u64).into(),
            item: (&from.inventory.get_slot(
                pumpkin_inventory::player::player_inventory::PlayerInventory::OFF_HAND_SLOT,
            ))
                .into(),
            slot: 0,
            selected_slot: 0,
            container_id: 119,
        };
        let be_armor_equipment = from.living_entity.bedrock_armor_packet(&[]);

        self.send_to_tracking_players_editioned(from.get_entity(), &je_packet, &be_mob_equipment);
        self.send_to_tracking_players_bedrock(from.get_entity(), &be_offhand_equipment);
        self.send_to_tracking_players_bedrock(from.get_entity(), &be_armor_equipment);
    }

    pub fn send_world_info(&self, player: &Arc<Player>) {
        self.send_arrival_world_info(player);
        player.set_health(20.0);
    }

    pub(crate) fn send_arrival_world_info(&self, player: &Arc<Player>) {
        if let ClientPlatform::Java(client) = player.client.as_ref() {
            // A player can miss a rule broadcast while detached during a dimension change.
            self.sync_immediate_respawn(player, None);
            self.worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .init_client(client);
        }

        // TODO: World spawn (compass stuff)

        if let ClientPlatform::Java(client) = player.client.as_ref()
            && client.version.load() >= JavaMinecraftVersion::V_1_20_2
        {
            player.try_send_client_packet(&CGameEvent::new(GameEvent::StartWaitingChunks, 0.0));
        }

        player.send_client_information();
        // The client just re-created the player entity (respawn or dimension change), so
        // it dropped its entity data; push it again or things like the second skin layer
        // stay hidden until the next change.
        player.get_entity().refresh_synced_data();

        chunker::update_position(player);
        // Update commands
    }

    pub fn explode(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
    ) {
        let explosion = Explosion::new(power, position, self.get_block_interaction(interaction));
        self.run_explosion(&explosion);
    }

    /// Explodes at `position` with `source` as the entity that exploded.
    pub fn explode_from(
        self: &Arc<Self>,
        source: &dyn EntityBase,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
    ) {
        let explosion = Explosion::new(power, position, self.get_block_interaction(interaction))
            .with_source(source);
        self.run_explosion(&explosion);
    }

    pub fn explode_with_calculator(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        interaction: ExplosionInteraction,
        damage_calculator: Option<Arc<dyn ExplosionDamageCalculator>>,
    ) {
        let mut explosion =
            Explosion::new(power, position, self.get_block_interaction(interaction));
        if let Some(calc) = damage_calculator {
            explosion = explosion.with_damage_calculator(calc);
        }
        self.run_explosion(&explosion);
    }

    #[must_use]
    pub fn get_block_interaction(&self, interaction: ExplosionInteraction) -> BlockInteraction {
        let game_rules = &self.level_info.load().game_rules;
        match interaction {
            ExplosionInteraction::None => BlockInteraction::Keep,
            ExplosionInteraction::Block => {
                Self::get_destroy_type(game_rules.block_explosion_drop_decay)
            }
            ExplosionInteraction::Mob => {
                if game_rules.mob_griefing {
                    Self::get_destroy_type(game_rules.mob_explosion_drop_decay)
                } else {
                    BlockInteraction::Keep
                }
            }
            ExplosionInteraction::Tnt => {
                Self::get_destroy_type(game_rules.tnt_explosion_drop_decay)
            }
            ExplosionInteraction::Trigger => BlockInteraction::TriggerBlock,
        }
    }

    #[must_use]
    pub const fn get_destroy_type(drop_decay: bool) -> BlockInteraction {
        if drop_decay {
            BlockInteraction::DestroyWithDecay
        } else {
            BlockInteraction::Destroy
        }
    }

    /// Queue one large MOB blast in this world's serial tick.
    pub fn queue_mob_explosion(
        self: &Arc<Self>,
        position: Vector3<f64>,
        power: f32,
        fire: bool,
        source: Option<&Arc<dyn EntityBase>>,
    ) -> bool {
        self.queue_mob_explosion_job(
            Uuid::new_v4(),
            position,
            power,
            fire,
            source.map(|entity| entity.get_entity().entity_uuid),
        )
    }

    /// Accept a large blast only after its request is durable. Repeated IDs
    /// acknowledge the original request, including completed jobs.
    pub fn queue_mob_explosion_job(
        &self,
        id: Uuid,
        position: Vector3<f64>,
        power: f32,
        fire: bool,
        source: Option<Uuid>,
    ) -> bool {
        self.large_explosions.queue(
            id,
            explosion::BlastRequest {
                center: [position.x, position.y, position.z],
                power,
                fire,
                source,
                interaction: self.get_block_interaction(explosion::ExplosionInteraction::Mob),
            },
        )
    }

    pub fn run_explosion(self: &Arc<Self>, explosion: &Explosion<'_>) {
        // `explode` fires the plugin explosion events itself.
        let block_count = explosion.explode(self);
        self.send_explosion(explosion, block_count);
    }

    /// Large explosions run in slices, so plugins see them once, before any block list exists.
    fn allow_explosion(self: &Arc<Self>, explosion: &Explosion<'_>) -> bool {
        let mut event = crate::plugin::api::events::entity::entity_explode::EntityExplodeEvent::new(
            self.clone(),
            explosion
                .source()
                .map_or(0, |source| source.get_entity().entity_id),
            explosion.center(),
            1.0,
            Vec::new(),
        );
        if let Some(server) = self.server.upgrade() {
            event = server.plugin_manager.fire_blocking(&server, event);
        }
        !event.cancelled
    }

    fn send_explosion(&self, explosion: &Explosion<'_>, block_count: u32) {
        let position = explosion.center();
        let power = explosion.power();
        let particle = explosion.particle();
        let sound = explosion.sound().map_or_else(
            || {
                // A client plays nothing for a sound it doesn't know.
                IdOr::Value(SoundEvent {
                    sound_name: "minecraft:intentionally_empty".into(),
                    range: None,
                })
            },
            |sound| IdOr::Id(sound as u16),
        );
        for player in self.players.load().iter() {
            if player.position().squared_distance_to_vec(&position) > 4096.0 {
                continue;
            }
            player.try_send_client_packet(&CExplosion::new(
                position,
                power,
                block_count as i32,
                None,
                VarInt(particle as i32),
                sound.clone(),
            ));
        }
    }

    pub(crate) fn despawn_dead_java_player_for_bedrock(&self, subject: &Entity) {
        let Some(player) = self.get_player_by_id(subject.entity_id) else {
            return;
        };
        if matches!(player.client.as_ref(), ClientPlatform::Java(_)) {
            self.broadcast_to_chunk_bedrock(
                subject.chunk_pos.load(),
                &CRemoveActor::new(VarLong(subject.entity_id.into())),
            );
        }
    }

    async fn refresh_java_player_for_bedrock(&self, subject: &Player) {
        if !matches!(subject.client.as_ref(), ClientPlatform::Java(_)) {
            return;
        }

        let (player_list, add_player) = subject.bedrock_spawn_packets();
        let remove = CRemoveActor::new(VarLong(subject.entity_id().into()));

        let Some(tracked) = self.entity_tracker.get_tracked_entity(subject.entity_id()) else {
            return;
        };
        for recipient in self.players.load().iter() {
            if tracked.is_seen_by(&recipient.gameprofile.id)
                && let ClientPlatform::Bedrock(client) = recipient.client.as_ref()
            {
                client.send_packet(&remove).await;
                client.send_packet(&player_list).await;
                client.send_packet(&add_player).await;
                if !subject.tab_list_listed.load(Ordering::Relaxed)
                    && let Ok(data) =
                        client.serialize_packet(&subject.bedrock_player_list_removal())
                {
                    let id = subject.gameprofile.id;
                    client.try_enqueue_packet_data_filtering(
                        data,
                        |_| {
                            let visibility = subject
                                .tab_list_visibility
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            (!subject.tab_list_listed.load(Ordering::Relaxed)).then_some(visibility)
                        },
                        |extra| {
                            entity_tracker::TrackedEntity::without_list_entry(
                                extra,
                                id,
                                CPlayerList::ACTION_REMOVE,
                            )
                        },
                    );
                }
            }
        }
    }

    pub async fn respawn_player(self: &Arc<Self>, player: &Arc<Player>, alive: bool) {
        self.respawn_player_with(player, alive, || {}).await;
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) async fn respawn_player_with(
        self: &Arc<Self>,
        player: &Arc<Player>,
        alive: bool,
        complete: impl FnOnce(),
    ) {
        let Ok(_respawn) = player.respawn_in_progress.try_lock() else {
            return;
        };
        // CRespawn rebuilds the client's player inventory even when its
        // world and live Player Arc do not change. Retire exactly the custom
        // paid Worn view (or its outstanding offer) before taking the world
        // gate, since inventory-close listeners may request a transition.
        if !player.can_change_world(self, self) || !player.prepare_worn_cargo_respawn() {
            return;
        }
        let source_transition = {
            let Ok(transfer) = player.dimension_transfer.try_lock() else {
                return;
            };
            if !player.can_change_world(self, self) {
                return;
            }
            transfer.clone()
        };
        let last_death_location = player
            .last_death_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let data_kept = u8::from(alive);

        let server = self.server.upgrade();
        let default_world = server
            .as_ref()
            .map_or_else(|| self.clone(), |s| s.find_respawn_dimension());

        // Copy spawn info from default world level_info to avoid holding lock across await
        let (spawn_x, spawn_y, spawn_z, spawn_yaw, spawn_pitch, keep_inventory) = {
            let info = default_world.level_info.load();
            (
                info.spawn_x,
                info.spawn_y,
                info.spawn_z,
                info.spawn_yaw,
                info.spawn_pitch,
                info.game_rules.keep_inventory,
            )
        };

        // Get respawn position and dimension
        let (position, yaw, pitch, respawn_dimension) = if let Some(respawn) =
            player.calculate_respawn_point(true).await
        {
            (
                respawn.position,
                respawn.yaw,
                respawn.pitch,
                respawn.dimension,
            )
        } else {
            // No valid respawn point - send notification if player had one set
            if player
                .respawn_point
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
            {
                player
                    .send_client_packet(&CGameEvent::new(GameEvent::NoRespawnBlockAvailable, 0.0))
                    .await;
                let mut guard = player
                    .respawn_point
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(point) = guard.as_ref()
                    && !point.force
                {
                    *guard = None;
                }
            }

            let origin = BlockPos::new(spawn_x, spawn_y, spawn_z);
            let position = if matches!(player.client.as_ref(), ClientPlatform::Bedrock(_)) {
                default_world
                    .level
                    .get_or_fetch_chunk(Vector2::new(spawn_x >> 4, spawn_z >> 4), |_| ())
                    .await;
                let top = default_world.get_top_block(Vector2::new(spawn_x, spawn_z));
                let pos_y = if top > default_world.dimension.min_y {
                    top + 1
                } else {
                    spawn_y
                };
                BlockPos::new(spawn_x, pos_y, spawn_z).to_f64()
            } else {
                default_world.find_player_spawn(origin).await
            };

            (
                position,
                spawn_yaw,
                spawn_pitch,
                default_world.dimension.clone(),
            )
        };

        let mut spawn_loc_event = crate::plugin::api::events::player::player_spawn_location::PlayerSpawnLocationEvent::new(
            player.clone(),
            position,
        );
        if let Some(ref s) = server {
            spawn_loc_event = s.plugin_manager.fire(s, spawn_loc_event).await;
        }
        let position = spawn_loc_event.spawn_pos;

        // Candidate destination world for a cross-dimension respawn.
        let candidate_world = if respawn_dimension == self.dimension {
            None
        } else {
            server.as_ref().map_or_else(
                || {
                    warn!("Could not get server for cross-dimension respawn");
                    None
                },
                |s| {
                    let worlds = s.worlds.load();
                    worlds
                        .iter()
                        .find(|w| w.dimension == respawn_dimension)
                        .cloned()
                },
            )
        };

        // Fire PlayerChangeWorldEvent (cancellable) before the transfer; it runs before
        // the non-cancellable PlayerRespawnEvent, which observes the resolved world.
        let (resolved_world, position, yaw, pitch) = if let Some(new_world) = candidate_world {
            if let Some(ref s) = server {
                let mut event = PlayerChangeWorldEvent {
                    player: player.clone(),
                    previous_world: self.clone(),
                    new_world: new_world.clone(),
                    position,
                    yaw,
                    pitch,
                    cancelled: false,
                };
                event = s.plugin_manager.fire(s, event).await;

                if event.cancelled {
                    (None, position, yaw, pitch)
                } else {
                    (
                        Some(event.new_world),
                        event.position,
                        event.yaw,
                        event.pitch,
                    )
                }
            } else {
                warn!("Server dropped during cross-dimension respawn");
                (None, position, yaw, pitch)
            }
        } else {
            if respawn_dimension != self.dimension {
                warn!(
                    "Target world {:?} not found, using world spawn in {:?}",
                    respawn_dimension, self.dimension
                );
            }
            (None, position, yaw, pitch)
        };

        // Cancelled or unresolved cross-dimension respawns fall back to the current
        // world's spawn below; otherwise the resolved values from the event apply.
        let (target_world, position, yaw, pitch) = resolved_world.as_ref().map_or_else(
            || (self.clone(), position, yaw, pitch),
            |new_world| (new_world.clone(), position, yaw, pitch),
        );
        let same_world = target_world.uuid == self.uuid;
        let target_world = if same_world {
            self.clone()
        } else {
            target_world
        };
        let Some(mut transfer) = player.lock_respawn_transition(&source_transition).await else {
            return;
        };
        if !player.can_change_world(self, &target_world) {
            return;
        }
        std::mem::take(&mut *transfer).cancel();
        let transition = transfer.clone();
        let chunk_batch_epoch = if same_world {
            None
        } else {
            debug!(
                "Cross-dimension respawn: {} -> {}",
                self.dimension.minecraft_name, target_world.dimension.minecraft_name
            );
            let epoch = player.suspend_chunk_batches();
            // Detach under the transfer lock already held here. The public removal path
            // takes that same lock before publishing departure.
            let detached = self.detach_player(player);
            debug_assert!(detached);
            self.publish_player_departure(player);
            player.unload_watched_chunks(self).await;
            player.change_world_chunks(&self.level, &target_world);
            player.get_entity().set_world(target_world.clone());
            target_world.attach_transferred_player(player);
            Some(epoch)
        };

        // A hook can finish a newer transfer or disconnect the player before it returns.
        drop(transfer);
        if let Some(server) = self.server.upgrade() {
            server
                .plugin_manager
                .fire(
                    &server,
                    PlayerRespawnEvent::new(
                        player.clone(),
                        self.clone(),
                        target_world.clone(),
                        position,
                        yaw,
                        pitch,
                        alive,
                    ),
                )
                .await;
        }
        let Some(transfer) = player.lock_respawn_transition(&transition).await else {
            return;
        };
        if !player.can_change_world(&target_world, &target_world) {
            return;
        }

        // Send respawn packet with target dimension (using send_packet_now to ensure proper order)
        player
            .send_client_packet(&CRespawn::new(
                PlayerSpawnData::new(
                    target_world.dimension.clone(),
                    biome::hash_seed(target_world.level.seed.0),
                    player.gamemode.load() as u8,
                    player.gamemode.load() as i8,
                    false,
                    target_world.is_flat(),
                    last_death_location,
                    VarInt(player.get_entity().portal_cooldown.load(Ordering::Relaxed) as i32),
                    target_world.sea_level.into(),
                )
                .with_dimension_type_id(VarInt(target_world.level.dimension_type_id)),
                data_kept,
            ))
            .await;

        // Inform the client of the default spawn position so the client doesn't
        // fall back to (0, 2, 0) while the world reloads (fixes rubberbanding).
        // This must be sent after the CRespawn packet for proper client positioning.
        let spawn_block_pos = BlockPos(Vector3::new(
            position.x.round() as i32,
            position.y.round() as i32,
            position.z.round() as i32,
        ));
        let bedrock_dimension = bedrock_dimension_id(&target_world.dimension);
        player
            .send_packet_now_editioned(
                &CPlayerSpawnPosition::new(
                    spawn_block_pos,
                    yaw,
                    pitch,
                    target_world.dimension.minecraft_name.to_string(),
                ),
                &pumpkin_protocol::bedrock::client::CSetSpawnPosition {
                    spawn_position_type:
                        pumpkin_protocol::bedrock::client::SpawnPositionType::WorldRespawn,
                    block_position: spawn_block_pos,
                    dimension_type: bedrock_dimension.into(),
                    spawn_block_pos,
                },
            )
            .await;

        // Vanilla `restartClientLoadTimerAfterRespawn`: invulnerable and still until loaded
        player.set_client_loaded(false);
        if !keep_inventory {
            player.set_experience(0, 0.0, 0);
            player.inventory.clear();
        }

        player.get_entity().set_pos(position);
        player.get_entity().set_rotation(yaw, pitch);
        player.get_entity().last_pos.store(position);
        // Restore health last so pickups only resume at the respawn position.
        player.living_entity.reset_state();
        player.send_interaction_range_attributes();

        player.send_permission_lvl_update();

        player.hunger_manager.restart();

        // TODO: difficulty, exp bar, status effect

        // Registered after positioning; a same-dimension respawn keeps its client entities.
        if same_world {
            // Clients never remove a dead entity themselves, so viewers would keep the corpse.
            target_world
                .entity_tracker
                .respawn_entity(&(player.clone() as Arc<dyn EntityBase>), &target_world);
        } else {
            target_world.add_arriving_player(player);
            target_world
                .entity_tracker
                .repair_respawned_player(player, &target_world);
        }

        player
            .living_entity
            .send_current_equipment_attribute_modifiers(Some(player.inventory.held_item()));

        // Load chunks and send world info FIRST (before teleport packet)
        target_world.send_world_info(player);
        if !target_world.send_center_chunk(player).await {
            return;
        }

        player.request_teleport(position, yaw, pitch);

        if let Some(epoch) = chunk_batch_epoch {
            player.resume_chunk_batches(epoch);
        }
        target_world.refresh_java_player_for_bedrock(player).await;
        complete();
        drop(transfer);
    }

    /// Returns true if enough players are sleeping and we should skip the night.
    pub fn should_skip_night(&self) -> bool {
        let percentage = self.players_sleeping_percentage();
        let status = self
            .sleep_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        status.are_enough_sleeping(percentage)
            && status.are_enough_deep_sleeping(percentage, &self.players.load())
    }

    fn players_sleeping_percentage(&self) -> i64 {
        self.level_info
            .load()
            .game_rules
            .players_sleeping_percentage
    }

    /// Vanilla `ServerLevel.wakeUpAllPlayers`.
    fn wake_up_all_players(&self) {
        self.sleep_status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_all_sleepers();
        for player in self.players.load().iter() {
            if player.is_sleeping() {
                player.stop_sleep_in_bed(false, false);
            }
        }
    }

    #[must_use]
    pub fn can_sleep_through_nights(&self) -> bool {
        self.players_sleeping_percentage() <= 100
    }

    /// Recounts sleeping players and announces the change, as vanilla
    /// `ServerLevel.updateSleepingPlayerList` does.
    pub fn update_sleeping_player_list(&self) {
        let players = self.players.load();
        if players.is_empty() {
            return;
        }
        let percentage = self.players_sleeping_percentage();
        let message = {
            let mut status = self
                .sleep_status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !status.update(&players) || !self.can_sleep_through_nights() {
                return;
            }
            if status.are_enough_sleeping(percentage) {
                TextComponent::translate(translation::java::SLEEP_SKIPPING_NIGHT, [])
            } else {
                TextComponent::translate(
                    translation::java::SLEEP_PLAYERS_SLEEPING,
                    [
                        TextComponent::text(status.amount_sleeping().to_string()),
                        TextComponent::text(status.sleepers_needed(percentage).to_string()),
                    ],
                )
            }
        };
        for player in players.iter() {
            player.send_system_message_raw(&message, true);
        }
    }

    // NOTE: This function doesn't actually await on anything, it just spawns two tokio tasks
    /// IMPORTANT: Chunks have to be non-empty
    fn spawn_world_entity_chunks(self: &Arc<Self>, player: Arc<Player>, chunks: Vec<Vector2<i32>>) {
        #[cfg(debug_assertions)]
        let inst = std::time::Instant::now();

        // Note: `chunks` originates from `Cylindrical::changed_chunks`, which is
        // already ordered from closest to farthest from center by the precompiled
        // cylindrical chunk view LUT. No re-sorting needed.

        let mut entity_receiver = self.level.receive_entity_chunks(chunks);
        let level = self.level.clone();
        let world = self.clone();

        player.clone().spawn_task(async move {
            'main: loop {
                let recv_result = tokio::select! {
                    () = player.client.await_close_interrupt() => {
                        debug!("Canceling player packet processing");
                        None
                    },
                    recv_result = entity_receiver.recv() => {
                        recv_result
                    }
                };

                let Some((chunk_weak, _first_load)) = recv_result else {
                    break;
                };

                let Some(chunk) = chunk_weak.upgrade() else {
                    continue;
                };

                let position = Vector2::new(chunk.x, chunk.z);

                if !level.is_chunk_watched(&position) {
                    // No longer watched: don't make its entities live. Leave the
                    // serialized data untouched so the normal unload path persists
                    // it as-is (nothing went live, so there is nothing to save).
                    trace!(
                        "Received entity chunk {:?}, but it is no longer watched; leaving it for the unload path",
                        &position
                    );
                    continue 'main;
                }

                if let Some(entities) = world.activate_entity_chunk(&chunk).await {
                    for entity in entities {
                        player.try_restore_vehicle(&entity);
                    }
                } else {
                    // Already live for other watchers: pair this player now so
                    // spawn packets and vehicle restore do not wait on a tracker tick.
                    world
                        .entity_tracker
                        .update_player_chunks(&player, &world, &[position]);
                }
            }

            #[cfg(debug_assertions)]
            debug!("Chunks queued after {}ms", inst.elapsed().as_millis());
        });
    }

    /// Keeps loaded entity chunks in range of non-stopped raids from being evicted while
    /// simulation distance holds their block chunks open outside player view distance.
    pub(crate) fn retain_active_raid_entity_chunks(&self, chunks_to_clean: &mut Vec<Vector2<i32>>) {
        if chunks_to_clean.is_empty() {
            return;
        }
        let centers: Vec<Vector2<i32>> = {
            let _raids_tick = self
                .raids_tick_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let raids = self
                .raids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            raids
                .raid_map
                .values()
                .filter(|raid| !raid.is_stopped())
                .map(|raid| raid.center.chunk_position())
                .collect()
        };
        if centers.is_empty() {
            return;
        }
        chunks_to_clean.retain(|pos| {
            let retained = self.level.is_chunk_loaded(pos)
                && centers.iter().any(|center| {
                    (pos.x - center.x).abs() <= raid::RAID_CHUNK_RADIUS
                        && (pos.y - center.y).abs() <= raid::RAID_CHUNK_RADIUS
                });
            if retained {
                // Flush block-entity state into the loaded chunk before tickets can release it.
                self.save_block_entities(*pos);
            }
            !retained
        });
    }

    /// Requests and activates an entity chunk asynchronously so restored raids do not wait
    /// on player view-distance requests (and never re-enter `raids_tick_lock` synchronously).
    pub(crate) fn request_raid_entity_chunk(self: &Arc<Self>, pos: Vector2<i32>) {
        if self
            .level
            .get_entity_chunk_sync(&pos)
            .is_some_and(|chunk| chunk.live.load(Ordering::Acquire))
        {
            return;
        }
        {
            let mut pending = self
                .pending_raid_entity_chunks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !pending.insert(pos) {
                return;
            }
        }
        let world = self.clone();
        if self
            .level
            .spawn_task(async move {
                let chunk = world.level.get_entity_chunk(pos).await;
                if world.level.is_chunk_loaded(&pos) {
                    world.activate_entity_chunk(&chunk).await;
                }
                world
                    .pending_raid_entity_chunks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&pos);
            })
            .is_none()
        {
            self.pending_raid_entity_chunks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&pos);
        }
    }

    /// Makes saved entities in a loaded chunk live once.
    pub(crate) async fn activate_entity_chunk(
        self: &Arc<Self>,
        chunk: &pumpkin_world::level::SyncEntityChunk,
    ) -> Option<Vec<Arc<dyn EntityBase>>> {
        let _gate = self.level.lock_entity_checkpoint().await;
        let mut data = chunk
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if chunk.live.load(Ordering::Acquire) {
            return None;
        }

        let entity_nbts = std::mem::take(&mut *data);
        let mut entities = Vec::new();
        for entity_nbt in &entity_nbts {
            let durable = entity_nbt.get_bool(DURABLE_ENTITY_MARKER) == Some(true);
            if durable
                && entity_nbt.get_uuid("UUID").is_none_or(|id| {
                    DURABLE_ENTITY_PENDING
                        .get()
                        .is_none_or(|hook| hook(self, id))
                })
            {
                data.push(entity_nbt.clone());
                continue;
            }
            let Some(root) = load_entity_from_nbt(entity_nbt, Vector3::default(), self) else {
                continue;
            };
            for entity in self_and_passengers(&root) {
                match entity.get_mob() {
                    Some(mob) => mob.mob_init_data_tracker(),
                    None => entity.init_data_tracker(),
                }

                let base = entity.get_entity();
                if !(durable
                    || crate::entity::projectile::firework_rocket::FireworkRocketEntity::has_native_rocket_record(entity_nbt)
                    || (Arc::ptr_eq(&entity, &root)
                        && resumes_ordinary_airborne_motion(
                            entity_nbt,
                            base.entity_type,
                            base.on_ground.load(Relaxed),
                            base.has_vehicle(),
                        )))
                {
                    entity.clear_motion_on_chunk_load();
                }
                if self.add_entity_silent(entity.clone())
                    && entity
                        .get_mob()
                        .and_then(|mob| mob.as_raider())
                        .is_some_and(|raider| raider.raid_id().is_some())
                {
                    self.loaded_raid_members.push(Arc::downgrade(&entity));
                }
                entities.push(entity);
            }
        }
        chunk.live.store(true, Ordering::Release);
        let pos = Vector2::new(chunk.x, chunk.z);
        self.level.replace_dormant_entity_uuids(pos, &data);
        self.level.replace_active_entity_snapshot_uuids(pos, &data);
        Some(entities)
    }

    /// Persist a fenced entity record, acknowledge its external transaction, and
    /// only then allow it to enter the live entity set. An unacknowledged
    /// record is preserved by chunk activation and ordinary snapshots.
    pub async fn publish_durable_entity(
        self: &Arc<Self>,
        record: &NbtCompound,
        acknowledge: impl FnOnce() -> bool + Send,
    ) -> bool {
        self.publish_durable_entities(&[record], acknowledge).await
    }

    fn prepare_durable_publications(
        self: &Arc<Self>,
        records: &[&NbtCompound],
    ) -> Option<DurablePublications> {
        let mut ids = rustc_hash::FxHashSet::with_capacity_and_hasher(
            records.len(),
            rustc_hash::FxBuildHasher,
        );
        let mut entries = Vec::with_capacity(records.len());
        for &record in records {
            let id = record.get_uuid("UUID")?;
            if !ids.insert(id)
                || record.get_bool(DURABLE_ENTITY_MARKER) != Some(true)
                || record.get("Passengers").is_some()
            {
                return None;
            }
            let entity = load_entity_from_nbt(record, Vector3::default(), self)?;
            let supported = matches!(
                record.get_string("id"),
                Some("minecraft:item" | "minecraft:interaction")
            ) || is_durable_controlled_projectile(record)
                || (is_durable_native_projectile(record)
                    && entity.get_projectile_owner().and_then(|owner| owner.uuid())
                        == record.get_uuid("Owner"))
                || crate::entity::projectile::firework_rocket::FireworkRocketEntity::is_durable_machine_record(record)
                || crate::entity::projectile::mounted_payload::is_durable_mounted_record(record)
                || is_durable_owned_marker_record(record)
                || (record.get_string("id") == Some("minecraft:splash_potion")
                    && crate::entity::projectile::splash_potion::SplashPotionEntity::is_fixed_impact_record(
                        record,
                    ))
                || crate::entity::vehicle::minecart::mounted::matches_record(record, Some(self.dimension.minecraft_name))
                || crate::entity::experience_orb::ExperienceOrbEntity::is_durable_record(record)
                || crate::entity::falling::FallingEntity::is_journaled_content_record(record)
                || (entity.get_living_entity().is_some()
                    && entity.get_player().is_none()
                    && entity.get_entity().is_alive());
            if !supported {
                return None;
            }
            entries.push(entity);
        }
        let pos = entries.first()?.get_entity().chunk_pos.load();
        if entries
            .iter()
            .any(|entity| entity.get_entity().chunk_pos.load() != pos)
        {
            return None;
        }
        Some((entries, ids, pos))
    }

    /// Persist a same-chunk batch in one write, acknowledge the whole batch, then admit it.
    pub async fn publish_durable_entities(
        self: &Arc<Self>,
        records: &[&NbtCompound],
        acknowledge: impl FnOnce() -> bool + Send,
    ) -> bool {
        let Some((entries, ids, pos)) = self.prepare_durable_publications(records) else {
            return false;
        };
        let gate = self.level.lock_entity_checkpoint().await;
        let _ticket = DurableEntityTicket::new(&self.level, pos);
        if ids.iter().any(|&id| self.get_entity_by_uuid(id).is_some())
            || self
                .level
                .drain_entity_checkpoint_writes(&gate)
                .await
                .is_err()
        {
            return false;
        }
        let Ok(cached) = self.level.get_entity_checkpoint_chunk(pos, true).await else {
            return false;
        };
        let Ok(saved) = self.level.saved_entity_checkpoint_chunk(&gate, pos).await else {
            return false;
        };
        let active = cached.live.load(Ordering::Acquire);
        let changed = {
            let (Ok(mut disk), Ok(mut snapshot)) = (saved.data.lock(), cached.data.lock()) else {
                return false;
            };
            let Some(changed) = stage_durable_records(&mut disk, &mut snapshot, records) else {
                return false;
            };
            self.index_durable_snapshot(pos, &snapshot, active);
            changed
        };
        if changed {
            saved.mark_dirty(true);
            if self
                .level
                .write_entity_chunk_durable(&gate, pos, saved)
                .await
                .is_err()
            {
                return false;
            }
        }
        if !acknowledge() {
            return false;
        }
        if active {
            for entity in entries {
                match entity.get_mob() {
                    Some(mob) => mob.mob_init_data_tracker(),
                    None => entity.init_data_tracker(),
                }
                if !self.add_entity_silent(entity) {
                    return false;
                }
            }
            let Ok(mut snapshot) = cached.data.lock() else {
                return false;
            };
            snapshot.retain(|entry| entry.get_uuid("UUID").is_none_or(|id| !ids.contains(&id)));
            self.index_durable_snapshot(pos, &snapshot, true);
        }
        true
    }

    fn index_durable_snapshot(&self, pos: Vector2<i32>, snapshot: &[NbtCompound], active: bool) {
        if active {
            self.level
                .replace_active_entity_snapshot_uuids(pos, snapshot);
            let pending: Vec<_> = snapshot
                .iter()
                .filter(|record| record.get_bool(DURABLE_ENTITY_MARKER) == Some(true))
                .cloned()
                .collect();
            self.level.replace_dormant_entity_uuids(pos, &pending);
        } else {
            self.level.replace_dormant_entity_uuids(pos, snapshot);
        }
    }

    /// Gets a `Player` by an entity id
    pub fn get_player_by_id(&self, id: i32) -> Option<Arc<Player>> {
        self.entity_index
            .player_by_id(&self.players.load_full(), id)
            .inspect(|_| entity_islands::check_reached(id))
    }

    /// Fires the event built by `event`, or returns `None` without building it when no plugin listens.
    pub fn plugin_event<E: Payload + 'static>(&self, event: impl FnOnce() -> E) -> Option<E> {
        let server = self.server.upgrade()?;
        if !server.plugin_manager.has_handlers::<E>() {
            return None;
        }
        Some(server.plugin_manager.fire_blocking(&server, event()))
    }

    /// Whether a plugin cancelled the event, see [`Self::plugin_event`].
    pub fn cancelled_by_plugin<E: Payload + Cancellable + 'static>(
        &self,
        event: impl FnOnce() -> E,
    ) -> bool {
        self.plugin_event(event)
            .is_some_and(|event| event.cancelled())
    }

    pub(crate) fn get_entity_or_part(&self, id: i32) -> Option<Arc<dyn EntityBase>> {
        self.get_entity_by_id(id)
            .or_else(|| self.entity_index.part_by_id(&self.entities, id))
    }

    /// Gets an entity by an entity id
    pub fn get_entity_by_id(&self, id: i32) -> Option<Arc<dyn EntityBase>> {
        if let Some(entity) = self.entity_index.by_id(&self.entities, id) {
            entity_islands::check_reached(id);
            return Some(entity);
        }
        if let Some(player) = self
            .entity_index
            .player_by_id(&self.players.load_full(), id)
        {
            entity_islands::check_reached(id);
            return Some(player as Arc<dyn EntityBase>);
        }
        None
    }

    /// Gets a `Player` by a username
    pub fn get_player_by_name(&self, name: &str) -> Option<Arc<Player>> {
        for player in self.players.load().iter() {
            if player.gameprofile.name.eq_ignore_ascii_case(name) {
                return Some(player.clone());
            }
        }
        None
    }

    /// Fast check whether any entity (excluding players) intersects `aabb`.
    #[must_use]
    pub fn has_entities_in_box(&self, aabb: &BoundingBox) -> bool {
        self.entity_index.has_any(&self.entities, aabb)
    }

    /// Fast zero-allocation check whether any entity or player other than `exclude_entity_id`
    /// intersects `aabb`.
    #[must_use]
    pub(crate) fn has_other_entity_or_player_in_box(
        &self,
        aabb: &BoundingBox,
        exclude_entity_id: i32,
    ) -> bool {
        if self
            .entity_index
            .has_other_in_box(&self.entities, aabb, exclude_entity_id)
        {
            return true;
        }
        let players = self.players.load();
        if players.len() <= 64 {
            return players.iter().any(|player| {
                let base = player.get_entity();
                base.entity_id != exclude_entity_id && base.bounding_box.load().intersects(aabb)
            });
        }
        self.entity_index
            .query_players(self.players.load_full(), *aabb)
            .any(|player| player.entity_id() != exclude_entity_id)
    }

    // Gets all entities at a Box
    pub fn get_all_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        let mut out = self.entity_index.query_with_parts(&self.entities, *aabb);
        for entity in &out {
            entity_islands::check_reached(entity.get_entity().entity_id);
        }
        let players = self.players.load();
        if players.len() <= 64 {
            for player in players.iter() {
                if player.get_entity().bounding_box.load().intersects(aabb) {
                    entity_islands::check_reached(player.entity_id());
                    out.push(Arc::clone(player) as Arc<dyn EntityBase>);
                }
            }
        } else {
            for player in self
                .entity_index
                .query_players(self.players.load_full(), *aabb)
            {
                entity_islands::check_reached(player.entity_id());
                out.push(player as Arc<dyn EntityBase>);
            }
        }
        out
    }

    /// Collects entities and players intersecting `aabb` that pass `type_matches` (for non-player
    /// entities) and `entity_filter` into `out`, checking reach and filtering before cloning `Arc`
    /// handles.
    pub(crate) fn collect_all_at_box_filtered_into(
        &self,
        aabb: &BoundingBox,
        type_matches: impl Fn(&'static EntityType) -> bool,
        mut entity_filter: impl FnMut(&dyn EntityBase) -> bool,
        out: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        self.entity_index.collect_filtered_with_parts_into(
            &self.entities,
            *aabb,
            type_matches,
            |entity| {
                entity_islands::check_reached(entity.get_entity().entity_id);
                entity_filter(entity)
            },
            out,
        );
        let players = self.players.load();
        if players.len() <= 64 {
            for player in players.iter() {
                if player.get_entity().bounding_box.load().intersects(aabb) {
                    entity_islands::check_reached(player.entity_id());
                    if entity_filter(player.as_ref()) {
                        out.push(Arc::clone(player) as Arc<dyn EntityBase>);
                    }
                }
            }
        } else {
            for player in self
                .entity_index
                .query_players(self.players.load_full(), *aabb)
            {
                entity_islands::check_reached(player.entity_id());
                if entity_filter(player.as_ref()) {
                    out.push(player as Arc<dyn EntityBase>);
                }
            }
        }
    }

    // Gets all non Player entities at a Box
    pub fn get_entities_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        let out = self.entity_index.query_with_parts(&self.entities, *aabb);
        for entity in &out {
            entity_islands::check_reached(entity.get_entity().entity_id);
        }
        out
    }

    /// Visits non-player entities intersecting `aabb` in list order without allocating a `Vec`.
    pub fn visit_entities_at_box(
        &self,
        aabb: &BoundingBox,
        mut visit: impl FnMut(Arc<dyn EntityBase>) -> std::ops::ControlFlow<()>,
    ) {
        self.entity_index.visit_boxes(
            &self.entities,
            *aabb,
            |_| true,
            true,
            |entity| {
                entity_islands::check_reached(entity.get_entity().entity_id);
                visit(entity)
            },
        );
    }

    /// Visits non-player entities intersecting `aabb` whose type passes `type_matches` in list order.
    pub fn visit_entities_of_type_at_box(
        &self,
        aabb: &BoundingBox,
        type_matches: impl Fn(&'static EntityType) -> bool,
        mut visit: impl FnMut(Arc<dyn EntityBase>) -> std::ops::ControlFlow<()>,
    ) {
        self.entity_index
            .visit_boxes(&self.entities, *aabb, type_matches, true, |entity| {
                entity_islands::check_reached(entity.get_entity().entity_id);
                visit(entity)
            });
    }

    #[inline]
    #[must_use]
    pub(crate) fn has_multipart_entities(&self) -> bool {
        self.has_multipart_entities.load(Ordering::Acquire)
    }

    /// Multipart bounds are combat geometry only; keep them out of the physical entity index.
    pub fn track_multipart_entity(&self, id: i32, active: bool) {
        if active {
            if !self.multipart_entities.contains_key(&id)
                && let Some(entity) = self.get_entity_by_id(id)
            {
                self.multipart_entities.insert(id, Arc::downgrade(&entity));
                self.has_multipart_entities.store(true, Ordering::Release);
            }
        } else if self.has_multipart_entities.load(Ordering::Acquire)
            && self.multipart_entities.remove(&id).is_some()
            && self.multipart_entities.is_empty()
        {
            self.has_multipart_entities.store(false, Ordering::Release);
        }
    }

    pub(crate) fn multipart_entities_at_box(&self, area: &BoundingBox) -> Vec<Arc<dyn EntityBase>> {
        self.multipart_entities_at_box_with_history(area, false)
    }

    pub(crate) fn multipart_entities_at_box_with_history(
        &self,
        area: &BoundingBox,
        include_previous: bool,
    ) -> Vec<Arc<dyn EntityBase>> {
        if !self.has_multipart_entities.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut result = Vec::new();
        for entry in &self.multipart_entities {
            let Some(entity) = entry.value().upgrade() else {
                continue;
            };
            let base = entity.get_entity();
            if base.is_removed() || base.world.load().uuid != self.uuid {
                continue;
            }
            let pos = base.pos.load();
            let relative = BoundingBox::new(area.min - pos, area.max - pos);
            let current_hit = base
                .multipart_regions()
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|(bounds, _)| bounds.intersects(&relative));
            if current_hit
                || (include_previous
                    && base.with_previous_multipart(|parts, origin| {
                        let relative = BoundingBox::new(area.min - origin, area.max - origin);
                        parts.iter().any(|(bounds, _)| bounds.intersects(&relative))
                    }))
            {
                entity_islands::check_reached(base.entity_id);
                result.push(entity);
            }
        }
        result.sort_by_key(|entity| entity.get_entity().entity_id);
        result
    }

    /// Non-player entities at a box whose type passes `matches`, in list order.
    pub fn get_entities_of_type_at_box(
        &self,
        aabb: &BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
    ) -> Vec<Arc<dyn EntityBase>> {
        let entities = self
            .entity_index
            .query_types_vec(&self.entities, *aabb, matches);
        for entity in &entities {
            entity_islands::check_reached(entity.get_entity().entity_id);
        }
        entities
    }

    // Gets all Player entities at a Box
    pub fn get_players_at_box(&self, aabb: &BoundingBox) -> Vec<Arc<Player>> {
        let players = self.players.load();
        if players.len() <= 64 {
            let mut out = Vec::new();
            for player in players.iter() {
                if player.get_entity().bounding_box.load().intersects(aabb) {
                    entity_islands::check_reached(player.entity_id());
                    out.push(Arc::clone(player));
                }
            }
            return out;
        }
        self.entity_index
            .query_players(self.players.load_full(), *aabb)
            .inspect(|player| entity_islands::check_reached(player.entity_id()))
            .collect()
    }

    /// Visits players intersecting `aabb` without allocating a `Vec` for common player counts.
    pub fn visit_players_at_box(
        &self,
        aabb: &BoundingBox,
        mut visit: impl FnMut(&Arc<Player>) -> std::ops::ControlFlow<()>,
    ) {
        let players = self.players.load();
        if players.len() <= 64 {
            for player in players.iter() {
                if player.get_entity().bounding_box.load().intersects(aabb) {
                    entity_islands::check_reached(player.entity_id());
                    if visit(player).is_break() {
                        break;
                    }
                }
            }
            return;
        }
        for player in self
            .entity_index
            .query_players(self.players.load_full(), *aabb)
        {
            entity_islands::check_reached(player.entity_id());
            if visit(&player).is_break() {
                break;
            }
        }
    }

    /// Retrieves a player by their unique UUID.
    ///
    /// This function searches the world's active player list for a player with the specified UUID.
    /// If found, it returns an `Arc<Player>` reference to the player. Otherwise, it returns `None`.
    ///
    /// # Arguments
    ///
    /// * `id`: The UUID of the player to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<Player>>` containing the player if found, or `None` if not.
    pub fn get_player_by_uuid(&self, id: uuid::Uuid) -> Option<Arc<Player>> {
        self.entity_index
            .player_by_uuid(&self.players.load_full(), id)
            .inspect(|player| entity_islands::check_reached(player.entity_id()))
    }

    /// Retrieves an entity by their unique UUID.
    ///
    /// This function searches the world's entities for one with the specified UUID.
    /// If found, it returns an `Arc<dyn EntityBase>` reference to that entity. Otherwise, it returns `None`.
    ///
    /// # Arguments
    ///
    /// * `id`: The UUID of the entity to retrieve.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<dyn EntityBase>>` containing the player if found, or `None` if not.
    pub fn get_entity_by_uuid(&self, id: uuid::Uuid) -> Option<Arc<dyn EntityBase>> {
        self.entity_index
            .by_uuid(&self.entities, id)
            .inspect(|entity| entity_islands::check_reached(entity.get_entity().entity_id))
            .or_else(|| {
                self.get_player_by_uuid(id)
                    .map(|player| player as Arc<dyn EntityBase>)
            })
    }

    /// Includes dormant saved identities and identities currently unloading.
    /// An incomplete disk index is treated as occupied to reject unsafe restores.
    pub fn entity_uuid_present_or_unknown(&self, id: Uuid) -> bool {
        self.level.entity_uuid_present_or_unknown(id, || {
            self.entities.contains_live_uuid(id)
                || self
                    .players
                    .load()
                    .iter()
                    .any(|player| player.get_entity().entity_uuid == id)
        })
    }

    /// A consistent live/dormant location snapshot, or None during an
    /// unindexed or in-flight unload. Multiple matches remain distinguishable.
    pub fn entity_uuid_locations(&self, id: Uuid) -> Option<EntityUuidLocations> {
        self.level.entity_uuid_locations(id, || {
            let mut live = Vec::new();
            for entity in self.entities.load().iter() {
                let base = entity.get_entity();
                if base.entity_uuid == id && !base.removed.load(Ordering::Acquire) {
                    live.push(base.chunk_pos.load());
                }
            }
            for player in self.players.load().iter() {
                let base = player.get_entity();
                if base.entity_uuid == id && !base.removed.load(Ordering::Acquire) {
                    live.push(base.chunk_pos.load());
                }
            }
            live
        })
    }

    /// Read a dormant root record without activating or generating entities.
    /// The startup caller excludes ticks and player admission.
    pub async fn dormant_entity_record(&self, id: Uuid) -> Result<Option<NbtCompound>, String> {
        let (live, dormant) = self
            .entity_uuid_locations(id)
            .ok_or_else(|| "unknown entity identity".to_owned())?;
        if !live.is_empty() || dormant.len() > 1 {
            return Err("ambiguous or live entity identity".into());
        }
        let Some(&pos) = dormant.first() else {
            return Ok(None);
        };
        let chunk = self
            .level
            .get_entity_chunk_checked(pos)
            .await
            .map_err(|err| err.to_string())?;
        if chunk.live.load(Ordering::Acquire) {
            return Err("entity chunk already active".into());
        }
        let data = chunk
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut matching = data
            .iter()
            .filter(|record| record.get_uuid("UUID") == Some(id));
        let result = matching
            .next()
            .cloned()
            .ok_or_else(|| "identity is not a root entity".to_owned())?;
        if matching.next().is_some() {
            return Err("duplicate root identity".into());
        }
        Ok(Some(result))
    }

    /// Try rather than wait: a synchronous native callback may be running
    /// on the simulation pool while an unload or save owns this gate.
    /// Retain the guard across preimage capture, journal commit and live
    /// publication. This fences lifecycle I/O, not arbitrary entity writes.
    pub fn try_entity_checkpoint(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        self.level.try_entity_checkpoint()
    }

    /// Persist the current entity population of a chunk under the lifecycle
    /// gate. The caller must additionally exclude live participant mutations.
    /// Do not regenerate a chunk whose authoritative read failed.
    pub async fn flush_entity_checkpoint(
        &self,
        gate: &tokio::sync::MutexGuard<'_, ()>,
        pos: Vector2<i32>,
    ) -> Result<(), String> {
        let chunk = self
            .level
            .get_entity_chunk_checked(pos)
            .await
            .map_err(|err| err.to_string())?;
        if !chunk.live.load(Ordering::Acquire) {
            return Err("entity checkpoint requires an active chunk".into());
        }
        let entities = self.entities.load_full();
        let local: Vec<_> = entities
            .iter()
            .filter(|entity| saved_chunk_pos(entity.as_ref()) == pos)
            .cloned()
            .collect();
        self.save_entities_by_chunk(&local, [pos], false).await;
        self.level
            .write_entity_chunk_durable(gate, pos, chunk)
            .await
            .map_err(|err| err.to_string())
    }

    /// Read a root record after flushing its active chunk under the lifecycle
    /// gate. The caller retains both the gate and the entity mutation fence.
    pub fn checkpointed_entity_record(
        &self,
        gate: &tokio::sync::MutexGuard<'_, ()>,
        pos: Vector2<i32>,
        id: Uuid,
    ) -> Option<NbtCompound> {
        self.checkpointed_root_record(gate, pos, id).ok().flatten()
    }

    /// Distinguish an absent record from an unavailable or ambiguous chunk.
    pub fn checkpointed_root_record(
        &self,
        _gate: &tokio::sync::MutexGuard<'_, ()>,
        pos: Vector2<i32>,
        id: Uuid,
    ) -> Result<Option<NbtCompound>, String> {
        let chunk = self
            .level
            .get_entity_chunk_sync(&pos)
            .ok_or_else(|| "missing checkpoint chunk".to_owned())?;
        if !chunk.live.load(Ordering::Acquire) {
            return Err("inactive checkpoint chunk".into());
        }
        let data = chunk
            .data
            .lock()
            .map_err(|_| "poisoned checkpoint chunk".to_owned())?;
        let mut records = data
            .iter()
            .filter(|record| record.get_uuid("UUID") == Some(id));
        let record = records.next();
        if records.next().is_some()
            || record.is_some_and(|record| entity_record_chunk(record) != Some(pos))
        {
            return Err("ambiguous checkpoint record".into());
        }
        Ok(record.cloned())
    }

    /// Persist an exact replacement of a checkpointed live root record.
    /// The caller must publish the corresponding live state before releasing
    /// the fences; after a write failure the committed journal must be replayed
    /// at startup, never retried as a new gameplay operation.
    pub async fn replace_checkpointed_entity_record(
        &self,
        gate: &tokio::sync::MutexGuard<'_, ()>,
        pos: Vector2<i32>,
        id: Uuid,
        before: &NbtCompound,
        after: &NbtCompound,
    ) -> Result<(), String> {
        self.replace_checkpointed_root_record(gate, pos, id, before, Some(after))
            .await
    }

    /// Replace or delete a root record while its live mutation fence is held.
    pub async fn replace_checkpointed_root_record(
        &self,
        gate: &tokio::sync::MutexGuard<'_, ()>,
        pos: Vector2<i32>,
        id: Uuid,
        before: &NbtCompound,
        after: Option<&NbtCompound>,
    ) -> Result<(), String> {
        if self.checkpointed_entity_record(gate, pos, id).as_ref() != Some(before)
            || after.is_some_and(|after| {
                after.get_uuid("UUID") != Some(id)
                    || entity_record_chunk(after) != Some(pos)
                    || before.get_string("id") != after.get_string("id")
            })
            || (!same_checkpoint_passengers(Some(before), after)
                && !checkpoint_preserves_passengers(Some(before), after))
        {
            return Err("stale or unsupported live entity record".into());
        }
        let chunk = self
            .level
            .get_entity_chunk_sync(&pos)
            .ok_or_else(|| "missing checkpoint chunk".to_owned())?;
        {
            let mut data = chunk
                .data
                .lock()
                .map_err(|_| "poisoned checkpoint chunk".to_owned())?;
            replace_root_record(&mut data, id, Some(before), after)?;
            chunk.mark_dirty(true);
            self.level.replace_active_entity_snapshot_uuids(pos, &data);
        };
        self.level
            .write_entity_chunk_durable(gate, pos, chunk)
            .await
            .map_err(|err| err.to_string())
    }

    /// Apply a startup journal edit to a dormant chunk. Never overwrite a
    /// different image, instantiate an entity, or manufacture a missing
    /// identity when the index is incomplete.
    pub async fn replace_dormant_entity_record(
        &self,
        id: Uuid,
        before: Option<&NbtCompound>,
        after: Option<&NbtCompound>,
    ) -> Result<(), String> {
        self.replace_dormant_root_record(id, before, after, false)
            .await
    }

    /// Replay a previously fenced entity tree before admitting players or ticks.
    pub async fn replace_dormant_entity_tree(
        &self,
        id: Uuid,
        before: Option<&NbtCompound>,
        after: Option<&NbtCompound>,
    ) -> Result<(), String> {
        if before.is_some() == after.is_some() {
            return Err("entity tree replay requires one exact image".into());
        }
        self.replace_dormant_root_record(id, before, after, true)
            .await
    }

    async fn replace_dormant_root_record(
        &self,
        id: Uuid,
        before: Option<&NbtCompound>,
        after: Option<&NbtCompound>,
        allow_passengers: bool,
    ) -> Result<(), String> {
        let gate = self.level.lock_entity_checkpoint().await;
        if self.dormant_entity_record(id).await?.as_ref() != before {
            return Err("stale entity record".into());
        }
        let (_, locations) = self
            .entity_uuid_locations(id)
            .ok_or_else(|| "unknown entity identity".to_owned())?;
        let pos = if let Some(pos) = locations.first() {
            *pos
        } else {
            let record = after.ok_or_else(|| "missing replacement".to_owned())?;
            entity_record_chunk(record).ok_or_else(|| "invalid entity position".to_owned())?
        };
        if let Some(after) = after
            && (after.get_uuid("UUID") != Some(id) || entity_record_chunk(after) != Some(pos))
        {
            return Err("invalid replacement identity or chunk".into());
        }
        if !allow_passengers
            && !same_checkpoint_passengers(before, after)
            && !checkpoint_preserves_passengers(before, after)
        {
            return Err("passenger trees require a separate transfer".into());
        }
        let chunk = self
            .level
            .get_entity_chunk_checked(pos)
            .await
            .map_err(|err| err.to_string())?;
        if chunk.live.load(Ordering::Acquire) {
            return Err("entity chunk already active".into());
        }
        {
            let mut data = chunk
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            replace_root_record(&mut data, id, before, after)?;
            chunk.mark_dirty(true);
        };
        self.level
            .write_entity_chunk_durable(&gate, pos, chunk.clone())
            .await
            .map_err(|err| err.to_string())?;
        let data = chunk
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.level.replace_dormant_entity_uuids(pos, &data);
        Ok(())
    }

    /// Gets a list of players whose location equals the given position in the world.
    ///
    /// It iterates through the players in the world and checks their location. If the player's location matches the
    /// given position, it will add this to a `Vec` which it later returns. If no
    /// player was found in that position, it will just return an empty `Vec`.
    ///
    /// # Arguments
    ///
    /// * `position`: The position the function will check.
    pub fn get_players_by_pos(&self, position: BlockPos) -> Vec<Arc<Player>> {
        self.players
            .load()
            .iter()
            .filter_map(|player| {
                let player_block_pos = player.get_entity().block_pos.load().0;
                (position.0.x == player_block_pos.x
                    && position.0.y == player_block_pos.y
                    && position.0.z == player_block_pos.z)
                    .then(|| Arc::clone(player))
            })
            .collect::<_>()
    }

    /// Gets the nearby players around a given world position.
    /// It "creates" a sphere and checks if whether players are inside
    /// and returns a `HashMap` where the UUID is the key and the `Player`
    /// object is the value.
    ///
    /// # Arguments
    /// * `pos`: The center of the sphere.
    /// * `radius`: The radius of the sphere. The higher the radius, the more area will be checked (in every direction).
    pub fn get_nearby_players(&self, pos: Vector3<f64>, radius: f64) -> Vec<Arc<Player>> {
        let radius_squared = radius.powi(2);

        self.players
            .load()
            .iter()
            .filter_map(|player| {
                let player_pos = player.get_entity().pos.load();
                (player_pos.squared_distance_to_vec(&pos) <= radius_squared).then(|| {
                    entity_islands::check_reached(player.entity_id());
                    player.clone()
                })
            })
            .collect()
    }

    pub fn get_nearby_entities(
        &self,
        pos: Vector3<f64>,
        radius: f64,
    ) -> HashMap<uuid::Uuid, Arc<dyn EntityBase>> {
        let radius_squared = radius.powi(2);
        if radius.is_finite() && radius >= 0.0 {
            let expand = radius + 1.0e-6;
            let area = BoundingBox::new(pos, pos).expand(expand, expand, expand);
            let mut out = HashMap::new();
            for entity in self
                .entity_index
                .query_types_vec(&self.entities, area, |_| true)
            {
                let base = entity.get_entity();
                if base.pos.load().squared_distance_to_vec(&pos) <= radius_squared {
                    entity_islands::check_reached(base.entity_id);
                    out.insert(base.entity_uuid, entity);
                }
            }
            return out;
        }

        self.entities
            .load()
            .iter()
            .filter_map(|entity| {
                let entity_pos = entity.get_entity().pos.load();
                (entity_pos.squared_distance_to_vec(&pos) <= radius_squared).then(|| {
                    entity_islands::check_reached(entity.get_entity().entity_id);
                    (entity.get_entity().entity_uuid, entity.clone())
                })
            })
            .collect()
    }

    /// Closest player that satisfies `predicate`. Unlike [`Self::get_closest_player`], a nearer
    /// player failing the predicate does not hide a farther one that passes it.
    pub fn get_nearest_player(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        predicate: impl Fn(&Arc<Player>) -> bool,
    ) -> Option<Arc<Player>> {
        let radius_squared = radius.powi(2);
        let players = self.players.load();
        let mut best: Option<(f64, &Arc<Player>)> = None;
        for player in players.iter() {
            let dist_sq = player.get_entity().pos.load().squared_distance_to_vec(&pos);
            if dist_sq <= radius_squared {
                entity_islands::check_reached(player.entity_id());
                if predicate(player)
                    && best.is_none_or(|(best_dist, _)| dist_sq.total_cmp(&best_dist).is_lt())
                {
                    best = Some((dist_sq, player));
                }
            }
        }
        best.map(|(_, player)| Arc::clone(player))
    }

    /// Closest entity that satisfies `predicate`. See [`Self::get_nearest_player`] for why this is
    /// not [`Self::get_closest_entity`] followed by a check.
    pub fn get_nearest_entity(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        entity_types: Option<&[&'static EntityType]>,
        predicate: impl Fn(&Arc<dyn EntityBase>) -> bool,
    ) -> Option<Arc<dyn EntityBase>> {
        let radius_squared = radius.powi(2);
        if radius.is_finite() && radius >= 0.0 {
            let expand = radius + 1.0e-6;
            let area = BoundingBox::new(pos, pos).expand(expand, expand, expand);
            let candidates = self
                .entity_index
                .query_types_vec(&self.entities, area, |ty| {
                    entity_types.is_none_or(|types| types.contains(&ty))
                });
            let mut best: Option<(f64, Arc<dyn EntityBase>)> = None;
            for entity in candidates {
                let base = entity.get_entity();
                let dist_sq = base.pos.load().squared_distance_to_vec(&pos);
                if dist_sq <= radius_squared {
                    entity_islands::check_reached(base.entity_id);
                    if predicate(&entity)
                        && best
                            .as_ref()
                            .is_none_or(|(best_dist, _)| dist_sq.total_cmp(best_dist).is_lt())
                    {
                        best = Some((dist_sq, entity));
                    }
                }
            }
            return best.map(|(_, entity)| entity);
        }

        self.get_nearby_entities(pos, radius)
            .into_values()
            .filter(|entity| {
                entity_types.is_none_or(|types| types.contains(&entity.get_entity().entity_type))
                    && predicate(entity)
            })
            .min_by(|a, b| {
                a.get_entity()
                    .pos
                    .load()
                    .squared_distance_to_vec(&pos)
                    .total_cmp(&b.get_entity().pos.load().squared_distance_to_vec(&pos))
            })
    }

    pub fn get_closest_player(&self, pos: Vector3<f64>, radius: f64) -> Option<Arc<Player>> {
        self.get_nearest_player(pos, radius, |_| true)
    }

    /// Gets the closest entity to a position, with optional filtering by entity type.
    ///
    /// # Arguments
    ///
    /// * `pos` - The position to search around.
    /// * `radius` - The radius to search within.
    /// * `entity_types` - Optional array of entity types to filter by. If None, all entity types are included.
    ///
    /// # Returns
    ///
    /// The closest entity that matches the filter criteria, or None if no entities are found.
    pub fn get_closest_entity(
        &self,
        pos: Vector3<f64>,
        radius: f64,
        entity_types: Option<&[&'static EntityType]>,
    ) -> Option<Arc<dyn EntityBase>> {
        self.get_nearest_entity(pos, radius, entity_types, |_| true)
    }

    /// Adds entities to the provided [`Vec`] that satisfy a particular condition and are
    /// present in the provided [`BoundingBox`].
    ///
    /// # Arguments
    ///
    /// * `list`: The `Vec` to add to.
    /// * `max_list_capacity`: The maximum capacity of `list` for adding entities. If this limit is reached, no more
    ///   entities will be added to the list. If `list` already reaches this limit, nothing happens.
    /// * `bounding_box`: The bounding box to filter any added entities.
    /// * `predicate`: A predicate function, which has to be `true` for an entity to be added to the list.
    pub fn extend_entities_in_box_where(
        &self,
        list: &mut Vec<Arc<dyn EntityBase>>,
        max_list_capacity: usize,
        bounding_box: BoundingBox,
        predicate: impl Fn(&dyn EntityBase) -> bool,
    ) {
        if list.len() >= max_list_capacity {
            return;
        }
        for player in self
            .entity_index
            .query_players(self.players.load_full(), bounding_box)
        {
            if predicate(player.as_ref()) {
                entity_islands::check_reached(player.entity_id());
                list.push(player);
                if list.len() > max_list_capacity {
                    return;
                }
            }
        }
        for entity in self.entity_index.query(&self.entities, bounding_box) {
            if predicate(entity.as_ref()) {
                entity_islands::check_reached(entity.get_entity().entity_id);
                list.push(entity);
                if list.len() > max_list_capacity {
                    return;
                }
            }
        }
    }

    /// Adds entities to the provided [`Vec`] that satisfy a particular condition.
    ///
    /// # Arguments
    ///
    /// * `list`: The `Vec` to add to.
    /// * `max_list_capacity`: The maximum capacity of `list` for adding entities. If this limit is reached, no more
    ///   entities will be added to the list. If `list` already reaches this limit, nothing happens.
    /// * `predicate`: A predicate function, which has to be `true` for an entity to be added to the list.
    pub fn extend_entities_where(
        &self,
        list: &mut Vec<Arc<dyn EntityBase>>,
        max_list_capacity: usize,
        predicate: impl Fn(&dyn EntityBase) -> bool,
    ) {
        if list.len() >= max_list_capacity {
            return;
        }
        // Loop the players.
        for player in self.players.load().iter() {
            if !predicate(player.as_ref()) {
                continue;
            }
            entity_islands::check_reached(player.entity_id());
            // We add the player to the list.
            list.push(player.clone());
            // Check if the list is too big.
            if list.len() > max_list_capacity {
                return;
            }
        }
        // Same with entities.
        for entity in self.entities.load().iter() {
            if entity.get_entity().is_removed() || !predicate(entity.as_ref()) {
                continue;
            }
            entity_islands::check_reached(entity.get_entity().entity_id);
            list.push(entity.clone());
            if list.len() > max_list_capacity {
                return;
            }
            // TODO: Implement ender dragon handling
        }
    }

    /// Adds a player to the world and broadcasts a join message if enabled.
    ///
    /// This function takes a player's UUID and an `Arc<Player>` reference.
    /// It inserts the player into the world's `current_players` map using the UUID as the key.
    /// Additionally, it broadcasts a join message to all connected players in the world.
    ///
    /// # Arguments
    ///
    /// * `player`: An `Arc<Player>` reference to the player object.
    pub fn add_player(&self, player: &Arc<Player>) -> Result<(), String> {
        if player.is_connectionless_actor() {
            return Err("Connectionless actors cannot join a world".into());
        }
        self.players.rcu(|current_list| {
            let mut new_list = (**current_list).clone();
            new_list.push(player.clone());
            new_list
        });
        self.update_sleeping_player_list();
        // Entity tracking starts in the spawn path, after the tab list reached viewers.
        if matches!(player.client.as_ref(), ClientPlatform::SimulatedPlayer(_)) {
            self.broadcast_new_player(player, Some(player.gameprofile.id));
            self.entity_tracker
                .add_entity(&(player.clone() as Arc<dyn EntityBase>), self);
        }
        Ok(())
    }

    fn broadcast_new_player(&self, player: &Player, except: Option<Uuid>) {
        let profile = &player.gameprofile;
        let properties = profile.properties.load();
        let tab_list_name = player.get_tab_list_name();
        let actions = [
            PlayerAction::AddPlayer {
                name: &profile.name,
                properties: &properties,
            },
            PlayerAction::UpdateGameMode(VarInt(player.gamemode.load() as i32)),
            PlayerAction::UpdateListed(player.tab_list_listed.load(Ordering::Relaxed)),
            PlayerAction::UpdateLatency(VarInt(player.tab_list_latency.load(Ordering::Relaxed))),
            PlayerAction::UpdateDisplayName(tab_list_name.as_ref()),
            PlayerAction::UpdateListOrder(VarInt(player.tab_list_order.load(Ordering::Relaxed))),
            PlayerAction::UpdateHat(true),
        ];
        let entry = [pumpkin_protocol::java::client::play::Player {
            uuid: profile.id,
            actions: &actions,
        }];
        let java = CPlayerInfoUpdate::new(Self::TAB_LIST_ADD_FLAGS, &entry);
        if let Some(server) = self.server.upgrade() {
            let players = server.player_list();
            let recipients = players.iter().filter(|p| Some(p.gameprofile.id) != except);
            Self::broadcast_java_players(&java, recipients.clone());
            Self::send_bedrock_tab_list_visibility(&server, player, recipients);
        } else {
            Self::broadcast_editioned_to(
                &java,
                &player.bedrock_tab_list_update(),
                self.players
                    .load()
                    .iter()
                    .filter(|p| Some(p.gameprofile.id) != except),
            );
        }
    }

    /// Starts tracking a player whose tab entry remains present during a dimension change.
    pub fn add_arriving_player(&self, player: &Arc<Player>) {
        self.entity_tracker
            .add_entity(&(player.clone() as Arc<dyn EntityBase>), self);
    }

    pub(crate) fn broadcast_bedrock_tab_list_visibility(&self, player: &Player) {
        if let Some(server) = self.server.upgrade() {
            Self::send_bedrock_tab_list_visibility(&server, player, server.player_list().iter());
        } else {
            self.broadcast_bedrock_all(&player.bedrock_tab_list_update());
        }
    }

    fn send_bedrock_tab_list_visibility<'a>(
        server: &Server,
        player: &Player,
        recipients: impl Iterator<Item = &'a Arc<Player>>,
    ) {
        let packet = player.bedrock_tab_list_update();
        for client in recipients.filter_map(|recipient| recipient.client.bedrock()) {
            Self::enqueue_bedrock_player_list_entry(server, client, player, &packet);
        }
    }

    pub(crate) fn queue_portal_teleport(
        &self,
        entity_id: i32,
        cause: TeleportCause,
        transition: portal::TeleportTransition,
        chunks: portal::PortalChunks,
    ) {
        if transition.new_world.level.cancel_token.is_cancelled() {
            return;
        }
        self.pending_portal_teleports.push(PendingPortalTeleport {
            entity_id,
            cause,
            transition,
            chunks,
        });
        self.discard_closed_transfers();
    }

    pub(crate) fn prepare_mount(
        self: &Arc<Self>,
        vehicle: &Entity,
        player_uuid: Uuid,
        position: Vector3<f64>,
    ) -> PendingMount {
        let vehicle_pos = vehicle.chunk_pos.load();
        let seat = BlockPos::floored_v(position).chunk_position();
        PendingMount {
            vehicle_id: vehicle.entity_id,
            player_uuid,
            vehicle_chunk: self.chunk_load_ticket(vehicle_pos, false),
            _seat_chunk: (seat != vehicle_pos).then(|| self.chunk_load_ticket(seat, false)),
        }
    }

    pub(crate) fn queue_pending_mount(&self, mount: PendingMount) {
        // A plugin may have redirected the player to a different world.
        if std::ptr::eq(self, mount.vehicle_chunk.world.as_ref()) {
            self.pending_mounts.push(mount);
            self.discard_closed_transfers();
        }
    }

    // An async lookup or arrival can race the last tick. Check after pushing
    // as well as on shutdown so a late ticket cannot keep its own world alive.
    fn discard_closed_transfers(&self) {
        if self.level.cancel_token.is_cancelled() {
            while self.pending_portal_teleports.pop().is_some() {}
            while self.pending_mounts.pop().is_some() {}
        }
    }

    pub(crate) fn drain_pending_portal_teleports(self: &Arc<Self>) {
        while let Some(pending) = self.pending_portal_teleports.pop() {
            let Some(entity_arc) = self.get_entity_by_id(pending.entity_id) else {
                continue;
            };
            Entity::complete_portal_teleport(
                self,
                &entity_arc,
                pending.cause,
                pending.transition,
                pending.chunks,
            );
        }
        while let Some(mount) = self.pending_mounts.pop() {
            if self.level.cancel_token.is_cancelled() {
                continue;
            }
            let Some(vehicle) = self.get_entity_by_id(mount.vehicle_id) else {
                continue;
            };
            let Some(player) = self.get_player_by_uuid(mount.player_uuid) else {
                continue;
            };
            if vehicle.get_entity().is_removed()
                || player.get_entity().is_removed()
                || player.get_entity().has_vehicle()
                || !Arc::ptr_eq(&vehicle.get_entity().world.load(), self)
                || !Arc::ptr_eq(&player.get_entity().world.load(), self)
            {
                continue;
            }
            let player_entity: Arc<dyn EntityBase> = player;
            vehicle
                .get_entity()
                .add_passenger_forced(vehicle.clone(), player_entity);
        }
    }

    // A kick can be cancelled, so check the destination before detaching from the old world.
    pub(crate) async fn can_enter_chunk(&self, player: &Player, position: Vector3<f64>) -> bool {
        !matches!(player.client.as_ref(), ClientPlatform::Java(_))
            || self
                .level
                .try_get_or_fetch_chunk(BlockPos::floored_v(position).chunk_position(), |_| ())
                .await
                .is_some()
    }

    /// Sends the centre chunk ahead of the teleport and records it as held.
    pub async fn send_center_chunk(&self, player: &Player) -> bool {
        let ClientPlatform::Java(java_client) = player.client.as_ref() else {
            return true;
        };
        let center_chunk = player.get_entity().chunk_pos.load();
        let epoch = player.chunk_send_epoch.load(Ordering::Relaxed);
        let chunk = self
            .level
            .get_or_fetch_chunk(center_chunk, std::clone::Clone::clone)
            .await;
        if chunk.has_pending_post_processing() {
            // The normal batch sends the watched chunk after post-processing.
            return true;
        }
        // A cancelled `ChunkSend` keeps the chunk pending -> the batch path fires it again,
        // and parks it for a later retry if cancelled there too.
        if java_client
            .send_chunks(&[chunk])
            .await
            .sent
            .contains(&center_chunk)
        {
            let mut sender = player
                .chunk_sender
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A world change resets the sender under this lock, after bumping the epoch,
            // so the chunk of the old world is not recorded in the new world's sender
            if player.chunk_send_epoch.load(Ordering::Relaxed) == epoch {
                sender.mark_sent_out_of_band(center_chunk);
            }
        }
        true
    }

    /// Must only be called after the player's own `CLogin` packet has been sent.
    pub fn pair_new_player_with_tracked_entities(&self, player: &Arc<Player>) {
        self.entity_tracker
            .pair_new_player_with_tracked_entities(player, self);
    }

    /// Detaches the player from this world. On disconnect, also removes their server-wide
    /// tab entry and fires the leave event. Transfers keep the entry.
    pub async fn remove_player(
        &self,
        player: &Arc<Player>,
        fire_event: bool,
    ) -> Option<Arc<Player>> {
        let transfer = player.dimension_transfer.lock().await;
        if !self.detach_player(player) {
            return None;
        }
        self.publish_player_departure(player);
        drop(transfer);
        if fire_event {
            self.announce_player_leave(player).await;
        }
        Some(player.clone())
    }

    pub(crate) fn detach_player(&self, player: &Arc<Player>) -> bool {
        Self::take_from_list(&self.players, player).is_some() || self.leave_credits(player)
    }

    pub(crate) fn attach_transferred_player(&self, player: &Arc<Player>) {
        self.players.rcu(|current| {
            let mut next = (**current).clone();
            next.push(player.clone());
            next
        });
    }

    pub(crate) fn publish_player_departure(&self, player: &Arc<Player>) {
        self.entity_tracker
            .remove_entity(player.as_ref() as &dyn EntityBase, self);
        let uuid = player.gameprofile.id;
        let entity_id = player.entity_id();

        let bedrock_remove_player = CPlayerList {
            action: CPlayerList::ACTION_REMOVE,
            entries: vec![PlayerListEntry {
                uuid,
                entity_unique_id: VarLong(entity_id as i64),
                username: player.gameprofile.name.clone(),
                xuid: String::new(),
                platform_chat_id: String::new(),
                build_platform: BuildPlatform::Unknown,
                skin: Skin::steve(),
                is_teacher: false,
                is_host: false,
                is_sub_client: player.client.bedrock().is_some_and(|c| c.is_sub_client()),
                player_color: [0, 0, 0, 0],
            }],
        };

        self.broadcast_editioned(&CRemovePlayerInfo::new(&[uuid]), &bedrock_remove_player);

        self.broadcast_editioned(
            &CRemoveEntities::new(&[entity_id.into()]),
            &CRemoveActor::new(VarLong(entity_id as i64)),
        );
    }

    pub(crate) async fn announce_player_leave(&self, player: &Arc<Player>) {
        let msg_comp = TextComponent::translate_cross(
            translation::java::MULTIPLAYER_PLAYER_LEFT,
            translation::bedrock::MULTIPLAYER_PLAYER_LEFT,
            [TextComponent::text(player.gameprofile.name.clone())],
        )
        .color_named(NamedColor::Yellow);
        let mut event = PlayerLeaveEvent::new(player.clone(), msg_comp);

        if let Some(server) = self.server.upgrade() {
            event = server.plugin_manager.fire(&server, event).await;

            if !event.cancelled {
                for player in self.players.load().iter() {
                    player.send_system_message(&event.leave_message);
                }
                info!("{}", event.leave_message.to_pretty_console());
            }
            self.update_sleeping_player_list();
        }
    }

    #[expect(clippy::needless_pass_by_value)]
    pub fn spawn_entity_non_save(&self, entity: Arc<dyn EntityBase>) {
        self.entity_tracker.add_entity(&entity, self);
        self.spawn_state.load().add_entity(self, entity.as_ref());

        self.entity_index.add_entity(&self.entities, &entity);
        if Self::entity_may_be_collidable(entity.as_ref()) {
            self.collidable_entity_count.fetch_add(1, Relaxed);
        }
        self.inc_entity_type_count(entity.get_entity().entity_type);
        if entity.get_entity().entity_type == &EntityType::ENDER_DRAGON {
            self.multipart_entities
                .insert(entity.get_entity().entity_id, Arc::downgrade(&entity));
            self.has_multipart_entities.store(true, Ordering::Release);
        }
        self.register_game_event_listener(entity.as_ref());
        self.finish_entity_spawn(&entity);
    }

    fn finish_entity_spawn(&self, entity: &Arc<dyn EntityBase>) {
        self.record_tick_spawn(entity.get_entity().entity_id);
        self.add_pending_riders(entity);
        if let Some(hook) = ENTITY_ADDED.get() {
            hook(self, entity);
        }
        crate::entity::mob::spawn::run_spawn_hook(self, entity.as_ref());
    }

    fn enqueue_java_player_list_snapshot(
        server: &Server,
        client: &JavaClient,
        players: &[Arc<Player>],
        allow_chat_reports: bool,
    ) {
        let mut data = Vec::with_capacity(players.len());
        for player in players {
            let properties = player.gameprofile.properties.load();
            let display_name = player.get_tab_list_name();
            let chat = allow_chat_reports.then(|| {
                let session = player
                    .chat_session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (session.session_id != Uuid::nil()
                    && !session.public_key.is_empty()
                    && !session.signature.is_empty())
                .then(|| InitChat {
                    session_id: session.session_id,
                    expires_at: session.expires_at,
                    public_key: session.public_key.clone(),
                    signature: session.signature.clone(),
                })
            });
            data.push((player, properties, display_name, chat));
        }
        // Login snapshots take these locks in UUID order and release them after enqueue.
        let mut subjects: Vec<_> = players.iter().collect();
        subjects.sort_unstable_by_key(|player| player.gameprofile.id);
        let _visibility: Vec<_> = subjects
            .iter()
            .map(|player| {
                player
                    .tab_list_visibility
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            })
            .collect();
        let actions: Vec<_> = data
            .iter_mut()
            .map(|(player, properties, display_name, chat)| {
                let mut actions = vec![PlayerAction::AddPlayer {
                    name: &player.gameprofile.name,
                    properties,
                }];
                if let Some(chat) = chat.take() {
                    actions.push(PlayerAction::InitializeChat(chat));
                }
                actions.extend([
                    PlayerAction::UpdateGameMode(VarInt(player.gamemode.load() as i32)),
                    PlayerAction::UpdateListed(player.tab_list_listed.load(Ordering::Relaxed)),
                    PlayerAction::UpdateLatency(VarInt(
                        player.tab_list_latency.load(Ordering::Relaxed),
                    )),
                    PlayerAction::UpdateDisplayName(display_name.as_ref()),
                    PlayerAction::UpdateListOrder(VarInt(
                        player.tab_list_order.load(Ordering::Relaxed),
                    )),
                    PlayerAction::UpdateHat(true),
                ]);
                actions
            })
            .collect();

        let flags = if allow_chat_reports {
            Self::TAB_LIST_ADD_FLAGS | PlayerInfoFlags::INITIALIZE_CHAT.bits()
        } else {
            Self::TAB_LIST_ADD_FLAGS
        };

        let entries: Vec<_> = players
            .iter()
            .zip(&actions)
            .filter(|(player, _)| server.is_player_list_entry_current(player))
            .map(|(player, actions)| java::client::play::Player {
                uuid: player.gameprofile.id,
                actions,
            })
            .collect();
        if !entries.is_empty() {
            client.try_send_packet(&CPlayerInfoUpdate::new(flags, &entries));
        }
    }

    fn enqueue_bedrock_player_list_entry(
        server: &Server,
        client: &BedrockClient,
        player: &Player,
        packet: &CPlayerList,
    ) {
        let data = match client.serialize_packet(packet) {
            Ok(data) => data,
            Err(err) => {
                error!("Failed to serialize Bedrock player list entry: {err}");
                return;
            }
        };
        let id = player.gameprofile.id;
        client.try_enqueue_packet_data_filtering(
            data,
            |_| {
                let visibility = player
                    .tab_list_visibility
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let listed = player.tab_list_listed.load(Ordering::Relaxed);
                (listed == (packet.action == CPlayerList::ACTION_ADD)
                    && server.is_player_list_entry_current(player))
                .then_some(visibility)
            },
            |extra| entity_tracker::TrackedEntity::without_list_entry(extra, id, packet.action),
        );
    }

    fn take_from_list(list: &ArcSwap<Vec<Arc<Player>>>, player: &Player) -> Option<Arc<Player>> {
        let mut removed = None;
        list.rcu(|current_list| {
            let mut new_list = (**current_list).clone();
            removed = new_list
                .iter()
                .position(|p| std::ptr::eq(p.as_ref(), player))
                .map(|pos| new_list.remove(pos));
            new_list
        });
        removed
    }

    /// Vanilla `ServerPlayer.showEndCredits` -> `removePlayerImmediately`: the player
    /// leaves the level for the credits, but keeps its tab list entry. Returns false if
    /// it was not in this world.
    pub fn take_player_out_for_credits(&self, player: &Arc<Player>) -> bool {
        let Some(player) = Self::take_from_list(&self.players, player) else {
            return false;
        };
        self.entity_tracker
            .remove_entity(player.as_ref() as &dyn EntityBase, self);
        self.broadcast_editioned(
            &CRemoveEntities::new(&[player.entity_id().into()]),
            &CRemoveActor::new(VarLong(i64::from(player.entity_id()))),
        );
        self.players_in_credits.rcu(|current_list| {
            let mut new_list = (**current_list).clone();
            new_list.push(player.clone());
            new_list
        });
        true
    }

    /// Puts a player watching the credits back into this world where it stands, when
    /// the credits did not take it elsewhere. Returns false if it was not watching them.
    pub fn bring_back_from_credits(&self, player: &Arc<Player>) -> bool {
        if !self.leave_credits(player) {
            return false;
        }
        self.players.rcu(|current_list| {
            let mut new_list = (**current_list).clone();
            new_list.push(player.clone());
            new_list
        });
        self.add_arriving_player(player);
        // Leaving the level dropped every entity from its client.
        self.pair_new_player_with_tracked_entities(player);
        true
    }

    /// Takes `player` off the credits list; it no longer watches them.
    fn leave_credits(&self, player: &Player) -> bool {
        let left = Self::take_from_list(&self.players_in_credits, player).is_some();
        if left {
            player.won_game.store(false, Ordering::Relaxed);
        }
        left
    }

    /// The player with this UUID, in the level or watching the credits.
    pub fn get_online_player_by_uuid(&self, id: Uuid) -> Option<Arc<Player>> {
        self.get_player_by_uuid(id).or_else(|| {
            self.players_in_credits
                .load()
                .iter()
                .find(|player| player.gameprofile.id == id)
                .cloned()
        })
    }

    /// Records the sequential order of an entity spawned while an entity ticks.
    fn record_tick_spawn(&self, entity_id: i32) {
        if let Some(order) = order::next_entity_order() {
            self.tick_spawns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((order, entity_id));
        }
    }

    /// Moves entities spawned by islands into sequential order, which is their next tick order.
    fn order_tick_spawns(&self) {
        let mut spawns = std::mem::take(
            &mut *self
                .tick_spawns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if spawns.len() < 2 {
            return;
        }
        spawns.sort_unstable();
        let rank: FxHashMap<i32, usize> = spawns
            .iter()
            .enumerate()
            .map(|(rank, (_, entity_id))| (*entity_id, rank))
            .collect();
        self.entities.order_spawns(&rank);
    }

    /// Adds the riders a mob queued while being finalized (vanilla `addFreshEntityWithPassengers`).
    fn add_pending_riders(&self, vehicle: &Arc<dyn EntityBase>) {
        let Some(mob) = vehicle.get_mob() else {
            return;
        };
        if let Some(own_vehicle) = mob.get_mob_entity().take_pending_vehicle() {
            // Taken first so this mob mounts before the vehicle's other riders.
            let riders = own_vehicle
                .get_mob()
                .map(|vehicle| vehicle.get_mob_entity().take_pending_riders())
                .unwrap_or_default();
            // A jockey can mount a mob that is already in the world.
            if self
                .get_entity_by_id(own_vehicle.get_entity().entity_id)
                .is_none()
            {
                own_vehicle.init_data_tracker();
                self.add_entity_silent(own_vehicle.clone());
            }
            own_vehicle
                .get_entity()
                .add_passenger(own_vehicle.clone(), vehicle.clone());
            for rider in riders {
                rider.init_data_tracker();
                self.add_entity_silent(rider.clone());
                own_vehicle
                    .get_entity()
                    .add_passenger(own_vehicle.clone(), rider);
            }
        }
        for rider in mob.get_mob_entity().take_pending_riders() {
            rider.init_data_tracker();
            self.add_entity_silent(rider.clone());
            vehicle.get_entity().add_passenger(vehicle.clone(), rider);
        }
    }

    /// Returns `false` when a plugin cancels the [`EntitySpawnEvent`].
    ///
    /// [`EntitySpawnEvent`]: crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent
    pub fn spawn_entity(self: &Arc<Self>, entity: Arc<dyn EntityBase>) -> bool {
        self.spawn_entity_when(entity, || true)
    }

    pub(crate) fn spawn_entity_when(
        self: &Arc<Self>,
        entity: Arc<dyn EntityBase>,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        let mut event = crate::plugin::api::events::entity::entity_spawn::EntitySpawnEvent::new(
            entity.get_entity().entity_id,
            entity.get_entity().entity_type.id.to_string(),
            entity.get_entity().pos.load(),
            self.clone(),
        );
        if let Some(server) = self.server.upgrade() {
            event = server.plugin_manager.fire_blocking(&server, event);
        }
        if event.cancelled {
            return false;
        }

        if crate::entity::player::connectionless_actor::capture_item(self, entity.as_ref()) {
            return true;
        }

        if let Some(hook) = ITEM_SPAWN_REPLACEMENT.get()
            && let Some(item) = entity.get_item_entity()
            && item.eligible_for_spawn_replacement()
            && let Some(replacement) = hook(item)
            && replacement.get_item_entity().is_none()
            && self.spawn_entity(replacement)
        {
            return true;
        }

        entity.init_data_tracker();
        self.add_entity_when(entity, commit)
    }

    /// Fires [`CreatureSpawnEvent`], then spawns the entity; `false` if either event is cancelled.
    ///
    /// [`CreatureSpawnEvent`]: crate::plugin::api::events::entity::creature_spawn::CreatureSpawnEvent
    pub fn spawn_creature(
        self: &Arc<Self>,
        entity: Arc<dyn EntityBase>,
        reason: crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason,
        player: Option<Arc<Player>>,
    ) -> bool {
        use crate::entity::mob::spawn::{EntitySpawnReason, mark_spawn};
        use crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason;

        let base = entity.get_entity();
        let mut event = crate::plugin::api::events::entity::creature_spawn::CreatureSpawnEvent::new(
            base.entity_id,
            base.entity_type.resource_name.to_string(),
            base.pos.load(),
            self.clone(),
            reason,
            player,
        );
        if let Some(server) = self.server.upgrade() {
            event = server.plugin_manager.fire_blocking(&server, event);
        }
        if event.cancelled {
            return false;
        }
        mark_spawn(
            entity.as_ref(),
            match reason {
                CreatureSpawnReason::SpawnerEgg => EntitySpawnReason::SpawnItemUse,
                CreatureSpawnReason::DispenseEgg => EntitySpawnReason::Dispenser,
                CreatureSpawnReason::Bucket => EntitySpawnReason::Bucket,
            },
        );
        self.spawn_entity(entity)
    }

    pub fn add_entity_silent(&self, entity: Arc<dyn EntityBase>) -> bool {
        self.add_entity_when(entity, || true)
    }

    #[expect(clippy::needless_pass_by_value)]
    fn add_entity_when(&self, entity: Arc<dyn EntityBase>, commit: impl FnOnce() -> bool) -> bool {
        if entity
            .get_player()
            .is_some_and(Player::is_connectionless_actor)
        {
            return false;
        }
        let base_entity = entity.get_entity();
        crate::entity::private_container::prepare(entity.as_ref(), false);

        // The entity stays live-only: it is written to its chunk's saved data on
        // unload (see `save_entities_by_chunk`), never at spawn, so it can't be both live and
        // serialized at once (which would double it on the next reload).
        if !self
            .entity_index
            .add_entity_when(&self.entities, &entity, commit)
        {
            return false;
        }
        if Self::entity_may_be_collidable(entity.as_ref()) {
            self.collidable_entity_count.fetch_add(1, Relaxed);
        }
        self.inc_entity_type_count(entity.get_entity().entity_type);
        if base_entity.entity_type == &EntityType::ENDER_DRAGON {
            self.multipart_entities
                .insert(base_entity.entity_id, Arc::downgrade(&entity));
            self.has_multipart_entities.store(true, Ordering::Release);
        }
        self.register_game_event_listener(entity.as_ref());
        self.spawn_state.load().add_entity(self, entity.as_ref());
        self.entity_tracker.add_entity(&entity, self);

        self.finish_entity_spawn(&entity);
        true
    }

    pub(crate) fn add_job_site_claimant(&self, pos: crate::entity::ai::brain::memory::GlobalPos) {
        *self.job_site_claimants.entry(pos).or_insert(0) += 1;
    }

    pub(crate) fn remove_job_site_claimant(
        &self,
        pos: crate::entity::ai::brain::memory::GlobalPos,
    ) {
        let remove = self
            .job_site_claimants
            .get_mut(&pos)
            .is_some_and(|mut entry| {
                *entry = entry.saturating_sub(1);
                *entry == 0
            });
        if remove {
            self.job_site_claimants
                .remove_if(&pos, |_, count| *count == 0);
        }
    }

    #[inline]
    pub(crate) fn job_site_claimant_count(
        &self,
        pos: &crate::entity::ai::brain::memory::GlobalPos,
    ) -> u32 {
        self.job_site_claimants.get(pos).map_or(0, |count| *count)
    }

    pub fn remove_entity(&self, entity: &dyn EntityBase) {
        self.discard_entity(entity);
    }

    pub(crate) fn dimension_transfer_tree(
        self: &Arc<Self>,
        root_id: i32,
    ) -> Option<DimensionTransferTree> {
        let root = self.get_entity_by_id(root_id)?;
        if root.get_entity().get_vehicle().is_some() {
            return None;
        }
        let mut nodes = Vec::new();
        let mut players = Vec::new();
        let mut identities = FxHashSet::default();
        for entity in self_and_passengers(&root) {
            let base = entity.get_entity();
            if !identities.insert(base.entity_uuid)
                || base.is_removed()
                || !Arc::ptr_eq(&base.world.load_full(), self)
                || !self
                    .get_entity_by_id(base.entity_id)
                    .is_some_and(|present| Arc::ptr_eq(&present, &entity))
            {
                return None;
            }
            if let Some(player) = entity.get_player() {
                let player = self
                    .get_player_by_uuid(player.gameprofile.id)
                    .filter(|live| std::ptr::eq(live.as_ref(), player))?;
                if player.client.closed() || !base.is_alive() {
                    return None;
                }
                players.push(player);
            }
            let vehicle = base
                .get_vehicle()
                .map(|vehicle| vehicle.get_entity().entity_id);
            nodes.push((entity, vehicle));
        }
        Some(DimensionTransferTree { nodes, players })
    }

    /// Publish an intact mount tree at the server tick boundary, keeping its IDs and seats.
    pub(crate) fn transfer_entity_tree(
        self: &Arc<Self>,
        expected: &DimensionTransferTree,
        destination: &Arc<Self>,
        position: Vector3<f64>,
        rotation: (f32, f32),
        settle: Option<EntityTreeSettlement>,
    ) -> Option<DimensionTransferArrival> {
        let source_gate = self.try_entity_checkpoint()?;
        let same_world = Arc::ptr_eq(self, destination);
        let destination_gate = if same_world {
            None
        } else {
            Some(destination.try_entity_checkpoint()?)
        };
        let mut player_gates = expected
            .players
            .iter()
            .map(|player| player.dimension_transfer.try_lock().ok())
            .collect::<Option<Vec<_>>>()?;
        if self.level.cancel_token.is_cancelled() || destination.level.cancel_token.is_cancelled() {
            return None;
        }
        let root = &expected.nodes.first()?.0;
        let current = self.dimension_transfer_tree(root.get_entity().entity_id)?;
        if expected.nodes.len() != current.nodes.len()
            || expected.nodes.iter().zip(&current.nodes).any(
                |((entity, vehicle), (now, now_vehicle))| {
                    !Arc::ptr_eq(entity, now) || vehicle != now_vehicle
                },
            )
            || (!same_world
                && current.nodes.iter().any(|(entity, _)| {
                    destination.entity_uuid_present_or_unknown(entity.get_entity().entity_uuid)
                }))
        {
            return None;
        }
        if let Some(settle) = settle {
            let destination_gate = destination_gate.as_ref()?;
            if !current.players.is_empty()
                || current
                    .nodes
                    .iter()
                    .any(|(entity, _)| !entity.saves_with_chunk())
            {
                return None;
            }
            let mutations = current
                .nodes
                .iter()
                .map(|(entity, _)| entity.get_entity().try_checkpoint_mutation())
                .collect::<Option<Vec<_>>>()?;
            let arrival = EntityTreeArrival::prepare(
                self,
                destination,
                &source_gate,
                destination_gate,
                root.as_ref(),
                position,
                rotation,
            )?;
            if !settle(root.as_ref(), arrival) {
                return None;
            }
            drop(mutations);
        }
        if !same_world {
            for gate in &mut player_gates {
                std::mem::take(&mut **gate).cancel();
            }
        }
        Some(self.publish_dimension_transfer_tree(current, root, destination, position, rotation))
    }

    /// Prepare durable moves for existing non-player roots while both worlds are fenced.
    /// Publish the trees only after the caller commits all participants.
    pub fn settle_entity_arrivals(
        self: &Arc<Self>,
        destination: &Arc<Self>,
        roots: &[(i32, Uuid)],
        position: Vector3<f64>,
        rotation: (f32, f32),
        settle: impl FnOnce(&[EntityTreeArrival<'_, '_>]) -> bool,
    ) -> bool {
        if Arc::ptr_eq(self, destination)
            || self.level.cancel_token.is_cancelled()
            || destination.level.cancel_token.is_cancelled()
            || roots.is_empty()
        {
            return false;
        }
        let (Some(source_gate), Some(destination_gate)) = (
            self.try_entity_checkpoint(),
            destination.try_entity_checkpoint(),
        ) else {
            return false;
        };
        let mut seen = FxHashSet::default();
        let mut trees = Vec::with_capacity(roots.len());
        for &(id, uuid) in roots {
            let Some(root) = self.get_entity_by_id(id) else {
                return false;
            };
            if root.get_entity().entity_uuid != uuid || root.get_entity().get_vehicle().is_some() {
                return false;
            }
            let Some(tree) = self.dimension_transfer_tree(id) else {
                return false;
            };
            if !tree.players.is_empty()
                || tree.nodes.iter().any(|(entity, _)| {
                    let base = entity.get_entity();
                    !seen.insert(base.entity_uuid)
                        || !entity.saves_with_chunk()
                        || destination.entity_uuid_present_or_unknown(base.entity_uuid)
                })
            {
                return false;
            }
            trees.push((root, tree));
        }
        let Some(mutations) = trees
            .iter()
            .flat_map(|(_, tree)| &tree.nodes)
            .map(|(entity, _)| entity.get_entity().try_checkpoint_mutation())
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        let Some(arrivals) = trees
            .iter()
            .map(|(root, _)| {
                EntityTreeArrival::prepare(
                    self,
                    destination,
                    &source_gate,
                    &destination_gate,
                    root.as_ref(),
                    position,
                    rotation,
                )
            })
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        if !settle(&arrivals) {
            return false;
        }
        drop(mutations);
        for (root, tree) in trees {
            self.publish_dimension_transfer_tree(tree, &root, destination, position, rotation);
        }
        true
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keep departure, movement and arrival publication in order"
    )]
    fn publish_dimension_transfer_tree(
        self: &Arc<Self>,
        transfer: DimensionTransferTree,
        root: &Arc<dyn EntityBase>,
        destination: &Arc<Self>,
        position: Vector3<f64>,
        (yaw, pitch): (f32, f32),
    ) -> DimensionTransferArrival {
        let same_world = Arc::ptr_eq(self, destination);
        let DimensionTransferTree { nodes, players } = transfer;
        let mut unwatched = Vec::new();
        let mut player_epochs = Vec::new();
        let delta_yaw = yaw - root.get_entity().yaw.load();
        if !same_world {
            // All players passed validation with their membership gates held.
            for player in &players {
                self.detach_player(player);
                self.publish_player_departure(player);
                let (epoch, chunks) = player.depart_dimension_transfer(self, destination);
                player_epochs.push(epoch);
                unwatched.extend(chunks);
            }
            let non_players = nodes
                .iter()
                .filter(|(entity, _)| entity.get_player().is_none());
            let ids: FxHashSet<_> = non_players
                .clone()
                .map(|(e, _)| e.get_entity().entity_id)
                .collect();
            for (entity, _) in non_players {
                self.spawn_state.load().remove_entity(self, entity.as_ref());
                self.entity_tracker.remove_entity(entity.as_ref(), self);
                if Self::entity_may_be_collidable(entity.as_ref()) {
                    let _ = self
                        .collidable_entity_count
                        .fetch_update(Relaxed, Relaxed, |c| Some(c.saturating_sub(1)));
                    destination.collidable_entity_count.fetch_add(1, Relaxed);
                }
                let ty = entity.get_entity().entity_type;
                self.dec_entity_type_count(ty);
                destination.inc_entity_type_count(ty);
                if self.has_multipart_entities.load(Ordering::Acquire)
                    && let Some((id, part)) = self
                        .multipart_entities
                        .remove(&entity.get_entity().entity_id)
                {
                    if self.multipart_entities.is_empty() {
                        self.has_multipart_entities.store(false, Ordering::Release);
                    }
                    destination.multipart_entities.insert(id, part);
                    destination
                        .has_multipart_entities
                        .store(true, Ordering::Release);
                }
                self.unregister_navigating_mob(entity.get_entity().entity_id);
                self.unregister_game_event_listener(entity.get_entity().entity_id);
                destination.register_game_event_listener(entity.as_ref());
            }
            self.entity_index
                .remove_entities_by_id(&self.entities, &ids);
        }
        for (entity, _) in &nodes {
            let base = entity.get_entity();
            if !same_world {
                if let Some(mob) = entity.get_mob()
                    && let Some(pos) = mob.get_mob_entity().cached_job_site()
                {
                    self.remove_job_site_claimant(pos);
                    destination.add_job_site_claimant(pos);
                }
                base.set_world(destination.clone());
            }
            base.reset_portal_cooldown();
            base.set_pos(position);
            base.set_rotation(base.yaw.load() + delta_yaw, base.pitch.load());
        }
        root.get_entity().set_rotation(yaw, pitch);
        crate::entity::position_riders(root.as_ref());

        if !same_world {
            for player in &players {
                player.queue_dimension_change(destination);
            }
            destination.players.rcu(|current| {
                let mut present = (**current).clone();
                present.extend(players.iter().cloned());
                present
            });
            let arriving: Vec<_> = nodes
                .iter()
                .filter(|(e, _)| e.get_player().is_none())
                .map(|(e, _)| e.clone())
                .collect();
            destination
                .entity_index
                .extend_entities(&destination.entities, &arriving);
            for player in &players {
                player.sync_dimension_change(self, destination);
            }
        }

        // Vehicle positions precede passenger corrections. No player position or
        // passenger link may arrive before the destination's respawn packet.
        for (entity, _) in &nodes {
            let base = entity.get_entity();
            let at = base.pos.load();
            base.last_pos.store(at);
            if let Some(player) = entity.get_player() {
                player.teleport_internal(at, base.yaw.load(), base.pitch.load());
            } else if same_world {
                base.teleport(
                    at,
                    Some(base.yaw.load()),
                    Some(base.pitch.load()),
                    destination,
                );
            } else {
                base.last_sent_pos.store(at);
            }
        }

        if !same_world {
            for (player, epoch) in players.iter().zip(player_epochs) {
                destination.add_arriving_player(player);
                player.resume_chunk_batches(epoch);
            }
            for (entity, _) in &nodes {
                if entity.get_player().is_none() {
                    destination
                        .spawn_state
                        .load()
                        .add_entity(destination, entity.as_ref());
                    destination.entity_tracker.add_entity(entity, destination);
                }
            }
        }
        DimensionTransferArrival { players, unwatched }
    }

    /// Returns whether this call claimed the entity's removal.
    pub fn discard_entity(&self, entity: &dyn EntityBase) -> bool {
        self.discard_entity_if(entity, || true)
    }

    pub(crate) fn discard_entity_if(
        &self,
        entity: &dyn EntityBase,
        condition: impl FnOnce() -> bool,
    ) -> bool {
        self.discard_entity_when(entity, RemovalReason::Discarded, condition, || {})
    }

    /// Run the pickup notification only for the collector that claimed removal,
    /// before the entity tracker sends the removal packet.
    pub(crate) fn discard_entity_with(
        &self,
        entity: &dyn EntityBase,
        on_claim: impl FnOnce(),
    ) -> bool {
        self.discard_entity_when(entity, RemovalReason::Discarded, || true, on_claim)
    }

    pub(crate) fn remove_entity_with_reason(
        &self,
        entity: &dyn EntityBase,
        reason: RemovalReason,
    ) -> bool {
        self.discard_entity_when(entity, reason, || true, || {})
    }

    fn discard_entity_when(
        &self,
        entity: &dyn EntityBase,
        reason: RemovalReason,
        condition: impl FnOnce() -> bool,
        on_claim: impl FnOnce(),
    ) -> bool {
        // Entity::remove passes its base projection; retain the registered living owner.
        let registered = self.get_entity_by_id(entity.get_entity().entity_id);
        let entity = registered.as_deref().unwrap_or(entity);
        let base_entity = entity.get_entity();
        let _mutation = base_entity.checkpoint_mutation();
        if base_entity.is_removed() || !condition() {
            return false;
        }
        // Share swap_leash's lock through the removal claim. The condition can
        // scan other leashes, and cleanup can reenter entity code.
        let leash = base_entity.cold_leashed_to().map(|leashed_to| {
            leashed_to.try_lock().unwrap_or_else(|error| match error {
                std::sync::TryLockError::Poisoned(error) => error.into_inner(),
                std::sync::TryLockError::WouldBlock => {
                    #[cfg(test)]
                    if let Some(contended) = DISCARD_LEASH_CONTENTION.take() {
                        let _ = contended.send(());
                    }
                    leashed_to
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                }
            })
        });
        if base_entity
            .removal_reason
            .compare_exchange(None, Some(reason))
            .is_err()
        {
            return false;
        }
        // The claim is visible to swap_leash now. Removal callbacks (cube splits) read the
        // leash and would deadlock on this non-reentrant lock.
        drop(leash);
        entity.on_remove(reason);
        base_entity.removed.store(true, Ordering::Release);
        on_claim();
        self.detach_removed_entity(entity, reason);
        true
    }

    /// Unregisters an entity whose removal was already claimed.
    pub(crate) fn detach_removed_entity(&self, entity: &dyn EntityBase, reason: RemovalReason) {
        let base_entity = entity.get_entity();
        if let Some(mob) = entity.get_mob() {
            mob.get_mob_entity().clear_cached_job_site(self);
            self.unregister_navigating_mob(base_entity.entity_id);
            self.unregister_game_event_listener(base_entity.entity_id);
        }
        if self.has_multipart_entities.load(Ordering::Acquire)
            && self
                .multipart_entities
                .remove(&base_entity.entity_id)
                .is_some()
            && self.multipart_entities.is_empty()
        {
            self.has_multipart_entities.store(false, Ordering::Release);
        }

        if let Some(vehicle) = base_entity.get_vehicle() {
            vehicle
                .get_entity()
                .remove_passenger_on_disconnect(base_entity.entity_id);
        }
        for passenger in base_entity.passenger_snapshot() {
            base_entity.remove_passenger(passenger.get_entity().entity_id);
        }

        self.spawn_state.load().remove_entity(self, entity);
        self.entity_tracker.remove_entity(entity, self);
        if Self::entity_may_be_collidable(entity) {
            let _ = self
                .collidable_entity_count
                .fetch_update(Relaxed, Relaxed, |c| Some(c.saturating_sub(1)));
        }
        self.dec_entity_type_count(base_entity.entity_type);
        self.entity_index.remove_entity(
            &self.entities,
            base_entity.entity_id,
            base_entity.entity_uuid,
        );
        if let Some(mob) = entity.get_mob() {
            mob.get_mob_entity().finish_removal(mob);
        }
        crate::entity::interaction::finish_removal(entity, reason);
        if self
            .entities_removed_since_trim
            .fetch_add(1, Relaxed)
            .wrapping_add(1)
            >= 256
            && self.entities_removed_since_trim.swap(0, Relaxed) >= 256
            && let Some(server) = self.server.upgrade()
        {
            server
                .compute_pool
                .spawn(pumpkin_world::reclaim_os_heap_throttled);
        }
    }

    pub(crate) fn entity_chunks_to_clean(&self) -> Vec<Vector2<i32>> {
        let active = self
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut chunks = self.level.clean_memory();
        chunks.retain(|pos| !active.contains(pos));
        // Worldgen can spawn mobs before their entity chunk has ever been loaded.
        let mut missing = FxHashSet::default();
        for entity in self.entities.load().iter() {
            let pos = saved_chunk_pos(entity.as_ref());
            if !active.contains(&pos)
                && !self.level.is_chunk_loaded(&pos)
                && self.level.get_entity_chunk_sync(&pos).is_none()
                && !self.level.is_chunk_retained(&pos)
            {
                missing.insert(pos);
            }
        }
        chunks.extend(missing);
        chunks
    }

    pub async fn remove_entities_in_chunks(
        self: &Arc<Self>,
        chunks: impl IntoIterator<Item = impl std::borrow::Borrow<Vector2<i32>>>,
    ) {
        let _gate = self.level.lock_entity_checkpoint().await;
        let chunks_set: FxHashSet<_> = chunks
            .into_iter()
            .map(|c| *c.borrow())
            .filter(|pos| !self.level.is_chunk_retained(pos))
            .collect();
        if chunks_set.is_empty() {
            return;
        }
        let mut unloading_uuids = self.level.reserve_unloading_entity_uuids();

        let entities_to_remove = self.entities.retain_and_collect(|entity| {
            let pos = saved_chunk_pos(entity.as_ref());
            if chunks_set.contains(&pos) {
                unloading_uuids.reserve(entity.get_entity().entity_uuid);
                crate::entity::interaction::begin_unload(entity.as_ref());
                false
            } else {
                true
            }
        });
        for entity in &entities_to_remove {
            if Self::entity_may_be_collidable(entity.as_ref()) {
                let _ = self
                    .collidable_entity_count
                    .fetch_update(Relaxed, Relaxed, |c| Some(c.saturating_sub(1)));
            }
            self.dec_entity_type_count(entity.get_entity().entity_type);
        }

        self.save_entities_by_chunk(&entities_to_remove, chunks_set.iter().copied(), true)
            .await;
        drop(unloading_uuids);

        let mut unloaded_knots = false;
        for entity in &entities_to_remove {
            let base = entity.get_entity();
            let is_knot = base.entity_type == &EntityType::LEASH_KNOT;
            // Serialize the unload claim with attachments to this knot.
            let knot_mutation = is_knot.then(|| base.checkpoint_mutation());
            let unloaded = base.removal_reason.load() == Some(RemovalReason::UnloadedToChunk)
                || base
                    .removal_reason
                    .compare_exchange(None, Some(RemovalReason::UnloadedToChunk))
                    .is_ok();
            drop(knot_mutation);
            if unloaded {
                base.removed.store(true, Ordering::Release);
                unloaded_knots |= is_knot;
            }
            self.entity_tracker.remove_entity(entity.as_ref(), self);
            self.spawn_state.load().remove_entity(self, entity.as_ref());
            self.unregister_navigating_mob(base.entity_id);
            self.unregister_game_event_listener(base.entity_id);
            if let Some(mob) = entity.get_mob() {
                mob.get_mob_entity().finish_removal(mob);
            }
            if unloaded {
                crate::entity::interaction::finish_removal(
                    entity.as_ref(),
                    RemovalReason::UnloadedToChunk,
                );
            }
        }

        if unloaded_knots {
            // Keep the removed knots alive while neighbouring mobs convert matching weak links.
            for entity in self.entities.load().iter() {
                if entity.get_mob().is_some() {
                    entity.get_entity().suspend_unloading_knot_leash();
                }
            }
        }
        drop(entities_to_remove);

        for chunk_pos in &chunks_set {
            self.save_block_entities(*chunk_pos);
            if self.tickable_block_entities.remove(chunk_pos).is_some() {
                self.tickable_be_gen.fetch_add(1, Ordering::Release);
            }
            if let Some((_, listeners)) = self.block_game_event_listeners.remove(chunk_pos) {
                self.block_game_event_listener_count
                    .fetch_sub(listeners.len(), Ordering::Release);
            }
            if let Some((_, entities)) = self.block_entities.remove_if(chunk_pos, |_, entities| {
                for position in entities.keys() {
                    self.clear_block_entity_metadata(position);
                }
                true
            }) {
                for (position, entity) in entities {
                    if entity
                        .as_any()
                        .is::<crate::block::entities::content::ContentBlockEntity>()
                    {
                        crate::block::entities::content::notify(
                            self,
                            position,
                            crate::block::entities::content::Change::Unloaded,
                        );
                    }
                }
            }
        }
    }

    pub(crate) fn set_block_breaking(
        &self,
        from: &Entity,
        location: BlockPos,
        progress: BlockBreakingProgress,
    ) {
        let chunk_pos = location.chunk_position(); // pumpkin's BlockPos already has this method
        let (stage, bedrock_event) = match progress {
            BlockBreakingProgress::Start { stage, speed } => (
                stage,
                Some((
                    LevelEvent::BlockStartBreak,
                    bedrock_block_breaking_rate(speed),
                )),
            ),
            BlockBreakingProgress::Update { stage, speed } => (
                stage,
                speed.map(|speed| {
                    (
                        LevelEvent::BlockUpdateBreak,
                        bedrock_block_breaking_rate(speed),
                    )
                }),
            ),
            BlockBreakingProgress::Stop => (-1, Some((LevelEvent::BlockStopBreak, 0))),
        };
        let je_packet = CSetBlockDestroyStage::new(from.entity_id.into(), location, stage as i8);

        if let Some((event_id, data)) = bedrock_event {
            let be_packet = CLevelEvent {
                event_id: VarInt(event_id as i32),
                position: Vector3::new(
                    location.0.x as f32,
                    location.0.y as f32,
                    location.0.z as f32,
                ),
                data: VarInt(data),
            };

            if let Some(player) = self.get_player_by_uuid(from.entity_uuid)
                && let ClientPlatform::Bedrock(client) = player.client.as_ref()
                && let Ok(packet_data) = client.serialize_packet(&be_packet)
            {
                client.try_enqueue_packet(packet_data);
            }

            self.broadcast_to_chunk_except_editioned(
                chunk_pos,
                &[from.entity_uuid],
                &je_packet,
                &be_packet,
            );
        } else {
            self.broadcast_to_chunk_except(chunk_pos, &[from.entity_uuid], &je_packet);
        }
    }

    pub fn set_block_state(
        self: &Arc<Self>,
        position: &BlockPos,
        block_state_id: BlockStateId,
        flags: BlockFlags,
    ) -> BlockStateId {
        self.set_block_state_if(position, block_state_id, flags, |_| true)
            .unwrap_or(BlockStateId::AIR)
    }

    /// `set_block_state`, but only when `condition` accepts the current state. The check and
    /// the write are atomic, so a block another task placed in between is never overwritten.
    /// Returns the replaced state, or `None` when nothing was written.
    pub fn set_block_state_if(
        self: &Arc<Self>,
        position: &BlockPos,
        block_state_id: BlockStateId,
        flags: BlockFlags,
        condition: impl Fn(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        let _mutation = self.block_mutation();
        if !self.is_in_build_limit(*position) {
            return None;
        }
        // The ordinary path never takes the block-entity lock. A departing heart must be
        // detached with its state before a plugin callback can install a replacement.
        let mut heart = None;
        let written = self.write_block_state_if(position, block_state_id, |current| {
            if current.is_vanilla()
                && current.to_block_id() == Block::CREAKING_HEART.id
                && block_state_id.to_block_id() != Block::CREAKING_HEART.id
            {
                heart = Some(current);
                return false;
            }
            condition(current)
        });
        if let Some(expected) = heart {
            if !condition(expected) {
                return None;
            }
            let BlockEntityLookup::Loaded(entity) = self.get_block_entity_if_chunk_loaded(position)
            else {
                return None;
            };
            self.replace_creaking_heart(
                position,
                expected,
                block_state_id,
                flags,
                entity.as_ref(),
                |_| {},
            )
        } else {
            Some(self.on_block_state_set(position, written?, block_state_id, flags, false))
        }
    }

    /// Remove the exact source of a stateless fall when its registered lazy content
    /// entity has never been materialized. A missing lookup alone is not sufficient:
    /// a malformed saved record or an unrelated live entity must remain intact.
    pub(crate) fn replace_absent_lazy_falling_source(
        self: &Arc<Self>,
        position: &BlockPos,
        expected: BlockStateId,
        leftover: BlockStateId,
    ) -> Option<BlockStateId> {
        let _mutation = self.block_mutation();
        if !self.is_in_build_limit(*position)
            || !pumpkin_data::content::is_lazy_entity(expected)
            || !expected.to_state().has_block_entity()
        {
            return None;
        }
        let expected_leftover = if expected.to_block().is_waterlogged(expected) {
            Block::WATER.default_state.id
        } else {
            BlockStateId::AIR
        };
        if leftover != expected_leftover || expected == leftover {
            return None;
        }
        let (chunk_pos, relative) = position.chunk_and_chunk_relative_position();
        let previous = self.level.read_chunk_sync(&chunk_pos, |chunk| {
            // Use the same pending -> live map -> section lock order as content
            // entity CAS. Even a vacant map entry holds its shard until the cell
            // is replaced, so a concurrent lazy creation cannot slip through.
            let pending = chunk
                .pending_block_entities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entities = self.block_entities.entry(chunk_pos);
            if pending.contains_key(position)
                || matches!(
                    &entities,
                    dashmap::mapref::entry::Entry::Occupied(entry)
                        if entry.get().contains_key(position)
                )
            {
                return None;
            }
            let previous = chunk.set_block_absolute_y_if(
                relative.x as usize,
                relative.y,
                relative.z as usize,
                leftover,
                |current| {
                    current == expected
                        && ordinary_cell_write_allowed(current, leftover)
                        && !self.level.chunk_eviction_in_progress(&chunk_pos)
                        && !self.custom_block_entity_data.contains_key(position)
                        && !self.native_block_entity_identities.contains_key(position)
                },
            )?;
            self.bump_block_change_gen(position);
            if !chunk.is_dirty() {
                chunk.mark_dirty(true);
            }
            drop(entities);
            drop(pending);
            Some(previous)
        })??;
        // The old entity was absent at the atomic replacement. Do not look
        // for or remove a new entity installed by a subsequent callback.
        Some(self.on_block_state_set(
            position,
            previous,
            leftover,
            BlockFlags::NOTIFY_ALL,
            true,
        ))
    }

    /// Keep the live identity stable while we change the physical half. Both ordinary and
    /// opted-in owners supersede their predecessor inside the exact same chunk-section CAS.
    /// Match the existing map-to-cell order used by restore; release the map before callbacks.
    pub(crate) fn set_bed_half_if(
        self: &Arc<Self>,
        pos: &BlockPos,
        expected_object: Option<&Weak<dyn BlockEntity>>,
        starting_ordered_use: bool,
        next: BlockStateId,
        flags: BlockFlags,
        condition: impl Fn(BlockStateId, Option<&crate::block::entities::bed::BedBlockEntity>) -> bool,
    ) -> Option<BlockStateId> {
        let _mutation = self.block_mutation();
        if !self.is_in_build_limit(*pos) {
            return None;
        }
        let (chunk_pos, relative) = pos.chunk_and_chunk_relative_position();
        // read_chunk_sync borrows its loaded-map shard for the callback. Acquire it
        // first, as in normal block-entity restoration, never from within the object map.
        let previous = self.level.read_chunk_sync(&chunk_pos, |chunk| {
            let cells = self.block_entities.entry(chunk_pos).or_default();
            let live = cells.get(pos);
            if expected_object.is_some_and(|expected| {
                live.is_none_or(|entity| !expected.ptr_eq(&Arc::downgrade(entity)))
            }) {
                return None;
            }
            let bed = live.and_then(|entity| {
                entity
                    .as_any()
                    .downcast_ref::<crate::block::entities::bed::BedBlockEntity>()
            });
            let previous = chunk.set_bed_half_state_if(
                [relative.x as usize, relative.z as usize],
                relative.y,
                next,
                starting_ordered_use,
                |current| {
                    // This check must be inside the physical CAS after taking the live-object
                    // map, not just after read_chunk_sync: otherwise the snapshot can finish
                    // between the admission check and a queued writer obtaining those guards.
                    (!starting_ordered_use || !self.level.chunk_eviction_in_progress(&chunk_pos))
                        && ordinary_cell_write_allowed(current, next)
                        && condition(current, bed)
                },
            )?;
            if previous != next {
                self.bump_block_change_gen(pos);
                if !chunk.is_dirty() {
                    chunk.mark_dirty(true);
                }
            }
            Some(previous)
        })??;
        Some(self.on_block_state_set(pos, previous, next, flags, false))
    }

    fn enter_chunk_lookup_cache(&self) -> ChunkLookupCacheGuard {
        let world_ptr = std::ptr::from_ref(self) as usize;
        CHUNK_LOOKUP_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            let prev_world = cache.world_ptr;
            let prev_depth = cache.depth;
            if prev_world == world_ptr {
                cache.depth = prev_depth + 1;
            } else {
                cache.clear_slots();
                cache.world_ptr = world_ptr;
                cache.depth = 1;
            }
            ChunkLookupCacheGuard {
                prev_world,
                prev_depth,
            }
        })
    }

    #[inline]
    pub(crate) fn with_cached_chunk<R>(
        &self,
        chunk_coordinate: &Vector2<i32>,
        f: impl FnOnce(&pumpkin_world::level::SyncChunk) -> R,
    ) -> Option<R> {
        let world_ptr = std::ptr::from_ref(self) as usize;
        CHUNK_LOOKUP_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.depth == 0 || cache.world_ptr != world_ptr {
                drop(cache);
                return self.level.read_chunk_sync(chunk_coordinate, f);
            }
            let idx = ChunkLookupCache::slot_index(*chunk_coordinate);
            let hit = cache.slots[idx]
                .as_ref()
                .is_some_and(|(p, _)| *p == *chunk_coordinate);
            if !hit {
                let chunk = self.level.read_chunk_sync(chunk_coordinate, Arc::clone)?;
                cache.slots[idx] = Some((*chunk_coordinate, chunk));
                cache.occupied |= 1u128 << idx;
            }
            cache.slots[idx].as_ref().map(|(_, chunk)| f(chunk))
        })
    }

    /// Writes the state into the loaded chunk
    fn write_block_state_if(
        &self,
        position: &BlockPos,
        block_state_id: BlockStateId,
        condition: impl FnOnce(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.with_cached_chunk(&chunk_coordinate, |chunk| {
            let replaced_block_state_id = chunk.set_block_absolute_y_if(
                relative.x as usize,
                relative.y,
                relative.z as usize,
                block_state_id,
                |current| {
                    ordinary_cell_write_allowed(current, block_state_id) && condition(current)
                },
            )?;
            // Mark chunk dirty if it isn't already
            if replaced_block_state_id != block_state_id {
                self.bump_block_change_gen(position);
                if !chunk.is_dirty() {
                    chunk.mark_dirty(true);
                }
            }
            Some(replaced_block_state_id)
        })
        .flatten()
    }

    /// Everything `set_block_state` does after the chunk write: callbacks, neighbour updates,
    /// client sync, POI and lighting.
    #[inline]
    fn is_poi_block(block_id: pumpkin_data::BlockId) -> bool {
        const WORDS: usize = (pumpkin_data::BlockId::COUNT as usize).div_ceil(64);
        static POI_BLOCK_BITS: std::sync::OnceLock<[u64; WORDS]> = std::sync::OnceLock::new();
        let raw = usize::from(block_id.as_u16());
        if raw >= pumpkin_data::BlockId::COUNT as usize {
            return false;
        }
        let bits = POI_BLOCK_BITS.get_or_init(|| {
            let mut bits = [0u64; WORDS];
            for id in 0..pumpkin_data::BlockId::COUNT {
                if let Some(bid) = pumpkin_data::BlockId::new(id) {
                    let block = Block::from_id(bid);
                    if block
                        .states
                        .iter()
                        .any(|s| PoiType::from_state_id(s.id.as_u16()).is_some())
                    {
                        let idx = usize::from(id);
                        bits[idx >> 6] |= 1u64 << (idx & 63);
                    }
                }
            }
            bits
        });
        (bits[raw >> 6] & (1u64 << (raw & 63))) != 0
    }

    fn update_poi(
        &self,
        position: &BlockPos,
        old_block: &Block,
        new_block: &Block,
        old_state_id: BlockStateId,
        new_state_id: BlockStateId,
    ) {
        if !Self::is_poi_block(old_block.id) && !Self::is_poi_block(new_block.id) {
            return;
        }
        let old = old_state_id
            .is_vanilla()
            .then(|| PoiType::from_state_id(old_state_id.as_u16()))
            .flatten();
        let new = new_state_id
            .is_vanilla()
            .then(|| PoiType::from_state_id(new_state_id.as_u16()))
            .flatten();
        if old == new {
            return;
        }
        let mut poi = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if old.is_some() {
            poi.remove(position);
        }
        if let Some(poi_type) = new {
            poi.add_poi(*position, poi_type);
        }
    }

    // Preserve vanilla callback, neighbor, POI and lighting update order.
    #[allow(clippy::too_many_lines)]
    fn on_block_state_set(
        self: &Arc<Self>,
        position: &BlockPos,
        replaced_block_state_id: BlockStateId,
        block_state_id: BlockStateId,
        flags: BlockFlags,
        entity_replaced: bool,
    ) -> BlockStateId {
        if !flags.contains(BlockFlags::FORCE_STATE) && replaced_block_state_id == block_state_id {
            return block_state_id;
        }

        let old_block = Block::from_state_id(replaced_block_state_id);
        let new_block = Block::from_state_id(block_state_id);
        let is_new_block = old_block != new_block;
        let block_moved = flags.contains(BlockFlags::MOVED);
        crate::block::entities::content::state_changed(
            self,
            *position,
            replaced_block_state_id,
            block_state_id,
            block_moved,
        );

        if !entity_replaced
            && is_new_block
            && old_block.block_entity_type != u16::MAX
            && (old_block.block_entity_type != new_block.block_entity_type
                || old_block.block_entity_type == pumpkin_data::content::CUSTOM_ENTITY_TYPE)
        {
            let departing = self.get_block_entity(position);
            if !flags.contains(BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK)
                && let Some(entity) = departing.clone()
            {
                entity.pre_remove_side_effects(self, replaced_block_state_id);
                entity.on_block_replaced(self, position);
            }
            // A callback may already have installed a replacement block entity.
            let replaced_by_callback = departing.is_some_and(|old| {
                self.get_block_entity(position)
                    .is_some_and(|current| !Arc::ptr_eq(&current, &old))
            });
            if !is_protected_cell(block_state_id) && !replaced_by_callback {
                self.remove_block_entity_unchecked(position);
            }
        }

        let mut may_have_changed_state = if is_new_block
            && (flags.contains(BlockFlags::NOTIFY_NEIGHBORS) || block_moved)
            && let Some(pumpkin_block) = self.block_registry.get_pumpkin_block(old_block.id)
        {
            pumpkin_block.on_state_replaced(crate::block::OnStateReplacedArgs {
                world: self,
                block: old_block,
                old_state_id: replaced_block_state_id,
                position,
                moved: block_moved,
                flags,
            });
            true
        } else {
            false
        };

        if !flags.contains(BlockFlags::SKIP_BLOCK_ADDED_CALLBACK) && is_new_block {
            if self.on_block_placed_checked(
                position,
                new_block,
                block_state_id,
                replaced_block_state_id,
                block_moved,
            ) {
                may_have_changed_state = true;
            }
        } else if !flags.contains(BlockFlags::SKIP_BLOCK_ADDED_CALLBACK)
            && !is_new_block
            && let Some((fluid, state)) = pumpkin_data::content::fluid_at_state(block_state_id)
            && state.is_source
        {
            if self.block_registry.on_placed_fluid(
                self,
                fluid,
                block_state_id,
                position,
                replaced_block_state_id,
                block_moved,
            ) {
                may_have_changed_state = true;
            }
        } else if flags.contains(BlockFlags::SKIP_BLOCK_ADDED_CALLBACK)
            && is_new_block
            && new_block.block_entity_type != u16::MAX
            && !pumpkin_data::content::is_lazy_entity(block_state_id)
            && self.get_block_entity(position).is_none()
            && let Some(entity) =
                crate::block::entities::create_block_entity_for_state(block_state_id, *position)
        {
            self.add_block_entity(entity);
        }

        // Level.java setBlock
        let state_unchanged = if may_have_changed_state {
            self.get_block_state_id(position) == block_state_id
        } else {
            true
        };
        if state_unchanged {
            self.propagate_block_change(
                position,
                (old_block, replaced_block_state_id),
                (new_block, block_state_id),
                flags,
            );
            self.update_poi(
                position,
                old_block,
                new_block,
                replaced_block_state_id,
                block_state_id,
            );
        }

        self.update_block_lighting(position, replaced_block_state_id, block_state_id);
        replaced_block_state_id
    }

    fn propagate_block_change(
        self: &Arc<Self>,
        position: &BlockPos,
        (old_block, replaced_block_state_id): (&'static Block, BlockStateId),
        (new_block, block_state_id): (&'static Block, BlockStateId),
        flags: BlockFlags,
    ) {
        let is_new_block = old_block != new_block;
        if flags.contains(BlockFlags::NOTIFY_LISTENERS) {
            self.send_block_updated(position, replaced_block_state_id, block_state_id);
        }

        if flags.contains(BlockFlags::NOTIFY_NEIGHBORS) {
            self.update_neighbors_at(position, old_block, None);
            if block_state_id.has_analog_output_signal() {
                self.update_neighbour_for_output_signal(position, new_block);
            } else if !replaced_block_state_id.is_vanilla()
                && replaced_block_state_id.has_analog_output_signal()
            {
                self.update_neighbour_for_output_signal(position, old_block);
            }
        }

        if !flags.intersects(BlockFlags::MOVED | BlockFlags::UPDATE_KNOWN_SHAPE) {
            let mut neighbour_update_flags = flags;
            neighbour_update_flags.remove(BlockFlags::NOTIFY_NEIGHBORS);
            neighbour_update_flags.remove(BlockFlags::SKIP_DROPS);
            let skip_wire_power_only_prepare =
                !is_new_block && old_block.id == Block::REDSTONE_WIRE.id && {
                    use pumpkin_data::block_properties::RedstoneWireLikeProperties;
                    let old_w = RedstoneWireLikeProperties::from_state_id(replaced_block_state_id);
                    let new_w = RedstoneWireLikeProperties::from_state_id(block_state_id);
                    old_w.north == new_w.north
                        && old_w.south == new_w.south
                        && old_w.east == new_w.east
                        && old_w.west == new_w.west
                };
            let needs_prepare = |block: &Block| -> bool {
                block.id == Block::REDSTONE_WIRE.id
                    || block.id == Block::TNT.id
                    || block.id.as_u16() >= pumpkin_data::BlockId::COUNT
            };
            if !skip_wire_power_only_prepare && needs_prepare(old_block) {
                self.block_registry.prepare(
                    self,
                    position,
                    old_block,
                    replaced_block_state_id,
                    neighbour_update_flags,
                );
            }
            self.block_registry.update_neighbors_with_state(
                self,
                position,
                block_state_id,
                neighbour_update_flags,
            );
            if !skip_wire_power_only_prepare && needs_prepare(new_block) {
                self.block_registry.prepare(
                    self,
                    position,
                    new_block,
                    block_state_id,
                    neighbour_update_flags,
                );
            }
        }
    }

    fn update_block_lighting(
        &self,
        position: &BlockPos,
        replaced_block_state_id: BlockStateId,
        block_state_id: BlockStateId,
    ) {
        let old_state = replaced_block_state_id.to_state();
        let new_state = block_state_id.to_state();
        let block_light_changed =
            old_state.luminance != new_state.luminance || old_state.opacity != new_state.opacity;
        let sky_light_changed = old_state.opacity != new_state.opacity
            || old_state.can_occlude() != new_state.can_occlude()
            || old_state.is_solid_render() != new_state.is_solid_render();
        if block_light_changed || sky_light_changed {
            if Self::wire_light_differs(old_state) || Self::wire_light_differs(new_state) {
                self.native_light_changes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(position.chunk_position());
            }
            self.level.light_engine.queue_lighting_at(
                *position,
                block_light_changed,
                sky_light_changed,
            );
        }
    }

    pub(crate) fn remove_creaking_heart(
        self: &Arc<Self>,
        position: &BlockPos,
        expected: BlockStateId,
        flags: BlockFlags,
        heart: Option<&Arc<dyn BlockEntity>>,
        on_removed: impl FnOnce(&dyn BlockEntity),
    ) -> Option<(BlockStateId, BlockStateId)> {
        let _mutation = self.block_mutation();
        let replacement = Fluid::fluid_state_of(expected).1.block_state_id;
        let previous =
            self.replace_creaking_heart(position, expected, replacement, flags, heart, on_removed)?;
        Some((previous, replacement))
    }

    #[cold]
    fn replace_creaking_heart(
        self: &Arc<Self>,
        position: &BlockPos,
        expected: BlockStateId,
        replacement: BlockStateId,
        flags: BlockFlags,
        heart: Option<&Arc<dyn BlockEntity>>,
        on_removed: impl FnOnce(&dyn BlockEntity),
    ) -> Option<BlockStateId> {
        let (chunk_pos, relative) = position.chunk_and_chunk_relative_position();
        let outgoing = self.with_cached_chunk(&chunk_pos, |chunk| {
            // Match the pending -> live -> state lock order of block entity publication.
            let mut pending = chunk
                .pending_block_entities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current = self.get_live_block_entity(position);
            match (heart, current.as_ref()) {
                (Some(original), Some(live)) if Arc::ptr_eq(original, live) => {}
                (None, None) => {}
                _ => return None,
            }
            chunk.set_block_absolute_y_if(
                relative.x as usize,
                relative.y,
                relative.z as usize,
                replacement,
                |current| current == expected && ordinary_cell_write_allowed(current, replacement),
            )?;
            if let Some(mut live) = self.block_entities.get_mut(&chunk_pos) {
                live.remove(position);
                if live.is_empty() {
                    drop(live);
                    self.block_entities
                        .remove_if(&chunk_pos, |_, entities| entities.is_empty());
                }
            }
            pending.remove(position);
            chunk
                .block_entity_snapshot_revision
                .fetch_add(1, Ordering::Release);
            self.untrack_tickable_block_entity(chunk_pos, position);
            self.clear_block_entity_metadata(position);
            self.bump_block_change_gen(position);
            chunk.mark_dirty(true);
            Some(current)
        })??;
        if let Some(entity) = outgoing {
            on_removed(entity.as_ref());
            if !flags.contains(BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK) {
                entity.on_block_replaced(self, position);
            }
        }
        // A listener can install or change the replacement while the old protector dies.
        if let Some(current) = self.get_block_state_id_if_loaded(position) {
            let block = current.to_block();
            if block != replacement.to_block()
                || (block.block_entity_type != u16::MAX
                    && self.get_live_block_entity(position).is_some())
            {
                // The nested change saw only the intermediate block. Propagate the
                // original loss of support without replacing the listener's new entity.
                self.propagate_block_change(
                    position,
                    (&Block::CREAKING_HEART, expected),
                    (block, current),
                    flags,
                );
                self.update_block_lighting(position, expected, current);
                if flags.intersects(BlockFlags::NOTIFY_NEIGHBORS | BlockFlags::MOVED) {
                    self.update_neighbour_for_output_signal(position, &Block::CREAKING_HEART);
                }
            } else {
                self.on_block_state_set(position, expected, current, flags, true);
            }
        }
        Some(expected)
    }

    /// Defers block entity removal and shape updates until every summon cell is cleared.
    pub(crate) fn clear_summon_blocks(
        self: &Arc<Self>,
        cells: &[(BlockPos, BlockStateId)],
    ) -> bool {
        // Competing summons must claim the same solid cell first, regardless of orientation.
        let mut ordered = cells.to_vec();
        ordered.sort_unstable_by_key(|(pos, _)| (pos.0.x, pos.0.y, pos.0.z));
        let air = BlockStateId::AIR;
        let mut changes: Vec<(BlockPos, BlockStateId)> = Vec::with_capacity(ordered.len());
        for (pos, expected) in ordered {
            let Some(change) = self.write_block_state_if(&pos, air, |state| state == expected)
            else {
                // No callbacks have run. Leave any intervening placement alone.
                for (pos, change) in changes {
                    self.write_block_state_if(&pos, change, |state| state == air);
                }
                return false;
            };
            changes.push((pos, change));
        }
        // A shape update can run plugins that place a new block entity in a cleared cell.
        let flags = BlockFlags::NOTIFY_LISTENERS;
        for (pos, change) in changes {
            self.on_block_state_set(
                &pos,
                change,
                air,
                flags | BlockFlags::UPDATE_KNOWN_SHAPE,
                false,
            );
        }
        for &(pos, previous) in cells {
            if previous != air && self.get_block_state_id_if_loaded(&pos) == Some(air) {
                self.update_neighbors_at(&pos, Block::from_state_id(previous), None);
            }
        }
        true
    }

    /// Runs the placed callbacks for a block and its fluid, like vanilla `BlockState.onPlace`.
    fn on_block_placed_checked(
        self: &Arc<Self>,
        position: &BlockPos,
        new_block: &Block,
        block_state_id: BlockStateId,
        replaced_block_state_id: BlockStateId,
        moved: bool,
    ) -> bool {
        let block_cb_ran = self.block_registry.on_placed_checked(
            self,
            new_block,
            block_state_id,
            position,
            replaced_block_state_id,
            moved,
        );
        let new_fluid = if block_cb_ran {
            self.get_fluid(position)
        } else {
            Fluid::of_block_state(block_state_id)
        };
        let fluid_cb_ran = self.block_registry.on_placed_fluid(
            self,
            new_fluid,
            block_state_id,
            position,
            replaced_block_state_id,
            moved,
        );
        block_cb_ran || fluid_cb_ran
    }

    pub fn break_block(
        self: &Arc<Self>,
        position: &BlockPos,
        cause: Option<&Arc<Player>>,
        flags: BlockFlags,
    ) -> Option<BlockStateId> {
        self.break_block_inner(
            position,
            cause,
            flags,
            None,
            None,
            BlockBreakAction::Indirect,
        )
    }

    /// Breaks a block on behalf of a non-player only if it still matches the
    /// expected state after the break event. Loot requires a successful write.
    pub(crate) fn break_block_if_state(
        self: &Arc<Self>,
        position: &BlockPos,
        expected: BlockStateId,
        flags: BlockFlags,
        breaker: Option<&dyn EntityBase>,
    ) -> Option<BlockStateId> {
        if !self.is_in_build_limit(*position) {
            return None;
        }
        self.break_block_inner(
            position,
            None,
            flags,
            Some(expected),
            breaker,
            BlockBreakAction::Indirect,
        )
    }

    /// Direct player mining, excluding secondary breaks such as the other half of a door.
    pub(crate) fn mine_block(
        self: &Arc<Self>,
        position: &BlockPos,
        player: &Arc<Player>,
        flags: BlockFlags,
        tool: &ItemStack,
    ) -> Option<BlockStateId> {
        let broken = self.break_block_inner(
            position,
            Some(player),
            flags,
            None,
            None,
            BlockBreakAction::Mining,
        )?;
        if let Some(observe) = crate::block::registry::player_block_mining_committed_hook() {
            observe(self, player, *position, broken, tool);
        }
        Some(broken)
    }

    pub(crate) fn remove_infested_block(
        self: &Arc<Self>,
        position: &BlockPos,
        expected: BlockStateId,
        flags: BlockFlags,
    ) -> Option<(BlockStateId, BlockStateId)> {
        let replacement = Fluid::fluid_state_of(expected).1.block_state_id;
        let previous =
            self.set_block_state_if(position, replacement, flags, |id| id == expected)?;
        Some((previous, replacement))
    }

    /// Settle a trusted ability's completed dig using its own resolved stack, without
    /// substituting the player's hand. The caller owns range, time and tool wear.
    pub fn mine_player_block_with_tool(
        self: &Arc<Self>,
        position: &BlockPos,
        player: &Arc<Player>,
        expected: BlockStateId,
        tool: &ItemStack,
    ) -> Option<BlockStateId> {
        if tool.is_empty()
            || !Arc::ptr_eq(self, &player.world())
            || !self.is_in_build_limit(*position)
            || !self
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_block(position.0.x, position.0.z)
            || self.get_block_state_id_if_loaded(position) != Some(expected)
        {
            return None;
        }
        let state = expected.to_state();
        let block = Block::from_state_id(expected);
        let mode = player.gamemode.load();
        let server = self.server.upgrade();
        if state.is_air()
            || block.hardness < 0.0
            || player.cannot_mine_block_with_tool(server.as_deref(), block, mode, tool)
        {
            return None;
        }
        let mut flags = BlockFlags::NOTIFY_ALL;
        if mode == pumpkin_util::GameMode::Creative
            || (state.tool_required() && !tool.is_correct_for_drops(block))
        {
            flags.insert(BlockFlags::SKIP_DROPS);
        }
        let broken = self.break_block_inner(
            position,
            Some(player),
            flags,
            Some(expected),
            None,
            BlockBreakAction::Ability(tool),
        )?;
        if let Some(server) = &server {
            server
                .block_registry
                .broken(self, block, player, position, server, state);
        }
        if mode != pumpkin_util::GameMode::Creative {
            player.record_survival_mine(block, tool, !flags.contains(BlockFlags::SKIP_DROPS));
        }
        if let Some(observe) = crate::block::registry::player_block_mining_committed_hook() {
            observe(self, player, *position, broken, tool);
        }
        Some(broken)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "keep mutation fence, callbacks, drops and block transition ordered"
    )]
    fn break_block_inner(
        self: &Arc<Self>,
        position: &BlockPos,
        cause: Option<&Arc<Player>>,
        flags: BlockFlags,
        expected: Option<BlockStateId>,
        // A non-player entity breaking the block, seen by loot as `this`.
        breaker: Option<&dyn EntityBase>,
        action: BlockBreakAction<'_>,
    ) -> Option<BlockStateId> {
        let mining = !matches!(action, BlockBreakAction::Indirect);
        let tool_override = match action {
            BlockBreakAction::Ability(tool) => Some(tool),
            _ => None,
        };
        let mut mutation = self.block_mutation();
        if let Some(player) = cause
            && self.is_in_spawn_protection(player, position)
        {
            player.send_system_message(&TextComponent::translate_cross(
                pumpkin_data::translation::java::BUILD_SPAWN_PROTECTION,
                pumpkin_data::translation::java::BUILD_SPAWN_PROTECTION,
                [TextComponent::text(player.gameprofile.name.clone())],
            ));
            return None;
        }

        let (broken_block, broken_block_state) = self.get_block_and_state(position);
        if broken_block_state.is_air() || expected.is_some_and(|id| id != broken_block_state.id) {
            return None;
        }

        let hook = (!broken_block_state.id.is_vanilla())
            .then(|| PLAYER_BREAK_HOOK.get())
            .flatten()
            .filter(|(filter, _)| filter(broken_block_state.id))
            .map(|(_, hook)| *hook);
        // Existing custom break callbacks are handheld: they cannot consume another
        // source's exact stack. Do not invoke one with the player's incidental held item.
        if tool_override.is_some() && (hook.is_some() || is_protected_cell(broken_block_state.id)) {
            return None;
        }
        if let Some(player) = cause {
            let globally_allowed = crate::block::registry::global_player_block_allowed(
                self,
                player,
                *position,
                broken_block_state.id,
                false,
            );
            if !globally_allowed
                || !crate::block::registry::content_player_block_allowed(
                    self,
                    player,
                    *position,
                    broken_block_state.id,
                    false,
                )
            {
                drop(mutation);
                if globally_allowed && let Some(hook) = hook {
                    hook(&PlayerBreakRequest {
                        world: self,
                        player,
                        position: *position,
                        state: broken_block_state.id,
                        allowed: false,
                        drop: false,
                    });
                }
                crate::block::registry::resync_denied_block_action(
                    self,
                    player,
                    *position,
                    pumpkin_util::Hand::Right,
                );
                return None;
            }
        }

        let heart = if broken_block == &Block::CREAKING_HEART {
            match self.get_block_entity_if_chunk_loaded(position) {
                BlockEntityLookup::Loaded(heart) => heart,
                BlockEntityLookup::Unloaded => return None,
            }
        } else {
            None
        };
        let experience = cause
            .filter(|_| broken_block == &Block::CREAKING_HEART)
            .map_or(0, |player| {
                crate::block::blocks::creaking_heart::CreakingHeartBlock::break_experience(
                    self,
                    broken_block_state.id,
                    player,
                )
            });
        let mut flags = flags;
        if flags.contains(BlockFlags::SKIP_DROPS)
            && cause.is_some_and(|p| p.gamemode.load() == pumpkin_util::GameMode::Creative)
            && self
                .get_block_entity(position)
                .is_some_and(|entity| entity.drops_for_creative_player())
        {
            flags.remove(BlockFlags::SKIP_DROPS);
        }

        let mut event = BlockBreakEvent::new(
            self.clone(),
            cause.cloned(),
            broken_block,
            *position,
            experience,
            !flags.contains(BlockFlags::SKIP_DROPS),
        );
        if let Some(server) = self.server.upgrade() {
            event = server.plugin_manager.fire_blocking(&server, event);
        }
        if event.cancelled {
            return None;
        }

        if let (Some(player), Some(hook)) = (cause, hook) {
            // A journaled custom decision takes the world checkpoint gate.
            let (_, fluid) = self.get_fluid_and_fluid_state(position);
            drop(mutation);
            match hook(&PlayerBreakRequest {
                world: self,
                player,
                position: *position,
                state: broken_block_state.id,
                allowed: true,
                drop: event.drop,
            }) {
                PlayerBreakOutcome::Broken => {
                    self.broadcast_destroy_block_particles(
                        position,
                        broken_block_state.id,
                        fluid.block_state_id,
                        cause,
                    );
                    return Some(broken_block_state.id);
                }
                PlayerBreakOutcome::Denied => {
                    crate::block::registry::resync_denied_block_action(
                        self,
                        player,
                        *position,
                        pumpkin_util::Hand::Right,
                    );
                    return None;
                }
                PlayerBreakOutcome::Pass => {
                    mutation = self.block_mutation();
                    if self.get_block_state_id_if_loaded(position) != Some(broken_block_state.id) {
                        return None;
                    }
                }
            }
        }

        if is_protected_cell(broken_block_state.id) {
            // A guarded transition takes the exclusive checkpoint, never
            // enter the mod while holding the ordinary mutation read gate.
            drop(mutation);
            let (_, fluid) = self.get_fluid_and_fluid_state(position);
            let handled =
                dispatch_protected_break(self, *position, broken_block_state.id, cause, event.drop);
            if handled {
                self.broadcast_destroy_block_particles(
                    position,
                    broken_block_state.id,
                    fluid.block_state_id,
                    cause,
                );
            }
            return handled.then_some(broken_block_state.id);
        }

        if cause.is_none() && has_non_player_break_hook(broken_block_state.id) {
            let (_, fluid) = self.get_fluid_and_fluid_state(position);
            drop(mutation);
            match dispatch_non_player_break(&NonPlayerBreakRequest {
                world: self,
                position: *position,
                state: broken_block_state.id,
                drop_items: event.drop,
                explosion: false,
                loot: loot::LootContextParameters {
                    world: Some(self),
                    killed_by_player: Some(false),
                    ..Default::default()
                },
            }) {
                NonPlayerBreakOutcome::Broken => {
                    self.broadcast_destroy_block_particles(
                        position,
                        broken_block_state.id,
                        fluid.block_state_id,
                        None,
                    );
                    return Some(broken_block_state.id);
                }
                NonPlayerBreakOutcome::Denied => return None,
                NonPlayerBreakOutcome::Pass => {
                    mutation = self.block_mutation();
                    if self.get_block_state_id_if_loaded(position) != Some(broken_block_state.id) {
                        return None;
                    }
                }
            }
        }

        if event.drop {
            flags.remove(BlockFlags::SKIP_DROPS);
        } else {
            flags.insert(BlockFlags::SKIP_DROPS);
        }

        let loot_preimage = if !flags.contains(BlockFlags::SKIP_DROPS)
            && cause.is_none_or(|player| player.gamemode.load() != pumpkin_util::GameMode::Creative)
        {
            crate::block::BlockLootPreimage::capture(self, position, broken_block_state.id)
        } else {
            None
        };
        let broken_block_state =
            crate::block::blocks::decorated_pot::DecoratedPotBlock::player_will_destroy(
                self,
                position,
                broken_block,
                broken_block_state,
                cause,
            );
        if let (Some(player), Some(server)) = (cause, self.server.upgrade()) {
            server.block_registry.player_will_destroy(
                self,
                broken_block,
                position,
                broken_block_state,
                player,
            );
        }
        if let Some(player) = cause.filter(|_| mining) {
            self.emit_game_event_with_context(
                pumpkin_data::game_event::GameEvent::BlockDestroy.name(),
                position.to_centered_f64(),
                &game_event::GameEventContext::new(Some(player.as_ref()), Some(broken_block_state)),
            );
            // A listener may have replaced the block or moved the player.
            if self.get_block_state_id(position) != broken_block_state.id
                || !Arc::ptr_eq(&player.world(), self)
            {
                return None;
            }
        }

        let releases_silverfish = broken_block.id.host_by_infested().is_some()
            && !flags.contains(BlockFlags::SKIP_DROPS)
            && cause.is_none_or(|player| !player.is_creative());
        let tool = tool_override
            .cloned()
            .or_else(|| cause.map(|player| player.inventory().held_item()));
        let mining_hook = tool
            .as_ref()
            .and_then(crate::block::player_mined_loot_hook)
            .filter(|_| {
                !flags.contains(BlockFlags::SKIP_DROPS)
                    && cause.is_some_and(|player| {
                        player.gamemode.load() != pumpkin_util::GameMode::Creative
                    })
            });
        let params = crate::world::loot::LootContextParameters {
            world: Some(self),
            tool: tool.clone().filter(|item| !item.is_empty()),
            block_state: Some(broken_block_state),
            position: Some(position.to_f64()),
            killed_by_player: Some(cause.is_some()),
            this_entity: cause
                .filter(|_| mining || mining_hook.is_some())
                .map(|player| player.as_ref() as &dyn EntityBase)
                .or(breaker),
            ..Default::default()
        };
        let block_entity = cause
            .filter(|player| player.gamemode.load() != pumpkin_util::GameMode::Creative)
            .filter(|_| broken_block.block_entity_type != u16::MAX)
            .and_then(|player| {
                self.get_block_entity(position)
                    .map(|entity| (player, entity))
            });
        let (mined_loot, other_preimage) = if mining_hook.is_some() {
            (
                Some(crate::block::collect_loot_with_preimage(
                    self,
                    broken_block,
                    position,
                    &params,
                    loot_preimage,
                )),
                None,
            )
        } else {
            (None, loot_preimage)
        };
        // Vanilla `Level.destroyBlock` rolls an entity's drops while the block still stands.
        let (breaker_loot, other_preimage) =
            if breaker.is_some() && mined_loot.is_none() && !flags.contains(BlockFlags::SKIP_DROPS)
            {
                (
                    Some(crate::block::collect_loot_with_preimage(
                        self,
                        broken_block,
                        position,
                        &params,
                        other_preimage,
                    )),
                    None,
                )
            } else {
                (None, other_preimage)
            };

        let removed = if broken_block == &Block::CREAKING_HEART {
            Some(self.remove_creaking_heart(position, broken_block_state.id, flags, heart.as_ref(), |entity| {
                if let Some(player) = cause {
                    crate::block::blocks::creaking_heart::CreakingHeartBlock::player_will_destroy(
                        self, position, entity, player, event.exp,
                    );
                }
            })?)
        } else {
            None
        };
        let committed = if let Some(expected) = expected
            .or_else(|| mining_hook.map(|_| broken_block_state.id))
            .filter(|_| removed.is_none())
        {
            let replacement = Fluid::fluid_state_of(expected).1.block_state_id;
            let previous = self.write_block_state_if(position, replacement, |id| id == expected)?;
            Some((previous, replacement))
        } else {
            None
        };

        if let Some(drops) = breaker_loot {
            for stack in drops {
                self.drop_stack(position, stack);
            }
            crate::block::drop_block_experience(self, broken_block, position, None);
        } else if mined_loot.is_none() && !flags.contains(BlockFlags::SKIP_DROPS) {
            crate::block::drop_loot_with_preimage(
                self,
                broken_block,
                position,
                true,
                &params,
                other_preimage,
                cause.map(AsRef::as_ref),
            );
        }

        let (broken_state_id, new_state_id) = match (removed, committed) {
            (Some(pair), _) => pair,
            (None, Some((previous, replacement))) => (
                self.on_block_state_set(position, previous, replacement, flags, false),
                replacement,
            ),
            (None, None) => {
                // Level.destroyBlock: the fluid's legacy block, air when empty.
                let replacement = Fluid::fluid_state_of(self.get_block_state_id(position))
                    .1
                    .block_state_id;
                (
                    self.set_block_state(position, replacement, flags),
                    replacement,
                )
            }
        };
        if let (Some(hook), Some(mut drops), Some(player), Some(tool)) =
            (mining_hook, mined_loot, cause, tool.as_ref())
        {
            drop(mutation);
            if !drops.is_empty() {
                hook(self, player, *position, broken_state_id, tool, &mut drops);
                let drops = crate::entity::player::mining_overflow::capture(player, tool, drops);
                for stack in drops {
                    self.drop_stack(position, stack);
                }
            }
            crate::block::drop_block_experience(self, broken_block, position, Some(tool));
        }
        if let Some((player, entity)) = block_entity
            && let Some(tool) = tool.as_ref()
        {
            entity.on_player_destroyed(self, broken_state_id, player, tool);
        }
        if releases_silverfish {
            crate::block::blocks::infested::InfestedBlock::spawn_after_break(
                self,
                position,
                tool.as_ref().unwrap_or(ItemStack::EMPTY),
            );
        }
        if tool_override.is_some() {
            // A distant ability has no client-predicted hand break, including for its owner.
            self.publish_displaced_block(position, broken_state_id, new_state_id);
        } else {
            self.broadcast_destroy_block_particles(position, broken_state_id, new_state_id, cause);
        }
        if broken_state_id != new_state_id {
            crate::entity::mob::piglin_ai::PiglinAi::on_guarded_block_broken(
                self,
                Block::from_state_id(broken_state_id),
                cause,
            );
        }

        Some(broken_state_id)
    }

    /// Publish the normal server-side break feedback for an already committed
    /// machine replacement. Does not mutate a cell or create more loot.
    pub fn publish_displaced_block(
        &self,
        position: &BlockPos,
        before: BlockStateId,
        after: BlockStateId,
    ) {
        // No player predicts machine destruction. Stock Java needs event 2001
        // for the baked block sound as well as its particles.
        self.broadcast_block_break_feedback(
            position,
            before,
            after,
            None,
            WorldEvent::ParticlesAndSoundDestroyBlock,
        );
        self.emit_game_event(
            pumpkin_data::game_event::GameEvent::BlockDestroy.name(),
            position.to_centered_f64(),
        );
    }

    fn broadcast_destroy_block_particles(
        &self,
        position: &BlockPos,
        broken_state_id: BlockStateId,
        new_state_id: BlockStateId,
        cause: Option<&Arc<Player>>,
    ) {
        self.broadcast_block_break_feedback(
            position,
            broken_state_id,
            new_state_id,
            cause,
            Self::destroy_particles_event(Block::from_state_id(broken_state_id)),
        );
    }

    /// Vanilla `Block.spawnDestroyParticles`: a straw bed breaks silently.
    fn destroy_particles_event(block: &Block) -> WorldEvent {
        if block == &Block::STRAW_BED {
            WorldEvent::ParticlesDestroyBlock
        } else {
            WorldEvent::ParticlesAndSoundDestroyBlock
        }
    }

    fn broadcast_block_break_feedback(
        &self,
        position: &BlockPos,
        broken_state_id: BlockStateId,
        new_state_id: BlockStateId,
        cause: Option<&Arc<Player>>,
        native_event: WorldEvent,
    ) {
        let broken_block = Block::from_state_id(broken_state_id);
        if !broken_block.is_air()
            && broken_state_id != new_state_id
            && broken_block != &Block::FIRE
            && broken_block != &Block::SOUL_FIRE
        {
            let java_event = broken_state_id
                .to_state()
                .custom_sound_profile()
                .and_then(|profile| profile.break_sound.map(|sound| (profile, sound)))
                .map_or(native_event, |(profile, break_sound)| {
                    let center = position.to_centered_f64();
                    let volume = profile.volume.midpoint(1.0);
                    let pitch = profile.pitch * 0.8;
                    if let Some(player) = cause {
                        self.play_sound_raw_expect(
                            player,
                            break_sound as u16,
                            SoundCategory::Blocks,
                            &center,
                            volume,
                            pitch,
                        );
                    } else {
                        self.play_sound_fine(
                            break_sound,
                            SoundCategory::Blocks,
                            &center,
                            volume,
                            pitch,
                        );
                    }
                    // The exact custom sound was already sent above.
                    WorldEvent::ParticlesDestroyBlock
                });
            let je_packet = CWorldEvent::new(
                java_event as i32,
                *position,
                broken_state_id.vanilla_view().as_u16().into(),
                false,
            );
            let be_packet = CLevelEvent {
                event_id: VarInt(LevelEvent::ParticlesDestroyBlock as i32),
                position: position.to_centered_f64().to_f32_lossy(),
                data: VarInt(BlockState::to_be_network_id(broken_state_id) as i32),
            };
            // Vanilla `ServerLevel.levelEvent`: broadcast within 64.0 blocks (3D Euclidean radius).
            let center = position.to_centered_f64();
            let exclude = cause.map(|player| player.get_entity().entity_uuid);
            if let Some(player) = cause {
                // Java predicts its own break effect; Bedrock needs the server event.
                if let ClientPlatform::Bedrock(client) = player.client.as_ref() {
                    client.try_enqueue_client_packet(&be_packet);
                }
            }
            let players = self.players.load();
            let mut java_recipients = Vec::new();
            for player in players.iter() {
                if exclude == Some(player.get_entity().entity_uuid)
                    || player.position().squared_distance_to_vec(&center) >= LEVEL_EVENT_RADIUS_SQ
                {
                    continue;
                }
                match player.client.as_ref() {
                    ClientPlatform::Java(client) => java_recipients.push(client),
                    ClientPlatform::Bedrock(client) => {
                        client.try_enqueue_client_packet(&be_packet);
                    }
                    ClientPlatform::SimulatedPlayer(_) => {}
                }
            }
            if !java_recipients.is_empty() {
                Self::broadcast_java_clients(&je_packet, java_recipients.into_iter());
            }
        }
    }

    #[must_use]
    pub fn get_block_drops(
        self: &Arc<Self>,
        position: &BlockPos,
        tool: Option<ItemStack>,
        entity: Option<&dyn EntityBase>,
    ) -> Vec<ItemStack> {
        let (block, state) = self.get_block_and_state(position);
        if state.is_air() {
            return Vec::new();
        }
        if state.tool_required()
            && !tool
                .as_ref()
                .is_some_and(|stack| stack.is_correct_for_drops(block))
        {
            return Vec::new();
        }
        let Some(loot_table) = block.loot_table.and_then(|key| self.get_loot_table(key)) else {
            return Vec::new();
        };
        let seed: i64 = rand::random();
        let params = crate::world::loot::LootContextParameters {
            world: Some(self),
            tool: Some(tool.unwrap_or_else(|| ItemStack::EMPTY.clone())),
            block_state: Some(state),
            position: Some(position.to_f64()),
            this_entity: entity,
            ..Default::default()
        };
        let mut items = crate::world::loot::generate_loot_from_handle(&loot_table, seed, &params);
        if !items.is_empty()
            && let Some(block_entity) = self.get_block_entity(position)
        {
            for stack in &mut items {
                if Block::from_item_id(stack.item.id) == Some(block) {
                    block_entity.collect_item_components(stack);
                }
            }
        }
        items
    }

    /// None leaves the ordinary natural-break path responsible for removal.
    fn scoped_natural_break(
        self: &Arc<Self>,
        position: &BlockPos,
        state: BlockStateId,
        tool: Option<&ItemStack>,
        drop_items: bool,
        trigger_effect: bool,
    ) -> Option<bool> {
        let (_, fluid) = self.get_fluid_and_fluid_state(position);
        match dispatch_non_player_break(&NonPlayerBreakRequest {
            world: self,
            position: *position,
            state,
            drop_items,
            explosion: false,
            loot: loot::LootContextParameters {
                world: Some(self),
                tool: tool.cloned().filter(|item| !item.is_empty()),
                ..Default::default()
            },
        }) {
            NonPlayerBreakOutcome::Broken => {
                if trigger_effect {
                    self.broadcast_destroy_block_particles(
                        position,
                        state,
                        fluid.block_state_id,
                        None,
                    );
                }
                Some(true)
            }
            NonPlayerBreakOutcome::Denied => Some(false),
            NonPlayerBreakOutcome::Pass => {
                (self.get_block_state_id_if_loaded(position) != Some(state)).then_some(false)
            }
        }
    }

    pub fn break_block_naturally(
        self: &Arc<Self>,
        position: &BlockPos,
        tool: Option<ItemStack>,
        trigger_effect: bool,
        mut flags: BlockFlags,
    ) -> bool {
        let (broken_block, broken_block_state) = self.get_block_and_state(position);
        if broken_block_state.is_air() {
            return false;
        }

        if is_protected_cell(broken_block_state.id) {
            return dispatch_protected_break(
                self,
                *position,
                broken_block_state.id,
                None,
                !flags.contains(BlockFlags::SKIP_DROPS),
            );
        }

        let can_harvest = !broken_block_state.tool_required()
            || tool
                .as_ref()
                .is_none_or(|stack| stack.is_correct_for_drops(broken_block));

        if has_non_player_break_hook(broken_block_state.id)
            && let Some(result) = self.scoped_natural_break(
                position,
                broken_block_state.id,
                tool.as_ref(),
                !flags.contains(BlockFlags::SKIP_DROPS) && can_harvest,
                trigger_effect,
            )
        {
            return result;
        }

        let tool = tool.unwrap_or_else(|| ItemStack::EMPTY.clone());
        let drops = !flags.contains(BlockFlags::SKIP_DROPS) && can_harvest;
        if drops {
            let params = crate::world::loot::LootContextParameters {
                world: Some(self),
                tool: (!tool.is_empty()).then(|| tool.clone()),
                block_state: Some(broken_block_state),
                position: Some(position.to_f64()),
                ..Default::default()
            };
            crate::block::drop_loot(self, broken_block, position, true, &params);
        }

        flags.insert(BlockFlags::SKIP_DROPS);
        let (_, fluid) = self.get_fluid_and_fluid_state(position);
        let new_state_id = fluid.block_state_id;

        let broken_state_id = self.set_block_state(position, new_state_id, flags);
        if drops && broken_block.id.host_by_infested().is_some() {
            crate::block::blocks::infested::InfestedBlock::spawn_after_break(self, position, &tool);
        }
        let broken_block = Block::from_state_id(broken_state_id);
        if trigger_effect
            && !broken_block.is_air()
            && broken_state_id != new_state_id
            && broken_block != &Block::FIRE
            && broken_block != &Block::SOUL_FIRE
        {
            let event = if let Some(profile) = broken_state_id.to_state().custom_sound_profile()
                && let Some(break_sound) = profile.break_sound
            {
                self.play_sound_fine(
                    break_sound,
                    SoundCategory::Blocks,
                    &position.to_centered_f64(),
                    profile.volume.midpoint(1.0),
                    profile.pitch * 0.8,
                );
                WorldEvent::ParticlesDestroyBlock
            } else {
                Self::destroy_particles_event(broken_block)
            };
            let je_packet = CWorldEvent::new(
                event as i32,
                *position,
                broken_state_id.vanilla_view().as_u16().into(),
                false,
            );
            let be_packet = CLevelEvent {
                event_id: VarInt(LevelEvent::ParticlesDestroyBlock as i32),
                position: position.to_centered_f64().to_f32_lossy(),
                data: VarInt(BlockState::to_be_network_id(broken_state_id) as i32),
            };
            // Vanilla `ServerLevel.levelEvent`: broadcast within 64.0 blocks (3D Euclidean radius).
            let center = position.to_centered_f64();
            let players = self.players.load();
            let mut java_recipients = Vec::new();
            for player in players.iter() {
                if player.position().squared_distance_to_vec(&center) >= LEVEL_EVENT_RADIUS_SQ {
                    continue;
                }
                match player.client.as_ref() {
                    ClientPlatform::Java(client) => java_recipients.push(client),
                    ClientPlatform::Bedrock(client) => {
                        client.try_enqueue_client_packet(&be_packet);
                    }
                    ClientPlatform::SimulatedPlayer(_) => {}
                }
            }
            if !java_recipients.is_empty() {
                Self::broadcast_java_clients(&je_packet, java_recipients.into_iter());
            }
        }

        broken_state_id != new_state_id || !broken_block.is_air()
    }

    #[must_use]
    pub const fn environment_attributes(&self) -> EnvironmentAttributes<'_> {
        EnvironmentAttributes::new(self)
    }

    #[must_use]
    pub fn get_sky_darken(&self) -> i32 {
        let sky_light_level = self.environment_attributes().get_dimension_value_f32(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplaySkyLightLevel,
        );
        (15.0 - sky_light_level).clamp(0.0, 15.0) as i32
    }

    #[must_use]
    pub fn is_bright_outside(&self) -> bool {
        !self.dimension.has_fixed_time && self.get_sky_darken() < 4
    }

    #[must_use]
    pub fn is_dark_outside(&self) -> bool {
        !self.dimension.has_fixed_time && !self.is_bright_outside()
    }

    /// Checks if daylight burns undead monsters (`EnvironmentAttributes.MONSTERS_BURN`).
    #[must_use]
    pub fn monsters_burn(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayMonstersBurn,
            pos,
        )
    }

    /// Checks if water evaporates here (`EnvironmentAttributes.WATER_EVAPORATES`).
    #[must_use]
    pub fn water_evaporates(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayWaterEvaporates,
            pos,
        )
    }

    /// Checks if bees should stay inside beehives/nests (`EnvironmentAttributes.BEES_STAY_IN_HIVE`).
    #[must_use]
    pub fn bees_stay_in_hive(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayBeesStayInHive,
            pos,
        )
    }

    /// Checks if a creaking heart is active (`EnvironmentAttributes.CREAKING_ACTIVE`).
    #[must_use]
    pub fn creaking_active(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayCreakingActive,
            pos,
        )
    }

    /// Checks if an eyeblossom flower should be open (`EnvironmentAttributes.EYEBLOSSOM_OPEN`).
    #[must_use]
    pub fn eyeblossom_open(&self, pos: &BlockPos) -> Option<bool> {
        self.environment_attributes().get_value_tri_state(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayEyeblossomOpen,
            pos,
        )
    }

    #[must_use]
    pub fn get_effective_sky_brightness(&self, pos: &BlockPos) -> i32 {
        self.effective_sky_brightness_from(self.get_sky_light_level(pos))
    }

    fn effective_sky_brightness_from(&self, sky_light: u8) -> i32 {
        i32::from(sky_light) - self.get_sky_darken()
    }

    #[must_use]
    pub fn get_sun_angle(&self, pos: &BlockPos) -> f32 {
        let sun_angle_deg = self.environment_attributes().get_value_f32(
            pumpkin_data::environment_attribute::EnvironmentAttribute::VisualSunAngle,
            pos,
        );
        sun_angle_deg * (std::f32::consts::PI / 180.0)
    }

    #[must_use]
    pub fn get_moon_phase(&self) -> MoonPhase {
        self.environment_attributes()
            .get_dimension_value_moon_phase()
    }

    #[must_use]
    pub fn get_moon_brightness(&self, pos: &BlockPos) -> f32 {
        let moon_phase = self.environment_attributes().get_value_moon_phase(pos);
        MOON_BRIGHTNESS_PER_PHASE[usize::from(moon_phase.index())]
    }

    #[must_use]
    pub fn can_pillager_patrol_spawn(&self, pos: &BlockPos) -> bool {
        self.environment_attributes().get_value_bool(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplayCanPillagerPatrolSpawn,
            pos,
        )
    }

    #[must_use]
    pub fn surface_slime_spawn_chance(&self, pos: &BlockPos) -> f32 {
        self.environment_attributes().get_value_f32(
            pumpkin_data::environment_attribute::EnvironmentAttribute::GameplaySurfaceSlimeSpawnChance,
            pos,
        )
    }

    #[must_use]
    pub fn villager_activity(&self, pos: &BlockPos, baby: bool) -> Activity {
        self.environment_attributes().get_value_activity(baby, pos)
    }

    pub fn get_raw_brightness(&self, pos: &BlockPos, sky_darken: u8) -> u8 {
        let (sky_light, block_light) = self.get_sky_and_block_light_level(pos);
        sky_light
            .saturating_sub(sky_darken)
            .max(block_light.unwrap_or(0))
    }

    pub fn get_max_local_raw_brightness(&self, pos: &BlockPos) -> u8 {
        self.get_raw_brightness(pos, self.get_sky_darken() as u8)
    }

    /// local brightness through the dimension curve.
    #[must_use]
    pub fn get_light_level_dependent_magic_value(&self, pos: &BlockPos) -> f32 {
        let (sky_light, block_light) = self.get_sky_and_block_light_level(pos);
        let darkened_sky = sky_light.saturating_sub(self.get_sky_darken() as u8);
        brightness::light_level_curve(
            darkened_sky.max(block_light.unwrap_or(0)),
            self.dimension.ambient_light,
        )
    }

    #[must_use]
    pub fn get_pathfinding_cost_from_light_levels(&self, pos: &BlockPos) -> f32 {
        self.get_light_level_dependent_magic_value(pos) - 0.5
    }

    /// [`Self::get_light_level_dependent_magic_value`] for a sky light the caller already read.
    #[must_use]
    pub fn light_level_dependent_magic_value_with_sky(&self, pos: &BlockPos, sky_light: u8) -> f32 {
        let sky_light = sky_light.saturating_sub(self.get_sky_darken() as u8);
        let block_light = self.get_block_light_level(pos).unwrap_or(0);
        brightness::light_level_curve(sky_light.max(block_light), self.dimension.ambient_light)
    }

    pub fn get_sky_and_block_light_level(&self, position: &BlockPos) -> (u8, Option<u8>) {
        self.level
            .light_engine
            .flush_all_light_if_pending(&self.level);
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.with_cached_chunk(&chunk_coordinate, |chunk| {
            let section_index = (relative.y - chunk.section.min_y) as usize / 16;
            let rel_y = (relative.y - chunk.section.min_y) as usize % 16;
            let rx = relative.x as usize;
            let rz = relative.z as usize;
            let light_engine = chunk
                .light_engine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let sky = if section_index >= light_engine.sky_light.len() {
                15
            } else {
                light_engine.sky_light[section_index].get(rx, rel_y, rz)
            };
            let block = light_engine
                .block_light
                .get(section_index)
                .map(|section| section.get(rx, rel_y, rz));
            (sky, block)
        })
        .unwrap_or((0, None))
    }

    pub fn get_block_light_level(&self, position: &BlockPos) -> Option<u8> {
        self.level.light_engine.flush_block_if_pending(&self.level);
        let (chunk_pos, relative) = position.chunk_and_chunk_relative_position();
        self.with_cached_chunk(&chunk_pos, |chunk| {
            let section_idx = (relative.y - chunk.section.min_y) as usize / 16;
            let light_engine = chunk.light_engine.lock().ok()?;
            Some(light_engine.block_light.get(section_idx)?.get(
                relative.x as usize,
                (relative.y - chunk.section.min_y) as usize % 16,
                relative.z as usize,
            ))
        })?
    }

    pub fn get_sky_light_level(&self, position: &BlockPos) -> u8 {
        self.level.light_engine.flush_sky_if_pending(&self.level);
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.with_cached_chunk(&chunk_coordinate, |chunk| {
            let section_index = (relative.y - chunk.section.min_y) as usize / 16;
            let light_engine = chunk
                .light_engine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if section_index >= light_engine.sky_light.len() {
                return 15;
            }
            light_engine.sky_light[section_index].get(
                relative.x as usize,
                (relative.y - chunk.section.min_y) as usize % 16,
                relative.z as usize,
            )
        })
        .unwrap_or(0)
    }

    #[must_use]
    pub fn can_see_sky(&self, position: &BlockPos) -> bool {
        self.is_within_build_height(position)
            && self.get_sky_light_level(position) >= MAX_LIGHT_LEVEL
    }

    /// [`Self::can_see_sky`] for a sky light the caller already read.
    #[must_use]
    pub const fn can_see_sky_with_light(&self, position: &BlockPos, sky_light: u8) -> bool {
        self.is_within_build_height(position) && sky_light >= MAX_LIGHT_LEVEL
    }

    const fn is_within_build_height(&self, position: &BlockPos) -> bool {
        position.0.y >= self.dimension.min_y
            && position.0.y < self.dimension.min_y + self.dimension.height
    }

    pub fn set_block_light_level(&self, position: &BlockPos, light_level: u8) {
        let _ = self
            .level
            .light_engine
            .set_block_light_level(&self.level, position, light_level);
    }

    pub fn set_sky_light_level(&self, position: &BlockPos, light_level: u8) {
        let _ = self
            .level
            .light_engine
            .set_sky_light_level(&self.level, position, light_level);
    }

    pub fn get_biome(&self, position: &BlockPos) -> &'static Biome {
        self.level.try_get_biome(position).unwrap_or(&Biome::PLAINS)
    }

    /// Read the seeded block-position biome without loading chunks or using a fallback.
    #[must_use]
    pub fn get_biome_if_loaded(&self, position: &BlockPos) -> Option<&'static Biome> {
        if !self.is_in_build_limit(*position) {
            return None;
        }
        self.level.get_biome_if_loaded(position)
    }

    pub fn schedule_block_tick(
        &self,
        block: &Block,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        self.schedule_block_tick_with_delay(block, block_pos, i32::from(delay), priority);
    }

    pub fn schedule_block_tick_with_delay(
        &self,
        block: &Block,
        block_pos: BlockPos,
        delay: i32,
        priority: TickPriority,
    ) -> bool {
        let tick_order = order::next_entity_order().unwrap_or_else(|| self.level.next_tick_order());
        let scheduled_tick = pumpkin_world::tick::ScheduledTick {
            delay,
            position: block_pos,
            priority,
            // The tick list stores the registry entry, not the caller's borrow.
            value: Block::from_id(block.id),
        };
        let chunk_pos = block_pos.chunk_position();
        if let Some(was_empty) = self.with_cached_chunk(&chunk_pos, |chunk| {
            let was_empty = chunk
                .block_ticks
                .schedule_tick_returning_was_empty(&scheduled_tick, tick_order);
            if !chunk.is_dirty() {
                chunk.mark_dirty(true);
            }
            was_empty
        }) {
            if was_empty && !self.level.chunks_with_scheduled_ticks.contains(&chunk_pos) {
                self.level.chunks_with_scheduled_ticks.insert(chunk_pos);
            }
            return true;
        }
        false
    }

    pub fn schedule_fluid_tick(
        &self,
        fluid: &'static Fluid,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        let tick_order = order::next_entity_order().unwrap_or_else(|| self.level.next_tick_order());
        let scheduled_tick = pumpkin_world::tick::ScheduledTick {
            delay: i32::from(delay),
            position: block_pos,
            priority,
            value: fluid,
        };
        let chunk_pos = block_pos.chunk_position();
        if let Some(was_empty) = self.with_cached_chunk(&chunk_pos, |chunk| {
            let was_empty = chunk
                .fluid_ticks
                .schedule_tick_returning_was_empty(&scheduled_tick, tick_order);
            if !chunk.is_dirty() {
                chunk.mark_dirty(true);
            }
            was_empty
        }) && was_empty
            && !self.level.chunks_with_scheduled_ticks.contains(&chunk_pos)
        {
            self.level.chunks_with_scheduled_ticks.insert(chunk_pos);
        }
    }

    pub fn is_block_tick_scheduled(&self, block_pos: &BlockPos, block: &Block) -> bool {
        self.with_cached_chunk(&block_pos.chunk_position(), |chunk| {
            chunk.block_ticks.is_scheduled(*block_pos, block)
        })
        .unwrap_or(false)
    }

    /// Returns whether `(block_pos, block)` is queued to run later in the current tick
    /// (vanilla `LevelTicks.willTickThisTick`). Only tracked for `checks_pending_tick` blocks.
    pub fn will_block_tick_this_tick(&self, block_pos: &BlockPos, block: &Block) -> bool {
        self.pending_block_ticks_this_tick
            .contains(&(*block_pos, block.id))
    }

    pub fn is_fluid_tick_scheduled(&self, block_pos: &BlockPos, fluid: &Fluid) -> bool {
        self.with_cached_chunk(&block_pos.chunk_position(), |chunk| {
            chunk.fluid_ticks.is_scheduled(*block_pos, fluid)
        })
        .unwrap_or(false)
    }

    /// Close container screens for all players who have a container open at the given block position.
    pub fn close_container_screens_at(&self, position: &BlockPos) {
        let players = self.players.load();
        for player in players.iter() {
            if player.open_container_pos.load() == Some(*position) {
                player.close_handled_screen();
            }
        }
    }

    pub(crate) fn fire_item_spawn_event(&self, entity: &Entity, stack: &ItemStack) -> bool {
        let mut item_event = crate::plugin::api::events::entity::item_spawn::ItemSpawnEvent::new(
            entity.entity_id,
            entity.pos.load(),
            stack.item.registry_key.to_string(),
        );
        if let Some(server) = self.server.upgrade() {
            item_event = server.plugin_manager.fire_blocking(&server, item_event);
        }
        !item_event.cancelled
    }

    pub fn drop_stack(self: &Arc<Self>, pos: &BlockPos, stack: ItemStack) {
        self.drop_stack_with_options(
            pos,
            stack,
            crate::entity::living::ImmediateDeathDropOptions::default(),
        );
    }

    pub(crate) fn drop_stack_with_options(
        self: &Arc<Self>,
        pos: &BlockPos,
        stack: ItemStack,
        options: crate::entity::living::ImmediateDeathDropOptions,
    ) {
        if stack.is_empty() {
            return;
        }

        self.spawn_item_at_with_options(Self::block_drop_position(pos), stack, options);
    }

    /// Roll the ordinary native block-drop origin without publishing an item.
    #[must_use]
    pub fn block_drop_position(pos: &BlockPos) -> Vector3<f64> {
        let half_height = f64::from(EntityType::ITEM.dimension[1]) / 2.0;
        // TODO: vanilla `popResource` rolls from `level.random`; not seed-reproducible.
        let mut r = rand::rng();
        Vector3::new(
            f64::from(pos.0.x) + 0.5 + r.random_range(-0.25..0.25),
            f64::from(pos.0.y) + 0.5 + r.random_range(-0.25..0.25) - half_height,
            f64::from(pos.0.z) + 0.5 + r.random_range(-0.25..0.25),
        )
    }

    /// Spawns `stack` as an item entity at exactly `spawn_pos`, unless a plugin cancels it.
    pub fn spawn_item_at(self: &Arc<Self>, spawn_pos: Vector3<f64>, stack: ItemStack) {
        self.spawn_item_at_with_options(
            spawn_pos,
            stack,
            crate::entity::living::ImmediateDeathDropOptions::default(),
        );
    }

    fn spawn_item_at_with_options(
        self: &Arc<Self>,
        spawn_pos: Vector3<f64>,
        stack: ItemStack,
        options: crate::entity::living::ImmediateDeathDropOptions,
    ) {
        if stack.is_empty() {
            return;
        }
        let entity = Entity::new(self.clone(), spawn_pos, &EntityType::ITEM);
        if !self.fire_item_spawn_event(&entity, &stack) {
            return;
        }
        let item = ItemEntity::new(entity, stack);
        item.set_drop_presentation(options.glowing, options.extended_lifetime);
        self.spawn_entity(Arc::new(item));
    }

    pub(crate) fn spawn_delayed_death_item(
        self: &Arc<Self>,
        position: Vector3<f64>,
        stack: ItemStack,
        options: crate::entity::living::DeathDropOptions,
    ) {
        self.spawn_directed_death_item(position, Vector3::default(), stack, options);
    }

    pub(crate) fn spawn_directed_death_item(
        self: &Arc<Self>,
        position: Vector3<f64>,
        velocity: Vector3<f64>,
        stack: ItemStack,
        options: crate::entity::living::DeathDropOptions,
    ) -> bool {
        if stack.is_empty() {
            return false;
        }
        let entity = Entity::new(self.clone(), position, &EntityType::ITEM);
        if !self.fire_item_spawn_event(&entity, &stack) {
            return false;
        }
        entity.set_has_no_gravity(options.no_gravity);
        let item = ItemEntity::new_with_velocity(entity, stack, velocity, options.pickup_delay);
        item.set_drop_presentation(
            options.glowing,
            options.extended_lifetime && !options.unlimited_lifetime,
        );
        if options.unlimited_lifetime {
            item.set_unlimited_lifetime();
        }
        self.spawn_entity(Arc::new(item))
    }

    pub fn drop_stack_from_face(
        self: &Arc<Self>,
        pos: &BlockPos,
        face: BlockDirection,
        stack: ItemStack,
    ) {
        if stack.is_empty() {
            return;
        }

        let offset = face.to_offset();
        let step_x = offset.x;
        let step_y = offset.y;
        let step_z = offset.z;

        let half_width = f64::from(EntityType::ITEM.dimension[0]) / 2.0;
        let half_height = f64::from(EntityType::ITEM.dimension[1]) / 2.0;

        let (spawn_pos, velocity) = {
            let mut r = rand::rng();
            let x = f64::from(pos.0.x)
                + 0.5
                + if step_x == 0 {
                    r.random_range(-0.25..0.25)
                } else {
                    f64::from(step_x) * (0.5 + half_width)
                };
            let y = f64::from(pos.0.y)
                + 0.5
                + if step_y == 0 {
                    r.random_range(-0.25..0.25)
                } else {
                    f64::from(step_y) * (0.5 + half_height)
                }
                - half_height;
            let z = f64::from(pos.0.z)
                + 0.5
                + if step_z == 0 {
                    r.random_range(-0.25..0.25)
                } else {
                    f64::from(step_z) * (0.5 + half_width)
                };

            let delta_x = if step_x == 0 {
                r.random_range(-0.1..0.1)
            } else {
                f64::from(step_x) * 0.1
            };
            let delta_y = if step_y == 0 {
                r.random_range(0.0..0.1)
            } else {
                f64::from(step_y) * 0.1 + 0.1
            };
            let delta_z = if step_z == 0 {
                r.random_range(-0.1..0.1)
            } else {
                f64::from(step_z) * 0.1
            };

            (
                Vector3::new(x, y, z),
                Vector3::new(delta_x, delta_y, delta_z),
            )
        };

        let entity = Entity::new(self.clone(), spawn_pos, &EntityType::ITEM);
        if !self.fire_item_spawn_event(&entity, &stack) {
            return;
        }

        let item_entity = Arc::new(ItemEntity::new_with_velocity(entity, stack, velocity, 10));
        self.spawn_entity(item_entity);
    }

    pub fn strike_lightning(self: &Arc<Self>, pos: Vector3<f64>, effect_only: bool) {
        use pumpkin_data::entity::EntityType;
        use uuid::Uuid;
        let server_ref = self.server.upgrade();
        if let Some(server_ref) = server_ref {
            let mut event =
                crate::plugin::api::events::world::lightning_strike::LightningStrikeEvent::new(
                    pos,
                    effect_only,
                );
            event = server_ref.plugin_manager.fire_blocking(&server_ref, event);
            if event.cancelled {
                return;
            }
        }

        let lightning = crate::entity::r#type::from_type(
            &EntityType::LIGHTNING_BOLT,
            pos,
            self,
            Uuid::new_v4(),
        );

        if let Some(bolt) = lightning
            .cast_any()
            .downcast_ref::<crate::entity::lightning::LightningBoltEntity>()
        {
            bolt.set_visual_only(effect_only);
        }

        self.spawn_entity(lightning);
    }

    /* ItemScatterer.java */
    pub fn scatter_inventory(
        self: &Arc<Self>,
        position: &BlockPos,
        inventory: &Arc<dyn Inventory>,
    ) {
        for i in 0..inventory.size() {
            self.scatter_stack(
                f64::from(position.0.x),
                f64::from(position.0.y),
                f64::from(position.0.z),
                inventory.remove_stack(i),
            );
        }
    }
    pub fn scatter_stack(self: &Arc<Self>, x: f64, y: f64, z: f64, mut stack: ItemStack) {
        const TRIANGULAR_DEVIATION: f64 = 0.114_850_001_711_398_36;

        const XZ_MODE: f64 = 0.0;
        const Y_MODE: f64 = 0.2;

        let width = f64::from(EntityType::ITEM.dimension[0]);
        let half_width = width / 2.0;
        let spawn_area = 1.0 - width;

        let mut rng = Xoroshiro::from_seed(get_seed());

        // TODO: Use world random here: world.random.nextDouble()
        let x = rng.next_f64().mul_add(spawn_area, x.floor()) + half_width;
        let y = rng.next_f64().mul_add(spawn_area, y.floor());
        let z = rng.next_f64().mul_add(spawn_area, z.floor()) + half_width;

        while !stack.is_empty() {
            let item = stack.split((rng.next_bounded_i32(21) + 10) as u8);
            let velocity = Vector3::new(
                rng.next_triangular(XZ_MODE, TRIANGULAR_DEVIATION),
                rng.next_triangular(Y_MODE, TRIANGULAR_DEVIATION),
                rng.next_triangular(XZ_MODE, TRIANGULAR_DEVIATION),
            );

            let entity = Entity::new(self.clone(), Vector3::new(x, y, z), &EntityType::ITEM);
            let entity = Arc::new(ItemEntity::new_with_velocity(entity, item, velocity, 10));
            self.spawn_entity(entity);
        }
    }
    /* End ItemScatterer.java */

    pub fn sync_world_event(&self, world_event: WorldEvent, position: BlockPos, data: i32) {
        self.sync_world_event_from(None, world_event, position, data);
    }

    /// Like [`Self::sync_world_event`], but skips `source`, whose client already played it.
    pub fn sync_world_event_from(
        &self,
        source: Option<&Player>,
        world_event: WorldEvent,
        position: BlockPos,
        data: i32,
    ) {
        // Vanilla `ServerLevel.levelEvent`: broadcast within 64.0 blocks (3D Euclidean radius).
        let center = position.to_centered_f64();
        let packet = CWorldEvent::new(world_event as i32, position, data, false);
        let players = self.players.load();
        let mut recipients = Vec::new();
        for player in players.iter() {
            if source.is_none_or(|source| source.entity_id() != player.entity_id())
                && player.position().squared_distance_to_vec(&center) < LEVEL_EVENT_RADIUS_SQ
                && let ClientPlatform::Java(client) = player.client.as_ref()
            {
                recipients.push(client);
            }
        }
        if !recipients.is_empty() {
            Self::broadcast_java_clients(&packet, recipients.into_iter());
        }
    }

    /// Sends a world event every player hears when `global_sound_events` is on, and a
    /// normal world event otherwise.
    pub fn sync_global_world_event(&self, world_event: WorldEvent, position: BlockPos, data: i32) {
        if !self.level_info.load().game_rules.global_sound_events {
            self.sync_world_event(world_event, position, data);
            return;
        }
        let Some(server) = self.server.upgrade() else {
            return;
        };
        let center = position.to_centered_f64();
        for player in server.get_all_players() {
            let player_pos = player.get_entity().pos.load();
            // Far players get it 32 blocks away in its direction, other dimensions on themselves.
            let sound_pos = if !std::ptr::eq(player.world().as_ref(), self) {
                player_pos
            } else if player_pos.squared_distance_to_vec(&center) < GLOBAL_EVENT_DISTANCE.powi(2) {
                center
            } else {
                player_pos + (center - player_pos).normalize() * GLOBAL_EVENT_DISTANCE
            };
            let packet = CWorldEvent::new(
                world_event as i32,
                BlockPos::floored_v(sound_pos),
                data,
                true,
            );
            Self::broadcast_java_players(&packet, std::iter::once(&player));
        }
    }

    pub fn set_block_destroy_stage(&self, entity_id: i32, location: BlockPos, stage: i8) {
        let chunk_pos = location.chunk_position();
        let packet = CSetBlockDestroyStage::new(entity_id.into(), location, stage);
        self.broadcast_to_chunk(chunk_pos, &packet);
    }
    #[must_use]
    pub fn is_valid(dest: BlockPos) -> bool {
        Self::is_valid_horizontally(dest) && Self::is_valid_vertically(dest.0.y)
    }
    #[must_use]
    pub fn is_valid_horizontally(dest: BlockPos) -> bool {
        // Note: 30_000_000 is not valid, but -30_000_000 is.
        (-30_000_000..30_000_000).contains(&dest.0.x)
            && (-30_000_000..30_000_000).contains(&dest.0.z)
    }
    #[must_use]
    pub fn is_valid_vertically(y: i32) -> bool {
        // Note: 20_000_000 is not valid, but -20_000_000 is.
        (-20_000_000..20_000_000).contains(&y)
    }
    #[must_use]
    pub fn is_in_build_limit(&self, dest: BlockPos) -> bool {
        self.is_in_height_limit(dest.0.y) && Self::is_valid_horizontally(dest)
    }
    #[must_use]
    pub fn is_in_height_limit(&self, y: i32) -> bool {
        (self.get_bottom_y()..=self.get_top_y()).contains(&y)
    }
    pub const fn get_bottom_y(&self) -> i32 {
        self.dimension.min_y
    }
    pub const fn get_top_y(&self) -> i32 {
        self.dimension.min_y + self.dimension.height - 1
    }
    /// Gets a `Block` from the block registry. Returns `Block::AIR` if the block was not found.
    pub fn get_block(&self, position: &BlockPos) -> &'static Block {
        self.get_block_state_id_if_loaded(position)
            .map_or(&Block::AIR, Block::from_state_id)
    }

    #[must_use]
    pub fn get_block_state_id_if_loaded(&self, position: &BlockPos) -> Option<BlockStateId> {
        if !self.is_in_build_limit(*position) {
            return None;
        }

        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.with_cached_chunk(&chunk_coordinate, |chunk| {
            chunk
                .section
                .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
        })?
    }

    #[must_use]
    pub fn get_block_state_if_loaded(&self, position: &BlockPos) -> Option<&'static BlockState> {
        self.get_block_state_id_if_loaded(position)
            .map(BlockState::from_id)
    }

    #[must_use]
    pub fn is_loaded(&self, position: &BlockPos) -> bool {
        self.get_block_state_id_if_loaded(position).is_some()
    }

    /// Whether every chunk touching the block rectangle is loaded.
    #[must_use]
    pub fn has_chunks_at(&self, x0: i32, z0: i32, x1: i32, z1: i32) -> bool {
        (x0 >> 4..=x1 >> 4).all(|chunk_x| {
            (z0 >> 4..=z1 >> 4)
                .all(|chunk_z| self.level.is_chunk_loaded(&Vector2::new(chunk_x, chunk_z)))
        })
    }

    /// Whether `pos` lies in a piece of a generated structure from the `structures` tag.
    #[must_use]
    pub fn has_structure_piece_at(
        &self,
        pos: BlockPos,
        structures: &pumpkin_data::tag::Tag,
    ) -> bool {
        let wanted: Vec<_> = structures
            .0
            .iter()
            .filter_map(pumpkin_data::structures::StructureKeys::from_name)
            .collect();
        self.level.world_gen().has_structure_piece_at(pos, &wanted)
    }

    /// A random living player in this world.
    #[must_use]
    pub fn get_random_player(&self) -> Option<Arc<Player>> {
        let players: Vec<_> = self
            .players
            .load()
            .iter()
            .filter(|player| player.living_entity.entity.is_alive())
            .cloned()
            .collect();
        players.choose(&mut rng()).cloned()
    }

    pub fn get_fluid(&self, position: &BlockPos) -> &'static pumpkin_data::fluid::Fluid {
        let id = self.get_block_state_id(position);
        Fluid::of_block_state(id)
    }

    pub fn get_block_and_fluid(
        &self,
        position: &BlockPos,
    ) -> (
        &'static pumpkin_data::Block,
        &'static pumpkin_data::fluid::Fluid,
    ) {
        let id = self.get_block_state_id(position);
        (id.to_block(), Fluid::of_block_state(id))
    }

    pub fn get_fluid_and_fluid_state(&self, position: &BlockPos) -> (&'static Fluid, FluidState) {
        Fluid::fluid_state_of(self.get_block_state_id(position))
    }

    /// Whether the fluid at `position` is in `tag`, with a source counting as the still fluid.
    pub fn fluid_state_has_tag(
        &self,
        position: &BlockPos,
        tag: &'static pumpkin_data::tag::Tag,
    ) -> bool {
        use pumpkin_data::tag::Taggable;
        let (fluid, state) = self.get_fluid_and_fluid_state(position);
        let fluid = if !state.is_source {
            fluid
        } else if fluid.matches_type(&Fluid::WATER) {
            &Fluid::WATER
        } else if fluid.matches_type(&Fluid::LAVA) {
            &Fluid::LAVA
        } else {
            fluid
        };
        fluid.has_tag(tag)
    }

    /// `FluidState#getHeight` includes the full block when the same fluid is above.
    /// Keep `state.height` as the own height used by flow-velocity calculations.
    pub fn get_fluid_height(&self, position: &BlockPos, fluid: &Fluid, state: &FluidState) -> f32 {
        if state.is_empty {
            0.0
        } else if fluid.matches_type(self.get_fluid(&position.up())) {
            1.0
        } else {
            state.height
        }
    }

    pub fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id)
    }

    /// Gets the `BlockState` from the block registry. Returns Air if the block state was not found.
    pub fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        let id = self.get_block_state_id(position);
        BlockState::from_id(id)
    }

    /// Gets the Block + Block state from the Block Registry, Returns Air if the Block state has not been found
    pub fn get_block_and_state(
        &self,
        position: &BlockPos,
    ) -> (&'static Block, &'static BlockState) {
        let id = self.get_block_state_id(position);
        BlockState::from_id_with_block(id)
    }

    /// Gets the Block + state id from the Block Registry, Returns Air if the Block state has not been found
    pub fn get_block_and_state_id(&self, position: &BlockPos) -> (&'static Block, BlockStateId) {
        let id = self.get_block_state_id(position);
        (Block::from_state_id(id), id)
    }

    /// Fires `event` and returns it, or `None` if it was cancelled, `block` is not at `position`,
    /// or a handler changed the state there.
    /// Returns whether any plugin handler is registered for block event `E`.
    #[inline]
    #[must_use]
    pub fn has_block_event_handlers<E>(&self) -> bool
    where
        E: crate::plugin::api::events::Payload + 'static,
    {
        self.server
            .upgrade()
            .is_some_and(|server| server.plugin_manager.has_handlers::<E>())
    }

    pub fn fire_block_event<E>(&self, position: &BlockPos, block: &Block, mut event: E) -> Option<E>
    where
        E: crate::plugin::api::events::Payload + crate::plugin::api::events::Cancellable + 'static,
    {
        let state_id = self.get_block_state_id(position);
        if Block::from_state_id(state_id) != block {
            return None;
        }
        let Some(server) = self.server.upgrade() else {
            return (!event.cancelled()).then_some(event);
        };
        if !server.plugin_manager.has_handlers::<E>() {
            return (!event.cancelled()).then_some(event);
        }
        event = server.plugin_manager.fire_blocking(&server, event);
        (!event.cancelled() && self.get_block_state_id(position) == state_id).then_some(event)
    }

    /// Updates neighboring blocks of a block with a specified source block
    pub fn update_neighbors_at(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        source_block: &Block,
        except: Option<BlockDirection>,
    ) {
        neighbor_updater::update_neighbors_at(self, block_pos, source_block, except);
    }

    /// Updates neighboring blocks of a block
    pub fn update_neighbors(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        except: Option<BlockDirection>,
    ) {
        let source_block = self.get_block(block_pos);
        self.update_neighbors_at(block_pos, source_block, except);
    }

    pub fn update_neighbor(self: &Arc<Self>, neighbor_block_pos: &BlockPos, source_block: &Block) {
        neighbor_updater::update_neighbor(self, neighbor_block_pos, source_block);
    }

    pub(crate) fn update_neighbors_batch(
        self: &Arc<Self>,
        positions: &[BlockPos],
        source_block: &Block,
    ) {
        neighbor_updater::update_neighbors_batch(self, positions, source_block);
    }

    /// Mirrors vanilla `DiodeBlock.updateNeighborsInFront` / `ObserverBlock.updateNeighborsInFront`:
    /// notifies `front_pos` directly and then updates its neighbors except `except`, in one pass.
    pub(crate) fn update_neighbors_in_front(
        self: &Arc<Self>,
        front_pos: &BlockPos,
        source_block: &Block,
        except: BlockDirection,
    ) {
        neighbor_updater::update_neighbors_in_front(self, front_pos, source_block, except);
    }

    #[inline]
    pub(crate) fn has_plugin_event(&self, flag: u32) -> bool {
        if let Some(flags) = self.plugin_event_flags.get() {
            return (flags.load(Ordering::Relaxed) & flag) != 0;
        }
        if let Some(server) = self.server.upgrade() {
            let flags = self
                .plugin_event_flags
                .get_or_init(|| Arc::clone(&server.plugin_manager.event_flags));
            return (flags.load(Ordering::Relaxed) & flag) != 0;
        }
        false
    }

    fn execute_neighbor_update(
        self: &Arc<Self>,
        position: &BlockPos,
        source_position: &BlockPos,
        source_block: &Block,
        include_fluid: bool,
    ) {
        let state_id = self.get_block_state_id(position);
        let has_physics_event = self.has_plugin_event(crate::plugin::EVENT_FLAG_BLOCK_PHYSICS);
        if is_air(state_id) && !has_physics_event {
            return;
        }
        let block = state_id.to_block();
        let fluid = include_fluid.then(|| Fluid::of_block_state(state_id));

        if has_physics_event {
            let mut event =
                crate::plugin::api::events::block::block_physics::BlockPhysicsEvent::new(
                    self.clone(),
                    *position,
                    *source_position,
                );
            if let Some(server) = self.server.upgrade() {
                event = server.plugin_manager.fire_blocking(&server, event);
            }
            if event.cancelled {
                return;
            }
        }

        if let Some(pumpkin_block) = self.block_registry.get_pumpkin_block(block.id) {
            pumpkin_block.on_neighbor_update(OnNeighborUpdateArgs {
                world: self,
                block,
                position,
                source_block,
                notify: false,
            });
        }

        if let Some(fluid) = fluid
            && fluid.id != Fluid::EMPTY.id
            && let Some(pumpkin_fluid) = self.block_registry.get_pumpkin_fluid(fluid.id)
        {
            pumpkin_fluid.on_neighbor_update(self, fluid, position, false);
        }
    }

    pub fn update_neighbour_for_output_signal(
        self: &Arc<Self>,
        pos: &BlockPos,
        changed_block: &Block,
    ) {
        for direction in BlockDirection::horizontal() {
            let mut relative_pos = pos.offset(direction.to_offset());
            if self.is_loaded(&relative_pos) {
                let state = self.get_block_state(&relative_pos);
                if state.id.to_block() == &Block::COMPARATOR {
                    self.update_neighbor(&relative_pos, changed_block);
                } else if state.is_solid_block() {
                    relative_pos = relative_pos.offset(direction.to_offset());
                    if self.is_loaded(&relative_pos) {
                        let second_state = self.get_block_state(&relative_pos);
                        if second_state.id.to_block() == &Block::COMPARATOR {
                            self.update_neighbor(&relative_pos, changed_block);
                        }
                    }
                }
            }
        }
    }

    /// Sends output-signal updates for block entities changed this tick, in list order.
    fn flush_comparator_updates(self: &Arc<Self>, block_entities: &[Arc<dyn BlockEntity>]) {
        for be in block_entities {
            // Vanilla `BlockEntity.setChanged` -> `Level.updateNeighbourForOutputSignal`.
            if !be.is_comparator_dirty() {
                continue;
            }
            be.clear_comparator_dirty();
            let pos = be.get_position();
            // The list is a snapshot, so the chunk may be gone by now.
            if let Some(state_id) = self.get_block_state_id_if_loaded(&pos) {
                self.update_neighbour_for_output_signal(&pos, state_id.to_block());
            }
        }
    }

    /// Mirrors vanilla `BlockEntity.setChanged` -> `LevelChunk.markUnsaved`, keeping
    /// `pending_block_entities` and `chunk.dirty` current for modified block entities.
    fn flush_dirty_block_entities(&self, block_entities: &[Arc<dyn BlockEntity>]) {
        let mut dirty_by_chunk: FxHashMap<Vector2<i32>, Vec<&Arc<dyn BlockEntity>>> =
            FxHashMap::default();
        for be in block_entities {
            if be.is_dirty() {
                dirty_by_chunk
                    .entry(be.get_position().chunk_position())
                    .or_default()
                    .push(be);
            }
        }
        for (chunk_pos, dirty_entities) in dirty_by_chunk {
            self.level.read_chunk_sync(&chunk_pos, |chunk| {
                self.write_block_entities_to_chunk(chunk, &dirty_entities);
            });
        }
    }

    pub fn update_from_neighbor_shapes(
        self: &Arc<Self>,
        state_id: BlockStateId,
        pos: &BlockPos,
    ) -> BlockStateId {
        let mut current_state_id = state_id;
        for direction in BlockDirection::abstract_block_update_order() {
            let block = Block::from_state_id(current_state_id);
            let Some(pumpkin_block) = self.block_registry.get_pumpkin_block(block.id) else {
                break;
            };
            let neighbor_pos = pos.offset(direction.to_offset());
            let neighbor_state_id = self.get_block_state_id(&neighbor_pos);
            current_state_id = pumpkin_block.get_state_for_neighbor_update(
                crate::block::GetStateForNeighborUpdateArgs {
                    world: self,
                    block,
                    state_id: current_state_id,
                    position: pos,
                    direction,
                    neighbor_position: &neighbor_pos,
                    neighbor_state_id,
                },
            );
        }
        current_state_id
    }

    /// Mirrors `ServerLevel.updateNeighboursOnBlockSet(pos, oldState)`.
    pub fn update_neighbours_on_block_set(
        self: &Arc<Self>,
        pos: &BlockPos,
        old_state_id: BlockStateId,
    ) {
        let current_state_id = self.get_block_state_id(pos);
        let current_block = Block::from_state_id(current_state_id);
        let old_block = Block::from_state_id(old_state_id);
        if old_block != current_block {
            self.block_registry.on_state_replaced(
                self,
                old_block,
                pos,
                old_state_id,
                false,
                BlockFlags::NOTIFY_NEIGHBORS,
            );
        }
        self.update_neighbors_at(pos, current_block, None);
        if current_state_id.has_analog_output_signal() {
            self.update_neighbour_for_output_signal(pos, current_block);
        }
    }

    /// Loads custom NBT into the block entity at `pos` while preserving its `id` and coordinates.
    /// Returns `None` if no block entity exists at `pos`, or `Some(changed)` indicating whether
    /// the serialized block-entity fields changed.
    pub fn load_block_entity_nbt(
        self: &Arc<Self>,
        pos: BlockPos,
        tag: &NbtCompound,
    ) -> Option<bool> {
        let _mutation = self.block_mutation();
        let existing = self.ensure_content_block_entity(&pos)?;
        let mut before = NbtCompound::new();
        existing.write_nbt(&mut before);

        let mut load_nbt = tag.clone();
        load_nbt.put_string("id", existing.resource_location().to_string());
        load_nbt.put_int("x", pos.0.x);
        load_nbt.put_int("y", pos.0.y);
        load_nbt.put_int("z", pos.0.z);
        let reloaded = crate::block::entities::block_entity_from_nbt(&load_nbt)?;

        let mut after = NbtCompound::new();
        reloaded.write_nbt(&mut after);
        let changed = before != after;

        let content = reloaded
            .as_any()
            .downcast_ref::<crate::block::entities::content::ContentBlockEntity>();
        // A no-op must not silently replace a content entity's incarnation
        // and invalidate its owner's live cache without an edit notification.
        if content.is_some() && !changed {
            return Some(false);
        }

        reloaded.set_world(Arc::downgrade(self));
        self.add_block_entity_inner(&reloaded, true);
        // Native data edits can introduce a deferred loot table; retain the
        // existing migration notification without rewriting the saved image.
        self.pending_block_entity_migrations
            .push(pos.chunk_position());

        reloaded.on_nbt_loaded(self, Some(existing.as_ref()));
        let current_state_id = self.get_block_state_id(&pos);
        self.send_block_updated(&pos, current_state_id, current_state_id);
        if current_state_id.has_analog_output_signal() {
            self.update_neighbour_for_output_signal(&pos, Block::from_state_id(current_state_id));
        }

        if changed && let Some(content) = content {
            crate::block::entities::content::notify(
                self,
                pos,
                crate::block::entities::content::Change::ExternalNbtEdited(
                    current_state_id,
                    content.incarnation(),
                ),
            );
        }

        Some(changed)
    }

    /// Mirrors `BlockInput.place(level, pos, update)`.
    pub fn place_block_input(
        self: &Arc<Self>,
        pos: &BlockPos,
        input: &crate::command::argument_types::block::BlockInput,
        flags: BlockFlags,
    ) -> bool {
        let mut state_id = if flags.contains(BlockFlags::UPDATE_KNOWN_SHAPE) {
            input.state_id
        } else {
            let shaped = self.update_from_neighbor_shapes(input.state_id, pos);
            if pumpkin_data::block_properties::is_air(shaped) {
                input.state_id
            } else {
                shaped
            }
        };
        state_id = input.overwrite_defined_properties(state_id);

        let replaced_state_id = self.set_block_state(pos, state_id, flags);
        let nbt_affected = input
            .nbt
            .as_ref()
            .is_some_and(|tag| self.load_block_entity_nbt(*pos, tag) == Some(true));

        replaced_state_id != state_id || nbt_affected
    }

    pub fn replace_with_state_for_neighbor_update(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        direction: BlockDirection,
        flags: BlockFlags,
    ) {
        neighbor_updater::update_shape(self, block_pos, direction, flags);
    }

    pub(crate) fn update_shapes_around(
        self: &Arc<Self>,
        position: &BlockPos,
        neighbor_state_id: BlockStateId,
        flags: BlockFlags,
    ) {
        neighbor_updater::update_shapes_around(self, position, neighbor_state_id, flags);
    }

    fn execute_shape_update(
        self: &Arc<Self>,
        block_pos: &BlockPos,
        direction: BlockDirection,
        neighbor_pos: &BlockPos,
        neighbor_state_id: BlockStateId,
        flags: BlockFlags,
    ) {
        let block_state_id = self.get_block_state_id(block_pos);
        if is_air(block_state_id) {
            return;
        }
        let block = block_state_id.to_block();

        if flags.contains(BlockFlags::SKIP_REDSTONE_WIRE_STATE_REPLACEMENT)
            && *block == Block::REDSTONE_WIRE
        {
            return;
        }

        let new_state_id = self.block_registry.get_state_for_neighbor_update(
            self,
            block,
            block_state_id,
            block_pos,
            direction,
            neighbor_pos,
            neighbor_state_id,
        );

        if new_state_id != block_state_id {
            if is_air(new_state_id) {
                let mut break_flags = flags | BlockFlags::NOTIFY_ALL;
                if let Some(server) = self.server.upgrade() {
                    let event = server.plugin_manager.fire_blocking(
                        &server,
                        crate::plugin::api::events::block::block_destroy::BlockDestroyEvent::new(
                            self.clone(),
                            block,
                            *block_pos,
                            !break_flags.contains(BlockFlags::SKIP_DROPS),
                        ),
                    );
                    if event.cancelled {
                        return;
                    }
                    if event.should_drop {
                        break_flags.remove(BlockFlags::SKIP_DROPS);
                    } else {
                        break_flags.insert(BlockFlags::SKIP_DROPS);
                    }
                }
                self.break_block_if_state(block_pos, block_state_id, break_flags, None);
            } else {
                self.set_block_state(block_pos, new_state_id, flags);
            }
        }
    }

    pub fn is_spawning_monsters(&self) -> bool {
        let level_data = self.level_info.load();
        level_data.game_rules.spawn_mobs && level_data.game_rules.spawn_monsters
    }

    /// Returns whether monsters can be spawned in the world
    pub fn should_spawn_monsters(&self) -> bool {
        let level_data = self.level_info.load();
        level_data.game_rules.spawn_mobs
            && level_data.game_rules.spawn_monsters
            && level_data.difficulty != Difficulty::Peaceful
    }

    /// The saved NBT of the block entity at the position, if any.
    pub fn get_block_entity_nbt(&self, block_pos: &BlockPos) -> Option<NbtCompound> {
        self.get_block_entity(block_pos)
            .map(|be| block_entity_nbt(be.as_ref()))
    }

    pub(crate) fn piston_block_entity_image(&self, pos: &BlockPos) -> Option<NbtCompound> {
        let mut saved = self.get_block_entity_nbt(pos)?;
        self.copy_block_entity_metadata(pos, &mut saved);
        Some(saved)
    }

    pub(crate) fn restore_piston_block_entity(
        self: &Arc<Self>,
        pos: BlockPos,
        saved: &NbtCompound,
    ) -> bool {
        let Some(entity) = self.get_block_entity(&pos) else {
            return false;
        };
        if saved.get_string("id") != Some(entity.resource_location())
            || self.load_block_entity_nbt(pos, saved).is_none()
        {
            return false;
        }
        if let Some(metadata) = saved.get_compound("PumpkinCustomData") {
            self.custom_block_entity_data.insert(pos, metadata.clone());
            if let Some(current) = self.get_block_entity_nbt(&pos) {
                self.add_block_entity_nbt(pos, &current);
            }
        }
        true
    }

    /// Obtain the durable image of a block entity without generating a chunk.
    /// The caller must fence mutation, saving and activation for the entire
    /// cross-file transaction. Loaded chunks first publish their live records.
    pub async fn durable_block_entity_image(
        &self,
        pos: BlockPos,
    ) -> Result<Option<NbtCompound>, String> {
        let chunk_pos = pos.chunk_position();
        let chunk = if let Some(chunk) = self.level.read_chunk_sync(&chunk_pos, Arc::clone) {
            self.snapshot_block_entities(&chunk);
            self.level
                .write_chunk_durable(chunk_pos, chunk.clone())
                .await
                .map_err(|err| err.to_string())?;
            chunk
        } else {
            let Some(chunk) = self
                .level
                .fetch_saved_chunk(chunk_pos)
                .await
                .map_err(|err| err.to_string())?
            else {
                return Ok(None);
            };
            chunk
        };
        let image = chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&pos)
            .cloned();
        Ok(image)
    }

    /// Replace an existing block entity record without changing its identity.
    /// Live custom entities retain their Arc and incarnation. Dormant edits
    /// operate on the saved chunk and never instantiate the block entity.
    /// As with `durable_block_entity_image`, the caller owns mutation fences.
    pub async fn durable_replace_block_entity(
        &self,
        pos: BlockPos,
        before: &NbtCompound,
        after: &NbtCompound,
    ) -> Result<(), String> {
        let chunk_pos = pos.chunk_position();
        let chunk = if let Some(chunk) = self.level.read_chunk_sync(&chunk_pos, Arc::clone) {
            self.snapshot_block_entities(&chunk);
            if let Some((state, incarnation, expected)) = self.content_entity_snapshot(&pos) {
                if &expected != before
                    || !self.compare_content_entity(&pos, state, incarnation, before, after)
                {
                    return Err("stale or unsupported live block entity".into());
                }
            } else {
                return Err("live block entity does not support exact replacement".into());
            }
            chunk
        } else {
            let chunk = self
                .level
                .fetch_saved_chunk(chunk_pos)
                .await
                .map_err(|err| err.to_string())?
                .ok_or_else(|| "missing block chunk".to_owned())?;
            {
                let mut records = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let current = records
                    .get_mut(&pos)
                    .ok_or_else(|| "missing block entity".to_owned())?;
                if current != before {
                    return Err("stale block entity".into());
                }
                *current = after.clone();
            };
            chunk
        };
        self.level
            .write_chunk_durable(chunk_pos, chunk)
            .await
            .map_err(|err| err.to_string())
    }

    /// Observe only an already-loaded content block entity that still owns this state.
    /// Does not hydrate, convert or clone its NBT.
    pub(crate) fn loaded_content_block_incarnation(
        &self,
        pos: &BlockPos,
        expected: BlockStateId,
    ) -> Option<u64> {
        use crate::block::entities::content::ContentBlockEntity;
        let key = pumpkin_data::content::state(expected.as_u32())?.entity?;
        let _mutation = self.block_mutation();
        let (chunk_pos, relative) = pos.chunk_and_chunk_relative_position();
        self.with_cached_chunk(&chunk_pos, |chunk| {
            let state = chunk.section.get_block_absolute_y(
                relative.x as usize,
                relative.y,
                relative.z as usize,
            )?;
            if state != expected {
                return None;
            }
            let entities = self.block_entities.get(&chunk_pos)?;
            let entity = entities
                .get(pos)?
                .as_any()
                .downcast_ref::<ContentBlockEntity>()?;
            (entity.resource_location() == key).then(|| entity.incarnation())
        })
        .flatten()
    }

    /// Snapshot a loaded custom entity with its exact block state and process-local
    /// incarnation. The latter prevents ABA replacement at the same position.
    pub fn content_entity_snapshot(
        &self,
        pos: &BlockPos,
    ) -> Option<(BlockStateId, u64, NbtCompound)> {
        use crate::block::entities::content::ContentBlockEntity;
        let entity = self.ensure_content_block_entity(pos)?;
        let _mutation = self.block_mutation();
        let (chunk_pos, relative) = pos.chunk_and_chunk_relative_position();
        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let entities = self.block_entities.get(&chunk_pos)?;
                let current = entities.get(pos)?;
                if !Arc::ptr_eq(current, &entity) {
                    return None;
                }
                let content = current.as_any().downcast_ref::<ContentBlockEntity>()?;
                chunk
                    .section
                    .with_block_absolute_y(
                        relative.x as usize,
                        relative.y,
                        relative.z as usize,
                        |state| {
                            if pumpkin_data::content::state(state.as_u32())
                                .and_then(|entry| entry.entity)
                                != Some(content.resource_location())
                            {
                                return None;
                            }
                            Some((state, content.incarnation(), block_entity_nbt(content)))
                        },
                    )
                    .flatten()
            })
            .flatten()
    }

    /// Read an occupied lectern's exact stack, page and live identity without loading chunks.
    pub fn lectern_book_snapshot(
        &self,
        pos: &BlockPos,
    ) -> Option<(BlockStateId, u64, i32, NbtCompound)> {
        use crate::block::entities::lectern::LecternBlockEntity;
        use pumpkin_data::block_properties::LecternLikeProperties;
        let entity = self.get_block_entity(pos)?;
        let _mutation = self.block_mutation();
        let (chunk_pos, relative) = pos.chunk_and_chunk_relative_position();
        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let entities = self.block_entities.get(&chunk_pos)?;
                let current = entities.get(pos)?;
                if !Arc::ptr_eq(current, &entity) {
                    return None;
                }
                let lectern = current.as_any().downcast_ref::<LecternBlockEntity>()?;
                chunk
                    .section
                    .with_block_absolute_y(
                        relative.x as usize,
                        relative.y,
                        relative.z as usize,
                        |state| {
                            if Block::from_state_id(state) != &Block::LECTERN
                                || !LecternLikeProperties::from_state_id(state).has_book
                            {
                                return None;
                            }
                            let (page, book) = lectern.book_snapshot()?;
                            Some((state, lectern.incarnation(), page, book))
                        },
                    )
                    .flatten()
            })
            .flatten()
    }

    /// Replace the live inventory only while the loaded lectern and exact snapshot match.
    #[expect(
        clippy::too_many_arguments,
        reason = "explicit preimage and replacement fields at the host boundary"
    )]
    pub fn compare_lectern_book(
        self: &Arc<Self>,
        pos: &BlockPos,
        expected_state: BlockStateId,
        incarnation: u64,
        expected_page: i32,
        expected: &NbtCompound,
        replacement: pumpkin_data::item_stack::ItemStack,
        page: i32,
    ) -> bool {
        use crate::block::blocks::lectern::LecternBlock;
        use crate::block::entities::lectern::LecternBlockEntity;
        use pumpkin_data::block_properties::LecternLikeProperties;
        let (chunk_pos, relative) = pos.chunk_and_chunk_relative_position();
        let changed = {
            let _mutation = self.block_mutation();
            self.level
                .read_chunk_sync(&chunk_pos, |chunk| {
                    let _pending = chunk
                        .pending_block_entities
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let entities = self.block_entities.get(&chunk_pos)?;
                    let current = entities.get(pos)?;
                    let lectern = current.as_any().downcast_ref::<LecternBlockEntity>()?;
                    if lectern.incarnation() != incarnation {
                        return None;
                    }
                    chunk
                        .section
                        .with_block_absolute_y(
                            relative.x as usize,
                            relative.y,
                            relative.z as usize,
                            |state| {
                                if state != expected_state
                                    || Block::from_state_id(state) != &Block::LECTERN
                                    || !LecternLikeProperties::from_state_id(state).has_book
                                {
                                    return None;
                                }
                                let page_changed = lectern.compare_book(
                                    expected_page,
                                    expected,
                                    replacement,
                                    page,
                                )?;
                                chunk.mark_dirty(true);
                                Some((current.clone(), page_changed))
                            },
                        )
                        .flatten()
                })
                .flatten()
        };
        let Some((entity, page_changed)) = changed else {
            return false;
        };
        self.update_block_entity(&entity);
        if page_changed
            && self
                .get_block_entity(pos)
                .is_some_and(|current| Arc::ptr_eq(&current, &entity))
            && self.get_block_state_id_if_loaded(pos).is_some_and(|state| {
                Block::from_state_id(state) == &Block::LECTERN
                    && LecternLikeProperties::from_state_id(state).has_book
            })
        {
            LecternBlock::pulse(self, pos);
        }
        true
    }

    /// Compare state, incarnation and saved custom fields, then commit the
    /// new fields to the live entity and its loaded chunk's saved copy.
    /// No mod callbacks or network operations run under these locks.
    pub fn compare_content_entity(
        &self,
        pos: &BlockPos,
        expected_state: BlockStateId,
        incarnation: u64,
        expected: &NbtCompound,
        replacement: &NbtCompound,
    ) -> bool {
        self.compare_content_entity_with(
            pos,
            expected_state,
            incarnation,
            expected,
            replacement,
            || Some(()),
        )
        .is_some()
    }

    /// Compare and replace the custom entity, preparing another locked
    /// participant only after validating the entity. The preparation must
    /// be nonblocking and read-only, and the returned guard must protect
    /// the other participant until its infallible commit. No mod callbacks
    /// or world operations may run in preparation.
    pub fn compare_content_entity_with<T>(
        &self,
        pos: &BlockPos,
        expected_state: BlockStateId,
        incarnation: u64,
        expected: &NbtCompound,
        replacement: &NbtCompound,
        prepare: impl Fn() -> Option<T>,
    ) -> Option<T> {
        use crate::block::entities::content::ContentBlockEntity;
        let _mutation = self.block_mutation();
        let (chunk_pos, relative) = pos.chunk_and_chunk_relative_position();
        self.level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let mut pending = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let entities = self.block_entities.get(&chunk_pos)?;
                let content = entities
                    .get(pos)
                    .and_then(|entity| entity.as_any().downcast_ref::<ContentBlockEntity>())?;
                if content.incarnation() != incarnation {
                    return None;
                }
                chunk
                    .section
                    .with_block_absolute_y(
                        relative.x as usize,
                        relative.y,
                        relative.z as usize,
                        |state| {
                            if state != expected_state
                                || pumpkin_data::content::state(state.as_u32())
                                    .and_then(|entry| entry.entity)
                                    != Some(content.resource_location())
                            {
                                return None;
                            }
                            let (mut saved, prepared) =
                                content.compare_data_with(expected, replacement, &prepare)?;
                            self.copy_block_entity_metadata(pos, &mut saved);
                            pending.insert(*pos, saved);
                            chunk.mark_dirty(true);
                            Some(prepared)
                        },
                    )
                    .flatten()
            })
            .flatten()
    }

    /// Atomically replace a loaded custom block and its entity only when the
    /// exact state, process-local incarnation and saved custom fields match.
    /// A destination with a block entity must provide its complete saved NBT;
    /// a destination without one must not. No drops are produced by this CAS.
    /// The caller handles any durable item transfer independently, and must
    /// not mistake this in-memory chunk transaction for a cross-file journal.
    pub fn compare_replace_content_entity(
        self: &Arc<Self>,
        pos: &BlockPos,
        expected_state: BlockStateId,
        incarnation: u64,
        expected: &NbtCompound,
        destination: BlockStateId,
        replacement: Option<&NbtCompound>,
    ) -> bool {
        use crate::block::entities::content::ContentBlockEntity;
        use crate::block::entities::{block_entity_from_nbt, create_block_entity_for_state};
        let _mutation = self.block_mutation();

        if incarnation == 0
            || expected_state == destination
            || !self.is_in_build_limit(*pos)
            || !ordinary_cell_write_allowed(expected_state, destination)
        {
            return false;
        }
        // Construct and validate before holding a world or section lock. This
        // includes checking the destination entity kind and exact coordinates;
        // silently reinterpreting a custom entity as a vanilla one is unsafe.
        let prototype = create_block_entity_for_state(destination, *pos);
        let next = match (prototype, replacement) {
            (None, None) => None,
            (Some(_), None) if pumpkin_data::content::is_lazy_entity(destination) => None,
            (Some(prototype), Some(saved))
                if saved.get_string("id") == Some(prototype.resource_location())
                    && saved.get_int("x") == Some(pos.0.x)
                    && saved.get_int("y") == Some(pos.0.y)
                    && saved.get_int("z") == Some(pos.0.z) =>
            {
                let Some(next) = block_entity_from_nbt(saved) else {
                    return false;
                };
                Some(next)
            }
            _ => return false,
        };
        if let Some(next) = &next
            && let Some(weak) = self.weak_self()
        {
            next.set_world(weak);
        }
        let (chunk_pos, relative) = pos.chunk_and_chunk_relative_position();
        let committed = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let mut pending = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(mut entities) = self.block_entities.get_mut(&chunk_pos) else {
                    return false;
                };
                let Some(content) = entities
                    .get(pos)
                    .and_then(|entity| entity.as_any().downcast_ref::<ContentBlockEntity>())
                else {
                    return false;
                };
                if content.incarnation() != incarnation {
                    return false;
                }
                // The state condition is executed under the section write lock,
                // and checks the entity data in the same order as regular CAS:
                // pending -> entity map -> section -> entity data.
                let changed = chunk
                    .set_block_absolute_y_if(
                        relative.x as usize,
                        relative.y,
                        relative.z as usize,
                        destination,
                        |current| current == expected_state && content.data_matches(expected),
                    )
                    .is_some();
                if !changed {
                    return false;
                }
                entities.remove(pos);
                if let Some(next) = &next {
                    entities.insert(*pos, next.clone());
                }
                self.sync_tickable_block_entity(chunk_pos, *pos, next.as_ref());
                self.clear_block_entity_metadata(pos);
                if let Some(saved) = replacement {
                    let mut saved = saved.clone();
                    self.copy_block_entity_metadata(pos, &mut saved);
                    pending.insert(*pos, saved);
                } else {
                    pending.remove(pos);
                }
                if expected_state != destination {
                    self.bump_block_change_gen(pos);
                }
                chunk.mark_dirty(true);
                true
            })
            .unwrap_or(false);
        if !committed {
            return false;
        }
        // Callbacks, client packets and menu closures must not execute under
        // pending, entity-map, section or inventory locks.
        self.close_container_screens_at(pos);
        self.on_block_state_set(
            pos,
            expected_state,
            destination,
            BlockFlags::NOTIFY_LISTENERS
                | BlockFlags::NOTIFY_NEIGHBORS
                | BlockFlags::SKIP_DROPS
                | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
                | BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK,
            true,
        );
        true
    }

    /// Publish a portable custom block and its saved entity together, before placement callbacks.
    pub fn place_portable_content_entity(
        self: &Arc<Self>,
        pos: &BlockPos,
        expected: BlockStateId,
        destination: BlockStateId,
        saved: &NbtCompound,
    ) -> bool {
        use crate::block::entities::{block_entity_from_nbt, create_block_entity_for_state};
        let _mutation = self.block_mutation();

        if expected == destination
            || !ordinary_cell_write_allowed(expected, destination)
            || expected.to_state().has_block_entity()
            || !self.is_in_build_limit(*pos)
            || pumpkin_data::content::state(destination.as_u32()).is_none()
        {
            return false;
        }
        let Some(prototype) = create_block_entity_for_state(destination, *pos) else {
            return false;
        };
        if saved.get_string("id") != Some(prototype.resource_location())
            || saved.get_int("x") != Some(pos.0.x)
            || saved.get_int("y") != Some(pos.0.y)
            || saved.get_int("z") != Some(pos.0.z)
        {
            return false;
        }
        let Some(next) = block_entity_from_nbt(saved) else {
            return false;
        };
        if let Some(weak) = self.weak_self() {
            next.set_world(weak);
        }
        let (chunk_pos, relative) = pos.chunk_and_chunk_relative_position();
        let committed = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let mut pending = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut entities = self.block_entities.entry(chunk_pos).or_default();
                if pending.contains_key(pos) || entities.contains_key(pos) {
                    return false;
                }
                if chunk
                    .set_block_absolute_y_if(
                        relative.x as usize,
                        relative.y,
                        relative.z as usize,
                        destination,
                        |current| current == expected,
                    )
                    .is_none()
                {
                    return false;
                }
                entities.insert(*pos, next.clone());
                self.track_tickable_block_entity(chunk_pos, *pos, &next);
                self.clear_block_entity_metadata(pos);
                let mut saved = saved.clone();
                self.copy_block_entity_metadata(pos, &mut saved);
                pending.insert(*pos, saved);
                if expected != destination {
                    self.bump_block_change_gen(pos);
                }
                chunk.mark_dirty(true);
                true
            })
            .unwrap_or(false);
        if !committed {
            return false;
        }
        self.on_block_state_set(pos, expected, destination, BlockFlags::NOTIFY_ALL, true);
        true
    }

    /// Like [`Self::get_block_entity_nbt`], for a caller already inside `read_chunk_sync`
    /// of the chunk holding `block_pos`. Reading that chunk again could deadlock.
    pub fn get_block_entity_nbt_in_chunk(
        &self,
        chunk: &ChunkData,
        block_pos: &BlockPos,
    ) -> Option<NbtCompound> {
        if let Some(entity) = self.get_live_block_entity(block_pos) {
            return Some(block_entity_nbt(entity.as_ref()));
        }
        chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(block_pos)
            .cloned()
    }

    fn weak_self(&self) -> Option<Weak<Self>> {
        self.server.upgrade().and_then(|server| {
            server
                .worlds
                .load()
                .iter()
                .find(|world| world.uuid == self.uuid)
                .map(Arc::downgrade)
        })
    }

    /// Vanilla `MovingPistonBlock.getCollisionShape`, block-local: the moved block at its
    /// current offset.
    #[must_use]
    pub fn moving_piston_collision_shapes(&self, pos: &BlockPos) -> Vec<BoundingBox> {
        self.get_block_entity(pos)
            .as_deref()
            .and_then(PistonBlockEntity::from_entity)
            .map(PistonBlockEntity::collision_shapes)
            .unwrap_or_default()
    }

    /// The block entity at `block_pos` if it is live, without restoring it from the chunk.
    #[must_use]
    pub fn get_live_block_entity(&self, block_pos: &BlockPos) -> Option<Arc<dyn BlockEntity>> {
        self.block_entities
            .get(&block_pos.chunk_position())
            .and_then(|entities| entities.get(block_pos).cloned())
    }

    pub(crate) fn save_heart_link(
        &self,
        heart: &crate::block::entities::creaking_heart::CreakingHeartBlockEntity,
    ) {
        let pos = heart.get_position();
        let chunk_pos = pos.chunk_position();
        self.level.read_chunk_sync(&chunk_pos, |chunk| {
            loop {
                // Read the heart outside the pending lock, as in write_block_entities_to_chunk.
                let revision = chunk.block_entity_snapshot_revision.load(Ordering::Acquire);
                let uuid = heart.creaking_uuid();
                let mut pending = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if chunk.block_entity_snapshot_revision.load(Ordering::Relaxed) != revision {
                    continue;
                }
                let Some(live) = self.block_entities.get(&chunk_pos) else {
                    return;
                };
                if !live
                    .get(&pos)
                    .is_some_and(|entity| std::ptr::addr_eq(entity.as_ref(), heart))
                {
                    return;
                }
                if let Some(tag) = pending.get_mut(&pos) {
                    tag.child_tags.remove("creaking_uuid");
                    if let Some(uuid) = uuid {
                        tag.put_uuid("creaking", uuid);
                    } else {
                        tag.child_tags.remove("creaking");
                    }
                    chunk
                        .block_entity_snapshot_revision
                        .fetch_add(1, Ordering::Release);
                    chunk.mark_dirty(true);
                }
                break;
            }
        });
    }

    pub(crate) fn get_block_entity_if_chunk_loaded(&self, pos: &BlockPos) -> BlockEntityLookup {
        if !self.is_in_build_limit(*pos) {
            return BlockEntityLookup::Loaded(None);
        }
        let Some(state) = self.get_block_state_id_if_loaded(pos) else {
            return BlockEntityLookup::Unloaded;
        };
        if !state.to_block().has_block_entity() {
            return BlockEntityLookup::Loaded(None);
        }
        let chunk_pos = pos.chunk_position();
        let mut entity = self.get_block_entity(pos);
        if entity.is_none()
            && state.to_block() == &Block::CREAKING_HEART
            && pumpkin_data::block_properties::CreakingHeartLikeProperties::from_state_id(state)
                .natural
            // A malformed saved record is not a missing generated heart. Leave
            // it intact and avoid recovering unrelated hearts on this lookup.
            && self.level.read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains_key(pos)
            }) == Some(false)
        {
            // Protectors can load before their home chunk becomes active.
            self.recover_creaking_hearts(chunk_pos);
            entity = self.get_block_entity(pos);
        }
        if self.level.is_chunk_loaded(&chunk_pos) {
            BlockEntityLookup::Loaded(entity)
        } else {
            BlockEntityLookup::Unloaded
        }
    }

    fn recover_creaking_hearts(&self, pos: Vector2<i32>) {
        let Some((scheduled, unchecked)) = self.level.read_chunk_sync(&pos, |chunk| {
            crate::block::entities::creaking_heart::recover_generated_hearts(chunk)
        }) else {
            return;
        };
        if scheduled {
            self.level.chunks_with_scheduled_ticks.insert(pos);
        }
        for heart in unchecked {
            crate::block::blocks::creaking_heart::CreakingHeartBlock::restore_support_check(
                self, heart,
            );
        }
    }

    pub fn get_block_entity(&self, block_pos: &BlockPos) -> Option<Arc<dyn BlockEntity>> {
        let _mutation = self.block_mutation();
        let chunk_pos = block_pos.chunk_position();
        if let Some(entity) = self
            .block_entities
            .get(&chunk_pos)
            .and_then(|m| m.get(block_pos).cloned())
        {
            return Some(entity);
        }

        match container_conversion::pending(self, *block_pos, false) {
            container_conversion::Outcome::Pass => {}
            container_conversion::Outcome::Deferred => {
                self.pending_block_entity_migrations.push(chunk_pos);
                return None;
            }
            container_conversion::Outcome::Converted => {
                return self
                    .block_entities
                    .get(&chunk_pos)
                    .and_then(|entities| entities.get(block_pos).cloned());
            }
        }

        // Serialize lazy publication with replacement/removal and snapshots.
        // Do not resurrect a copied pending record after it has been removed.
        let relative = block_pos.chunk_relative_position();
        let (entity, inserted) = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let pending = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entity) = self
                    .block_entities
                    .get(&chunk_pos)
                    .and_then(|entities| entities.get(block_pos).cloned())
                {
                    return Some((entity, false));
                }
                let nbt = pending.get(block_pos)?;
                let state = chunk.section.get_block_absolute_y(
                    relative.x as usize,
                    relative.y,
                    relative.z as usize,
                )?;
                if let Some(id) = nbt.get_string("id")
                    && pumpkin_data::content::entity_name(id).is_some()
                    && pumpkin_data::content::state(state.as_u32()).and_then(|entry| entry.entity)
                        != Some(id)
                {
                    return None;
                }
                let entity = block_entity_from_nbt(nbt)?;
                if let Some(weak) = self.weak_self() {
                    entity.set_world(weak);
                }
                if let Some(custom_data) = nbt
                    .get_compound("PumpkinCustomData")
                    .or_else(|| nbt.get_compound("BukkitValues"))
                {
                    self.custom_block_entity_data
                        .insert(*block_pos, custom_data.clone());
                } else {
                    self.custom_block_entity_data.remove(block_pos);
                }
                self.native_block_entity_identities.remove(block_pos);
                self.block_entities
                    .entry(chunk_pos)
                    .or_default()
                    .insert(*block_pos, entity.clone());
                self.track_tickable_block_entity(chunk_pos, *block_pos, &entity);
                Some((entity, true))
            })
            .flatten()?;
        if inserted
            && entity
                .as_any()
                .is::<crate::block::entities::content::ContentBlockEntity>()
        {
            crate::block::entities::content::notify(
                self,
                *block_pos,
                crate::block::entities::content::Change::Loaded(self.get_block_state_id(block_pos)),
            );
        }
        Some(entity)
    }

    /// Returns an existing block entity at `block_pos`, or lazily materializes one when the
    /// loaded block state is a lazy custom content block entity.
    ///
    /// Lazily materialized entities are inserted into both the live map and the chunk's pending
    /// map (keeping checkpoint/CAS invariants consistent) without marking the chunk dirty until
    /// actual data is written.
    #[must_use]
    pub fn ensure_content_block_entity(
        &self,
        block_pos: &BlockPos,
    ) -> Option<Arc<dyn BlockEntity>> {
        if let Some(entity) = self.get_block_entity(block_pos) {
            return Some(entity);
        }
        let chunk_pos = block_pos.chunk_position();
        let relative = block_pos.chunk_relative_position();
        let outcome = {
            let _mutation = self.block_mutation();
            self.level
                .read_chunk_sync(&chunk_pos, |chunk| {
                    let mut pending = chunk
                        .pending_block_entities
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(entity) = self
                        .block_entities
                        .get(&chunk_pos)
                        .and_then(|entities| entities.get(block_pos).cloned())
                    {
                        return Ok(Some(entity));
                    }
                    let Some(state) = chunk.section.get_block_absolute_y(
                        relative.x as usize,
                        relative.y,
                        relative.z as usize,
                    ) else {
                        return Ok(None);
                    };
                    let Some(entry) = pumpkin_data::content::state(state.as_u32()) else {
                        return Ok(None);
                    };
                    if !entry.lazy_entity {
                        return Ok(None);
                    }
                    let Some(id) = entry.entity else {
                        return Ok(None);
                    };
                    if pending.get(block_pos).and_then(|nbt| nbt.get_string("id")) == Some(id) {
                        return Err(());
                    }
                    let entity: Arc<dyn BlockEntity> = Arc::new(
                        crate::block::entities::content::ContentBlockEntity::new(id, *block_pos),
                    );
                    if let Some(weak) = self.weak_self() {
                        entity.set_world(weak);
                    }
                    let saved = block_entity_nbt(entity.as_ref());
                    pending.insert(*block_pos, saved);
                    self.block_entities
                        .entry(chunk_pos)
                        .or_default()
                        .insert(*block_pos, entity.clone());
                    self.track_tickable_block_entity(chunk_pos, *block_pos, &entity);
                    Ok(Some(entity))
                })
                .unwrap_or(Ok(None))
        };
        match outcome {
            Ok(entity) => entity,
            Err(()) => self.get_block_entity(block_pos),
        }
    }

    fn bedrock_block_entity_data(
        &self,
        state_id: BlockStateId,
        position: BlockPos,
    ) -> Option<NbtCompound> {
        self.get_block_entity(&position)?
            .bedrock_block_actor_data(state_id)
    }

    /// Builds Bedrock block actor tags that are not represented by Java block states alone.
    pub fn bedrock_chunk_block_actors(&self, chunk: &ChunkData) -> Vec<NbtCompound> {
        let chunk_pos = Vector2::new(chunk.x, chunk.z);
        let live_entities: FxHashMap<_, _> = self
            .block_entities
            .get(&chunk_pos)
            .map(|entities| {
                entities
                    .iter()
                    .map(|(position, entity)| (*position, entity.clone()))
                    .collect()
            })
            .unwrap_or_default();
        // The block writer locks sections before pending NBT. Release the pending
        // lock before reading any state, including for live actors.
        let pending: Vec<_> = chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(position, _)| !live_entities.contains_key(position))
            .map(|(position, nbt)| (*position, nbt.clone()))
            .collect();

        live_entities
            .iter()
            .filter_map(|(position, entity)| {
                let relative = position.chunk_relative_position();
                chunk
                    .section
                    .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize)
                    .and_then(|state_id| {
                        bedrock_chest_block_actor(state_id, *position)
                            .or_else(|| entity.bedrock_block_actor_data(state_id))
                    })
            })
            .chain(pending.iter().filter_map(|(position, nbt)| {
                let relative = position.chunk_relative_position();
                let state_id = chunk.section.get_block_absolute_y(
                    relative.x as usize,
                    relative.y,
                    relative.z as usize,
                )?;
                bedrock_chest_block_actor(state_id, *position)
                    .or_else(|| block_entity_from_nbt(nbt)?.bedrock_block_actor_data(state_id))
            }))
            .collect()
    }

    // The caller transfers an owned entity; keep a reference for notifications
    // after the conditional insertion.
    #[allow(clippy::needless_pass_by_value)]
    pub fn add_block_entity(&self, block_entity: Arc<dyn BlockEntity>) {
        self.add_block_entity_inner(&block_entity, false);
    }

    fn add_block_entity_inner(&self, block_entity: &Arc<dyn BlockEntity>, preserve_metadata: bool) {
        let _mutation = self.block_mutation();
        if block_entity.needs_world_ref()
            && let Some(weak) = self.weak_self()
        {
            block_entity.set_world(weak);
        }
        let block_pos = block_entity.get_position();
        let chunk_pos = block_pos.chunk_position();
        let block_entity_nbt = block_entity.update_packet_nbt();
        // Network update NBT is deliberately incomplete (for example, chests
        // omit deferred loot metadata). Never use it as the persisted record.
        let full_nbt = block_entity
            .eager_pending_nbt()
            .then(|| self::block_entity_nbt(block_entity.as_ref()));

        // Both representations change together under the pending-record lock.
        if self
            .with_cached_chunk(&chunk_pos, |chunk| {
                let mut pending = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut entities = self.block_entities.entry(chunk_pos).or_default();
                if !entities
                    .get(&block_pos)
                    .is_some_and(|old| Arc::ptr_eq(old, block_entity))
                {
                    chunk.retire_ordered_bed_save_identity(&block_pos);
                    self.native_block_entity_identities.remove(&block_pos);
                    if !preserve_metadata {
                        self.custom_block_entity_data.remove(&block_pos);
                    }
                }
                entities.insert(block_pos, block_entity.clone());
                self.track_tickable_block_entity(chunk_pos, block_pos, block_entity);
                if let Some(mut saved) = full_nbt {
                    self.copy_block_entity_metadata(&block_pos, &mut saved);
                    pending.insert(block_pos, saved);
                } else if !pending.is_empty() {
                    pending.remove(&block_pos);
                }
                if !chunk.is_dirty() {
                    chunk.mark_dirty(true);
                }
            })
            .is_none()
        {
            let mut entities = self.block_entities.entry(chunk_pos).or_default();
            if !entities
                .get(&block_pos)
                .is_some_and(|old| Arc::ptr_eq(old, block_entity))
            {
                self.native_block_entity_identities.remove(&block_pos);
                if !preserve_metadata {
                    self.custom_block_entity_data.remove(&block_pos);
                }
            }
            entities.insert(block_pos, block_entity.clone());
            self.track_tickable_block_entity(chunk_pos, block_pos, block_entity);
        }
        if MovingBlocks::is_moving_block(block_entity.as_ref()) {
            self.moving_blocks.track(block_pos);
        }

        if let Some(nbt) = block_entity_nbt
            && self.has_watching_player(chunk_pos)
        {
            let bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed();
            self.broadcast_to_chunk(
                chunk_pos,
                &CBlockEntityData::new(
                    block_entity.get_position(),
                    VarInt(block_entity.get_id() as i32),
                    bytes.as_ref().into(),
                ),
            );
        }

        if self.has_bedrock_players() {
            let state = self.get_block_state(&block_pos);
            if let Some(data) = bedrock_chest_block_actor(state.id, block_pos)
                .or_else(|| block_entity.bedrock_block_actor_data(state.id))
            {
                self.broadcast_to_chunk_bedrock(chunk_pos, &CBlockActorData::new(block_pos, data));
            }
        }
    }

    pub fn add_block_entity_nbt(&self, block_pos: BlockPos, nbt: &NbtCompound) {
        let _mutation = self.block_mutation();
        if self
            .level
            .read_chunk_sync(&block_pos.chunk_position(), |chunk| {
                let mut pending = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut saved = nbt.clone();
                self.copy_block_entity_metadata(&block_pos, &mut saved);
                pending.insert(block_pos, saved);
                chunk.mark_dirty(true);
            })
            .is_some()
        {
            self.pending_block_entity_migrations
                .push(block_pos.chunk_position());
        }
    }

    /// Updates a live block entity's persisted NBT snapshot without cloning `nbt` or queueing a
    /// pending-entity migration scan when the entity is already live without a loot table.
    pub fn sync_live_block_entity_nbt(&self, block_pos: BlockPos, mut nbt: NbtCompound) {
        let _mutation = self.block_mutation();
        let chunk_pos = block_pos.chunk_position();
        let inserted = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                let mut pending = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.copy_block_entity_metadata(&block_pos, &mut nbt);
                pending.insert(block_pos, nbt);
                chunk.mark_dirty(true);
            })
            .is_some();
        if inserted {
            let needs_migration = self
                .block_entities
                .get(&chunk_pos)
                .and_then(|entities| {
                    entities
                        .get(&block_pos)
                        .map(|entity| entity.has_loot_table())
                })
                .unwrap_or(true);
            if needs_migration {
                self.pending_block_entity_migrations.push(chunk_pos);
            }
        }
    }

    pub(crate) fn sync_tickable_block_entity(
        &self,
        chunk_pos: Vector2<i32>,
        pos: BlockPos,
        entity: Option<&Arc<dyn BlockEntity>>,
    ) {
        if let Some(entity) = entity {
            self.track_tickable_block_entity(chunk_pos, pos, entity);
        } else {
            self.untrack_tickable_block_entity(chunk_pos, &pos);
        }
    }

    pub(crate) fn track_tickable_block_entity(
        &self,
        chunk_pos: Vector2<i32>,
        pos: BlockPos,
        entity: &Arc<dyn BlockEntity>,
    ) {
        if entity.game_event_listener().is_some() {
            self.has_seen_block_game_event_listener
                .store(true, Ordering::Release);
            let mut listeners = self
                .block_game_event_listeners
                .entry(chunk_pos)
                .or_default();
            if listeners.insert(pos, Arc::clone(entity)).is_none() {
                self.block_game_event_listener_count
                    .fetch_add(1, Ordering::Release);
            }
        } else {
            self.untrack_block_game_event_listener(chunk_pos, &pos);
        }

        if MovingBlocks::is_moving_block(entity.as_ref()) {
            self.moving_blocks.track_restored(pos);
        } else {
            self.moving_blocks.untrack(&pos);
        }
        if entity.may_tick() {
            self.tickable_block_entities
                .entry(chunk_pos)
                .or_default()
                .insert(pos, Arc::clone(entity));
            self.tickable_be_gen.fetch_add(1, Ordering::Release);
        } else {
            self.remove_tickable_block_entity_entry(chunk_pos, &pos);
        }
    }

    fn untrack_block_game_event_listener(&self, chunk_pos: Vector2<i32>, pos: &BlockPos) {
        let became_empty = self
            .block_game_event_listeners
            .get_mut(&chunk_pos)
            .is_some_and(|mut entries| {
                if entries.remove(pos).is_some() {
                    self.block_game_event_listener_count
                        .fetch_sub(1, Ordering::Release);
                    entries.is_empty()
                } else {
                    false
                }
            });
        if became_empty {
            self.block_game_event_listeners
                .remove_if(&chunk_pos, |_, entries| entries.is_empty());
        }
    }

    pub(crate) fn untrack_tickable_block_entity(&self, chunk_pos: Vector2<i32>, pos: &BlockPos) {
        self.moving_blocks.untrack(pos);
        self.untrack_block_game_event_listener(chunk_pos, pos);
        self.remove_tickable_block_entity_entry(chunk_pos, pos);
    }

    fn remove_tickable_block_entity_entry(&self, chunk_pos: Vector2<i32>, pos: &BlockPos) {
        let mut removed = false;
        let became_empty = self
            .tickable_block_entities
            .get_mut(&chunk_pos)
            .is_some_and(|mut entities| {
                removed = entities.remove(pos).is_some();
                removed && entities.is_empty()
            });
        if became_empty {
            self.tickable_block_entities
                .remove_if(&chunk_pos, |_, entities| entities.is_empty());
        }
        if removed {
            self.tickable_be_gen.fetch_add(1, Ordering::Release);
        }
    }

    pub fn remove_block_entity(&self, block_pos: &BlockPos) {
        let _mutation = self.block_mutation();
        if self
            .get_block_state_id_if_loaded(block_pos)
            .is_some_and(is_protected_cell)
        {
            return;
        }
        self.remove_block_entity_unchecked(block_pos);
    }

    fn remove_block_entity_unchecked(&self, block_pos: &BlockPos) {
        let _mutation = self.block_mutation();
        let chunk_pos = block_pos.chunk_position();
        // The NBT copy also serves lazy loading; leaving it revives removed entities.
        let remove_live = || {
            let (removed, became_empty) =
                self.block_entities
                    .get_mut(&chunk_pos)
                    .map_or((false, false), |mut entities| {
                        let removed = entities.remove(block_pos).is_some();
                        (removed, removed && entities.is_empty())
                    });
            if became_empty {
                self.block_entities
                    .remove_if(&chunk_pos, |_, entities| entities.is_empty());
            }
            if removed {
                self.untrack_tickable_block_entity(chunk_pos, block_pos);
            }
            removed
        };
        let removed = self
            .with_cached_chunk(&chunk_pos, |chunk| {
                let mut pending = chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let removed_pending = !pending.is_empty() && pending.remove(block_pos).is_some();
                let removed = remove_live() || removed_pending;
                if removed {
                    chunk.retire_ordered_bed_save_identity(block_pos);
                    self.clear_block_entity_metadata(block_pos);
                    if !chunk.is_dirty() {
                        chunk.mark_dirty(true);
                    }
                }
                removed
            })
            .unwrap_or_else(|| {
                let removed = remove_live();
                if removed {
                    self.clear_block_entity_metadata(block_pos);
                }
                removed
            });
        let _ = removed;
    }

    #[cfg(feature = "gametest")]
    fn index_test_instance_pois(&self, chunk_pos: Vector2<i32>) {
        let positions = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .filter_map(|(pos, nbt)| {
                        (nbt.get_string("id")
                            == Some(
                                crate::block::entities::test_instance_block::TestInstanceBlockBlockEntity::ID,
                            ))
                        .then_some(*pos)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if positions.is_empty() {
            return;
        }
        let mut poi = self
            .portal_poi
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pos in positions {
            poi.add_poi(pos, PoiType::TestInstance);
        }
    }

    /// Requeue already loaded ticking chunks for deferred block entity checks.
    /// This does not load chunks or wake inventories on the calling thread.
    pub fn queue_loaded_block_entity_migrations(&self, area: Option<(Vector2<i32>, u32)>) -> usize {
        let active = self
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut queued = 0;
        for &pos in active.iter() {
            if area.is_some_and(|(center, radius)| {
                pos.x.abs_diff(center.x) > radius || pos.y.abs_diff(center.y) > radius
            }) || !self.level.is_chunk_loaded(&pos)
            {
                continue;
            }
            self.pending_block_entity_migrations.push(pos);
            queued += 1;
        }
        queued
    }

    /// Returns `true` when at least one container conversion deferred waiting on
    /// neighboring chunks to finish loading.
    fn migrate_pending_block_entities(&self, chunk_pos: Vector2<i32>) -> bool {
        const MAX_MIGRATIONS_PER_CHUNK_TICK: usize = 16;
        let conversion_installed = container_conversion::is_installed();
        let existing_map = self.block_entities.get(&chunk_pos);
        let mut positions: Vec<BlockPos> = self
            .level
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk
                    .pending_block_entities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .keys()
                    .copied()
                    .filter(|pos| {
                        existing_map
                            .as_deref()
                            .and_then(|m| m.get(pos))
                            .is_none_or(|entity| conversion_installed && entity.has_loot_table())
                    })
                    .collect()
            })
            .unwrap_or_default();
        drop(existing_map);
        if positions.is_empty() {
            return false;
        }
        // Bound the number of expensive conversion callbacks per active-chunk
        // tick. Iteration must be stable: selecting the first 16 keys of a
        // randomized hash map would starve any pending record after those keys
        // whenever the earlier records defer. Process a deterministic rotating
        // window of 16 positions and retain a retry while this chunk has more.
        positions.sort_unstable_by_key(|pos| (pos.0.y, pos.0.x, pos.0.z));
        let count = positions.len();
        let start = if count > MAX_MIGRATIONS_PER_CHUNK_TICK {
            // Advance a whole batch each tick so consecutive windows do not
            // spend their migration budget on the same saved entities.
            let phase = usize::try_from(self.get_world_age().max(0)).unwrap_or(0) % count;
            (phase * MAX_MIGRATIONS_PER_CHUNK_TICK) % count
        } else {
            0
        };
        if count > MAX_MIGRATIONS_PER_CHUNK_TICK {
            self.pending_block_entity_migrations.push(chunk_pos);
        }
        let mut deferred = false;
        for offset in 0..count.min(MAX_MIGRATIONS_PER_CHUNK_TICK) {
            let index = (start + offset) % count;
            let pos = positions[index];
            let already_loaded = self
                .block_entities
                .get(&chunk_pos)
                .and_then(|m| m.get(&pos).cloned());
            if let Some(entity) = already_loaded {
                if entity.has_loot_table() {
                    container_conversion::live(self, &entity, true);
                }
            } else {
                match container_conversion::pending(self, pos, true) {
                    container_conversion::Outcome::Deferred => {
                        deferred = true;
                    }
                    container_conversion::Outcome::Converted => {}
                    container_conversion::Outcome::Pass => {
                        if let Some(entity) = self.get_block_entity(&pos) {
                            self.update_block_entity(&entity);
                        }
                    }
                }
            }
        }
        deferred
    }

    pub fn update_block_entity(&self, block_entity: &Arc<dyn BlockEntity>) {
        let _mutation = self.block_mutation();
        let block_pos = block_entity.get_position();
        let chunk_pos = block_pos.chunk_position();
        // An old entity's tick may finish after a replacement. Do not
        // publish its update or resurrect its saved record.
        if self.level.read_chunk_sync(&chunk_pos, |chunk| {
            self.persist_current_block_entity(chunk, block_entity)
        }) != Some(true)
        {
            return;
        }
        if let Some(nbt) = block_entity.update_packet_nbt() {
            let bytes = pumpkin_nbt::Nbt::from(nbt).write_unnamed();
            self.broadcast_to_chunk(
                chunk_pos,
                &CBlockEntityData::new(
                    block_entity.get_position(),
                    VarInt(block_entity.get_id() as i32),
                    bytes.as_ref().into(),
                ),
            );
        }

        let state = self.get_block_state(&block_pos);
        if let Some(data) = bedrock_chest_block_actor(state.id, block_pos)
            .or_else(|| block_entity.bedrock_block_actor_data(state.id))
        {
            self.broadcast_to_chunk_bedrock(chunk_pos, &CBlockActorData::new(block_pos, data));
        }
    }

    pub fn spawn_structure_entity(
        self: &Arc<Self>,
        mut nbt: NbtCompound,
        biome: Option<&'static Biome>,
        finalize: bool,
    ) {
        nbt.child_tags.remove("UUID");
        let explicit_variant = nbt.get_string("variant").map(ToString::to_string);
        if let Some(entity) = load_static_entity_from_nbt(&nbt, Vector3::default(), self) {
            if finalize && let Some(mob) = entity.get_mob() {
                let biome =
                    biome.unwrap_or_else(|| self.get_biome(&entity.get_entity().block_pos.load()));
                // Apply worldgen biome before `finalize_spawn` for one-shot biome mobs
                // (e.g. Villager) and after for mobs whose `finalize_spawn` reads `world.get_biome`
                // on an unloaded chunk.
                mob.finalize_spawn_in_biome(biome);
                mob.finalize_spawn(
                    self,
                    crate::entity::mob::spawn::EntitySpawnReason::Structure,
                    None,
                );
                mob.finalize_spawn_in_biome(biome);
                if let Some(variant) = explicit_variant.as_deref() {
                    mob.mob_set_variant_name(variant);
                }
            }
            self.spawn_entity(entity);
        }
    }

    #[must_use]
    pub fn intersects_aabb_with_hit(
        from: Vector3<f64>,
        to: Vector3<f64>,
        min: Vector3<f64>,
        max: Vector3<f64>,
    ) -> Option<(f64, BlockDirection, Vector3<f64>)> {
        let dir = to.sub(&from);
        let mut tmin: f64 = 0.0;
        let mut tmax: f64 = 1.0;

        let mut hit_axis = None;
        let mut hit_is_min = false;

        macro_rules! check_axis {
            ($axis:ident, $dir_axis:ident, $min_axis:ident, $max_axis:ident) => {{
                if dir.$dir_axis.abs() < 1e-8 {
                    if from.$dir_axis < min.$min_axis || from.$dir_axis > max.$max_axis {
                        return None;
                    }
                } else {
                    let inv_d = 1.0 / dir.$dir_axis;
                    let t_near = (min.$min_axis - from.$dir_axis) * inv_d;
                    let t_far = (max.$max_axis - from.$dir_axis) * inv_d;

                    let (t_entry, t_exit, is_min_face) = if inv_d >= 0.0 {
                        (t_near, t_far, true)
                    } else {
                        (t_far, t_near, false)
                    };

                    if t_entry > tmin {
                        tmin = t_entry;
                        hit_axis = Some(stringify!($axis));
                        hit_is_min = is_min_face;
                    }
                    tmax = tmax.min(t_exit);
                    if tmax < tmin {
                        return None;
                    }
                }
            }};
        }

        check_axis!(x, x, x, x);
        check_axis!(y, y, y, y);
        check_axis!(z, z, z, z);

        if tmax < 0.0 || tmin > 1.0 {
            return None;
        }

        let direction = match (hit_axis, hit_is_min) {
            (Some("x"), true) => BlockDirection::West,
            (Some("x"), false) => BlockDirection::East,
            (Some("y"), true) => BlockDirection::Down,
            (Some("y"), false) => BlockDirection::Up,
            (Some("z"), true) => BlockDirection::North,
            (Some("z"), false) => BlockDirection::South,
            _ => {
                if dir.y < 0.0 {
                    BlockDirection::Up
                } else if dir.y > 0.0 {
                    BlockDirection::Down
                } else {
                    BlockDirection::North
                }
            }
        };

        let t_hit = tmin.max(0.0);
        let hit_pos = from + dir * t_hit;
        Some((t_hit, direction, hit_pos))
    }

    /// Clips the segment against the outline shapes of `state`. A shapeless block,
    /// air above all, cannot be hit.
    fn clip_outline_shapes(
        state: &BlockState,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<(BlockDirection, Vector3<f64>)> {
        let mut closest_hit: Option<(f64, BlockDirection, Vector3<f64>)> = None;

        for shape in state.get_block_outline_shapes_at(block_pos) {
            let world_min = shape.min.add(&block_pos.0.to_f64());
            let world_max = shape.max.add(&block_pos.0.to_f64());

            if let Some((t, dir, hit_pos)) =
                Self::intersects_aabb_with_hit(from, to, world_min, world_max)
                && closest_hit
                    .as_ref()
                    .is_none_or(|(closest_t, _, _)| t < *closest_t)
            {
                closest_hit = Some((t, dir, hit_pos));
            }
        }

        closest_hit.map(|(_, dir, hit_pos)| (dir, hit_pos))
    }

    pub fn ray_outline_check_detailed(
        &self,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> Option<(BlockDirection, Vector3<f64>)> {
        Self::clip_outline_shapes(self.get_block_state(block_pos), block_pos, from, to)
    }

    fn ray_outline_check(
        &self,
        block_pos: &BlockPos,
        from: Vector3<f64>,
        to: Vector3<f64>,
    ) -> (bool, Option<BlockDirection>) {
        if let Some((dir, _)) = self.ray_outline_check_detailed(block_pos, from, to) {
            (true, Some(dir))
        } else {
            let state = self.get_block_state(block_pos);
            if state.outline_shapes.is_empty() {
                (true, None)
            } else {
                (false, None)
            }
        }
    }

    /// Traces a ray through the world, testing blocks and fluids according to `context`.
    /// Vanilla: `BlockGetter.clip(ClipContext)`.
    pub fn clip(
        &self,
        context: &pumpkin_world::clip::ClipContext,
    ) -> pumpkin_world::clip::BlockHitResult {
        pumpkin_world::clip::clip(self, context)
    }

    /// Like [`Self::clip`], but a ray leaving the world border stops at it. The flag says whether
    /// the hit is the border rather than a block.
    pub fn clip_including_border(
        &self,
        context: &pumpkin_world::clip::ClipContext,
    ) -> (pumpkin_world::clip::BlockHitResult, bool) {
        let hit = self.clip(context);
        let Ok(border) = self.worldborder.lock() else {
            return (hit, false);
        };
        let from = context.from;
        if !border.is_within_bounds(from.x, from.z, 0.0)
            || border.is_within_bounds(hit.location.x, hit.location.z, 0.0)
        {
            return (hit, false);
        }
        let delta = hit.location - from;
        let location = border.clamp_to_bounds(hit.location);
        let border_hit = pumpkin_world::clip::BlockHitResult::hit(
            location,
            BlockDirection::get_nearest(delta.x, delta.y, delta.z),
            BlockPos::floored(location.x, location.y, location.z),
            false,
        );
        (border_hit, true)
    }

    pub fn ray_trace_block(
        &self,
        start_pos: Vector3<f64>,
        end_pos: Vector3<f64>,
        include_fluids: bool,
    ) -> Option<(BlockPos, BlockDirection, Vector3<f64>)> {
        let fluid = if include_fluids {
            pumpkin_world::clip::ClipFluid::Any
        } else {
            pumpkin_world::clip::ClipFluid::None
        };
        let hit = self.clip(&pumpkin_world::clip::ClipContext::new(
            start_pos,
            end_pos,
            pumpkin_world::clip::ClipBlock::Outline,
            fluid,
        ));
        if hit.is_miss {
            None
        } else {
            Some((hit.block_pos, hit.direction, hit.location))
        }
    }

    pub fn ray_trace_entities(
        &self,
        start: Vector3<f64>,
        end: Vector3<f64>,
    ) -> Vec<(Arc<dyn EntityBase>, Vector3<f64>, f64)> {
        if start == end {
            return Vec::new();
        }

        let min_x = start.x.min(end.x) - 1.0;
        let max_x = start.x.max(end.x) + 1.0;
        let min_y = start.y.min(end.y) - 1.0;
        let max_y = start.y.max(end.y) + 1.0;
        let min_z = start.z.min(end.z) - 1.0;
        let max_z = start.z.max(end.z) + 1.0;
        let ray_box = BoundingBox::new(
            Vector3::new(min_x, min_y, min_z),
            Vector3::new(max_x, max_y, max_z),
        );

        let mut hits = Vec::new();

        for entity in self.entity_index.query(&self.entities, ray_box) {
            let bb = entity.get_entity().bounding_box.load();
            if let Some((t, _, hit_pos)) =
                Self::intersects_aabb_with_hit(start, end, bb.min, bb.max)
            {
                let distance = (hit_pos - start).length();
                hits.push((entity, hit_pos, distance, t));
            }
        }

        for player in self
            .entity_index
            .query_players(self.players.load_full(), ray_box)
        {
            let bb = player.get_entity().bounding_box.load();
            if let Some((t, _, hit_pos)) =
                Self::intersects_aabb_with_hit(start, end, bb.min, bb.max)
            {
                let distance = (hit_pos - start).length();
                hits.push((player as Arc<dyn EntityBase>, hit_pos, distance, t));
            }
        }

        hits.sort_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal));
        hits.into_iter()
            .map(|(ent, hit_pos, dist, _)| (ent, hit_pos, dist))
            .collect()
    }

    /// Returns the closest entity the segment from `start` to `end` hits, or
    /// `None`. Convenience wrapper over [`Self::ray_trace_entities`].
    pub fn ray_trace_entity(
        &self,
        start: Vector3<f64>,
        end: Vector3<f64>,
    ) -> Option<(Arc<dyn EntityBase>, Vector3<f64>, f64)> {
        self.ray_trace_entities(start, end).into_iter().next()
    }

    /// Traces the block grid from `start_pos` to `end_pos` (vanilla
    /// `Block.clip` semantics) and returns the first block the ray actually
    /// passes through whose outline collides and whose `hit_check` returns
    /// true, together with the direction reported for that hit. The start
    /// block is tested like any other; since the ray begins inside it, the
    /// reported direction there is a fallback rather than a true entry face.
    /// Returns `None` when nothing is hit or the ray starts and ends in the
    /// same block.
    pub fn raycast(
        self: &Arc<Self>,
        start_pos: Vector3<f64>,
        end_pos: Vector3<f64>,
        hit_check: impl Fn(&BlockPos, &Arc<Self>) -> bool,
    ) -> Option<(BlockPos, BlockDirection)> {
        if start_pos == end_pos {
            return None;
        }

        let adjust = -1.0e-7f64;
        let to = end_pos.lerp(&start_pos, adjust);
        let from = start_pos.lerp(&end_pos, adjust);

        let mut block = BlockPos::floored(from.x, from.y, from.z);

        if hit_check(&block, self) {
            let (collision, direction) = self.ray_outline_check(&block, from, to);
            if let Some(dir) = direction
                && collision
            {
                return Some((block, dir));
            }
        }

        let difference = to.sub(&from);

        let step = difference.sign();

        let delta = Vector3::new(
            if step.x == 0 {
                f64::MAX
            } else {
                (f64::from(step.x)) / difference.x
            },
            if step.y == 0 {
                f64::MAX
            } else {
                (f64::from(step.y)) / difference.y
            },
            if step.z == 0 {
                f64::MAX
            } else {
                (f64::from(step.z)) / difference.z
            },
        );

        let mut next = Vector3::new(
            delta.x
                * (if step.x > 0 {
                    1.0 - (from.x - from.x.floor())
                } else {
                    from.x - from.x.floor()
                }),
            delta.y
                * (if step.y > 0 {
                    1.0 - (from.y - from.y.floor())
                } else {
                    from.y - from.y.floor()
                }),
            delta.z
                * (if step.z > 0 {
                    1.0 - (from.z - from.z.floor())
                } else {
                    from.z - from.z.floor()
                }),
        );

        while next.x <= 1.0 || next.y <= 1.0 || next.z <= 1.0 {
            let block_direction = match (next.x, next.y, next.z) {
                (x, y, z) if x < y && x < z => {
                    block.0.x += step.x;
                    next.x += delta.x;
                    if step.x > 0 {
                        BlockDirection::West
                    } else {
                        BlockDirection::East
                    }
                }
                (_, y, z) if y < z => {
                    block.0.y += step.y;
                    next.y += delta.y;
                    if step.y > 0 {
                        BlockDirection::Down
                    } else {
                        BlockDirection::Up
                    }
                }
                _ => {
                    block.0.z += step.z;
                    next.z += delta.z;
                    if step.z > 0 {
                        BlockDirection::North
                    } else {
                        BlockDirection::South
                    }
                }
            };

            if hit_check(&block, self) {
                let (collision, direction) = self.ray_outline_check(&block, from, to);
                if collision {
                    if let Some(dir) = direction {
                        return Some((block, dir));
                    }
                    return Some((block, block_direction));
                }
            }
        }

        None
    }

    /// Broadcasts a packet to all players who currently have the target chunk loaded.
    pub fn broadcast_to_chunk<P: ClientPacket>(&self, chunk_pos: Vector2<i32>, packet: &P) {
        let players = self.players.load();

        let recipients = players.iter().filter(|p| {
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        Self::broadcast_java_players(packet, recipients);
    }

    pub fn broadcast_to_chunk_bedrock<P: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        packet: &P,
    ) {
        let players = self.players.load();
        let recipients = players.iter().filter_map(|player| {
            if player
                .watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
                && let ClientPlatform::Bedrock(client) = player.client.as_ref()
            {
                return Some(client);
            }
            None
        });
        Self::broadcast_bedrock_grouped(packet, recipients);
    }

    pub fn broadcast_to_chunk_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();

        let recipients = players.iter().filter(|p| {
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }

        Self::broadcast_java_clients(je_packet, java_recipients.into_iter());
        Self::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }

    /// Broadcasts a packet to chunk watchers, excluding specific players.
    pub fn broadcast_to_chunk_except<P: ClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        except: &[uuid::Uuid],
        packet: &P,
    ) {
        let players = self.players.load();

        let recipients = players.iter().filter(|p| {
            if except.contains(&p.get_entity().entity_uuid) {
                return false;
            }
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        Self::broadcast_java_players(packet, recipients);
    }

    pub fn broadcast_to_chunk_except_editioned<J: ClientPacket, B: BClientPacket>(
        &self,
        chunk_pos: Vector2<i32>,
        except: &[uuid::Uuid],
        je_packet: &J,
        be_packet: &B,
    ) {
        let players = self.players.load();
        let recipients = players.iter().filter(|p| {
            if except.contains(&p.get_entity().entity_uuid) {
                return false;
            }
            p.watched_section
                .load()
                .is_within_distance(chunk_pos.x, chunk_pos.y)
        });

        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();

        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }

        Self::broadcast_java_clients(je_packet, java_recipients.into_iter());
        Self::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }

    pub fn emit_game_event_kind(
        &self,
        kind: pumpkin_data::game_event::GameEvent,
        position: Vector3<f64>,
    ) {
        self.emit_game_event_kind_with_context(
            kind,
            position,
            &game_event::GameEventContext::new(None, None),
        );
    }

    /// Dispatch a known native event without allocating its id unless plugins are listening.
    pub(crate) fn emit_game_event_kind_with_context(
        &self,
        kind: pumpkin_data::game_event::GameEvent,
        position: Vector3<f64>,
        context: &game_event::GameEventContext<'_>,
    ) {
        if self.has_plugin_event(crate::plugin::EVENT_FLAG_GENERIC_GAME_EVENT) {
            self.emit_game_event_with_context(kind.name(), position, context);
        } else {
            self.post_game_event(kind, position, context);
        }
    }

    pub fn emit_game_event(&self, event_key: impl Into<String>, position: Vector3<f64>) {
        self.emit_game_event_with_context(
            event_key,
            position,
            &game_event::GameEventContext::new(None, None),
        );
    }

    pub fn emit_game_event_with_context(
        &self,
        event_key: impl Into<String>,
        position: Vector3<f64>,
        context: &game_event::GameEventContext<'_>,
    ) {
        let key = event_key.into();
        if self.has_plugin_event(crate::plugin::EVENT_FLAG_GENERIC_GAME_EVENT) {
            let mut event = crate::plugin::api::events::world::generic_game::GenericGameEvent::new(
                key, position,
            );
            if let Some(server) = self.server.upgrade() {
                event = server.plugin_manager.fire_blocking(&server, event);
            }
            if event.cancelled {
                return;
            }
            if let Some(kind) = pumpkin_data::game_event::GameEvent::from_name(&event.event_key) {
                self.post_game_event(kind, event.position, context);
            }
            return;
        }
        if let Some(kind) = pumpkin_data::game_event::GameEvent::from_name(&key) {
            self.post_game_event(kind, position, context);
        }
    }

    pub async fn unload(self: &Arc<Self>) {
        let event =
            crate::plugin::api::events::world::world_load::WorldUnloadEvent::new(self.clone());
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire(&server, event).await;
        }
    }

    async fn save_forced_chunks(&self) {
        let forced_chunks = self
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let folder = self.level.level_folder.dim_folder.clone();
        match tokio::task::spawn_blocking(move || {
            pumpkin_world::world_info::data_files::write_forced_chunks(&folder, forced_chunks)
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!("Failed to save forced chunks: {error}"),
            Err(error) => warn!("Failed to save forced chunks: {error}"),
        }
    }

    async fn snapshot_entities(&self, save_all_entities: bool, arena: &[Vector2<i32>]) {
        if save_all_entities {
            let entities = self.entities.load_full();
            self.save_entities_by_chunk(&entities, self.level.live_entity_chunk_positions(), false)
                .await;
        } else if !arena.is_empty() {
            let positions: FxHashSet<_> = arena.iter().copied().collect();
            let entities: Vec<_> = self
                .entities
                .load_full()
                .iter()
                .filter(|entity| positions.contains(&entity.get_entity().chunk_pos.load()))
                .cloned()
                .collect();
            self.save_entities_by_chunk(&entities, positions, false)
                .await;
        }
    }

    async fn snapshot_dragon_fight(
        &self,
        save_all_entities: bool,
    ) -> Result<Option<NbtCompound>, String> {
        let Some(mutex) = &self.dragon_fight else {
            self.snapshot_entities(save_all_entities, &[]).await;
            return Ok(None);
        };
        let lock = || {
            mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        // A crystal removal can invalidate the first snapshot. Retry once for the
        // aborted ritual, but never wait on a plugin that is itself calling save-all.
        for _ in 0..2 {
            let (revision, data, arena) = {
                let fight = lock();
                if fight.arena_updates != 0 {
                    return Err("Dragon arena update in progress".into());
                }
                let arena = if fight.is_respawning() || fight.arena_revision != 0 {
                    fight.arena_chunks().collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                (fight.arena_revision, fight.save(), arena)
            };
            self.snapshot_entities(save_all_entities, &arena).await;
            if !arena.is_empty() {
                self.level
                    .save_chunk_snapshot(&arena)
                    .await
                    .map_err(|err| format!("Failed to save dragon arena: {err}"))?;
            }
            let mut fight = lock();
            if fight.arena_revision == revision && fight.arena_updates == 0 {
                fight.arena_revision = 0;
                if !fight.is_respawning() {
                    fight.respawn_crystals.clear();
                }
                return Ok(Some(data));
            }
        }
        Err("Dragon arena changed during save".into())
    }

    async fn save_dimension_data(&self, save_all_entities: bool) -> Result<(), String> {
        self.write_dimension_data(save_all_entities).await?;
        if self.dragon_fight.is_none()
            && self.dimension.minecraft_name == Dimension::THE_END.minecraft_name
        {
            return Err("Dragon fight disabled because its save could not be loaded".into());
        }
        Ok(())
    }

    async fn write_dimension_data(&self, save_all_entities: bool) -> Result<(), String> {
        let _save_guard = self.dimension_data_save_lock.lock().await;
        // A raid write failure must not skip entity or dragon checkpoints on shutdown.
        let raids = self.save_raids().await;
        let snapshot = {
            // Activation, unloading and durable travel all use the same checkpoint gate.
            let _gate = self.level.lock_entity_checkpoint().await;
            self.snapshot_dragon_fight(save_all_entities).await?
        };
        if let Some(data) = snapshot {
            let folder = self.level.level_folder.dim_folder.clone();
            tokio::task::spawn_blocking(move || {
                pumpkin_world::world_info::data_files::write_saved_data(
                    &folder,
                    dragon_fight::SAVE_FILE,
                    data,
                )
            })
            .await
            .map_err(|err| format!("Dimension save task failed: {err}"))?
            .map_err(|err| format!("Failed to save dragon fight: {err}"))?;
        }
        raids
    }

    async fn save_raids(&self) -> Result<(), String> {
        let data = {
            let _snapshot = self
                .raid_snapshot_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.raids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .to_nbt()
        };
        if let Some(data) = data {
            let folder = self.level.level_folder.dim_folder.clone();
            tokio::task::spawn_blocking(move || raid::storage::write(&folder, data))
                .await
                .map_err(|err| format!("Raid save task failed: {err}"))?
                .map_err(|err| format!("Failed to save raids: {err}"))?;
        }
        Ok(())
    }

    pub async fn save(&self) -> Result<(), String> {
        self.save_forced_chunks().await;
        let result = self.save_dimension_data(true).await;

        let chunks: Vec<Vector2<i32>> = self
            .block_entities
            .iter()
            .map(|chunk_block_entities| *chunk_block_entities.key())
            .collect();
        for chunk_pos in chunks {
            self.save_block_entities(chunk_pos);
        }

        if let Ok(mut portal_poi) = self.portal_poi.try_lock() {
            let _ = portal_poi.save_all();
        }

        {
            let custom_data = self
                .custom_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !custom_data.is_empty() {
                let custom_data_path = self
                    .level
                    .level_folder
                    .root_folder
                    .join("pumpkin_custom_data.nbt");
                let nbt = pumpkin_nbt::Nbt::from(custom_data.clone());
                let _ = std::fs::write(custom_data_path, nbt.write());
            }
        }

        self.level
            .should_save
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.level.level_channel.notify();

        result?;
        let save_event = crate::plugin::api::events::world::world_save::WorldSaveEvent::new(
            format!("{:?}", self.dimension),
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire(&server, save_event).await;
        }
        Ok(())
    }

    pub fn set_custom_data(&self, namespace: &str, key: &str, value: pumpkin_nbt::tag::NbtTag) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut namespace_data = custom_data
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                pumpkin_nbt::tag::NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        custom_data.child_tags.insert(
            namespace.into(),
            pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
        );
    }

    pub fn get_custom_data(&self, namespace: &str, key: &str) -> Option<pumpkin_nbt::tag::NbtTag> {
        let custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        custom_data
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_custom_data(&self, namespace: &str, key: &str) {
        let mut custom_data = self
            .custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some(pumpkin_nbt::tag::NbtTag::Compound(mut namespace_data)) =
            custom_data.child_tags.remove(namespace)
        else {
            return;
        };

        namespace_data.child_tags.remove(key);
        if !namespace_data.is_empty() {
            custom_data.child_tags.insert(
                namespace.into(),
                pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
            );
        }
    }

    pub fn has_custom_data(&self, namespace: &str, key: &str) -> bool {
        self.get_custom_data(namespace, key).is_some()
    }

    pub fn set_block_entity_custom_data(
        &self,
        pos: &BlockPos,
        namespace: &str,
        key: &str,
        value: pumpkin_nbt::tag::NbtTag,
    ) {
        self.write_block_entity_metadata(pos, namespace, key, Some(value));
    }

    pub fn get_block_entity_custom_data(
        &self,
        pos: &BlockPos,
        namespace: &str,
        key: &str,
    ) -> Option<pumpkin_nbt::tag::NbtTag> {
        self.custom_block_entity_data
            .get(pos)?
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_block_entity_custom_data(&self, pos: &BlockPos, namespace: &str, key: &str) {
        self.write_block_entity_metadata(pos, namespace, key, None);
    }

    pub fn has_block_entity_custom_data(&self, pos: &BlockPos, namespace: &str, key: &str) -> bool {
        self.get_block_entity_custom_data(pos, namespace, key)
            .is_some()
    }

    pub fn populate_chunk(&self, chunk_pos: Vector2<i32>) {
        let populate_event =
            crate::plugin::api::events::world::chunk_populate::ChunkPopulateEvent::new(chunk_pos);
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, populate_event);
        }
    }

    pub fn unload_chunk(&self, chunk_pos: Vector2<i32>) {
        let unload_event =
            crate::plugin::api::events::world::chunk_unload::ChunkUnloadEvent::new(chunk_pos);
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, unload_event);
        }
    }

    pub fn load_entities(&self, chunk_pos: Vector2<i32>, entity_count: usize) {
        let load_event = crate::plugin::api::events::world::entities_load::EntitiesLoadEvent::new(
            chunk_pos,
            entity_count,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, load_event);
        }
    }

    pub fn unload_entities(&self, chunk_pos: Vector2<i32>, entity_count: usize) {
        let unload_event =
            crate::plugin::api::events::world::entities_unload::EntitiesUnloadEvent::new(
                chunk_pos,
                entity_count,
            );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, unload_event);
        }
    }

    #[must_use]
    pub fn get_loot_table(&self, key: &str) -> Option<crate::world::loot::LootTableHandle> {
        self.server.upgrade().map_or_else(
            || {
                let full_key = if key.contains(':') {
                    key.to_string()
                } else {
                    format!("minecraft:{key}")
                };
                pumpkin_data::loot_table::get_loot_table(key)
                    .or_else(|| pumpkin_data::loot_table::get_loot_table(&full_key))
                    .map(|table| {
                        crate::world::loot::LootTableHandle::Dynamic(table).named(full_key)
                    })
            },
            |server| server.datapack_manager.get_loot_table(key),
        )
    }

    pub fn generate_loot(&self, loot_table: String) {
        let loot_event =
            crate::plugin::api::events::world::loot_generate::LootGenerateEvent::new(loot_table);
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, loot_event);
        }
    }

    pub fn skip_time(&self, skip_amount: i64) {
        let time_event =
            crate::plugin::api::events::world::time_skip::TimeSkipEvent::new(skip_amount);
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, time_event);
        }
    }

    pub fn trigger_raid(&self, pos: BlockPos) {
        let raid_event = crate::plugin::api::events::raid::raid_trigger::RaidTriggerEvent::new(pos);
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, raid_event);
        }
    }

    pub fn spawn_raid_wave(&self, wave: u32, pos: BlockPos) {
        let wave_event =
            crate::plugin::api::events::raid::raid_spawn_wave::RaidSpawnWaveEvent::new(wave, pos);
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, wave_event);
        }
    }

    pub fn finish_raid(&self, victory: bool) {
        let raid_event =
            crate::plugin::api::events::raid::raid_finish::RaidFinishEvent::new(victory);
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, raid_event);
        }
    }

    pub fn stop_raid(&self, reason: String) {
        let raid_event = crate::plugin::api::events::raid::raid_stop::RaidStopEvent::new(reason);
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, raid_event);
        }
    }

    pub fn async_structure_generate(
        &self,
        world_name: String,
        structure_name: String,
        pos: BlockPos,
    ) {
        let event = crate::plugin::api::events::world::async_structure_generate::AsyncStructureGenerateEvent::new(
            world_name,
            structure_name,
            pos,
        );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, event);
        }
    }

    pub fn async_structure_spawn(&self, world_name: String, structure_name: String, pos: BlockPos) {
        let event =
            crate::plugin::api::events::world::async_structure_spawn::AsyncStructureSpawnEvent::new(
                world_name,
                structure_name,
                pos,
            );
        if let Some(server) = self.server.upgrade() {
            server.plugin_manager.fire_blocking(&server, event);
        }
    }
}

impl BlockAccessor for World {
    fn get_block(&self, position: &BlockPos) -> &'static Block {
        self.get_block_state_id_if_loaded(position)
            .map_or(&Block::AIR, Block::from_state_id)
    }
    fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        self.get_block_state_id_if_loaded(position)
            .map_or(Block::AIR.default_state, BlockState::from_id)
    }

    fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id)
    }

    fn get_block_and_state(&self, position: &BlockPos) -> (&'static Block, &'static BlockState) {
        let id = self
            .get_block_state_id_if_loaded(position)
            .unwrap_or(Block::AIR.default_state.id);
        BlockState::from_id_with_block(id)
    }
}

fn bedrock_block_breaking_rate(speed: f32) -> i32 {
    (speed.clamp(0.0, 1.0) * f32::from(u16::MAX)) as i32
}

/// Fixed radius-8 spawning footprint around every player that loads chunks,
/// independent of simulation distance.
fn natural_spawn_chunk_count(player_chunks: impl Iterator<Item = Vector2<i32>>) -> i32 {
    let offsets =
        pumpkin_data::chunk_view_lut::get_chebyshev_square(natural_spawner::SPAWN_DISTANCE_CHUNK);
    let mut chunks = FxHashSet::default();
    for center in player_chunks {
        for &(dx, dz) in offsets {
            chunks.insert(center.add_raw(i32::from(dx), i32::from(dz)));
        }
    }
    chunks.len() as i32
}

#[derive(Default)]
struct NaturalSpawnChunkCache {
    player_chunks: Vec<Vector2<i32>>,
    count: i32,
}

impl NaturalSpawnChunkCache {
    fn count(&mut self, mut player_chunks: Vec<Vector2<i32>>) -> i32 {
        player_chunks.sort_unstable_by_key(|pos| (pos.x, pos.y));
        player_chunks.dedup();
        if self.player_chunks != player_chunks {
            self.count = natural_spawn_chunk_count(player_chunks.iter().copied());
            self.player_chunks = player_chunks;
        }
        self.count
    }
}

/// Vanilla `ServerChunkCache.tickChunks` gates persistent categories on game
/// time, so daylight changes do not shift the 400-tick schedule.
fn spawn_persistent(world: &World) -> bool {
    world.get_world_age() % 400 == 0
}

fn spawn_list_for_tick(
    world: &Arc<World>,
    spawn_state: &SpawnState,
    spawn_mobs: bool,
    spawn_enemies: bool,
) -> Vec<&'static MobCategory> {
    let spawn_passives = spawn_persistent(world) && spawn_mobs;
    natural_spawner::get_filtered_spawning_categories(
        spawn_state,
        spawn_mobs,
        spawn_enemies,
        spawn_passives,
    )
}

impl ChunkSaveHook for World {
    fn before_chunk_save(&self, chunk: &ChunkData, unloading: bool) {
        self.sync_block_entities_to_chunk(chunk, unloading);
    }
}

pub struct WorldPortal(pub Arc<World>);

// Pure Beauty :cap:
impl WorldPortalExt for WorldPortal {
    fn game_time(&self) -> Option<i64> {
        Some(self.0.get_world_age())
    }

    fn can_place_at(
        &self,
        block: &pumpkin_data::Block,
        state: &BlockState,
        block_accessor: &dyn BlockAccessor,
        block_pos: &BlockPos,
    ) -> bool {
        self.0.block_registry.can_place_at(
            None,
            None,
            block_accessor,
            None,
            block,
            state,
            block_pos,
            None,
            None,
        )
    }

    fn mirror(&self, block: &Block, state_id: BlockStateId, mirror: Mirror) -> &'static BlockState {
        self.0.block_registry.mirror(block, state_id, mirror)
    }

    fn rotate(
        &self,
        block: &Block,
        state_id: BlockStateId,
        rotation: Rotation,
    ) -> &'static BlockState {
        self.0.block_registry.rotate(block, state_id, rotation)
    }

    fn spawn_mobs_for_chunk_generation(
        &self,
        cache: &mut dyn GenerationCache,
        biome: &'static Biome,
        chunk_x: i32,
        chunk_z: i32,
    ) {
        natural_spawner::spawn_mobs_for_chunk_generation(&self.0, cache, biome, chunk_x, chunk_z);
    }

    fn spawn_structure_entities(&self, entities: Vec<(NbtCompound, &'static Biome, bool)>) {
        for (mut nbt, biome, finalize) in entities {
            nbt.child_tags.remove("UUID");
            let entity = STRUCTURE_ENTITY_LOADER
                .get()
                .and_then(|load| load(&self.0, &nbt))
                .or_else(|| load_static_entity_from_nbt(&nbt, Vector3::default(), &self.0));
            if let Some(entity) = entity {
                if finalize && let Some(mob) = entity.get_mob() {
                    mob.finalize_spawn_in_biome(biome);
                }
                crate::entity::mob::spawn::mark_spawn(
                    entity.as_ref(),
                    crate::entity::mob::spawn::EntitySpawnReason::Structure,
                );
                crate::entity::private_container::prepare(entity.as_ref(), true);
                self.0.spawn_entity(entity);
            }
        }
    }
}

struct CubicCurve {
    a: f32,
    b: f32,
    c: f32,
}

impl CubicCurve {
    fn new(v1: f32, v2: f32) -> Self {
        Self {
            a: 3.0 * v1 - 3.0 * v2 + 1.0,
            b: -6.0 * v1 + 3.0 * v2,
            c: 3.0 * v1,
        }
    }

    fn sample(&self, t: f32) -> f32 {
        ((self.a * t + self.b) * t + self.c) * t
    }

    fn sample_gradient(&self, t: f32) -> f32 {
        (3.0 * self.a * t + 2.0 * self.b) * t + self.c
    }
}

/// Calculates the celestial (sun) angle fraction in `[0.0, 1.0]`.
/// Matches vanilla 26.2 `EnvironmentAttributes.SUN_ANGLE` easing with `symmetricCubicBezier(0.362, 0.241)`.
#[must_use]
pub fn calculate_celestial_angle(time_of_day: i64) -> f32 {
    let ticks = time_of_day.rem_euclid(24000);
    let alpha = if ticks < 6000 {
        (ticks + 18000) as f32 / 24000.0
    } else {
        (ticks - 6000) as f32 / 24000.0
    };

    let x_curve = CubicCurve::new(0.362, 0.638);
    let y_curve = CubicCurve::new(0.241, 0.759);

    let mut t = alpha;
    let mut solved = false;
    for _ in 0..4 {
        let error = x_curve.sample(t) - alpha;
        if error.abs() < 1e-5 {
            solved = true;
            break;
        }
        let gradient = x_curve.sample_gradient(t);
        if gradient < 1e-5 {
            break;
        }
        t -= (error / gradient).clamp(-0.25, 0.25);
    }

    if !solved {
        let mut t0 = 0.0f32;
        let mut t1 = 1.0f32;
        for _ in 0..64 {
            if t0 >= t1 {
                break;
            }
            let error = x_curve.sample(t) - alpha;
            if error.abs() < 1e-5 {
                break;
            }
            if error < 0.0 {
                t0 = t;
            } else {
                t1 = t;
            }
            t = f32::midpoint(t1, t0);
        }
    }

    y_curve.sample(t)
}

fn saving_vehicle(entity: &dyn EntityBase) -> Option<Arc<dyn EntityBase>> {
    entity
        .get_entity()
        .get_vehicle()
        .filter(|vehicle| vehicle.get_player().is_none() && !vehicle.get_entity().is_removed())
}

fn is_saved_as_passenger(entity: &dyn EntityBase) -> bool {
    saving_vehicle(entity).is_some()
}

fn saved_chunk_pos(entity: &dyn EntityBase) -> Vector2<i32> {
    entity.chunk_lifecycle_anchor().unwrap_or_else(|| {
        saving_vehicle(entity).map_or_else(
            || entity.get_entity().chunk_pos.load(),
            |vehicle| saved_chunk_pos(vehicle.as_ref()),
        )
    })
}

/// A non-persistent, reference-counted chunk lease.
pub struct ChunkLoadTicket {
    world: Arc<World>,
    pos: Vector2<i32>,
    ticking: bool,
}

impl Drop for ChunkLoadTicket {
    fn drop(&mut self) {
        if self.ticking {
            self.world.release_ticking_chunk(self.pos);
        } else {
            let mut loading = self
                .world
                .level
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loading.remove_ticket(
                self.pos,
                pumpkin_world::chunk_system::ChunkLoading::FULL_CHUNK_LEVEL,
            );
            loading.send_change();
        }
    }
}

struct DurableEntityTicket<'a> {
    level: &'a Level,
    pos: Vector2<i32>,
}

impl<'a> DurableEntityTicket<'a> {
    fn new(level: &'a Level, pos: Vector2<i32>) -> Self {
        let mut loading = level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loading.add_ticket(
            pos,
            pumpkin_world::chunk_system::ChunkLoading::MAX_LEVEL - 1,
        );
        loading.send_change();
        Self { level, pos }
    }
}

impl Drop for DurableEntityTicket<'_> {
    fn drop(&mut self) {
        let mut loading = self
            .level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loading.remove_ticket(
            self.pos,
            pumpkin_world::chunk_system::ChunkLoading::MAX_LEVEL - 1,
        );
        loading.send_change();
    }
}

/// Live snapshots replace old records except for fenced publications.
/// Dormant records remain authoritative and are only replaced by UUID.
/// A root/seat checkpoint can change the custom data of one direct passenger.
/// Each full record must otherwise match, including the root and rider identities.
fn checkpoint_preserves_passengers(
    before: Option<&NbtCompound>,
    after: Option<&NbtCompound>,
) -> bool {
    use pumpkin_nbt::tag::NbtTag;

    fn passengers(record: &NbtCompound) -> Option<&[NbtTag]> {
        record.get_list("Passengers")
    }
    if before.and_then(passengers).is_none_or(<[_]>::is_empty)
        && after.and_then(passengers).is_none_or(<[_]>::is_empty)
    {
        return true;
    }
    let (Some(before), Some(after)) = (before, after) else {
        return false;
    };
    let (Some([NbtTag::Compound(old_rider)]), Some([NbtTag::Compound(new_rider)])) =
        (passengers(before), passengers(after))
    else {
        return false;
    };
    let same_except = |a: &NbtCompound, b: &NbtCompound, excluded: &[&str]| {
        let matches = |record: &NbtCompound, other: &NbtCompound| {
            record.child_tags.iter().all(|(key, value)| {
                excluded.contains(&key.as_ref()) || other.get(key) == Some(value)
            })
        };
        matches(a, b) && matches(b, a)
    };
    old_rider.get_uuid("UUID").is_some()
        && passengers(old_rider).is_none_or(<[_]>::is_empty)
        && passengers(new_rider).is_none_or(<[_]>::is_empty)
        && same_except(before, after, &["data", "Passengers"])
        && same_except(old_rider, new_rider, &["data"])
}

fn entity_record_chunk(record: &NbtCompound) -> Option<Vector2<i32>> {
    let pos = record.get_list("Pos")?;
    if pos.len() != 3 {
        return None;
    }
    let coord = |index: usize| {
        let value = pos.get(index)?.extract_double()?.floor();
        (value.is_finite() && value >= f64::from(i32::MIN) && value <= f64::from(i32::MAX))
            .then_some((value as i32) >> 4)
    };
    Some(Vector2::new(coord(0)?, coord(2)?))
}

type DurablePublications = (
    Vec<Arc<dyn EntityBase>>,
    rustc_hash::FxHashSet<Uuid>,
    Vector2<i32>,
);

/// Validate both images before staging any publication records.
fn stage_durable_records(
    saved: &mut Vec<NbtCompound>,
    cached: &mut Vec<NbtCompound>,
    records: &[&NbtCompound],
) -> Option<bool> {
    fn missing<'a>(
        data: &[NbtCompound],
        records: &[&'a NbtCompound],
    ) -> Option<Vec<&'a NbtCompound>> {
        let mut missing = Vec::new();
        for &record in records {
            let id = record.get_uuid("UUID");
            let mut matching = data.iter().filter(|entry| entry.get_uuid("UUID") == id);
            if let Some(existing) = matching.next() {
                if existing != record || matching.next().is_some() {
                    return None;
                }
            } else {
                missing.push(record);
            }
        }
        Some(missing)
    }

    let missing_saved = missing(saved, records)?;
    let missing_cached = missing(cached, records)?;
    let changed = !missing_saved.is_empty();
    saved.extend(missing_saved.into_iter().cloned());
    cached.extend(missing_cached.into_iter().cloned());
    Some(changed)
}

/// Root payload edits may carry an unchanged passenger tree. Transfers that
/// create, remove or edit passengers use the dedicated passenger checkpoint.
fn same_checkpoint_passengers(before: Option<&NbtCompound>, after: Option<&NbtCompound>) -> bool {
    fn passengers(record: Option<&NbtCompound>) -> Option<&NbtTag> {
        record
            .and_then(|record| record.get("Passengers"))
            .filter(|tag| !matches!(tag, NbtTag::List(list) if list.is_empty()))
    }
    match (passengers(before), passengers(after)) {
        (None, None) => true,
        (Some(left @ NbtTag::List(_)), Some(right @ NbtTag::List(_))) => left == right,
        _ => false,
    }
}

#[test]
fn ordinary_airborne_motion_admission_is_exact_and_bounded() {
    let mut record = NbtCompound::new();
    record.put_bool("OnGround", false);
    record.put_list(
        "Motion",
        vec![
            NbtTag::Double(0.0),
            NbtTag::Double(-0.14354293113664757),
            NbtTag::Double(0.0),
        ],
    );
    for kind in [&EntityType::ARMOR_STAND, &EntityType::ITEM] {
        assert!(resumes_ordinary_airborne_motion(
            &record, kind, false, false
        ));
        assert!(!resumes_ordinary_airborne_motion(
            &record, kind, true, false
        ));
        assert!(!resumes_ordinary_airborne_motion(
            &record, kind, false, true
        ));
    }
    assert!(!resumes_ordinary_airborne_motion(
        &record,
        &EntityType::PIG,
        false,
        false
    ));
    let mut settled = record.clone();
    settled.put_bool("OnGround", true);
    assert!(!resumes_ordinary_airborne_motion(
        &settled,
        &EntityType::ITEM,
        false,
        false
    ));
    let mut passenger_tree = record.clone();
    passenger_tree.put_list("Passengers", vec![NbtTag::Compound(NbtCompound::new())]);
    assert!(!resumes_ordinary_airborne_motion(
        &passenger_tree,
        &EntityType::ARMOR_STAND,
        false,
        false
    ));
    assert!(!resumes_ordinary_airborne_motion(
        &NbtCompound::new(),
        &EntityType::ITEM,
        false,
        false
    ));
    for invalid in [f64::NAN, f64::INFINITY, 10.000_001] {
        let mut malformed = record.clone();
        malformed.put_list(
            "Motion",
            vec![
                NbtTag::Double(0.0),
                NbtTag::Double(invalid),
                NbtTag::Double(0.0),
            ],
        );
        assert!(!resumes_ordinary_airborne_motion(
            &malformed,
            &EntityType::ITEM,
            false,
            false
        ));
    }
    let mut wrong_shape = record;
    wrong_shape.put_list("Motion", vec![NbtTag::Double(0.0), NbtTag::Double(0.1)]);
    assert!(!resumes_ordinary_airborne_motion(
        &wrong_shape,
        &EntityType::ITEM,
        false,
        false
    ));
}

#[test]
fn checkpoint_payload_edits_preserve_the_exact_passenger_tree() {
    let mut rider = NbtCompound::new();
    rider.put_uuid("UUID", Uuid::from_u128(1));
    let mut before = NbtCompound::new();
    before.put_list("Passengers", vec![NbtTag::Compound(rider.clone())]);
    let mut after = before.clone();
    after.put_int("Mode", 1);
    assert!(same_checkpoint_passengers(Some(&before), Some(&after)));
    rider.put_uuid("UUID", Uuid::from_u128(2));
    after.put_list("Passengers", vec![NbtTag::Compound(rider)]);
    assert!(!same_checkpoint_passengers(Some(&before), Some(&after)));
    assert!(!same_checkpoint_passengers(Some(&before), None));
    assert!(!same_checkpoint_passengers(None, Some(&after)));
}

fn replace_root_record(
    records: &mut Vec<NbtCompound>,
    id: Uuid,
    before: Option<&NbtCompound>,
    after: Option<&NbtCompound>,
) -> Result<(), String> {
    let mut matching = records
        .iter()
        .enumerate()
        .filter(|(_, record)| record.get_uuid("UUID") == Some(id));
    let existing = matching.next();
    if matching.next().is_some() || existing.map(|(_, record)| record) != before {
        return Err("stale or duplicate entity record".into());
    }
    if !same_checkpoint_passengers(before, after) && !checkpoint_preserves_passengers(before, after)
    {
        return Err("entity checkpoint cannot change the passenger tree".into());
    }
    match (existing.map(|(index, _)| index), after) {
        (Some(index), Some(after)) => records[index] = after.clone(),
        (Some(index), None) => {
            records.remove(index);
        }
        (None, Some(after)) => records.push(after.clone()),
        (None, None) => {}
    }
    Ok(())
}

fn merge_entity_records(data: &mut Vec<NbtCompound>, live: bool, fresh: Vec<NbtCompound>) {
    if live {
        // Fenced records have not joined the live set yet.
        data.retain(|record| record.get_bool(DURABLE_ENTITY_MARKER) == Some(true));
        if data.is_empty() {
            *data = fresh;
            return;
        }
    }

    for record in fresh {
        if let Some(uuid) = record.get_uuid("UUID") {
            data.retain(|existing| existing.get_uuid("UUID") != Some(uuid));
        }
        data.push(record);
    }
}

fn block_entity_nbt(block_entity: &dyn BlockEntity) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    block_entity.write_internal(&mut nbt);
    nbt
}

#[cfg(test)]
mod natural_spawn_tests {
    use super::{NaturalSpawnChunkCache, Vector2, natural_spawn_chunk_count, spawn_list_for_tick};

    #[test]
    fn natural_spawn_cap_uses_fixed_eight_chunk_radius() {
        assert_eq!(
            natural_spawn_chunk_count([Vector2::new(0, 0)].into_iter()),
            289
        );
        assert_eq!(
            natural_spawn_chunk_count([Vector2::new(0, 0), Vector2::new(1, 0)].into_iter()),
            306
        );
    }

    #[test]
    fn natural_spawn_chunk_cache_invalidates_when_players_move() {
        let mut cache = NaturalSpawnChunkCache::default();
        assert_eq!(cache.count(vec![Vector2::new(0, 0)]), 289);
        assert_eq!(
            cache.count(vec![Vector2::new(0, 0), Vector2::new(1, 0)]),
            306
        );
        assert_eq!(cache.count(vec![Vector2::new(1, 0)]), 289);
    }

    #[tokio::test]
    async fn passive_cadence_selects_persistent_categories_by_world_age()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::world::natural_spawner::SpawnState;
        use pumpkin_data::entity::MobCategory;

        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let mut state = SpawnState::empty();
        state.set_spawnable_chunk_count(289);

        world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .load_from(400, 1);
        let categories = spawn_list_for_tick(&world, &state, true, false);
        assert!(
            !categories
                .iter()
                .any(|category| category.id == MobCategory::CREATURE.id)
        );

        world
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .load_from(1, 400);
        let categories = spawn_list_for_tick(&world, &state, true, false);
        assert!(
            categories
                .iter()
                .any(|category| category.id == MobCategory::CREATURE.id)
        );

        world.level.shutdown().await;
        Ok(())
    }
}

#[cfg(test)]
mod durable_owned_marker_tests {
    use super::{DURABLE_ENTITY_MARKER, DURABLE_OWNED_MARKER_KEY, is_durable_owned_marker_record};
    use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};

    #[test]
    fn one_owned_passive_marker_payload_is_the_entire_admitted_shape() {
        let key = "fixture:passive_geometry";
        let mut record = NbtCompound::new();
        record.put("id", NbtTag::String("minecraft:marker".into()));
        record.put_bool(DURABLE_ENTITY_MARKER, true);
        let mut payload = NbtCompound::new();
        payload.put_int("Geometry", 17);
        let mut data = NbtCompound::new();
        data.put_compound(key, payload.clone());
        record.put_compound("data", data.clone());
        assert!(!is_durable_owned_marker_record(&record));
        record.put(DURABLE_OWNED_MARKER_KEY, NbtTag::String(key.into()));
        assert!(is_durable_owned_marker_record(&record));
        data.put_compound("foreign:another", payload);
        record.put_compound("data", data);
        assert!(!is_durable_owned_marker_record(&record));
    }
}
