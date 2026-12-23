use crate::block::PathComputationType;
use crate::entity::EntityBase;
use crate::entity::mob::spawn::{
    EntitySpawnReason, SpawnGroupData, SpawnRuleLevel, finalize_spawn, mark_spawn,
};
use crate::entity::r#type::{check_spawn_rules, from_type};
use crate::world::World;
use dashmap::DashMap;
use pumpkin_data::biome::{SpawnCosts, SpawnCostsLookup, Spawner};
use pumpkin_data::chunk::Biome;
use pumpkin_data::entity::{EntityType, MobCategory, SpawnLocation};
use pumpkin_data::tag::Block::MINECRAFT_PREVENT_MOB_SPAWNING_INSIDE;
use pumpkin_data::tag::Fluid::{MINECRAFT_LAVA, MINECRAFT_WATER};
use pumpkin_data::tag::Taggable;
use pumpkin_data::tag::WorldgenBiome::MINECRAFT_REDUCE_WATER_AMBIENT_SPAWNS;
use pumpkin_data::{Block, BlockDirection, BlockId, BlockState, SpawnFloorPredicate};
use pumpkin_util::GameMode;
use pumpkin_util::math::get_section_cord;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::random::xoroshiro128::Xoroshiro;
use pumpkin_util::random::{RandomImpl, get_seed};
use pumpkin_world::chunk::{ChunkData, ChunkHeightmapType};
use pumpkin_world::generation::proto_chunk::GenerationCache;
use pumpkin_world::world::BlockAccessor;
use rand::{RngExt, rng};
use rustc_hash::{FxBuildHasher, FxHashSet};
use std::fmt;
use std::sync::atomic::{AtomicI32, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use uuid::Uuid;

const MAGIC_NUMBER: i32 = 17 * 17;
/// Native category ids stay fixed; embedder ids are assigned above this boundary.
pub const FIRST_EMBEDDER_SPAWN_CATEGORY: usize = MobCategory::SPAWNING_CATEGORIES.len();
/// Upper limit of the shared native spawn-category bit mask.
pub const MAX_SPAWN_CATEGORIES: usize = u64::BITS as usize;

static EMBEDDER_CATEGORIES: OnceLock<Box<[&'static MobCategory]>> = OnceLock::new();

/// Publish the startup-only named categories in ascending contiguous id order.
/// An empty list preserves vanilla's allocation-free per-category counters.
pub fn install_embedder_spawn_categories(categories: Box<[&'static MobCategory]>) -> bool {
    categories.len() <= MAX_SPAWN_CATEGORIES - FIRST_EMBEDDER_SPAWN_CATEGORY
        && categories.iter().enumerate().all(|(i, category)| {
            category.id == FIRST_EMBEDDER_SPAWN_CATEGORY + i
                && category.max > 0
                && (1..=1024).contains(&category.despawn_distance)
        })
        && EMBEDDER_CATEGORIES.set(categories).is_ok()
}

pub(crate) fn embedder_categories() -> &'static [&'static MobCategory] {
    EMBEDDER_CATEGORIES.get().map_or(&[], Box::as_ref)
}

fn spawning_categories() -> impl Iterator<Item = &'static MobCategory> {
    MobCategory::SPAWNING_CATEGORIES
        .into_iter()
        .chain(embedder_categories().iter().copied())
}

#[inline]
fn category_mask(category: &MobCategory) -> u64 {
    // Checked even for a third-party engine caller supplying an unknown id.
    u32::try_from(category.id)
        .ok()
        .and_then(|id| 1u64.checked_shl(id))
        .unwrap_or(0)
}

/// A natural spawn entry an embedder adds to biome spawn pools, for a mob Pumpkin doesn't define.
#[derive(Clone, Copy, Debug)]
pub struct EmbedderSpawn {
    /// The embedder's id for the mob, handed back to `check` and `create`.
    pub id: &'static str,
    /// Stable registration index within the embedder's mob type.
    pub index: usize,
    /// The vanilla type used for size, caps, despawn and any non-overridden spawn cost.
    pub carrier: &'static EntityType,
    /// Native dimensions for the registered type when they differ from the carrier.
    pub dimensions: Option<pumpkin_util::math::boundingbox::EntityDimensions>,
    /// The pool it is in.
    pub category: &'static MobCategory,
    pub location: &'static SpawnLocation,
    pub weight: i32,
    pub min_count: i32,
    pub max_count: i32,
    /// Also apply the carrier's vanilla spawn rules before `check`.
    pub carrier_rules: bool,
    /// Use a newly registered mob's default `ON_GROUND` terrain rules.
    pub default_ground_placement: bool,
    /// Logical species limits, if the carrier's group behavior does not apply.
    pub pack_limits: Option<EmbedderSpawnPackLimits>,
}

/// Class-derived native pack stopping rules, independent of the weighted biome range.
#[derive(Clone, Copy, Debug)]
pub struct EmbedderSpawnPackLimits {
    pub max_cluster_size: i32,
    pub use_carrier_group_stop: bool,
}

pub type EmbedderSpawnFactory =
    fn(&Arc<World>, &EmbedderSpawn, Vector3<f64>) -> Option<Arc<dyn EntityBase>>;

/// Hooks that let an embedder add mobs to the natural spawner.
pub struct EmbedderSpawns {
    /// Extra entries for a biome's pool of one category.
    pub entries: fn(&'static Biome, &'static MobCategory) -> Arc<[EmbedderSpawn]>,
    /// The logical category of a mob, including a mob restored from a save.
    pub category: fn(&dyn EntityBase) -> Option<&'static MobCategory>,
    /// The mob's own spawn rule at a position (vanilla `SpawnPlacements` predicate).
    pub check: fn(&Arc<World>, &EmbedderSpawn, &BlockPos, EntitySpawnReason) -> bool,
    /// Create the mob at a position without adding it to the world.
    pub create: EmbedderSpawnFactory,
    /// Called after insertion; returning true marks the group as claimed for later members.
    pub spawned:
        fn(&Arc<World>, &EmbedderSpawn, &dyn EntityBase, EntitySpawnReason, u64, bool) -> bool,
}

type StructureSpawnEntries =
    fn(pumpkin_data::structures::StructureKeys, &'static MobCategory) -> Arc<[EmbedderSpawn]>;

static EMBEDDER_STRUCTURE_SPAWNS: OnceLock<StructureSpawnEntries> = OnceLock::new();

/// Adds native piece-bounded pool entries. Install the matching chunk cache filter first.
pub fn install_embedder_structure_spawns(entries: StructureSpawnEntries) -> bool {
    EMBEDDER_STRUCTURE_SPAWNS.set(entries).is_ok()
}

static NEXT_SPAWN_GROUP: AtomicU64 = AtomicU64::new(1);

static EMBEDDER_SPAWNS: OnceLock<EmbedderSpawns> = OnceLock::new();

/// Installs the embedder spawn hooks before worlds tick. Only the first call succeeds.
pub fn install_embedder_spawns(spawns: EmbedderSpawns) -> bool {
    EMBEDDER_SPAWNS.set(spawns).is_ok()
}

fn embedder_entries(biome: &'static Biome, category: &'static MobCategory) -> Arc<[EmbedderSpawn]> {
    EMBEDDER_SPAWNS.get().map_or_else(
        || Arc::<[EmbedderSpawn]>::from([]),
        |spawns| (spawns.entries)(biome, category),
    )
}

#[inline]
fn embedder_entries_opt(
    biome: &'static Biome,
    category: &'static MobCategory,
) -> Option<Arc<[EmbedderSpawn]>> {
    EMBEDDER_SPAWNS
        .get()
        .map(|spawns| (spawns.entries)(biome, category))
        .filter(|entries| !entries.is_empty())
}

/// Snapshot of `Worldborder` bounds captured once per tick for lock-free spawn checks.
#[derive(Clone, Copy)]
pub(crate) struct BorderBounds {
    min_x: f64,
    max_x: f64,
    min_z: f64,
    max_z: f64,
}

impl BorderBounds {
    #[must_use]
    pub(crate) fn from_world(world: &World) -> Self {
        let border = world
            .worldborder
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let half = border.new_diameter / 2.0;
        Self {
            min_x: border.center_x - half,
            max_x: border.center_x + half,
            min_z: border.center_z - half,
            max_z: border.center_z + half,
        }
    }

    #[inline]
    #[must_use]
    fn contains(self, x: f64, z: f64) -> bool {
        x >= self.min_x && x < self.max_x && z >= self.min_z && z < self.max_z
    }

    #[inline]
    #[must_use]
    fn contains_block(self, x: i32, z: i32) -> bool {
        self.contains(f64::from(x), f64::from(z))
            && self.contains(f64::from(x + 1), f64::from(z + 1))
    }

    #[inline]
    fn contains_chunk(self, chunk: Vector2<i32>) -> bool {
        let x = f64::from(chunk.x << 4);
        let z = f64::from(chunk.y << 4);
        self.contains(x, z) && self.contains(x + 15.0, z + 15.0)
    }
}

struct ResolvedVanillaPool {
    entries: Box<[(&'static Spawner, &'static EntityType)]>,
    total_weight: i64,
}

const RESOLVED_BIOME_CAP: usize = 128;
static RESOLVED_VANILLA_POOLS: [[OnceLock<ResolvedVanillaPool>; 8]; RESOLVED_BIOME_CAP] =
    [const { [const { OnceLock::new() }; 8] }; RESOLVED_BIOME_CAP];
// Per-biome cache for whether any MONSTER spawner in the biome has `can_spawn_far_from_player`.
// Values: 0 = uncached, 1 = false (vanilla only), 2 = false (with embedder), 3 = true.
static BIOME_MONSTER_FAR_CACHE: [AtomicU8; RESOLVED_BIOME_CAP] =
    [const { AtomicU8::new(0) }; RESOLVED_BIOME_CAP];

#[inline]
fn biome_monster_can_spawn_far(biome: &'static Biome) -> bool {
    let idx = usize::from(biome.id);
    let has_embedder = EMBEDDER_SPAWNS.get().is_some();
    if idx < RESOLVED_BIOME_CAP {
        let cached = BIOME_MONSTER_FAR_CACHE[idx].load(Relaxed);
        if cached == 3 {
            return true;
        }
        if cached == 2 || (!has_embedder && cached == 1) {
            return false;
        }
    }
    let vanilla_far = resolved_vanilla_pool(biome, &MobCategory::MONSTER).map_or_else(
        || {
            pool(biome, &MobCategory::MONSTER).iter().any(|s| {
                s.weight > 0
                    && EntityType::from_name(
                        s.r#type.strip_prefix("minecraft:").unwrap_or(s.r#type),
                    )
                    .is_some_and(|et| et.can_spawn_far_from_player)
            })
        },
        |resolved| {
            resolved
                .entries
                .iter()
                .any(|(_, et)| et.can_spawn_far_from_player)
        },
    );
    let embedder_far = !vanilla_far
        && embedder_entries_opt(biome, &MobCategory::MONSTER).is_some_and(|entries| {
            entries.iter().any(|spawn| {
                spawn.weight > 0
                    && spawn.category == spawn.carrier.category
                    && spawn.carrier.can_spawn_far_from_player
            })
        });
    let far = vanilla_far || embedder_far;
    if idx < RESOLVED_BIOME_CAP {
        let code = if far {
            3
        } else if has_embedder {
            2
        } else {
            1
        };
        BIOME_MONSTER_FAR_CACHE[idx].store(code, Relaxed);
    }
    far
}

fn build_resolved_vanilla_pool(
    biome: &'static Biome,
    category: &'static MobCategory,
) -> ResolvedVanillaPool {
    let mut entries = Vec::new();
    let mut total_weight = 0i64;
    for spawner in pool(biome, category) {
        if spawner.weight <= 0 {
            continue;
        }
        let name = spawner
            .r#type
            .strip_prefix("minecraft:")
            .unwrap_or(spawner.r#type);
        if let Some(entity_type) = EntityType::from_name(name) {
            total_weight += i64::from(spawner.weight);
            entries.push((spawner, entity_type));
        }
    }
    ResolvedVanillaPool {
        entries: entries.into_boxed_slice(),
        total_weight,
    }
}

#[inline]
fn resolved_vanilla_pool(
    biome: &'static Biome,
    category: &'static MobCategory,
) -> Option<&'static ResolvedVanillaPool> {
    let biome_idx = usize::from(biome.id);
    if biome_idx >= RESOLVED_BIOME_CAP || category.id >= 8 {
        return None;
    }
    Some(
        RESOLVED_VANILLA_POOLS[biome_idx][category.id]
            .get_or_init(|| build_resolved_vanilla_pool(biome, category)),
    )
}

#[inline]
const fn category_never_spawns_far(category: &'static MobCategory) -> bool {
    category.id >= FIRST_EMBEDDER_SPAWN_CATEGORY
        || category.id == MobCategory::AMBIENT.id
        || category.id == MobCategory::AXOLOTLS.id
        || category.id == MobCategory::UNDERGROUND_WATER_CREATURE.id
        || category.id == MobCategory::WATER_CREATURE.id
        || category.id == MobCategory::WATER_AMBIENT.id
}

/// One entry of a biome's spawn pool: vanilla, or an embedder's.
#[derive(Clone, Copy)]
pub enum SpawnEntry {
    Vanilla(&'static Spawner, &'static EntityType),
    Embedder(EmbedderSpawn),
}

// Built-in biomes need no registered-name lookup. A runtime biome may explicitly price a
// registered mob differently from the carrier; when absent, retain the established fallback.
fn registered_spawn_cost<'a, 'n>(
    table: &'a SpawnCostsLookup,
    carrier: &str,
    name: impl FnOnce() -> Option<&'n str>,
) -> Option<&'a SpawnCosts> {
    if let SpawnCostsLookup::Runtime(costs) = table
        && !costs.is_empty()
        && let Some(cost) = name().and_then(|id| costs.get(id))
    {
        return Some(cost);
    }
    table.get(carrier)
}

fn counted_spawn_cost<'a>(biome: &'a Biome, entity: &dyn EntityBase) -> Option<&'a SpawnCosts> {
    registered_spawn_cost(
        &biome.spawn_costs,
        entity.get_entity().entity_type.resource_name,
        || entity.named_entity_type(),
    )
}

impl SpawnEntry {
    /// A registered mob declares the real spawning category. Its wire carrier
    /// may be a vanilla non-natural entity; its isolated vanilla entry may not.
    fn admits_natural_pool(self, category: &'static MobCategory) -> bool {
        category != &MobCategory::MISC
            && match self {
                Self::Vanilla(_, entity_type) => entity_type.category != &MobCategory::MISC,
                Self::Embedder(spawn) => spawn.category == category,
            }
    }

    const fn cost_name(self) -> Option<&'static str> {
        match self {
            Self::Vanilla(..) => None,
            Self::Embedder(spawn) => Some(spawn.id),
        }
    }

    fn spawn_bounds(self, position: Vector3<f64>) -> pumpkin_util::math::boundingbox::BoundingBox {
        if let Self::Embedder(spawn) = self
            && let Some(dimensions) = spawn.dimensions
        {
            return pumpkin_util::math::boundingbox::BoundingBox::new_from_pos(
                position.x,
                position.y,
                position.z,
                &dimensions,
            );
        }
        self.entity_type()
            .get_spawn_bounding_box(position.x, position.y, position.z)
    }

    #[must_use]
    pub const fn entity_type(self) -> &'static EntityType {
        match self {
            Self::Vanilla(_, entity_type) => entity_type,
            Self::Embedder(spawn) => spawn.carrier,
        }
    }

    const fn counts(self) -> (i32, i32) {
        match self {
            Self::Vanilla(spawner, _) => (spawner.min_count, spawner.max_count),
            Self::Embedder(spawn) => (spawn.min_count, spawn.max_count),
        }
    }

    const fn pack_limits(self) -> EmbedderSpawnPackLimits {
        if let Self::Embedder(spawn) = self
            && let Some(limits) = spawn.pack_limits
        {
            limits
        } else {
            EmbedderSpawnPackLimits {
                max_cluster_size: self.entity_type().limit_per_chunk,
                use_carrier_group_stop: true,
            }
        }
    }

    const fn location(self) -> &'static SpawnLocation {
        match self {
            Self::Vanilla(_, entity_type) => &entity_type.spawn_restriction.location,
            Self::Embedder(spawn) => spawn.location,
        }
    }

    const fn placement_type(self) -> Option<&'static EntityType> {
        match self {
            Self::Embedder(spawn) if spawn.default_ground_placement => None,
            _ => Some(self.entity_type()),
        }
    }

    fn create(self, world: &Arc<World>, position: Vector3<f64>) -> Option<Arc<dyn EntityBase>> {
        match self {
            Self::Vanilla(_, entity_type) => {
                Some(from_type(entity_type, position, world, Uuid::new_v4()))
            }
            Self::Embedder(spawn) => EMBEDDER_SPAWNS
                .get()
                .and_then(|spawns| (spawns.create)(world, &spawn, position)),
        }
    }

    fn prepare_spawn(
        self,
        entity: &Arc<dyn EntityBase>,
        world: &Arc<World>,
        reason: EntitySpawnReason,
        group: Option<SpawnGroupData>,
    ) -> Option<SpawnGroupData> {
        match self {
            Self::Vanilla(..) => {
                let next = finalize_spawn(entity, world, reason, group);
                entity.init_data_tracker();
                next
            }
            Self::Embedder(..) => {
                // The embedder initializes its mob. Keep the publication hook
                // without running the vanilla carrier's species-specific logic.
                mark_spawn(entity.as_ref(), reason);
                group
            }
        }
    }

    fn spawned(
        self,
        world: &Arc<World>,
        entity: &dyn EntityBase,
        reason: EntitySpawnReason,
        group: u64,
        claimed: &mut bool,
    ) {
        if let Self::Embedder(spawn) = self
            && let Some(hooks) = EMBEDDER_SPAWNS.get()
        {
            *claimed |= (hooks.spawned)(world, &spawn, entity, reason, group, *claimed);
        }
    }

    /// Vanilla `SpawnPlacements.checkSpawnRules`, or the carrier's and the embedder's.
    const fn uses_carrier_rules(self) -> bool {
        match self {
            Self::Vanilla(..) => true,
            Self::Embedder(spawn) => spawn.carrier_rules,
        }
    }

    fn check_rules(
        self,
        world: &Arc<World>,
        level: &dyn SpawnRuleLevel,
        pos: &BlockPos,
        is_thundering: bool,
        reason: EntitySpawnReason,
    ) -> bool {
        match self {
            Self::Vanilla(_, entity_type) => {
                check_spawn_rules(entity_type, level, pos, is_thundering, reason)
            }
            Self::Embedder(spawn) => {
                (!spawn.carrier_rules
                    || check_spawn_rules(spawn.carrier, level, pos, is_thundering, reason))
                    && EMBEDDER_SPAWNS
                        .get()
                        .is_some_and(|spawns| (spawns.check)(world, &spawn, pos, reason))
            }
        }
    }
}

/// An entire group enters the pending queue together so a tick cannot split its
/// vanilla group data or the embedder's one-per-group claim.
struct PendingGenerationSpawn {
    world: Weak<World>,
    entry: SpawnEntry,
    group: u64,
    chunk: Vector2<i32>,
    members: Vec<Vec<GenerationCandidate>>,
    queued: i64,
}

struct GenerationCandidate {
    position: Vector3<f64>,
    check: BlockPos,
    biome: &'static Biome,
}

/// The fork lights generated chunks as they join the level. Use those blocks
/// and lights with `WorldGenRegion`'s daylight and block-only collision rules.
/// The generator supplied the biome before the chunk was made visible.
struct SpawnRegion<'a> {
    world: &'a World,
    candidate: &'a GenerationCandidate,
}

impl BlockAccessor for SpawnRegion<'_> {
    fn get_block(&self, position: &BlockPos) -> &'static Block {
        BlockAccessor::get_block(self.world, position)
    }

    fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        BlockAccessor::get_block_state(self.world, position)
    }

    fn get_block_state_id(&self, position: &BlockPos) -> pumpkin_data::BlockStateId {
        BlockAccessor::get_block_state_id(self.world, position)
    }

    fn get_block_and_state(&self, position: &BlockPos) -> (&'static Block, &'static BlockState) {
        BlockAccessor::get_block_and_state(self.world, position)
    }
}

impl SpawnRuleLevel for SpawnRegion<'_> {
    fn world(&self) -> &World {
        self.world
    }

    fn get_sky_light_level(&self, pos: &BlockPos) -> u8 {
        self.world.get_sky_light_level(pos)
    }

    fn get_block_light_level(&self, pos: &BlockPos) -> u8 {
        self.world.get_block_light_level(pos).unwrap_or(0)
    }

    fn get_sky_darken(&self) -> u8 {
        0
    }

    fn get_biome(&self, pos: &BlockPos) -> &'static Biome {
        if *pos == self.candidate.check {
            self.candidate.biome
        } else {
            self.world.get_biome(pos)
        }
    }
}

static PENDING_GENERATION: Mutex<Vec<PendingGenerationSpawn>> = Mutex::new(Vec::new());

/// Give up on a chunk that never joins the world.
const PENDING_GENERATION_TICKS: i64 = 1200;

/// Finish chunk generation spawns whose chunks have joined `world`.
pub fn spawn_pending_generation(world: &Arc<World>) {
    let now = world.get_world_age();
    let ready = {
        let mut pending = PENDING_GENERATION
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if pending.is_empty() {
            return;
        }
        let mut ready = Vec::new();
        pending.retain_mut(|spawn| {
            let Some(owner) = spawn.world.upgrade() else {
                return false;
            };
            if !Arc::ptr_eq(&owner, world) {
                return true;
            }
            if world.level.is_chunk_loaded(&spawn.chunk) {
                ready.push((spawn.entry, spawn.group, std::mem::take(&mut spawn.members)));
                return false;
            }
            now - spawn.queued < PENDING_GENERATION_TICKS
        });
        ready
    };
    for (entry, group, members) in ready {
        let mut group_data = None;
        let mut claimed = false;
        for candidates in members {
            for candidate in candidates {
                let region = SpawnRegion {
                    world,
                    candidate: &candidate,
                };
                let reason = EntitySpawnReason::ChunkGeneration(candidate.biome);
                if !region.is_space_empty(entry.spawn_bounds(candidate.position))
                    || !entry.check_rules(world, &region, &candidate.check, false, reason)
                {
                    continue;
                }
                let Some(entity) = entry.create(world, candidate.position) else {
                    continue;
                };
                entity
                    .get_entity()
                    .set_rotation(rand::random::<f32>() * 360.0, 0.0);
                if entry.uses_carrier_rules()
                    && !entity.get_mob().is_some_and(|mob| {
                        mob.check_spawn_rules(&region) && mob.check_spawn_obstruction(&region)
                    })
                {
                    continue;
                }
                group_data = entry.prepare_spawn(&entity, world, reason, group_data);
                world.spawn_entity_non_save(entity.clone());
                entry.spawned(world, entity.as_ref(), reason, group, &mut claimed);
                break;
            }
        }
    }
}

/// Vanilla `WeightedRandomList.getRandom` over the biome's entries and the embedder's.
fn choose_weighted(vanilla: &'static [Spawner], embedder: &[EmbedderSpawn]) -> Option<SpawnEntry> {
    choose_weighted_with_rng(vanilla, embedder, &mut rng())
}

fn choose_weighted_resolved(
    resolved: &ResolvedVanillaPool,
    embedder: &[EmbedderSpawn],
    rng: &mut impl rand::Rng,
) -> Option<SpawnEntry> {
    let mut total = resolved.total_weight;
    for spawn in embedder {
        if spawn.weight > 0 {
            total += i64::from(spawn.weight);
        }
    }
    if total <= 0 {
        return None;
    }
    let mut roll = rng.random_range(0..total);
    if roll < resolved.total_weight {
        for &(spawner, entity_type) in &resolved.entries {
            roll -= i64::from(spawner.weight);
            if roll < 0 {
                return Some(SpawnEntry::Vanilla(spawner, entity_type));
            }
        }
    } else {
        roll -= resolved.total_weight;
        for &spawn in embedder {
            if spawn.weight > 0 {
                roll -= i64::from(spawn.weight);
                if roll < 0 {
                    return Some(SpawnEntry::Embedder(spawn));
                }
            }
        }
    }
    None
}

fn choose_weighted_with_rng(
    vanilla: &'static [Spawner],
    embedder: &[EmbedderSpawn],
    rng: &mut impl rand::Rng,
) -> Option<SpawnEntry> {
    let mut resolved = Vec::with_capacity(vanilla.len());
    let mut total = 0i64;
    for spawner in vanilla {
        if spawner.weight <= 0 {
            continue;
        }
        let name = spawner
            .r#type
            .strip_prefix("minecraft:")
            .unwrap_or(spawner.r#type);
        if let Some(entity_type) = EntityType::from_name(name) {
            total += i64::from(spawner.weight);
            resolved.push((spawner, entity_type));
        }
    }
    let vanilla_total = total;
    for spawn in embedder {
        if spawn.weight > 0 {
            total += i64::from(spawn.weight);
        }
    }
    if total <= 0 {
        return None;
    }
    let mut roll = rng.random_range(0..total);
    if roll < vanilla_total {
        for (spawner, entity_type) in resolved {
            roll -= i64::from(spawner.weight);
            if roll < 0 {
                return Some(SpawnEntry::Vanilla(spawner, entity_type));
            }
        }
    } else {
        roll -= vanilla_total;
        for &spawn in embedder {
            if spawn.weight > 0 {
                roll -= i64::from(spawn.weight);
                if roll < 0 {
                    return Some(SpawnEntry::Embedder(spawn));
                }
            }
        }
    }
    None
}

/// A biome's vanilla spawn pool of one category.
#[must_use]
pub const fn pool(biome: &'static Biome, category: &'static MobCategory) -> &'static [Spawner] {
    match category.id {
        id if id == MobCategory::MONSTER.id => biome.spawners.monster,
        id if id == MobCategory::CREATURE.id => biome.spawners.creature,
        id if id == MobCategory::AMBIENT.id => biome.spawners.ambient,
        id if id == MobCategory::AXOLOTLS.id => biome.spawners.axolotls,
        id if id == MobCategory::UNDERGROUND_WATER_CREATURE.id => {
            biome.spawners.underground_water_creature
        }
        id if id == MobCategory::WATER_CREATURE.id => biome.spawners.water_creature,
        id if id == MobCategory::WATER_AMBIENT.id => biome.spawners.water_ambient,
        id if id == MobCategory::MISC.id => biome.spawners.misc,
        _ => &[],
    }
}

pub(crate) const SPAWN_DISTANCE_CHUNK: u8 = 8;

pub struct MobCounts {
    vanilla: [AtomicI32; FIRST_EMBEDDER_SPAWN_CATEGORY],
    named: Box<[AtomicI32]>,
}

impl Default for MobCounts {
    fn default() -> Self {
        Self::with_named_count(embedder_categories().len())
    }
}

impl fmt::Debug for MobCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(
                self.vanilla
                    .iter()
                    .chain(self.named.iter())
                    .map(|a| a.load(Relaxed)),
            )
            .finish()
    }
}

impl Clone for MobCounts {
    fn clone(&self) -> Self {
        Self {
            vanilla: std::array::from_fn(|i| AtomicI32::new(self.vanilla[i].load(Relaxed))),
            named: self
                .named
                .iter()
                .map(|v| AtomicI32::new(v.load(Relaxed)))
                .collect(),
        }
    }
}

impl MobCounts {
    fn with_named_count(named: usize) -> Self {
        Self {
            vanilla: std::array::from_fn(|_| AtomicI32::new(0)),
            named: (0..named).map(|_| AtomicI32::new(0)).collect(),
        }
    }

    #[inline]
    fn counter(&self, category: &'static MobCategory) -> Option<&AtomicI32> {
        if category.id < FIRST_EMBEDDER_SPAWN_CATEGORY {
            self.vanilla.get(category.id)
        } else {
            self.named.get(category.id - FIRST_EMBEDDER_SPAWN_CATEGORY)
        }
    }

    #[inline]
    pub fn add(&self, category: &'static MobCategory) {
        if let Some(counter) = self.counter(category) {
            counter.fetch_add(1, Relaxed);
        }
    }

    #[inline]
    pub fn remove(&self, category: &'static MobCategory) {
        if let Some(counter) = self.counter(category) {
            counter.fetch_sub(1, Relaxed);
        }
    }

    #[inline]
    pub fn can_spawn(&self, category: &'static MobCategory) -> bool {
        self.below_limit(category, category.max)
    }

    #[inline]
    fn below_limit(&self, category: &'static MobCategory, max: i32) -> bool {
        self.counter(category)
            .is_some_and(|counter| counter.load(Relaxed) < max)
    }
}

#[derive(Clone, Copy)]
struct ActiveSpawnPlayer {
    entity_id: i32,
    chunk_pos: Vector2<i32>,
    pos: Vector3<f64>,
}

pub struct LocalMobCapCalculator {
    player_mob_counts: DashMap<i32, MobCounts, FxBuildHasher>,
    players: Option<Box<[(ActiveSpawnPlayer, MobCounts)]>>,
}

impl Clone for LocalMobCapCalculator {
    fn clone(&self) -> Self {
        let player_mob_counts = DashMap::with_hasher_and_shard_amount(FxBuildHasher, 4);
        for r in &self.player_mob_counts {
            player_mob_counts.insert(*r.key(), r.value().clone());
        }
        let players = self
            .players
            .as_ref()
            .map(|slice| slice.iter().map(|(p, c)| (*p, c.clone())).collect());
        Self {
            player_mob_counts,
            players,
        }
    }
}

impl Default for LocalMobCapCalculator {
    fn default() -> Self {
        Self {
            player_mob_counts: DashMap::with_hasher_and_shard_amount(FxBuildHasher, 4),
            players: None,
        }
    }
}

impl fmt::Debug for LocalMobCapCalculator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalMobCapCalculator")
            .field("player_mob_counts", &self.player_mob_counts)
            .field(
                "player_count",
                &self.players.as_ref().map_or(0, |p| p.len()),
            )
            .finish()
    }
}

impl LocalMobCapCalculator {
    #[must_use]
    pub fn for_world(world: &World) -> Self {
        let world_players = world.players.load();
        let mut active = Vec::with_capacity(world_players.len());
        for player in world_players.iter() {
            if player.gamemode.load() == GameMode::Spectator {
                continue;
            }
            let entity = &player.living_entity.entity;
            active.push((
                ActiveSpawnPlayer {
                    entity_id: entity.entity_id,
                    chunk_pos: entity.chunk_pos.load(),
                    pos: entity.pos.load(),
                },
                MobCounts::default(),
            ));
        }
        Self {
            player_mob_counts: DashMap::with_hasher_and_shard_amount(FxBuildHasher, 2),
            players: Some(active.into_boxed_slice()),
        }
    }

    const fn calc_distance(chunk_pos: Vector2<i32>, player_pos: &Vector3<f64>) -> f64 {
        let dx = (chunk_pos.x * 16 + 8) as f64 - player_pos.x;
        let dz = (chunk_pos.y * 16 + 8) as f64 - player_pos.z;
        dx * dx + dz * dz
    }

    #[inline]
    fn nearest_player_distance_sq(&self, world: &World, x: f64, y: f64, z: f64) -> Option<f64> {
        let mut min_dst_sq = f64::MAX;
        let mut found = false;
        if let Some(players) = &self.players {
            for (p, _) in players {
                let dx = x - p.pos.x;
                let dy = y - p.pos.y;
                let dz = z - p.pos.z;
                let dist_sq = dx * dx + dy * dy + dz * dz;
                if dist_sq < min_dst_sq {
                    min_dst_sq = dist_sq;
                    found = true;
                    if min_dst_sq <= 576.0 {
                        return Some(min_dst_sq);
                    }
                }
            }
        } else {
            let players = world.players.load();
            for player in players.iter() {
                if player.gamemode.load() != GameMode::Spectator {
                    let ppos = player.position();
                    let dx = x - ppos.x;
                    let dy = y - ppos.y;
                    let dz = z - ppos.z;
                    let dist_sq = dx * dx + dy * dy + dz * dz;
                    if dist_sq < min_dst_sq {
                        min_dst_sq = dist_sq;
                        found = true;
                    }
                }
            }
        }
        found.then_some(min_dst_sq)
    }

    #[inline]
    fn min_player_dy_sq(&self, world: &World, y: f64) -> Option<f64> {
        let mut min_dy_sq = f64::MAX;
        let mut found = false;
        if let Some(players) = &self.players {
            for (p, _) in players {
                let dy = y - p.pos.y;
                let dy_sq = dy * dy;
                if dy_sq < min_dy_sq {
                    min_dy_sq = dy_sq;
                    found = true;
                }
            }
        } else {
            let players = world.players.load();
            for player in players.iter() {
                if player.gamemode.load() != GameMode::Spectator {
                    let dy = y - player.position().y;
                    let dy_sq = dy * dy;
                    if dy_sq < min_dy_sq {
                        min_dy_sq = dy_sq;
                        found = true;
                    }
                }
            }
        }
        found.then_some(min_dy_sq)
    }

    #[inline]
    fn allowed_categories_for_chunk(
        &self,
        world: &World,
        chunk_pos: Vector2<i32>,
        wanted_mask: u64,
    ) -> u64 {
        if wanted_mask == 0 {
            return 0;
        }
        let mut allowed = 0u64;
        let named = if wanted_mask >> FIRST_EMBEDDER_SPAWN_CATEGORY == 0 {
            &[]
        } else {
            embedder_categories()
        };
        let categories = || {
            MobCategory::SPAWNING_CATEGORIES
                .into_iter()
                .chain(named.iter().copied())
        };
        if let Some(players) = &self.players {
            for (p, counts) in players {
                if (chunk_pos.x - p.chunk_pos.x).abs() <= 9
                    && (chunk_pos.y - p.chunk_pos.y).abs() <= 9
                    && Self::calc_distance(chunk_pos, &p.pos) < 16384.0
                {
                    let missing = wanted_mask & !allowed;
                    for category in categories() {
                        let bit = category_mask(category);
                        if (missing & bit) != 0 && counts.can_spawn(category) {
                            allowed |= bit;
                        }
                    }
                    if allowed == wanted_mask {
                        break;
                    }
                }
            }
        } else {
            for player in world.players.load().iter() {
                if player.gamemode.load() == GameMode::Spectator {
                    continue;
                }
                if Self::calc_distance(chunk_pos, &player.position()) < 16384.0 {
                    let counts = self.player_mob_counts.get(&player.entity_id());
                    let missing = wanted_mask & !allowed;
                    for category in categories() {
                        let bit = category_mask(category);
                        if (missing & bit) != 0
                            && counts.as_ref().is_none_or(|c| c.can_spawn(category))
                        {
                            allowed |= bit;
                        }
                    }
                    if allowed == wanted_mask {
                        break;
                    }
                }
            }
        }
        allowed
    }

    pub fn add_mob(&self, chunk_pos: Vector2<i32>, world: &World, category: &'static MobCategory) {
        if let Some(players) = &self.players {
            for (p, counts) in players {
                if (chunk_pos.x - p.chunk_pos.x).abs() <= 9
                    && (chunk_pos.y - p.chunk_pos.y).abs() <= 9
                    && Self::calc_distance(chunk_pos, &p.pos) < 16384.0
                {
                    counts.add(category);
                }
            }
        } else {
            for player in world.players.load().iter() {
                if player.gamemode.load() == GameMode::Spectator {
                    continue;
                }
                if Self::calc_distance(chunk_pos, &player.position()) < 16384.0 {
                    self.player_mob_counts
                        .entry(player.entity_id())
                        .or_default()
                        .add(category);
                }
            }
        }
    }

    pub fn remove_mob(
        &self,
        chunk_pos: Vector2<i32>,
        world: &World,
        category: &'static MobCategory,
    ) {
        if let Some(players) = &self.players {
            for (p, counts) in players {
                if (chunk_pos.x - p.chunk_pos.x).abs() <= 9
                    && (chunk_pos.y - p.chunk_pos.y).abs() <= 9
                    && Self::calc_distance(chunk_pos, &p.pos) < 16384.0
                {
                    counts.remove(category);
                }
            }
        } else {
            for player in world.players.load().iter() {
                if player.gamemode.load() == GameMode::Spectator {
                    continue;
                }
                if Self::calc_distance(chunk_pos, &player.position()) < 16384.0
                    && let Some(count) = self.player_mob_counts.get(&player.entity_id())
                {
                    count.remove(category);
                }
            }
        }
    }

    #[must_use]
    pub fn can_spawn_for_players(&self, category: &'static MobCategory, players: &[i32]) -> bool {
        if let Some(active) = &self.players {
            for &player in players {
                if let Some((_, counts)) = active.iter().find(|(p, _)| p.entity_id == player) {
                    if counts.can_spawn(category) {
                        return true;
                    }
                } else {
                    return true;
                }
            }
            return false;
        }
        for &player in players {
            if let Some(count) = self.player_mob_counts.get(&player) {
                if count.can_spawn(category) {
                    return true;
                }
            } else {
                return true;
            }
        }
        false
    }

    pub fn can_spawn(
        &self,
        category: &'static MobCategory,
        world: &World,
        chunk_pos: Vector2<i32>,
    ) -> bool {
        if let Some(players) = &self.players {
            for (p, counts) in players {
                if (chunk_pos.x - p.chunk_pos.x).abs() <= 9
                    && (chunk_pos.y - p.chunk_pos.y).abs() <= 9
                    && Self::calc_distance(chunk_pos, &p.pos) < 16384.0
                    && counts.can_spawn(category)
                {
                    return true;
                }
            }
        } else {
            for player in world.players.load().iter() {
                if player.gamemode.load() == GameMode::Spectator {
                    continue;
                }
                if Self::calc_distance(chunk_pos, &player.position()) < 16384.0
                    && self
                        .player_mob_counts
                        .get(&player.entity_id())
                        .is_none_or(|c| c.can_spawn(category))
                {
                    return true;
                }
            }
        }
        false
    }
}

#[derive(Debug, Clone)]
struct PointCharge(BlockPos, f64);

impl PointCharge {
    /// Change in spawn potential this charge adds at `pos`.
    ///
    /// Widen before subtracting, like vanilla's `Vec3i.distSqr` does with `i2d`;
    /// multiplying in `i32` overflows past ~46341 blocks before any cast runs.
    fn get_potential_change(&self, pos: &BlockPos) -> f64 {
        let dx = self.0.0.x as f64 - pos.0.x as f64;
        let dy = self.0.0.y as f64 - pos.0.y as f64;
        let dz = self.0.0.z as f64 - pos.0.z as f64;
        let dist_sq = dx * dx + dy * dy + dz * dz;
        if dist_sq == 0.0 {
            f64::INFINITY
        } else {
            self.1 / dist_sq.sqrt()
        }
    }
}

#[derive(Default, Debug)]
struct PotentialCalculator(std::sync::Mutex<Vec<PointCharge>>);

impl Clone for PotentialCalculator {
    fn clone(&self) -> Self {
        Self(std::sync::Mutex::new(
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        ))
    }
}

impl PotentialCalculator {
    pub fn add_charge(&self, pos: &BlockPos, charge: f64) {
        if charge != 0.0 {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(PointCharge(*pos, charge));
        }
    }

    pub fn remove_charge(&self, pos: &BlockPos, charge: f64) {
        if charge != 0.0 {
            let mut charges = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(idx) = charges.iter().position(|c| c.0 == *pos && c.1 == charge) {
                charges.swap_remove(idx);
            }
        }
    }

    pub fn get_potential_energy_change(&self, pos: &BlockPos, charge: f64) -> f64 {
        if charge == 0.0 {
            return 0.0;
        }
        let mut sum: f64 = 0.0;
        let charges = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for i in charges.iter() {
            sum += i.get_potential_change(pos);
        }
        sum * charge
    }
}

pub struct SpawnState {
    spawnable_chunk_count: i32,
    pub mob_category_counts: MobCounts,
    spawn_potential: PotentialCalculator,
    local_mob_cap_calculator: LocalMobCapCalculator,
}

impl Clone for SpawnState {
    fn clone(&self) -> Self {
        Self {
            spawnable_chunk_count: self.spawnable_chunk_count,
            mob_category_counts: self.mob_category_counts.clone(),
            spawn_potential: self.spawn_potential.clone(),
            local_mob_cap_calculator: self.local_mob_cap_calculator.clone(),
        }
    }
}

impl fmt::Debug for SpawnState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpawnState")
            .field("spawnable_chunk_count", &self.spawnable_chunk_count)
            .field("mob_category_counts", &self.mob_category_counts)
            .field("spawn_potential", &self.spawn_potential)
            .field("local_mob_cap_calculator", &self.local_mob_cap_calculator)
            .finish()
    }
}

fn counts_toward_spawn_limit(entity: &dyn EntityBase) -> bool {
    entity.counts_toward_mob_cap()
        && entity.get_mob().is_none_or(|mob| {
            !mob.get_mob_entity().persistence_required.load(Relaxed)
                && !mob.requires_custom_persistence()
        })
}

pub(crate) fn spawn_category(entity: &dyn EntityBase) -> &'static MobCategory {
    let carrier = entity.get_entity().entity_type.category;
    entity.get_mob().map_or(carrier, |mob| {
        *mob.get_mob_entity().spawn_category.get_or_init(|| {
            EMBEDDER_SPAWNS
                .get()
                .and_then(|spawns| (spawns.category)(entity))
                .unwrap_or(carrier)
        })
    })
}

impl SpawnState {
    #[must_use]
    pub const fn spawnable_chunk_count(&self) -> i32 {
        self.spawnable_chunk_count
    }

    #[must_use]
    pub fn empty() -> Self {
        Self {
            spawnable_chunk_count: 0,
            mob_category_counts: MobCounts::default(),
            spawn_potential: PotentialCalculator::default(),
            local_mob_cap_calculator: LocalMobCapCalculator::default(),
        }
    }

    pub const fn set_spawnable_chunk_count(&mut self, count: i32) {
        self.spawnable_chunk_count = count;
    }

    pub fn add_entity(&self, world: &World, entity: &dyn EntityBase) {
        if !counts_toward_spawn_limit(entity) {
            return;
        }
        let base_entity = entity.get_entity();
        let entity_type = base_entity.entity_type;
        let category = spawn_category(entity);
        if category == &MobCategory::MISC {
            return;
        }
        let entity_pos = base_entity.block_pos.load();
        if SpawnCosts::applies_to(entity_type) || EMBEDDER_SPAWNS.get().is_some() {
            let biome = world.get_biome(&entity_pos);
            if let Some(cost) = counted_spawn_cost(biome, entity) {
                self.spawn_potential.add_charge(&entity_pos, cost.charge);
            }
        }
        if entity.get_mob().is_some() || entity_type.mob {
            self.local_mob_cap_calculator
                .add_mob(base_entity.chunk_pos.load(), world, category);
        }
        self.mob_category_counts.add(category);
    }

    pub fn remove_entity(&self, world: &World, entity: &dyn EntityBase) {
        if !counts_toward_spawn_limit(entity) {
            return;
        }
        let base_entity = entity.get_entity();
        let entity_type = base_entity.entity_type;
        let category = spawn_category(entity);
        if category == &MobCategory::MISC {
            return;
        }
        let entity_pos = base_entity.block_pos.load();
        if SpawnCosts::applies_to(entity_type) || EMBEDDER_SPAWNS.get().is_some() {
            let biome = world.get_biome(&entity_pos);
            if let Some(cost) = counted_spawn_cost(biome, entity) {
                self.spawn_potential.remove_charge(&entity_pos, cost.charge);
            }
        }
        if entity.get_mob().is_some() || entity_type.mob {
            self.local_mob_cap_calculator
                .remove_mob(base_entity.chunk_pos.load(), world, category);
        }
        self.mob_category_counts.remove(category);
    }

    pub fn new(chunk_count: i32, entities: &super::EntityStore, world: &World) -> Self {
        let potential = PotentialCalculator::default();
        let local_mob_cap = LocalMobCapCalculator::for_world(world);
        let counter = MobCounts::default();
        let custom_spawns = EMBEDDER_SPAWNS.get().is_some();
        for entity in entities.load().iter() {
            if !counts_toward_spawn_limit(entity.as_ref()) {
                continue;
            }
            let base_entity = entity.get_entity();
            let entity_type = base_entity.entity_type;
            let category = spawn_category(entity.as_ref());
            if category == &MobCategory::MISC {
                continue;
            }
            let chunk_pos = base_entity.chunk_pos.load();
            if custom_spawns || SpawnCosts::applies_to(entity_type) {
                let entity_pos = base_entity.block_pos.load();
                let biome = world.get_biome(&entity_pos);
                if let Some(cost) = counted_spawn_cost(biome, entity.as_ref()) {
                    potential.add_charge(&entity_pos, cost.charge);
                }
            }
            if entity.get_mob().is_some() || entity_type.mob {
                local_mob_cap.add_mob(chunk_pos, world, category);
            }
            counter.add(category);
        }
        Self {
            spawnable_chunk_count: chunk_count,
            mob_category_counts: counter,
            spawn_potential: potential,
            local_mob_cap_calculator: local_mob_cap,
        }
    }

    #[inline]
    pub fn can_spawn_for_category_global(&self, category: &'static MobCategory) -> bool {
        self.mob_category_counts.below_limit(
            category,
            category.max.saturating_mul(self.spawnable_chunk_count) / MAGIC_NUMBER,
        )
    }

    pub fn can_spawn_for_category_local(
        &self,
        world: &Arc<World>,
        category: &'static MobCategory,
        chunk_pos: Vector2<i32>,
    ) -> bool {
        self.local_mob_cap_calculator
            .can_spawn(category, world, chunk_pos)
    }

    pub fn can_spawn(
        &self,
        entity_type: &'static EntityType,
        pos: &BlockPos,
        world: &Arc<World>,
    ) -> bool {
        self.can_spawn_named(entity_type, None, pos, world)
    }

    fn can_spawn_named(
        &self,
        carrier: &'static EntityType,
        registered: Option<&str>,
        pos: &BlockPos,
        world: &Arc<World>,
    ) -> bool {
        if !SpawnCosts::applies_to(carrier)
            && registered.is_none()
            && EMBEDDER_SPAWNS.get().is_none()
        {
            return true;
        }
        let biome = world.get_biome(pos);
        registered_spawn_cost(&biome.spawn_costs, carrier.resource_name, || registered).is_none_or(
            |cost| {
                self.spawn_potential
                    .get_potential_energy_change(pos, cost.charge)
                    <= cost.energy_budget
            },
        )
    }
}

#[must_use]
pub fn get_filtered_spawning_categories(
    state: &SpawnState,
    spawn_friendlies: bool,
    spawn_enemies: bool,
    spawn_passives: bool,
) -> Vec<&'static MobCategory> {
    let mut ret = Vec::with_capacity(FIRST_EMBEDDER_SPAWN_CATEGORY + embedder_categories().len());
    for category in spawning_categories() {
        let is_type_allowed = if category.is_friendly {
            spawn_friendlies
        } else {
            spawn_enemies
        };

        if !is_type_allowed {
            continue;
        }

        if category.is_persistent && !spawn_passives {
            continue;
        }

        if state.can_spawn_for_category_global(category) {
            ret.push(category);
        }
    }
    ret
}

pub fn spawn_for_chunk(
    world: &Arc<World>,
    chunk_pos: Vector2<i32>,
    chunk: &Arc<ChunkData>,
    spawn_state: &SpawnState,
    spawn_list: &Vec<&'static MobCategory>,
    is_thundering: bool,
) {
    let spawn_origin = spawn_origin(world);
    let border = BorderBounds::from_world(world);
    let active_chunks = Arc::clone(
        &world
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let mut rand_gen = rng();
    spawn_for_chunk_fast(
        world,
        chunk_pos,
        chunk,
        spawn_state,
        spawn_list,
        is_thundering,
        spawn_origin,
        border,
        Some(&active_chunks),
        &mut rand_gen,
    );
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
pub(crate) fn spawn_for_chunk_fast(
    world: &Arc<World>,
    chunk_pos: Vector2<i32>,
    chunk: &Arc<ChunkData>,
    spawn_state: &SpawnState,
    spawn_list: &Vec<&'static MobCategory>,
    is_thundering: bool,
    spawn_origin: Option<(i32, i32, i32)>,
    border: BorderBounds,
    active_chunks: Option<&FxHashSet<Vector2<i32>>>,
    rand_gen: &mut impl rand::Rng,
) {
    let mut wanted_mask = 0u64;
    for &category in spawn_list {
        wanted_mask |= category_mask(category);
    }
    let allowed_mask = spawn_state
        .local_mob_cap_calculator
        .allowed_categories_for_chunk(world, chunk_pos, wanted_mask);
    if allowed_mask == 0 {
        return;
    }

    let mut picks: [(&'static MobCategory, BlockPos); 8] =
        [(&MobCategory::MISC, BlockPos::new(0, 0, 0)); 8];
    let mut pick_count = 0usize;
    let mut overflow = Vec::new();
    {
        let heightmap = chunk
            .heightmap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &category in spawn_list {
            if (allowed_mask & (category_mask(category))) == 0 {
                continue;
            }
            let x = (chunk_pos.x << 4) + rand_gen.random_range(0..16);
            let z = (chunk_pos.y << 4) + rand_gen.random_range(0..16);
            let temp_y =
                heightmap.get(ChunkHeightmapType::WorldSurface, x, z, chunk.section.min_y) + 1;
            let y = if temp_y <= world.min_y {
                world.min_y
            } else {
                rand_gen.random_range(world.min_y..=temp_y)
            };
            if y > world.min_y {
                let pos = BlockPos::new(x, y, z);
                if pick_count < picks.len() {
                    picks[pick_count] = (category, pos);
                    pick_count += 1;
                } else {
                    overflow.push((category, pos));
                }
            }
        }
    }

    let mut filtered_coords: [(usize, i32, usize); 8] = [(0, 0, 0); 8];
    let mut filtered_picks: [(&'static MobCategory, BlockPos); 8] =
        [(&MobCategory::MISC, BlockPos::new(0, 0, 0)); 8];
    let mut filtered_count = 0usize;
    let mut filtered_overflow: Vec<(&'static MobCategory, BlockPos)> = Vec::new();
    for &(category, random_pos) in picks[..pick_count].iter().chain(overflow.iter()) {
        if category_never_spawns_far(category) {
            let despawn = f64::from(category.despawn_distance);
            if spawn_state
                .local_mob_cap_calculator
                .min_player_dy_sq(world, f64::from(random_pos.0.y))
                .is_none_or(|dy_sq| dy_sq > despawn * despawn)
            {
                continue;
            }
        }
        if filtered_count < filtered_picks.len() {
            filtered_picks[filtered_count] = (category, random_pos);
            filtered_coords[filtered_count] = (
                (random_pos.0.x & 15) as usize,
                random_pos.0.y,
                (random_pos.0.z & 15) as usize,
            );
            filtered_count += 1;
        } else {
            filtered_overflow.push((category, random_pos));
        }
    }
    if filtered_count > 0 {
        let mut states: [Option<pumpkin_data::BlockStateId>; 8] = [None; 8];
        chunk.section.get_blocks_absolute_y(
            &filtered_coords[..filtered_count],
            &mut states[..filtered_count],
        );
        for i in 0..filtered_count {
            let state = BlockState::from_id(states[i].unwrap_or(Block::AIR.default_state.id));
            if state.is_solid_block() {
                continue;
            }
            let (category, random_pos) = filtered_picks[i];
            spawn_category_for_position_fast(
                category,
                world,
                random_pos,
                chunk_pos,
                Some(chunk),
                spawn_state,
                is_thundering,
                spawn_origin,
                border,
                active_chunks,
                rand_gen,
                true,
            );
        }
    }
    for (category, random_pos) in filtered_overflow {
        spawn_category_for_position_fast(
            category,
            world,
            random_pos,
            chunk_pos,
            Some(chunk),
            spawn_state,
            is_thundering,
            spawn_origin,
            border,
            active_chunks,
            rand_gen,
            false,
        );
    }
}

/// Parallel read-only candidate filtering (`allowed_mask`, heightmap random pos, `min_player_dy_sq`,
/// single-lock `is_solid_block`) across active chunks, followed by sequential spawning in shuffled
/// order for surviving non-solid picks only.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn spawn_for_chunks_parallel(
    world: &Arc<World>,
    active_loaded: &[(Vector2<i32>, Arc<ChunkData>)],
    spawn_state: &SpawnState,
    spawn_list: &Vec<&'static MobCategory>,
    is_thundering: bool,
    spawn_origin: Option<(i32, i32, i32)>,
    border: BorderBounds,
    active_chunks: &FxHashSet<Vector2<i32>>,
    rand_gen: &mut impl rand::Rng,
) {
    use rand::SeedableRng;
    use rand::seq::SliceRandom;
    use rayon::prelude::{IndexedParallelIterator, ParallelIterator, ParallelSlice};

    let mut wanted_mask = 0u64;
    for &category in spawn_list {
        wanted_mask |= category_mask(category);
    }

    let collect_slice = |base_idx: usize,
                         slice: &[(Vector2<i32>, Arc<ChunkData>)],
                         local_rng: &mut rand::rngs::SmallRng|
     -> Vec<(usize, &'static MobCategory, BlockPos)> {
        let mut out = Vec::new();
        let mut picks: [(&'static MobCategory, BlockPos); 8] =
            [(&MobCategory::MISC, BlockPos::new(0, 0, 0)); 8];
        let mut coords: [(usize, i32, usize); 8] = [(0, 0, 0); 8];
        let mut states: [Option<pumpkin_data::BlockStateId>; 8] = [None; 8];
        let mut overflow: Vec<(&'static MobCategory, BlockPos)> = Vec::new();
        for (offset, (chunk_pos, chunk)) in slice.iter().enumerate() {
            let allowed_mask = spawn_state
                .local_mob_cap_calculator
                .allowed_categories_for_chunk(world, *chunk_pos, wanted_mask);
            if allowed_mask == 0 {
                continue;
            }
            let mut pick_count = 0usize;
            overflow.clear();
            {
                let heightmap = chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for &category in spawn_list {
                    if (allowed_mask & (category_mask(category))) == 0 {
                        continue;
                    }
                    let x = (chunk_pos.x << 4) + local_rng.random_range(0..16);
                    let z = (chunk_pos.y << 4) + local_rng.random_range(0..16);
                    let temp_y =
                        heightmap.get(ChunkHeightmapType::WorldSurface, x, z, chunk.section.min_y)
                            + 1;
                    let y = if temp_y <= world.min_y {
                        world.min_y
                    } else {
                        local_rng.random_range(world.min_y..=temp_y)
                    };
                    if y <= world.min_y {
                        continue;
                    }
                    if category_never_spawns_far(category) {
                        let despawn = f64::from(category.despawn_distance);
                        if spawn_state
                            .local_mob_cap_calculator
                            .min_player_dy_sq(world, f64::from(y))
                            .is_none_or(|dy_sq| dy_sq > despawn * despawn)
                        {
                            continue;
                        }
                    }
                    let pos = BlockPos::new(x, y, z);
                    if pick_count < picks.len() {
                        picks[pick_count] = (category, pos);
                        coords[pick_count] = ((x & 15) as usize, y, (z & 15) as usize);
                        pick_count += 1;
                    } else {
                        overflow.push((category, pos));
                    }
                }
            }
            let chunk_idx = base_idx + offset;
            if pick_count > 0 {
                chunk
                    .section
                    .get_blocks_absolute_y(&coords[..pick_count], &mut states[..pick_count]);
                for i in 0..pick_count {
                    let state =
                        BlockState::from_id(states[i].unwrap_or(Block::AIR.default_state.id));
                    if !state.is_solid_block() {
                        let (category, pos) = picks[i];
                        out.push((chunk_idx, category, pos));
                    }
                }
            }
            for &(category, pos) in &overflow {
                let raw = chunk.section.get_block_absolute_y(
                    (pos.0.x & 15) as usize,
                    pos.0.y,
                    (pos.0.z & 15) as usize,
                );
                if !BlockState::from_id(raw.unwrap_or(Block::AIR.default_state.id)).is_solid_block()
                {
                    out.push((chunk_idx, category, pos));
                }
            }
        }
        out
    };

    let mut candidates = if active_loaded.len() >= 1_024 {
        let seed_base = rand_gen.random::<u64>();
        let batches: Vec<Vec<(usize, &'static MobCategory, BlockPos)>> = active_loaded
            .par_chunks(512)
            .enumerate()
            .map(|(batch_idx, slice)| {
                let mut local_rng = rand::rngs::SmallRng::seed_from_u64(
                    seed_base.wrapping_add((batch_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
                );
                collect_slice(batch_idx * 512, slice, &mut local_rng)
            })
            .collect();
        let total: usize = batches.iter().map(Vec::len).sum();
        if total == 0 {
            return;
        }
        let mut merged = Vec::with_capacity(total);
        for mut batch in batches {
            merged.append(&mut batch);
        }
        merged
    } else {
        let mut local_rng = rand::rngs::SmallRng::seed_from_u64(rand_gen.random::<u64>());
        let out = collect_slice(0, active_loaded, &mut local_rng);
        if out.is_empty() {
            return;
        }
        out
    };
    candidates.shuffle(rand_gen);

    for (chunk_idx, category, random_pos) in candidates {
        let (chunk_pos, chunk) = &active_loaded[chunk_idx];
        let cat_bit = category_mask(category);
        if spawn_state
            .local_mob_cap_calculator
            .allowed_categories_for_chunk(world, *chunk_pos, cat_bit)
            == 0
        {
            continue;
        }
        spawn_category_for_position_fast(
            category,
            world,
            random_pos,
            *chunk_pos,
            Some(chunk),
            spawn_state,
            is_thundering,
            spawn_origin,
            border,
            Some(active_chunks),
            rand_gen,
            true,
        );
    }
}

pub fn get_random_pos_within(
    min_y: i32,
    chunk_pos: &Vector2<i32>,
    chunk: &Arc<ChunkData>,
) -> BlockPos {
    let mut rng = Xoroshiro::from_seed(get_seed());

    let x = (chunk_pos.x << 4) + rng.next_bounded_i32(16);
    let z = (chunk_pos.y << 4) + rng.next_bounded_i32(16);
    let temp_y = chunk
        .heightmap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(ChunkHeightmapType::WorldSurface, x, z, chunk.section.min_y)
        + 1;
    let y = rng.next_inbetween_i32(min_y, temp_y.max(min_y));
    BlockPos::new(x, y, z)
}

/// Spawns the initial passive creatures for a newly generated chunk, like vanilla
/// `NaturalSpawner::spawnMobsForChunkGeneration`.
pub fn spawn_mobs_for_chunk_generation(
    world: &Arc<World>,
    cache: &mut dyn GenerationCache,
    biome: &'static Biome,
    chunk_x: i32,
    chunk_z: i32,
) {
    let creatures = biome.spawners.creature;
    let embedder = embedder_entries(biome, &MobCategory::CREATURE);

    if (creatures.is_empty() && embedder.is_empty())
        || !world.level_info.load().game_rules.spawn_mobs
    {
        return;
    }

    let border = BorderBounds::from_world(world);
    let xo = chunk_x << 4;
    let zo = chunk_z << 4;

    while rand::random::<f32>() < biome.creature_spawn_probability {
        let Some(entry) = choose_weighted(creatures, &embedder) else {
            return;
        };

        let (min_count, max_count) = entry.counts();
        let count = min_count + rand::random_range(0..=(max_count - min_count).max(0));
        let entity_type = entry.entity_type();

        let mut x = xo + rand::random_range(0..16);
        let mut z = zo + rand::random_range(0..16);
        let start_x = x;
        let start_z = z;
        let mut members = Vec::new();

        for _ in 0..count {
            let mut candidates = Vec::new();

            for _ in 0..4 {
                let pos = if entry.placement_type().is_some() {
                    get_top_non_colliding_pos(world, cache, entity_type, x, z)
                } else {
                    top_non_colliding_pos(
                        world,
                        cache,
                        pumpkin_util::HeightMap::MotionBlockingNoLeaves,
                        entry.location(),
                        x,
                        z,
                    )
                };

                let summonable = matches!(entry, SpawnEntry::Embedder(_)) || entity_type.summonable;
                if summonable
                    && is_spawn_position_ok_cache_at(
                        world,
                        border,
                        cache,
                        &pos,
                        entry.placement_type(),
                        entry.location(),
                    )
                {
                    let width = match entry {
                        SpawnEntry::Embedder(spawn) if spawn.default_ground_placement => spawn
                            .dimensions
                            .map_or(f64::from(entity_type.dimension[0]), |d| {
                                f64::from(d.width.min(8.0))
                            }),
                        _ => f64::from(entity_type.dimension[0]),
                    };
                    let fx =
                        (f64::from(x)).clamp(f64::from(xo) + width, f64::from(xo) + 16.0 - width);
                    let fz =
                        (f64::from(z)).clamp(f64::from(zo) + width, f64::from(zo) + 16.0 - width);
                    let check = BlockPos::new(fx.floor() as i32, pos.0.y, fz.floor() as i32);
                    candidates.push(GenerationCandidate {
                        position: Vector3::new(fx, f64::from(pos.0.y), fz),
                        check,
                        biome: cache.get_biome_for_terrain_gen(check.0.x, check.0.y, check.0.z),
                    });
                }

                x += rand::random_range(0..5) - rand::random_range(0..5);
                z += rand::random_range(0..5) - rand::random_range(0..5);
                while x < xo || x >= xo + 16 || z < zo || z >= zo + 16 {
                    x = start_x + rand::random_range(0..5) - rand::random_range(0..5);
                    z = start_z + rand::random_range(0..5) - rand::random_range(0..5);
                }
            }
            if !candidates.is_empty() {
                members.push(candidates);
            }
        }
        if !members.is_empty() {
            PENDING_GENERATION
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(PendingGenerationSpawn {
                    world: Arc::downgrade(world),
                    entry,
                    group: NEXT_SPAWN_GROUP.fetch_add(1, Relaxed),
                    chunk: Vector2::new(chunk_x, chunk_z),
                    members,
                    queued: world.get_world_age(),
                });
        }
    }
}

pub fn get_top_non_colliding_pos(
    world: &World,
    cache: &dyn GenerationCache,
    entity_type: &'static EntityType,
    x: i32,
    z: i32,
) -> BlockPos {
    top_non_colliding_pos(
        world,
        cache,
        entity_type.spawn_restriction.heightmap,
        &entity_type.spawn_restriction.location,
        x,
        z,
    )
}

fn top_non_colliding_pos(
    world: &World,
    cache: &dyn GenerationCache,
    heightmap: pumpkin_util::HeightMap,
    location: &SpawnLocation,
    x: i32,
    z: i32,
) -> BlockPos {
    let mut y = cache.get_top_y(&heightmap, x, z);
    let mut pos_vec = Vector3::new(x, y, z);
    let min_y = world.min_y;

    if world.dimension.has_ceiling {
        loop {
            y -= 1;
            pos_vec.y = y;
            if GenerationCache::get_block_state(cache, &pos_vec)
                .to_state()
                .is_air()
                || y <= min_y
            {
                break;
            }
        }

        loop {
            y -= 1;
            pos_vec.y = y;
            if !GenerationCache::get_block_state(cache, &pos_vec)
                .to_state()
                .is_air()
                || y <= min_y
            {
                break;
            }
        }
    }

    let pos = BlockPos::new(x, y, z);

    adjust_spawn_pos_for_location(cache, pos, location)
}

pub fn adjust_spawn_position_cache(
    cache: &dyn GenerationCache,
    pos: BlockPos,
    entity_type: &'static EntityType,
) -> BlockPos {
    adjust_spawn_pos_for_location(cache, pos, &entity_type.spawn_restriction.location)
}

fn adjust_spawn_pos_for_location(
    cache: &dyn GenerationCache,
    pos: BlockPos,
    location: &SpawnLocation,
) -> BlockPos {
    if matches!(location, SpawnLocation::OnGround) {
        let below = pos.down();
        let state = GenerationCache::get_block_state(cache, &below.0).to_state();

        if !state.is_full_cube() && !state.is_liquid() {
            return below;
        }
    }
    pos
}

pub fn adjust_spawn_position(
    world: &World,
    pos: BlockPos,
    entity_type: &'static EntityType,
) -> BlockPos {
    if matches!(
        entity_type.spawn_restriction.location,
        SpawnLocation::OnGround
    ) {
        let below = pos.down();
        let (block, state) = world.get_block_and_state(&below);
        if world
            .block_registry
            .is_pathfindable(block, state, PathComputationType::Land)
        {
            return below;
        }
    }
    pos
}

pub fn spawn_category_for_position(
    category: &'static MobCategory,
    world: &Arc<World>,
    pos: BlockPos,
    chunk_pos: Vector2<i32>,
    spawn_state: &SpawnState,
    is_thundering: bool,
) {
    let spawn_origin = spawn_origin(world);
    let border = BorderBounds::from_world(world);
    let active_chunks = Arc::clone(
        &world
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let mut rand_gen = rng();
    spawn_category_for_position_fast(
        category,
        world,
        pos,
        chunk_pos,
        None,
        spawn_state,
        is_thundering,
        spawn_origin,
        border,
        Some(&active_chunks),
        &mut rand_gen,
        false,
    );
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn spawn_category_for_position_fast(
    category: &'static MobCategory,
    world: &Arc<World>,
    pos: BlockPos,
    chunk_pos: Vector2<i32>,
    chunk: Option<&ChunkData>,
    spawn_state: &SpawnState,
    is_thundering: bool,
    spawn_origin: Option<(i32, i32, i32)>,
    border: BorderBounds,
    active_chunks: Option<&FxHashSet<Vector2<i32>>>,
    rand_gen: &mut impl rand::Rng,
    already_checked_non_solid: bool,
) {
    let y_start = pos.0.y;
    if !already_checked_non_solid {
        let state = if let Some(chunk) = chunk
            && get_section_cord(pos.0.x) == chunk_pos.x
            && get_section_cord(pos.0.z) == chunk_pos.y
        {
            let raw = chunk.section.get_block_absolute_y(
                (pos.0.x & 15) as usize,
                y_start,
                (pos.0.z & 15) as usize,
            );
            BlockState::from_id(raw.unwrap_or(Block::AIR.default_state.id))
        } else {
            world.get_block_state(&pos)
        };
        if state.is_solid_block() {
            return;
        }
    }

    let mut cluster_size = 0;

    for _ in 0..3 {
        let mut x = pos.0.x;
        let mut z = pos.0.z;
        let mut current_spawner: Option<SpawnEntry> = None;
        let mut max = (rand_gen.random::<f32>() * 4.0).ceil() as i32;
        let mut group_size = 0;
        let mut group_data = None;
        let mut group: Option<u64> = None;
        let mut group_claimed = false;
        let mut ll = 0;

        while ll < max {
            x += rand_gen.random_range(0..6) - rand_gen.random_range(0..6);
            z += rand_gen.random_range(0..6) - rand_gen.random_range(0..6);
            let check_pos = BlockPos::new(x, y_start, z);
            let xx = f64::from(x) + 0.5;
            let zz = f64::from(z) + 0.5;

            let origin_ok = spawn_origin.is_none_or(|(sx, sy, sz)| {
                let dx = f64::from(sx) - f64::from(check_pos.0.x);
                let dy = (f64::from(sy) + 0.5) - f64::from(check_pos.0.y);
                let dz = f64::from(sz) - f64::from(check_pos.0.z);
                dx * dx + dy * dy + dz * dz >= 576.0
            });
            let target_chunk = Vector2::new(get_section_cord(x), get_section_cord(z));
            let chunk_ok = target_chunk == chunk_pos
                || (border.contains_chunk(target_chunk)
                    && active_chunks.map_or_else(
                        || {
                            world
                                .active_chunks
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .contains(&target_chunk)
                        },
                        |active| active.contains(&target_chunk),
                    ));
            let nearest_player_distance_sq = if origin_ok && chunk_ok {
                spawn_state
                    .local_mob_cap_calculator
                    .nearest_player_distance_sq(world, xx, f64::from(y_start), zz)
            } else {
                None
            };

            if let Some(player_distance_sq) = nearest_player_distance_sq
                && player_distance_sq > 576.0
            {
                let just_chosen = current_spawner.is_none();
                if just_chosen {
                    if category.id == MobCategory::MONSTER.id {
                        let despawn = f64::from(category.despawn_distance);
                        if player_distance_sq > despawn * despawn {
                            let same_chunk = chunk.filter(|_| target_chunk == chunk_pos);
                            if structure_spawn_pool_fast(world, category, &check_pos, same_chunk)
                                .is_none()
                                && !biome_monster_can_spawn_far(spawn_biome(
                                    world, &check_pos, same_chunk,
                                ))
                            {
                                ll += 1;
                                continue;
                            }
                        }
                    }
                    let Some(entry) = choose_spawn_entry_fast(
                        world, category, &check_pos, chunk_pos, chunk, rand_gen,
                    ) else {
                        break;
                    };
                    current_spawner = Some(entry);
                    let (min_count, max_count) = entry.counts();
                    max = min_count + rand_gen.random_range(0..=(max_count - min_count).max(0));
                }

                let Some(entry) = current_spawner else {
                    break;
                };
                let entity_type = entry.entity_type();

                if is_valid_spawn_position_for_entry_fast(
                    world,
                    &check_pos,
                    chunk_pos,
                    chunk,
                    category,
                    entry,
                    player_distance_sq,
                    is_thundering,
                    border,
                    just_chosen,
                ) && spawn_state.can_spawn_named(
                    entity_type,
                    entry.cost_name(),
                    &check_pos,
                    world,
                ) && let Some(entity) =
                    entry.create(world, Vector3::new(xx, f64::from(y_start), zz))
                {
                    entity
                        .get_entity()
                        .set_rotation(rand_gen.random::<f32>() * 360.0, 0.0);

                    let is_valid_for_mob = entity.get_mob().is_none_or(|mob| {
                        let despawn_dist =
                            f64::from(spawn_category(entity.as_ref()).despawn_distance);
                        !(player_distance_sq > despawn_dist * despawn_dist
                            && mob.remove_when_far_away(player_distance_sq))
                            && (!entry.uses_carrier_rules()
                                || mob.check_spawn_rules(world.as_ref()))
                            && mob.check_spawn_obstruction(world.as_ref())
                    });

                    if is_valid_for_mob {
                        group_data = entry.prepare_spawn(
                            &entity,
                            world,
                            EntitySpawnReason::Natural,
                            group_data,
                        );
                        cluster_size += 1;
                        group_size += 1;
                        let limits = entry.pack_limits();
                        let max_group_size_reached = limits.use_carrier_group_stop
                            && entity
                                .get_mob()
                                .is_some_and(|mob| mob.is_max_group_size_reached(group_size));
                        world.spawn_entity_non_save(entity.clone());
                        let group_id =
                            *group.get_or_insert_with(|| NEXT_SPAWN_GROUP.fetch_add(1, Relaxed));
                        entry.spawned(
                            world,
                            entity.as_ref(),
                            EntitySpawnReason::Natural,
                            group_id,
                            &mut group_claimed,
                        );
                        if cluster_size >= limits.max_cluster_size {
                            return;
                        }

                        if max_group_size_reached {
                            break;
                        }
                    }
                }
            }

            ll += 1;
        }
    }
}

#[must_use]
pub fn get_nearest_player(pos: &Vector3<f64>, player_positions: &[Vector3<f64>]) -> f64 {
    let mut min_dst_sq = f64::MAX;

    for player_pos in player_positions {
        let cur_dst_sq = player_pos.squared_distance_to_vec(pos);
        if cur_dst_sq < min_dst_sq {
            min_dst_sq = cur_dst_sq;
        }
    }
    min_dst_sq
}

pub(super) fn spawn_origin(world: &World) -> Option<(i32, i32, i32)> {
    let info = world.level_info.load();
    (info.spawn_dimension == world.dimension.minecraft_name).then_some((
        info.spawn_x,
        info.spawn_y,
        info.spawn_z,
    ))
}

pub fn is_right_distance_to_player_and_spawn_point(
    world: &World,
    pos: &BlockPos,
    chunk_pos: &Vector2<i32>,
    nearest_player_distance_sq: f64,
) -> bool {
    if nearest_player_distance_sq <= 576.0 {
        return false;
    }

    let level_info = world.level_info.load();
    if level_info.spawn_dimension == world.dimension.minecraft_name {
        let dx = f64::from(level_info.spawn_x) - f64::from(pos.0.x);
        let dy = (f64::from(level_info.spawn_y) + 0.5) - f64::from(pos.0.y);
        let dz = f64::from(level_info.spawn_z) - f64::from(pos.0.z);
        if dx * dx + dy * dy + dz * dz < 576.0 {
            return false;
        }
    }

    let chunk_x = get_section_cord(pos.0.x);
    let chunk_z = get_section_cord(pos.0.z);
    let target_chunk = Vector2::new(chunk_x, chunk_z);
    target_chunk == *chunk_pos
        || (world
            .active_chunks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&target_chunk)
            && world
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_chunk(chunk_x, chunk_z))
}

struct SpawnPool {
    vanilla: &'static [Spawner],
    added: Option<Arc<[EmbedderSpawn]>>,
}

impl SpawnPool {
    /// Like ChunkGenerator.getMobsAt, a structure replaces the entire biome pool,
    /// even when it has no entries from the embedder.
    fn resolve(
        structure: Option<Self>,
        biome: impl FnOnce() -> &'static Biome,
        category: &'static MobCategory,
    ) -> Self {
        structure.unwrap_or_else(|| {
            let biome = biome();
            Self {
                vanilla: pool(biome, category),
                added: embedder_entries_opt(biome, category),
            }
        })
    }

    fn choose(&self) -> Option<SpawnEntry> {
        choose_weighted(self.vanilla, self.added.as_deref().unwrap_or_default())
    }
}

fn structure_spawn_pool_in_bounds(
    bounds: &[pumpkin_world::chunk::ChunkStructureBounds],
    category: &'static MobCategory,
    pos: &BlockPos,
    below_is_nether_bricks: bool,
    entries: Option<StructureSpawnEntries>,
) -> Option<SpawnPool> {
    use pumpkin_data::structures::{BoundingBoxType, Structure, StructureKeys};

    let piece_entries = |entry: &pumpkin_world::chunk::ChunkStructureBounds| {
        let entries = entries?;
        if !entry.pieces.iter().any(|piece| piece.contains_pos(&pos.0)) {
            return None;
        }
        let spawns = entries(entry.structure, category);
        (!spawns.is_empty()).then_some(spawns)
    };
    let native_pool = |key| {
        Structure::get(&key)
            .spawn_overrides
            .iter()
            .find(|entry| entry.category == category)
    };

    // Fortress brick floors admit vanilla fortress spawns between pieces.
    if category == &MobCategory::MONSTER
        && below_is_nether_bricks
        && let Some(fortress) = bounds.iter().find(|entry| {
            entry.structure == StructureKeys::Fortress && entry.bounding_box.contains_pos(&pos.0)
        })
        && let Some(native) = native_pool(StructureKeys::Fortress)
    {
        return Some(SpawnPool {
            vanilla: native.spawns,
            added: piece_entries(fortress),
        });
    }

    for entry in bounds {
        let native = native_pool(entry.structure).filter(|choice| match choice.bounding_box {
            BoundingBoxType::Full => entry.bounding_box.contains_pos(&pos.0),
            BoundingBoxType::Piece => entry.pieces.iter().any(|piece| piece.contains_pos(&pos.0)),
        });
        let added = piece_entries(entry);
        if native.is_some() || added.is_some() {
            return Some(SpawnPool {
                vanilla: native.map_or(&[], |entry| entry.spawns),
                added,
            });
        }
    }
    None
}

fn structure_spawn_pool_at(
    world: &World,
    category: &'static MobCategory,
    pos: &BlockPos,
) -> Option<SpawnPool> {
    world.level.with_structure_spawn_bounds(pos, |bounds| {
        let below_is_nether_bricks = category == &MobCategory::MONSTER
            && bounds
                .iter()
                .any(|entry| entry.structure == pumpkin_data::structures::StructureKeys::Fortress)
            && world.get_block(&pos.down()).id == Block::NETHER_BRICKS.id;

        structure_spawn_pool_in_bounds(
            bounds,
            category,
            pos,
            below_is_nether_bricks,
            EMBEDDER_STRUCTURE_SPAWNS.get().copied(),
        )
    })?
}

#[must_use]
pub fn can_spawn_mob_at(
    world: &World,
    category: &'static MobCategory,
    spawner_type: &'static str,
    pos: &BlockPos,
) -> bool {
    let spawners = structure_spawn_pool_at(world, category, pos).map_or_else(
        || pool(world.get_biome(pos), category),
        |structure| structure.vanilla,
    );
    let target = spawner_type
        .strip_prefix("minecraft:")
        .unwrap_or(spawner_type);
    spawners.iter().any(|s| {
        let name = s.r#type.strip_prefix("minecraft:").unwrap_or(s.r#type);
        name == target
    })
}

/// Picks a weighted random spawner for `category` at `block_pos`, checking structure spawn
/// overrides before falling back to the biome spawners.
#[must_use]
pub fn get_random_spawn_mob_at(
    world: &Arc<World>,
    category: &'static MobCategory,
    block_pos: &BlockPos,
) -> Option<&'static Spawner> {
    match choose_spawn_entry(world, category, block_pos)? {
        SpawnEntry::Vanilla(spawner, _) => Some(spawner),
        SpawnEntry::Embedder(_) => None,
    }
}

/// Vanilla `NaturalSpawner.getRandomSpawnMobAt`, including embedder entries.
#[must_use]
fn choose_spawn_entry_fast(
    world: &Arc<World>,
    category: &'static MobCategory,
    block_pos: &BlockPos,
    chunk_pos: Vector2<i32>,
    chunk: Option<&ChunkData>,
    rand_gen: &mut impl rand::Rng,
) -> Option<SpawnEntry> {
    let same_chunk = chunk.filter(|_| {
        get_section_cord(block_pos.0.x) == chunk_pos.x
            && get_section_cord(block_pos.0.z) == chunk_pos.y
    });
    let biome = spawn_biome(world, block_pos, same_chunk);
    if category == &MobCategory::WATER_AMBIENT
        && biome.has_tag(&MINECRAFT_REDUCE_WATER_AMBIENT_SPAWNS)
        && rand_gen.random::<f32>() < 0.98f32
    {
        None
    } else {
        let structure_pool = same_chunk.map_or_else(
            || structure_spawn_pool_at(world, category, block_pos),
            |chunk| {
                world
                    .level
                    .with_chunk_structure_spawn_bounds(chunk, |bounds| {
                        if bounds.is_empty() {
                            return None;
                        }
                        let below_is_nether_bricks = category == &MobCategory::MONSTER
                            && bounds.iter().any(|entry| {
                                entry.structure == pumpkin_data::structures::StructureKeys::Fortress
                            })
                            && world.get_block(&block_pos.down()).id == Block::NETHER_BRICKS.id;
                        structure_spawn_pool_in_bounds(
                            bounds,
                            category,
                            block_pos,
                            below_is_nether_bricks,
                            EMBEDDER_STRUCTURE_SPAWNS.get().copied(),
                        )
                    })
            },
        );
        if let Some(structure) = structure_pool {
            choose_weighted_with_rng(
                structure.vanilla,
                structure.added.as_deref().unwrap_or_default(),
                rand_gen,
            )
        } else {
            let added = embedder_entries_opt(biome, category);
            let added_slice = added.as_deref().unwrap_or_default();
            if let Some(resolved) = resolved_vanilla_pool(biome, category) {
                choose_weighted_resolved(resolved, added_slice, rand_gen)
            } else {
                choose_weighted_with_rng(pool(biome, category), added_slice, rand_gen)
            }
        }
    }
}

pub fn choose_spawn_entry(
    world: &Arc<World>,
    category: &'static MobCategory,
    block_pos: &BlockPos,
) -> Option<SpawnEntry> {
    let biome = world.get_biome(block_pos);
    if category == &MobCategory::WATER_AMBIENT
        && biome.has_tag(&MINECRAFT_REDUCE_WATER_AMBIENT_SPAWNS)
        && rng().random::<f32>() < 0.98f32
    {
        None
    } else {
        SpawnPool::resolve(
            structure_spawn_pool_at(world, category, block_pos),
            || biome,
            category,
        )
        .choose()
    }
}

#[must_use]
pub fn is_valid_spawn_position_for_type(
    world: &Arc<World>,
    block_pos: &BlockPos,
    category: &'static MobCategory,
    entity_type: &'static EntityType,
    spawner_type: &'static str,
    distance: f64,
    is_thundering: bool,
) -> bool {
    structure_spawn_pool_at(world, category, block_pos)
        .map_or_else(
            || pool(world.get_biome(block_pos), category),
            |structure| structure.vanilla,
        )
        .iter()
        .find(|spawner| spawner.r#type == spawner_type)
        .is_some_and(|spawner| {
            is_valid_spawn_position_for_entry(
                world,
                block_pos,
                category,
                SpawnEntry::Vanilla(spawner, entity_type),
                distance,
                is_thundering,
            )
        })
}

/// Vanilla `NaturalSpawner.isValidSpawnPostitionForType` for a vanilla or embedder entry.
#[must_use]
pub fn is_valid_spawn_position_for_entry(
    world: &Arc<World>,
    block_pos: &BlockPos,
    category: &'static MobCategory,
    entry: SpawnEntry,
    distance: f64,
    is_thundering: bool,
) -> bool {
    let border = BorderBounds::from_world(world);
    is_valid_spawn_position_for_entry_fast(
        world,
        block_pos,
        Vector2::new(
            get_section_cord(block_pos.0.x),
            get_section_cord(block_pos.0.z),
        ),
        None,
        category,
        entry,
        distance,
        is_thundering,
        border,
        false,
    )
}

#[inline]
fn structure_spawn_pool_fast(
    world: &World,
    category: &'static MobCategory,
    block_pos: &BlockPos,
    same_chunk: Option<&ChunkData>,
) -> Option<SpawnPool> {
    same_chunk.map_or_else(
        || structure_spawn_pool_at(world, category, block_pos),
        |chunk| {
            world
                .level
                .with_chunk_structure_spawn_bounds(chunk, |bounds| {
                    if bounds.is_empty() {
                        return None;
                    }
                    let below_is_nether_bricks = category == &MobCategory::MONSTER
                        && bounds.iter().any(|entry| {
                            entry.structure == pumpkin_data::structures::StructureKeys::Fortress
                        })
                        && block_state_id_fast(world, &block_pos.down(), Some(chunk))
                            .to_block()
                            .id
                            == Block::NETHER_BRICKS.id;
                    structure_spawn_pool_in_bounds(
                        bounds,
                        category,
                        block_pos,
                        below_is_nether_bricks,
                        EMBEDDER_STRUCTURE_SPAWNS.get().copied(),
                    )
                })
        },
    )
}

#[inline]
fn spawn_biome(
    world: &World,
    block_pos: &BlockPos,
    same_chunk: Option<&ChunkData>,
) -> &'static Biome {
    same_chunk.map_or_else(
        || world.get_biome(block_pos),
        |chunk| {
            world
                .level
                .biome_in_chunk(block_pos, chunk)
                .unwrap_or(&Biome::PLAINS)
        },
    )
}

fn entry_in_pool_fast(
    world: &World,
    block_pos: &BlockPos,
    category: &'static MobCategory,
    entry: SpawnEntry,
    entity_type: &'static EntityType,
    same_chunk: Option<&ChunkData>,
) -> bool {
    match entry {
        SpawnEntry::Vanilla(spawner, _) => {
            if !entity_type.summonable {
                return false;
            }
            if let Some(structure) =
                structure_spawn_pool_fast(world, category, block_pos, same_chunk)
            {
                let target = spawner
                    .r#type
                    .strip_prefix("minecraft:")
                    .unwrap_or(spawner.r#type);
                structure.vanilla.iter().any(|s| {
                    let name = s.r#type.strip_prefix("minecraft:").unwrap_or(s.r#type);
                    name == target
                })
            } else {
                let biome = spawn_biome(world, block_pos, same_chunk);
                resolved_vanilla_pool(biome, category).map_or_else(
                    || {
                        let target = spawner
                            .r#type
                            .strip_prefix("minecraft:")
                            .unwrap_or(spawner.r#type);
                        pool(biome, category).iter().any(|s| {
                            let name = s.r#type.strip_prefix("minecraft:").unwrap_or(s.r#type);
                            name == target
                        })
                    },
                    |resolved| {
                        resolved
                            .entries
                            .iter()
                            .any(|(_, et)| et.id == entity_type.id)
                    },
                )
            }
        }
        SpawnEntry::Embedder(spawn) => {
            let spawns = SpawnPool::resolve(
                structure_spawn_pool_fast(world, category, block_pos, same_chunk),
                || spawn_biome(world, block_pos, same_chunk),
                category,
            );
            spawns.added.is_some_and(|added| {
                added.iter().any(|other| {
                    other.id == spawn.id && other.index == spawn.index && other.weight > 0
                })
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[must_use]
fn is_valid_spawn_position_for_entry_fast(
    world: &Arc<World>,
    block_pos: &BlockPos,
    chunk_pos: Vector2<i32>,
    chunk: Option<&ChunkData>,
    category: &'static MobCategory,
    entry: SpawnEntry,
    distance: f64,
    is_thundering: bool,
    border: BorderBounds,
    just_chosen: bool,
) -> bool {
    let entity_type = entry.entity_type();
    if !entry.admits_natural_pool(category) {
        return false;
    }
    let (entry_category, can_spawn_far) = match entry {
        SpawnEntry::Embedder(spawn) if spawn.category != entity_type.category => (
            spawn.category,
            spawn.category == &MobCategory::CREATURE || spawn.category == &MobCategory::MISC,
        ),
        _ => (entity_type.category, entity_type.can_spawn_far_from_player),
    };
    let despawn_distance = f64::from(entry_category.despawn_distance);
    if !can_spawn_far && distance > despawn_distance * despawn_distance {
        return false;
    }
    let same_chunk = chunk.filter(|_| {
        get_section_cord(block_pos.0.x) == chunk_pos.x
            && get_section_cord(block_pos.0.z) == chunk_pos.y
    });
    let in_pool = if just_chosen {
        match entry {
            SpawnEntry::Vanilla(_, _) => entity_type.summonable,
            SpawnEntry::Embedder(_) => true,
        }
    } else {
        entry_in_pool_fast(world, block_pos, category, entry, entity_type, same_chunk)
    };
    if !in_pool {
        return false;
    }
    let valid_placement = entry.placement_type().map_or_else(
        || on_ground_placement_fast(world, block_pos, None, border, same_chunk),
        |placement_type| {
            is_spawn_position_ok_at_fast(
                world,
                block_pos,
                placement_type,
                entry.location(),
                border,
                same_chunk,
            )
        },
    );
    if !valid_placement {
        return false;
    }
    if !entry.check_rules(
        world,
        world.as_ref(),
        block_pos,
        is_thundering,
        EntitySpawnReason::Natural,
    ) {
        return false;
    }
    world.is_space_empty(entry.spawn_bounds(Vector3::new(
        f64::from(block_pos.0.x) + 0.5,
        f64::from(block_pos.0.y),
        f64::from(block_pos.0.z) + 0.5,
    )))
}

#[inline]
fn block_state_id_fast(
    world: &World,
    pos: &BlockPos,
    same_chunk: Option<&ChunkData>,
) -> pumpkin_data::BlockStateId {
    same_chunk.map_or_else(
        || world.get_block_state_id(pos),
        |chunk| {
            if !world.is_in_build_limit(*pos) {
                return Block::AIR.default_state.id;
            }
            chunk
                .section
                .get_block_absolute_y((pos.0.x & 15) as usize, pos.0.y, (pos.0.z & 15) as usize)
                .unwrap_or(Block::AIR.default_state.id)
        },
    )
}

#[inline]
fn block_state_if_loaded_fast(
    world: &World,
    pos: &BlockPos,
    same_chunk: Option<&ChunkData>,
) -> Option<&'static BlockState> {
    same_chunk.map_or_else(
        || world.get_block_state_if_loaded(pos),
        |chunk| {
            if !world.is_in_build_limit(*pos) {
                return None;
            }
            chunk
                .section
                .get_block_absolute_y((pos.0.x & 15) as usize, pos.0.y, (pos.0.z & 15) as usize)
                .map(BlockState::from_id)
        },
    )
}

#[must_use]
fn is_spawn_position_ok_at_fast(
    world: &World,
    block_pos: &BlockPos,
    entity_type: &'static EntityType,
    location: &SpawnLocation,
    border: BorderBounds,
    same_chunk: Option<&ChunkData>,
) -> bool {
    match location {
        SpawnLocation::InLava => {
            border.contains_block(block_pos.0.x, block_pos.0.z)
                && pumpkin_data::fluid::Fluid::of_block_state(block_state_id_fast(
                    world, block_pos, same_chunk,
                ))
                .has_tag(&MINECRAFT_LAVA)
        }
        SpawnLocation::InWater => {
            if !border.contains_block(block_pos.0.x, block_pos.0.z) {
                return false;
            }
            let (cur_id, above_id) = same_chunk.map_or_else(
                || {
                    (
                        block_state_id_fast(world, block_pos, None),
                        block_state_id_fast(world, &block_pos.up(), None),
                    )
                },
                |chunk| {
                    let (c, a) = chunk.section.get_block_pair_up_absolute_y(
                        (block_pos.0.x & 15) as usize,
                        block_pos.0.y,
                        (block_pos.0.z & 15) as usize,
                    );
                    (
                        c.unwrap_or(Block::AIR.default_state.id),
                        a.unwrap_or(Block::AIR.default_state.id),
                    )
                },
            );
            if !pumpkin_data::fluid::Fluid::of_block_state(cur_id).has_tag(&MINECRAFT_WATER) {
                return false;
            }
            !BlockState::from_id(above_id).is_solid_block()
        }
        SpawnLocation::OnGround => {
            on_ground_placement_fast(world, block_pos, Some(entity_type), border, same_chunk)
        }
        SpawnLocation::Unrestricted => true,
    }
}

fn on_ground_placement_fast(
    world: &World,
    pos: &BlockPos,
    placement_type: Option<&EntityType>,
    border: BorderBounds,
    same_chunk: Option<&ChunkData>,
) -> bool {
    if !world.is_in_build_limit(*pos) || !border.contains_block(pos.0.x, pos.0.z) {
        return false;
    }
    if let Some(chunk) = same_chunk {
        let (floor_id, current_id, above_id) = chunk.section.get_block_column_3_absolute_y(
            (pos.0.x & 15) as usize,
            pos.0.y,
            (pos.0.z & 15) as usize,
        );
        let floor = BlockState::from_id(floor_id.unwrap_or(Block::AIR.default_state.id));
        if !valid_spawn_floor(floor, placement_type) {
            return false;
        }
        let current = BlockState::from_id(current_id.unwrap_or(Block::AIR.default_state.id));
        if !valid_spawn_cell(world, current, placement_type) {
            return false;
        }
        if pos.0.y == world.get_top_y() {
            return true;
        }
        let above = BlockState::from_id(above_id.unwrap_or(Block::AIR.default_state.id));
        return valid_spawn_cell(world, above, placement_type);
    }
    let Some(floor) = block_state_if_loaded_fast(world, &pos.down(), None) else {
        return false;
    };
    if !valid_spawn_floor(floor, placement_type) {
        return false;
    }
    let Some(current) = block_state_if_loaded_fast(world, pos, None) else {
        return false;
    };
    if !valid_spawn_cell(world, current, placement_type) {
        return false;
    }
    if pos.0.y == world.get_top_y() {
        return true;
    }
    block_state_if_loaded_fast(world, &pos.up(), None)
        .is_some_and(|above| valid_spawn_cell(world, above, placement_type))
}

#[must_use]
pub fn is_spawn_position_ok(
    world: &Arc<World>,
    block_pos: &BlockPos,
    entity_type: &'static EntityType,
) -> bool {
    is_spawn_position_ok_at(
        world,
        block_pos,
        entity_type,
        &entity_type.spawn_restriction.location,
    )
}

/// `is_spawn_position_ok` with the placement location given separately from the type.
#[must_use]
pub fn is_spawn_position_ok_at(
    world: &Arc<World>,
    block_pos: &BlockPos,
    entity_type: &'static EntityType,
    location: &SpawnLocation,
) -> bool {
    let within_bounds = || {
        world
            .worldborder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_block(block_pos.0.x, block_pos.0.z)
    };

    match location {
        SpawnLocation::InLava => {
            within_bounds() && world.get_fluid(block_pos).has_tag(&MINECRAFT_LAVA)
        }
        SpawnLocation::InWater => {
            if !within_bounds() {
                return false;
            }
            let above_state = world.get_block_state(&block_pos.up());
            world.get_fluid(block_pos).has_tag(&MINECRAFT_WATER) && !above_state.is_solid_block()
        }
        SpawnLocation::OnGround => {
            is_on_ground_spawn_position_ok_loaded(world, block_pos, entity_type)
        }
        SpawnLocation::Unrestricted => true,
    }
}

/// Vanilla `ON_GROUND` placement, using only loaded block states. This is not
/// an entity collision, light, difficulty or natural-spawn rule check.
#[must_use]
pub fn is_on_ground_spawn_position_ok_loaded(
    world: &World,
    pos: &BlockPos,
    entity_type: &'static EntityType,
) -> bool {
    on_ground_placement(world, pos, Some(entity_type))
}

fn on_ground_placement(world: &World, pos: &BlockPos, placement_type: Option<&EntityType>) -> bool {
    if !world.is_in_build_limit(*pos)
        || !world
            .worldborder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_block(pos.0.x, pos.0.z)
    {
        return false;
    }
    let Some(floor) = world.get_block_state_if_loaded(&pos.down()) else {
        return false;
    };
    if !valid_spawn_floor(floor, placement_type) {
        return false;
    }
    let Some(current) = world.get_block_state_if_loaded(pos) else {
        return false;
    };
    if !valid_spawn_cell(world, current, placement_type) {
        return false;
    }
    // Vanilla reads void air above the build ceiling, but missing in-range
    // terrain must never be substituted with air.
    if pos.0.y == world.get_top_y() {
        return true;
    }
    world
        .get_block_state_if_loaded(&pos.up())
        .is_some_and(|above| valid_spawn_cell(world, above, placement_type))
}

#[must_use]
pub fn is_spawn_position_ok_cache(
    world: &World,
    cache: &dyn GenerationCache,
    block_pos: &BlockPos,
    entity_type: &'static EntityType,
) -> bool {
    is_spawn_position_ok_cache_at(
        world,
        BorderBounds::from_world(world),
        cache,
        block_pos,
        Some(entity_type),
        &entity_type.spawn_restriction.location,
    )
}

fn is_spawn_position_ok_cache_at(
    world: &World,
    border: BorderBounds,
    cache: &dyn GenerationCache,
    block_pos: &BlockPos,
    placement_type: Option<&EntityType>,
    location: &SpawnLocation,
) -> bool {
    let pos_vec = block_pos.0;
    if !matches!(location, SpawnLocation::Unrestricted)
        && !border.contains_block(pos_vec.x, pos_vec.z)
    {
        return false;
    }
    let state = GenerationCache::get_block_state(cache, &pos_vec).to_state();

    match location {
        SpawnLocation::InLava => {
            pumpkin_data::fluid::Fluid::of_block_state(state.id).has_tag(&MINECRAFT_LAVA)
        }
        SpawnLocation::InWater => {
            let above_pos = block_pos.up().0;
            let above_state = GenerationCache::get_block_state(cache, &above_pos).to_state();

            pumpkin_data::fluid::Fluid::of_block_state(state.id).has_tag(&MINECRAFT_WATER)
                && !above_state.is_solid_block()
        }
        SpawnLocation::OnGround => {
            let down_pos = block_pos.down().0;
            let up_pos = block_pos.up().0;

            let down = GenerationCache::get_block_state(cache, &down_pos).to_state();
            let up = GenerationCache::get_block_state(cache, &up_pos).to_state();

            let is_valid_spawn_below = valid_spawn_floor(down, placement_type);

            if is_valid_spawn_below {
                valid_spawn_cell(world, state, placement_type)
                    && valid_spawn_cell(world, up, placement_type)
            } else {
                false
            }
        }
        SpawnLocation::Unrestricted => true,
    }
}

#[must_use]
pub fn is_valid_empty_spawn_block(
    world: &World,
    state: &'static BlockState,
    entity_type: &'static EntityType,
) -> bool {
    valid_spawn_cell(world, state, Some(entity_type))
}

fn valid_spawn_cell(
    world: &World,
    state: &'static BlockState,
    placement_type: Option<&EntityType>,
) -> bool {
    if state.is_full_cube() {
        return false;
    }
    let block = Block::from_state_id(state.id);
    if is_signal_source(block.id)
        || (!state.id.is_vanilla() && world.block_registry.is_signal_source(block, state))
        || state.is_liquid()
        || ((placement_type.is_none() || !state.id.is_vanilla())
            && !pumpkin_data::fluid::Fluid::fluid_state_of(state.id)
                .1
                .is_empty)
    {
        return false;
    }
    if block.has_tag(&MINECRAFT_PREVENT_MOB_SPAWNING_INSIDE) {
        return false;
    }
    !is_block_dangerous(placement_type, state)
}

/// Java's block-class isSignalSource overrides. Every state of these vanilla
/// block types returns true in 26.3; connection direction and power level are
/// irrelevant. The block-state extractor does not currently export this flag.
const fn is_signal_source(id: BlockId) -> bool {
    matches!(
        id,
        BlockId::TEST_BLOCK
            | BlockId::DETECTOR_RAIL
            | BlockId::REDSTONE_WIRE
            | BlockId::LEVER
            | BlockId::STONE_PRESSURE_PLATE
            | BlockId::OAK_PRESSURE_PLATE
            | BlockId::SPRUCE_PRESSURE_PLATE
            | BlockId::BIRCH_PRESSURE_PLATE
            | BlockId::JUNGLE_PRESSURE_PLATE
            | BlockId::ACACIA_PRESSURE_PLATE
            | BlockId::CHERRY_PRESSURE_PLATE
            | BlockId::DARK_OAK_PRESSURE_PLATE
            | BlockId::PALE_OAK_PRESSURE_PLATE
            | BlockId::MANGROVE_PRESSURE_PLATE
            | BlockId::POPLAR_PRESSURE_PLATE
            | BlockId::BAMBOO_PRESSURE_PLATE
            | BlockId::REDSTONE_TORCH
            | BlockId::REDSTONE_WALL_TORCH
            | BlockId::STONE_BUTTON
            | BlockId::JUKEBOX
            | BlockId::REPEATER
            | BlockId::TRIPWIRE_HOOK
            | BlockId::OAK_BUTTON
            | BlockId::SPRUCE_BUTTON
            | BlockId::BIRCH_BUTTON
            | BlockId::JUNGLE_BUTTON
            | BlockId::ACACIA_BUTTON
            | BlockId::CHERRY_BUTTON
            | BlockId::DARK_OAK_BUTTON
            | BlockId::PALE_OAK_BUTTON
            | BlockId::MANGROVE_BUTTON
            | BlockId::POPLAR_BUTTON
            | BlockId::BAMBOO_BUTTON
            | BlockId::TRAPPED_CHEST
            | BlockId::LIGHT_WEIGHTED_PRESSURE_PLATE
            | BlockId::HEAVY_WEIGHTED_PRESSURE_PLATE
            | BlockId::COMPARATOR
            | BlockId::DAYLIGHT_DETECTOR
            | BlockId::REDSTONE_BLOCK
            | BlockId::OBSERVER
            | BlockId::LECTERN
            | BlockId::CRIMSON_PRESSURE_PLATE
            | BlockId::WARPED_PRESSURE_PLATE
            | BlockId::CRIMSON_BUTTON
            | BlockId::WARPED_BUTTON
            | BlockId::TARGET
            | BlockId::POLISHED_BLACKSTONE_PRESSURE_PLATE
            | BlockId::POLISHED_BLACKSTONE_BUTTON
            | BlockId::SCULK_SENSOR
            | BlockId::CALIBRATED_SCULK_SENSOR
            | BlockId::LIGHTNING_ROD
            | BlockId::EXPOSED_LIGHTNING_ROD
            | BlockId::WEATHERED_LIGHTNING_ROD
            | BlockId::OXIDIZED_LIGHTNING_ROD
            | BlockId::WAXED_LIGHTNING_ROD
            | BlockId::WAXED_EXPOSED_LIGHTNING_ROD
            | BlockId::WAXED_WEATHERED_LIGHTNING_ROD
            | BlockId::WAXED_OXIDIZED_LIGHTNING_ROD
    )
}

#[must_use]
pub(crate) fn is_valid_spawn_floor(
    state: &'static BlockState,
    entity_type: &'static EntityType,
) -> bool {
    valid_spawn_floor(state, Some(entity_type))
}

fn valid_spawn_floor(state: &'static BlockState, placement_type: Option<&EntityType>) -> bool {
    match Block::from_state_id(state.id).spawn_floor_predicate() {
        SpawnFloorPredicate::Default => {
            state.is_side_solid(BlockDirection::Up) && state.luminance < 14
        }
        SpawnFloorPredicate::Never => false,
        SpawnFloorPredicate::Always => true,
        SpawnFloorPredicate::OcelotOrParrot => {
            matches!(placement_type, Some(t) if t == &EntityType::OCELOT || t == &EntityType::PARROT)
        }
        SpawnFloorPredicate::PolarBear => placement_type == Some(&EntityType::POLAR_BEAR),
        SpawnFloorPredicate::FireImmune => placement_type.is_some_and(|t| t.fire_immune),
    }
}

pub(crate) fn is_block_dangerous(
    placement_type: Option<&EntityType>,
    state: &'static BlockState,
) -> bool {
    let block = Block::from_state_id(state.id);
    if placement_type.is_some_and(|t| block.has_tag(t.immune_to)) {
        return false;
    }
    if !placement_type.is_some_and(|t| t.fire_immune) && is_burning_block(block, state) {
        return true;
    }
    block.id == Block::WITHER_ROSE.id
        || block.id == Block::SWEET_BERRY_BUSH.id
        || block.id == Block::CACTUS.id
        || block.id == Block::POWDER_SNOW.id
}

fn is_burning_block(block: &Block, state: &BlockState) -> bool {
    block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_FIRE)
        || block.id == Block::LAVA.id
        || block.id == Block::MAGMA_BLOCK.id
        || block.id == Block::LAVA_CAULDRON.id
        || (block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_CAMPFIRES)
            && block.get_property(state.id, pumpkin_data::PropertyKey::Lit)
                == Some(pumpkin_data::Property::Lit(true)))
}

#[cfg(test)]
mod natural_spawner_hotpath_tests {
    #[test]
    fn named_ecology_uses_neither_carrier_nor_other_named_caps() {
        use super::{FIRST_EMBEDDER_SPAWN_CATEGORY, MobCategory, MobCounts, category_mask};

        const MARINE: MobCategory = MobCategory {
            id: FIRST_EMBEDDER_SPAWN_CATEGORY,
            max: 20,
            is_friendly: true,
            is_persistent: false,
            despawn_distance: 128,
        };
        const OTHER: MobCategory = MobCategory {
            id: FIRST_EMBEDDER_SPAWN_CATEGORY + 1,
            ..MARINE
        };
        let counts = MobCounts::with_named_count(2);
        for _ in 0..20 {
            counts.add(&MARINE);
            counts.add(&MobCategory::WATER_AMBIENT);
        }
        assert!(!counts.can_spawn(&MARINE));
        assert!(!counts.can_spawn(&MobCategory::WATER_AMBIENT));
        assert!(counts.can_spawn(&OTHER));
        assert!(counts.can_spawn(&MobCategory::UNDERGROUND_WATER_CREATURE));
        assert_eq!(category_mask(&MARINE) & category_mask(&OTHER), 0);

        counts.remove(&MARINE);
        assert!(counts.can_spawn(&MARINE));
        assert!(!counts.can_spawn(&MobCategory::WATER_AMBIENT));
        assert!(!counts.below_limit(&MARINE, 10)); // reduced eligible chunk count
        assert!(!MobCounts::with_named_count(0).can_spawn(&MARINE));
    }

    use super::*;

    #[test]
    fn fast_spawn_cell_matches_vanilla_registry_and_fluid_checks() {
        use pumpkin_data::{BlockStateId, fluid::Fluid};
        let registry = crate::block::registry::default_registry();
        for raw in 0..BlockStateId::COUNT {
            let id = BlockStateId::new(raw).expect("vanilla state");
            let (block, state) = BlockState::from_id_with_block(id);
            if state.is_full_cube() {
                continue;
            }
            assert_eq!(
                is_signal_source(block.id),
                registry.is_signal_source(block, state),
                "{}",
                block.name
            );
            assert_eq!(
                state.is_liquid(),
                Fluid::of_block_state(id).id != Fluid::EMPTY.id,
                "{}",
                block.name
            );
        }
    }

    #[test]
    fn natural_pool_honors_the_registered_category_not_the_carrier_category() {
        const TYPE: &EntityType = &EntityType::IRON_GOLEM;
        const VANILLA: &Spawner = &Spawner {
            r#type: "minecraft:iron_golem",
            min_count: 1,
            max_count: 1,
            weight: 80,
        };
        assert_eq!(TYPE.category, &MobCategory::MISC);
        let registered = SpawnEntry::Embedder(EmbedderSpawn {
            id: "sample:ground_monster",
            index: 0,
            carrier: TYPE,
            dimensions: None,
            category: &MobCategory::MONSTER,
            location: &SpawnLocation::OnGround,
            weight: 80,
            min_count: 1,
            max_count: 1,
            carrier_rules: false,
            default_ground_placement: true,
            pack_limits: None,
        });
        assert!(registered.admits_natural_pool(&MobCategory::MONSTER));
        assert_eq!(
            registered.pack_limits().max_cluster_size,
            TYPE.limit_per_chunk
        );
        assert!(registered.pack_limits().use_carrier_group_stop);
        let SpawnEntry::Embedder(mut registered) = registered else {
            return;
        };
        registered.pack_limits = Some(EmbedderSpawnPackLimits {
            max_cluster_size: 2,
            use_carrier_group_stop: false,
        });
        let registered = SpawnEntry::Embedder(registered);
        assert_eq!(registered.pack_limits().max_cluster_size, 2);
        assert!(!registered.pack_limits().use_carrier_group_stop);
        assert!(!registered.admits_natural_pool(&MobCategory::CREATURE));
        assert!(!registered.admits_natural_pool(&MobCategory::MISC));
        assert!(!SpawnEntry::Vanilla(VANILLA, TYPE).admits_natural_pool(&MobCategory::MONSTER));
    }

    #[test]
    fn named_spawn_costs_override_carriers_at_the_native_energy_boundary() {
        let authored = |charge, energy_budget| SpawnCosts {
            charge,
            energy_budget,
        };
        let table = SpawnCostsLookup::Runtime(std::collections::BTreeMap::from([
            ("sample:burrower".into(), authored(0.4, 0.1)),
            ("sample:flier".into(), authored(0.25, 0.1)),
            ("zombie".into(), authored(0.75, 0.2)),
        ]));
        let cost =
            |name| registered_spawn_cost(&table, "zombie", || Some(name)).expect("priced entry");
        let other = cost("sample:burrower");
        let charges = PotentialCalculator::default();
        let source = BlockPos::new(0, 64, 0);
        let near = BlockPos::new(1, 64, 0);
        let far = BlockPos::new(2, 64, 0);
        charges.add_charge(&source, other.charge);
        assert!(charges.get_potential_energy_change(&near, other.charge) > other.energy_budget);
        assert!(charges.get_potential_energy_change(&far, other.charge) <= other.energy_budget);
        let flier = cost("sample:flier");
        assert!(charges.get_potential_energy_change(&near, flier.charge) <= flier.energy_budget);
        assert_eq!(cost("sample:unknown").charge.to_bits(), 0.75f64.to_bits());
        assert!(registered_spawn_cost(&table, "bat", || Some("sample:uncharged")).is_none());
        charges.remove_charge(&source, other.charge);
        assert!(charges.get_potential_energy_change(&near, other.charge) <= other.energy_budget);
        let stock = SpawnCostsLookup::Vanilla(&[]);
        assert!(
            registered_spawn_cost(&stock, "bat", || panic!("stock biome must not query mod"))
                .is_none()
        );
    }

    #[test]
    fn resolved_vanilla_pools_match_raw_biome_spawners() {
        for biome_id in 0u8..=127 {
            let Some(biome) = Biome::from_id(biome_id) else {
                continue;
            };
            for category in MobCategory::SPAWNING_CATEGORIES {
                let resolved = resolved_vanilla_pool(biome, category).expect("biome/cat in table");
                let mut expected_weight = 0i64;
                let mut expected_count = 0usize;
                for spawner in pool(biome, category) {
                    if spawner.weight <= 0 {
                        continue;
                    }
                    let name = spawner
                        .r#type
                        .strip_prefix("minecraft:")
                        .unwrap_or(spawner.r#type);
                    if let Some(et) = EntityType::from_name(name) {
                        expected_weight += i64::from(spawner.weight);
                        assert_eq!(resolved.entries[expected_count].1.id, et.id);
                        expected_count += 1;
                    }
                }
                assert_eq!(resolved.entries.len(), expected_count);
                assert_eq!(resolved.total_weight, expected_weight);
            }
        }
    }

    #[test]
    fn never_far_categories_have_no_distant_or_larger_despawn_entries() {
        for biome_id in 0u8..=127 {
            let Some(biome) = Biome::from_id(biome_id) else {
                continue;
            };
            for category in MobCategory::SPAWNING_CATEGORIES {
                if !category_never_spawns_far(category) {
                    continue;
                }
                for spawner in pool(biome, category) {
                    let name = spawner
                        .r#type
                        .strip_prefix("minecraft:")
                        .unwrap_or(spawner.r#type);
                    let Some(et) = EntityType::from_name(name) else {
                        continue;
                    };
                    assert!(!et.can_spawn_far_from_player);
                    assert!(et.category.despawn_distance <= category.despawn_distance);
                }
            }
        }
    }

    #[test]
    fn border_bounds_matches_worldborder_containment() {
        let wb = crate::world::border::Worldborder::new(10.0, -20.0, 100.0, 0, 5, 15);
        let half = wb.new_diameter / 2.0;
        let bounds = BorderBounds {
            min_x: wb.center_x - half,
            max_x: wb.center_x + half,
            min_z: wb.center_z - half,
            max_z: wb.center_z + half,
        };
        for x in [-45, -40, 0, 59, 60, 65] {
            for z in [-75, -70, -20, 29, 30, 35] {
                assert_eq!(
                    bounds.contains(f64::from(x), f64::from(z)),
                    wb.contains(f64::from(x), f64::from(z))
                );
                assert_eq!(bounds.contains_block(x, z), wb.contains_block(x, z));
            }
        }
    }

    #[tokio::test]
    async fn wolf_pack_uses_first_spawn_biome_before_chunk_load()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{ai::test_support::world, mob::spawn::SpawnGroupData};
        use pumpkin_data::wolf_variant::WolfVariant;

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let mut group = None;
        for (x, biome) in [(4.0, &Biome::GROVE), (8.0, &Biome::FOREST)] {
            let wolf = from_type(
                &EntityType::WOLF,
                Vector3::new(x, 64.0, 4.0),
                &world,
                Uuid::new_v4(),
            );
            group = finalize_spawn(
                &wolf,
                &world,
                EntitySpawnReason::ChunkGeneration(biome),
                group,
            );
            assert!(matches!(
                group,
                Some(SpawnGroupData::WolfPack(WolfVariant::Snowy))
            ));
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn spawn_state_counts_entities_outside_active_chunks()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{ai::test_support::world, r#type::from_type};

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        // Nothing has been marked active, so the entity's chunk is outside the
        // simulation-distance set. Vanilla still counts it through `getFullChunk`.
        assert!(
            world
                .active_chunks
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        let entity: Arc<dyn EntityBase> = from_type(
            &EntityType::ZOMBIE,
            Vector3::new(8.0, 64.0, 8.0),
            &world,
            Uuid::new_v4(),
        );
        let entities = crate::world::EntityStore::new();
        entities.push(entity);

        let state = SpawnState::new(289, &entities, &world);

        assert_eq!(
            state
                .mob_category_counts
                .counter(&MobCategory::MONSTER)
                .ok_or("missing monster category")?
                .load(Relaxed),
            1
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn pack_crossing_into_a_neighbor_requires_the_whole_chunk_inside_the_border()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let pos = BlockPos::new(96, 64, 0);
        *world.active_chunks.write().map_err(|_| "active chunks")? =
            Arc::new(std::iter::once(pos.chunk_position()).collect());
        let allowed = || {
            is_right_distance_to_player_and_spawn_point(&world, &pos, &Vector2::new(5, 0), 625.0)
        };

        world.worldborder.lock().map_err(|_| "border")?.new_diameter = 200.0;
        assert!(!allowed());
        world.worldborder.lock().map_err(|_| "border")?.new_diameter = 224.0;
        assert!(allowed());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn spawn_distance_uses_the_configured_respawn_dimension()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::ai::test_support::world_in_dimension;
        use pumpkin_data::dimension::Dimension;

        let folder = tempfile::tempdir()?;
        let world = world_in_dimension(&folder, Dimension::THE_NETHER.clone());
        let mut info = (**world.level_info.load()).clone();
        let pos = BlockPos::new(info.spawn_x, info.spawn_y, info.spawn_z);
        let allowed = || {
            is_right_distance_to_player_and_spawn_point(&world, &pos, &pos.chunk_position(), 625.0)
        };
        assert!(allowed());
        info.spawn_dimension = world.dimension.minecraft_name.to_owned();
        world.level_info.store(Arc::new(info));
        assert!(!allowed());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn stationary_mob_uses_spawn_cost_from_newly_loaded_neighbor()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{ai::test_support::world, r#type::from_type};
        use pumpkin_world::chunk::ChunkData;

        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let pos = BlockPos::new(0, 64, 5);
        let mob: Arc<dyn EntityBase> = from_type(
            &EntityType::ENDERMAN,
            Vector3::new(0.5, 64.0, 5.5),
            &world,
            Uuid::new_v4(),
        );
        let entities = crate::world::EntityStore::new();
        entities.push(mob);
        // Vanilla 26.4 BiomeManager with seed 0 selects quart (-1, 16, 0).
        let chunk = ChunkData::empty_sync(-1, 0);
        chunk
            .section
            .biome_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)[8]
            .set(3, 0, 0, Biome::WARPED_FOREST.id);
        world.level.loaded_chunks.insert(Vector2::new(-1, 0), chunk);
        let state = SpawnState::new(289, &entities, &world);
        assert!(!state.can_spawn(&EntityType::ENDERMAN, &pos, &world));
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn potential_change_is_finite_beyond_i32_range() {
        let origin = BlockPos::new(0, 64, 0);
        for (far, distance) in [
            (BlockPos::new(46_342, 64, 0), 46_342.0),
            (
                BlockPos::new(40_000, 64, 40_000),
                40_000f64.hypot(40_000f64),
            ),
        ] {
            let change = PointCharge(far, 1.0).get_potential_change(&origin);

            assert_eq!(change, 1.0 / distance, "wrong potential for {far:?}");
        }
    }

    #[test]
    fn vanilla_spawn_floor_predicates_are_preserved() {
        for (block, entity_type, expected) in [
            (&Block::BEDROCK, &EntityType::CREEPER, false),
            (&Block::STONE, &EntityType::CREEPER, true),
            (&Block::GLASS, &EntityType::CREEPER, false),
            (&Block::OAK_LEAVES, &EntityType::OCELOT, true),
            (&Block::OAK_LEAVES, &EntityType::CREEPER, false),
            (&Block::ICE, &EntityType::POLAR_BEAR, true),
            (&Block::ICE, &EntityType::CREEPER, false),
            (&Block::MAGMA_BLOCK, &EntityType::BLAZE, true),
            (&Block::MAGMA_BLOCK, &EntityType::CREEPER, false),
            (&Block::JACK_O_LANTERN, &EntityType::CREEPER, true),
        ] {
            assert_eq!(
                is_valid_spawn_floor(block.default_state, entity_type),
                expected,
                "{}",
                block.name
            );
        }
    }

    #[test]
    fn spawners_are_picked_by_weight() {
        use rand::{SeedableRng, rngs::StdRng};

        const fn spawner(r#type: &'static str, weight: i32) -> Spawner {
            Spawner {
                r#type,
                min_count: 1,
                max_count: 1,
                weight,
            }
        }
        static WEIGHTED: [Spawner; 2] = [
            spawner("minecraft:zombie", 99),
            spawner("minecraft:skeleton", 1),
        ];
        static ZERO: [Spawner; 2] = [
            spawner("minecraft:zombie", 0),
            spawner("minecraft:skeleton", 1),
        ];
        let mut rng = StdRng::seed_from_u64(0);
        let mut pick = |spawners| {
            choose_weighted_with_rng(spawners, &[], &mut rng)
                .map(|entry| entry.entity_type().resource_name)
        };
        let rare = (0..10_000)
            .filter(|_| pick(&WEIGHTED) == Some("skeleton"))
            .count();
        assert!(
            (50..=150).contains(&rare),
            "rare spawner picked {rare} times"
        );
        for _ in 0..1_000 {
            assert_eq!(pick(&ZERO), Some("skeleton"));
        }
        assert!(pick(&ZERO[..1]).is_none());
        assert!(pick(&[]).is_none());
    }

    #[test]
    fn structure_spawn_overrides_match_piece_and_full_bounds() {
        use pumpkin_data::structures::StructureKeys;
        use pumpkin_util::math::block_box::BlockBox;
        use pumpkin_world::chunk::ChunkStructureBounds;

        let structure_spawn_override_at =
            |bounds: &[ChunkStructureBounds], category, pos: &BlockPos, bricks| {
                structure_spawn_pool_in_bounds(bounds, category, pos, bricks, None)
                    .map(|pool| pool.vanilla)
            };

        let fortress = [ChunkStructureBounds {
            structure: StructureKeys::Fortress,
            bounding_box: BlockBox::new(0, 40, 0, 31, 80, 31),
            pieces: Box::new([BlockBox::new(4, 50, 4, 12, 60, 12)]),
        }];

        // Inside a fortress piece: returns fortress monster overrides with 26.4 counts.
        let in_piece = structure_spawn_override_at(
            &fortress,
            &MobCategory::MONSTER,
            &BlockPos::new(8, 55, 8),
            false,
        )
        .expect("fortress piece override");
        let wither = in_piece
            .iter()
            .find(|s| s.r#type == "minecraft:wither_skeleton")
            .expect("wither skeleton");
        assert_eq!(
            (wither.weight, wither.min_count, wither.max_count),
            (8, 5, 5)
        );
        let skeleton = in_piece
            .iter()
            .find(|s| s.r#type == "minecraft:skeleton")
            .expect("skeleton");
        assert_eq!(
            (skeleton.weight, skeleton.min_count, skeleton.max_count),
            (2, 5, 5)
        );
        let blaze = in_piece
            .iter()
            .find(|s| s.r#type == "minecraft:blaze")
            .expect("blaze");
        assert_eq!((blaze.weight, blaze.min_count, blaze.max_count), (10, 2, 3));

        // Outside pieces but inside outer fortress bounds: only overrides on nether bricks.
        let outside_piece = BlockPos::new(20, 55, 20);
        assert!(
            structure_spawn_override_at(&fortress, &MobCategory::MONSTER, &outside_piece, false)
                .is_none()
        );
        assert!(
            structure_spawn_override_at(&fortress, &MobCategory::MONSTER, &outside_piece, true)
                .is_some()
        );

        // Ancient City full bounds suppresses monster spawning with an empty slice (not None).
        let ancient_city = [ChunkStructureBounds {
            structure: StructureKeys::AncientCity,
            bounding_box: BlockBox::new(0, -50, 0, 15, -20, 15),
            pieces: Box::new([]),
        }];
        let suppressed = structure_spawn_override_at(
            &ancient_city,
            &MobCategory::MONSTER,
            &BlockPos::new(5, -35, 5),
            false,
        );
        assert!(matches!(suppressed, Some(&[])));

        // Swamp hut piece overrides both monster (witch) and creature (cat).
        let swamp_hut = [ChunkStructureBounds {
            structure: StructureKeys::SwampHut,
            bounding_box: BlockBox::new(0, 60, 0, 10, 70, 10),
            pieces: Box::new([BlockBox::new(2, 62, 2, 8, 68, 8)]),
        }];
        let hut_monsters = structure_spawn_override_at(
            &swamp_hut,
            &MobCategory::MONSTER,
            &BlockPos::new(5, 64, 5),
            false,
        )
        .expect("swamp hut monster");
        assert_eq!(hut_monsters.len(), 1);
        assert_eq!(hut_monsters[0].r#type, "minecraft:witch");
        let hut_creatures = structure_spawn_override_at(
            &swamp_hut,
            &MobCategory::CREATURE,
            &BlockPos::new(5, 64, 5),
            false,
        )
        .expect("swamp hut creature");
        assert_eq!(hut_creatures.len(), 1);
        assert_eq!(hut_creatures[0].r#type, "minecraft:cat");
    }

    #[test]
    fn unlit_campfire_is_not_dangerous_for_spawning() {
        use pumpkin_data::block_properties::CampfireLikeProperties;
        let mut unlit = CampfireLikeProperties::default(&Block::CAMPFIRE);
        unlit.lit = false;
        let unlit_state = BlockState::from_id(unlit.to_state_id(&Block::CAMPFIRE));

        let mut lit = CampfireLikeProperties::default(&Block::CAMPFIRE);
        lit.lit = true;
        let lit_state = BlockState::from_id(lit.to_state_id(&Block::CAMPFIRE));

        assert!(!is_block_dangerous(Some(&EntityType::ZOMBIE), unlit_state));
        assert!(is_block_dangerous(Some(&EntityType::ZOMBIE), lit_state));
        assert!(!is_block_dangerous(Some(&EntityType::BLAZE), lit_state));
    }
}
