use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{
    Arc, LazyLock, Mutex,
    atomic::{AtomicU8, AtomicU32, Ordering::Relaxed},
};

use pumpkin_data::{
    Block, BlockId, BlockState, BlockStateId,
    attributes::Attributes,
    damage::DamageType,
    entity::EntityType,
    fluid::Fluid,
    item_stack::ItemStack,
    particle::Particle,
    sound::Sound,
    tag::{Tag, Taggable},
};
use pumpkin_util::math::{
    boundingbox::BoundingBox, position::BlockPos, vector2::Vector2, vector3::Vector3,
};
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::world::BlockAccessor;
use rand::{RngExt, seq::SliceRandom};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    block::{
        ExplodeArgs,
        blocks::fire::{FireBlockBase, fire::FireBlock},
        collect_loot,
    },
    entity::{EntityBase, item::ItemEntity, projectile::is_redirectable, tnt::TNTEntity},
    world::loot::LootContextParameters,
};

use super::{BlockFlags, World};

mod persisted;
pub(super) use persisted::BlastRequest;
use persisted::{BlastSnapshot, SnapshotPhase};

/// Remove positions from the blast after ray collection, before block effects and fire.
pub type ExplosionBlockFilter = fn(&World, Option<&dyn EntityBase>, &mut Vec<BlockPos>);
static EXPLOSION_BLOCK_FILTER: std::sync::OnceLock<ExplosionBlockFilter> =
    std::sync::OnceLock::new();

pub fn install_explosion_block_filter(hook: ExplosionBlockFilter) -> bool {
    EXPLOSION_BLOCK_FILTER.set(hook).is_ok()
}

/// Snapshot additional block resistance once before each explosion ray march.
pub type ExplosionResistanceHook = fn(&World, &mut FxHashMap<BlockPos, f32>);
static EXPLOSION_RESISTANCE: std::sync::OnceLock<ExplosionResistanceHook> =
    std::sync::OnceLock::new();

pub fn install_explosion_resistance_hook(hook: ExplosionResistanceHook) -> bool {
    EXPLOSION_RESISTANCE.set(hook).is_ok()
}


/// A bounded fluid-transparent mob impact with authored flat rays and a
/// tagged replacement for regenerating terrain. Existing blasts do not use it.
pub struct FlatMobTerrainProfile {
    stops: FxHashSet<BlockId>,
    regenerates: FxHashSet<BlockId>,
    replacement: BlockStateId,
    generation: u64,
}

pub const MAX_FLAT_MOB_TERRAIN_POWER: f32 = 5.0;

impl FlatMobTerrainProfile {
    pub fn new(
        stops: impl IntoIterator<Item = BlockId>,
        regenerates: impl IntoIterator<Item = BlockId>,
        replacement: BlockStateId,
        generation: u64,
    ) -> Option<Self> {
        let stops: FxHashSet<_> = stops.into_iter().collect();
        let regenerates: FxHashSet<_> = regenerates.into_iter().collect();
        let state = replacement.to_state();
        let replacement_block = replacement.to_block().id;
        if stops.is_empty()
            || stops.len() > 4_096
            || regenerates.is_empty()
            || regenerates.len() > 4_096
            || state.is_air()
            || state.has_block_entity()
            || !Fluid::fluid_state_of(replacement).1.is_empty
            || stops.contains(&replacement_block)
            || super::is_protected_cell(replacement)
        {
            return None;
        }
        Some(Self {
            stops,
            regenerates,
            replacement,
            generation,
        })
    }
}

#[derive(Clone, Copy)]
struct FlatRaySample {
    state: BlockStateId,
    charge: f32,
}

const FLAT_RAY_STEP: f64 = 0.300_000_011_920_928_96;
const FLAT_RAY_FADE: f32 = 0.225_000_01;

static FLAT_MOB_RAY_DIRS: LazyLock<[[f64; 3]; RAY_COUNT]> = LazyLock::new(|| {
    let mut dirs = [[0.0; 3]; RAY_COUNT];
    let mut index = 0;
    for x in 0u8..16 {
        for y in 0u8..16 {
            for z in 0u8..16 {
                if x > 0 && x < 15 && y > 0 && y < 15 && z > 0 && z < 15 {
                    continue;
                }
                let [dx, dy, dz] = [x, y, z].map(|axis| {
                    f64::from(f32::from(axis) / 15.0 * 2.0 - 1.0)
                });
                let dy = dy * 0.5;
                let length = (dx * dx + dy * dy + dz * dz).sqrt();
                dirs[index] = [dx / length, dy / length, dz / length];
                index += 1;
            }
        }
    }
    dirs
});

fn flat_ray_charge(resistance: f32, wet: bool) -> Option<f32> {
    if wet {
        return Some(0.0);
    }
    (resistance.is_finite() && resistance >= 0.0)
        .then_some((resistance + 0.3) * 0.3)
}

/// The terminal dry cell is still collected: the authored ray entered it
/// with positive energy, even if its block resistance exhausts the ray.
fn march_flat_mob_ray(
    mut point: [f64; 3],
    direction: [f64; 3],
    mut energy: f32,
    mut sample: impl FnMut(BlockPos) -> Option<FlatRaySample>,
    mut collect: impl FnMut(BlockPos, BlockStateId),
) {
    // At the bounded maximum power, even all-fluid rays exhaust before 30 steps.
    for _ in 0..32 {
        if energy <= 0.0 {
            break;
        }
        let pos = BlockPos::floored(point[0], point[1], point[2]);
        let Some(cell) = sample(pos) else {
            break;
        };
        energy -= cell.charge;
        collect(pos, cell.state);
        for axis in 0..3 {
            point[axis] += direction[axis] * FLAT_RAY_STEP;
        }
        energy -= FLAT_RAY_FADE;
    }
}

/// Defines the type of explosion interaction with the world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplosionInteraction {
    None,
    Block,
    Mob,
    Tnt,
    Trigger,
}

/// Defines how an explosion interacts with blocks in the world.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BlockInteraction {
    /// Keeps blocks intact (no block damage, no drops).
    Keep,
    /// Destroys blocks and drops 100% of items without decay.
    Destroy,
    /// Destroys blocks and applies loot decay based on explosion radius.
    DestroyWithDecay,
    /// Triggers block effects without destroying them.
    TriggerBlock,
}

/// Defines how damage and block destruction are calculated for an explosion.
pub trait ExplosionDamageCalculator: Send + Sync {
    /// Returns the block's explosion resistance. If None, the block is treated as air/empty.
    fn get_block_explosion_resistance(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        block: &Block,
        fluid: &pumpkin_data::fluid::FluidState,
    ) -> Option<f32> {
        if block.default_state.is_air() && fluid.is_empty {
            None
        } else {
            Some(fluid.blast_resistance.max(block.blast_resistance))
        }
    }

    /// Returns whether this block should be destroyed / affected by the explosion.
    fn should_block_explode(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        _block: &Block,
        _power: f32,
    ) -> bool {
        true
    }

    /// Returns whether the entity should take damage from the explosion.
    fn should_damage_entity(&self, _explosion: &Explosion, _entity: &dyn EntityBase) -> bool {
        true
    }

    /// Returns knockback multiplier for the given entity (default 1.0).
    fn get_knockback_multiplier(&self, _entity: &dyn EntityBase) -> f32 {
        1.0
    }

    /// Calculates the damage amount to deal to the entity given the exposure.
    fn get_entity_damage_amount(
        &self,
        explosion: &Explosion,
        entity: &dyn EntityBase,
        exposure: f32,
    ) -> f32 {
        let radius = explosion.power as f64 * 2.0;
        let distance = (entity
            .get_entity()
            .pos
            .load()
            .squared_distance_to_vec(&explosion.pos))
        .sqrt()
            / radius;
        let damage_multiplier = (1.0 - distance) * exposure as f64;
        // Vanilla scales by the doubled radius, not the power.
        (f64::midpoint(damage_multiplier * damage_multiplier, damage_multiplier) * 7.0 * radius
            + 1.0) as f32
    }
}

/// Default explosion damage calculator implementing vanilla standard explosion rules.
pub struct DefaultExplosionDamageCalculator;

impl ExplosionDamageCalculator for DefaultExplosionDamageCalculator {}

/// A configurable explosion damage calculator (e.g. for wind charges, mace wind bursts).
pub struct SimpleExplosionDamageCalculator {
    pub explodes_blocks: bool,
    pub damages_entities: bool,
    pub knockback_multiplier: Option<f32>,
    pub immune_blocks: Option<&'static Tag>,
}

impl SimpleExplosionDamageCalculator {
    #[must_use]
    pub const fn new(
        explodes_blocks: bool,
        damages_entities: bool,
        knockback_multiplier: Option<f32>,
        immune_blocks: Option<&'static Tag>,
    ) -> Self {
        Self {
            explodes_blocks,
            damages_entities,
            knockback_multiplier,
            immune_blocks,
        }
    }
}

impl ExplosionDamageCalculator for SimpleExplosionDamageCalculator {
    fn get_block_explosion_resistance(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        block: &Block,
        fluid: &pumpkin_data::fluid::FluidState,
    ) -> Option<f32> {
        if let Some(immune_tag) = self.immune_blocks {
            return block.has_tag(immune_tag).then_some(3_600_000.0);
        }
        if block.default_state.is_air() && fluid.is_empty {
            None
        } else {
            Some(fluid.blast_resistance.max(block.blast_resistance))
        }
    }

    fn should_block_explode(
        &self,
        _explosion: &Explosion,
        _world: &World,
        _pos: &BlockPos,
        _block: &Block,
        _power: f32,
    ) -> bool {
        self.explodes_blocks
    }

    fn should_damage_entity(&self, _explosion: &Explosion, _entity: &dyn EntityBase) -> bool {
        self.damages_entities
    }

    fn get_knockback_multiplier(&self, _entity: &dyn EntityBase) -> f32 {
        self.knockback_multiplier.unwrap_or(1.0)
    }
}

/// The loaded chunks around an explosion, looked up once. Its rays and exposure checks read
/// blocks through them instead of finding the chunk in the level for every block.
pub(crate) struct ExplosionChunks<'w> {
    world: &'w World,
    min_x: i32,
    min_z: i32,
    width: i32,
    depth: i32,
    chunks: Vec<Option<Arc<ChunkData>>>,
    cache: Option<BlockCache>,
}

/// Block states read during one pass, in a cube around the explosion. Each cell holds the
/// pass stamp in its high half and the state in its low half: a cell from an earlier pass is
/// stale, so starting a pass forgets everything without clearing the cube. A pass is a stretch
/// in which nothing can change a block: the ray march, or one entity's exposure.
struct BlockCache {
    origin: [i32; 3],
    side: i32,
    cells: Vec<AtomicU32>,
    stamp: AtomicU32,
    /// Per-local-Y layer air summary for the current pass: 0 = unknown, 1 = all AIR, 2 = non-air.
    y_layer_air: [AtomicU8; Self::MAX_SIDE as usize],
}

thread_local! {
    static EXPLOSION_BLOCK_CACHE: RefCell<Option<BlockCache>> = const { RefCell::new(None) };
}

const LAYER_UNKNOWN: u8 = 0;
const LAYER_ALL_AIR: u8 = 1;
const LAYER_HAS_BLOCK: u8 = 2;

impl BlockCache {
    /// Cubes past this side read the chunks directly, rather than allocate a large cube.
    const MAX_SIDE: i32 = 64;

    fn acquire(center: Vector3<f64>, radius: f64) -> Option<Self> {
        let radius = radius.ceil() as i32;
        let side = 2 * radius + 1;
        if side > Self::MAX_SIDE {
            return None;
        }
        let at = |v: f64| v.floor() as i32 - radius;
        let origin = [at(center.x), at(center.y), at(center.z)];
        let needed = (side * side * side) as usize;
        if let Some(mut cached) = EXPLOSION_BLOCK_CACHE.with(|slot| slot.borrow_mut().take()) {
            cached.origin = origin;
            cached.side = side;
            if cached.cells.len() < needed {
                cached.cells.resize_with(needed, || AtomicU32::new(0));
            }
            cached.next_pass();
            return Some(cached);
        }
        Some(Self {
            origin,
            side,
            cells: (0..needed).map(|_| AtomicU32::new(0)).collect(),
            stamp: AtomicU32::new(1),
            y_layer_air: std::array::from_fn(|_| AtomicU8::new(LAYER_UNKNOWN)),
        })
    }

    fn cell(&self, position: &BlockPos) -> Option<&AtomicU32> {
        let offset = |axis: usize, v: i32| {
            let d = v - self.origin[axis];
            (0..self.side).contains(&d).then_some(d)
        };
        let x = offset(0, position.0.x)?;
        let y = offset(1, position.0.y)?;
        let z = offset(2, position.0.z)?;
        self.cells
            .get(((y * self.side + z) * self.side + x) as usize)
    }

    fn next_pass(&self) {
        let stamp = self.stamp.load(Relaxed) + 1;
        if stamp > u32::from(u16::MAX) {
            for cell in &self.cells {
                cell.store(0, Relaxed);
            }
            self.stamp.store(1, Relaxed);
        } else {
            self.stamp.store(stamp, Relaxed);
        }
        for layer in &self.y_layer_air[..self.side as usize] {
            layer.store(LAYER_UNKNOWN, Relaxed);
        }
    }
}

impl Drop for ExplosionChunks<'_> {
    fn drop(&mut self) {
        if let Some(cache) = self.cache.take() {
            EXPLOSION_BLOCK_CACHE.with(|slot| {
                let mut slot = slot.borrow_mut();
                if slot
                    .as_ref()
                    .is_none_or(|existing| cache.cells.len() >= existing.cells.len())
                {
                    *slot = Some(cache);
                }
            });
        }
    }
}

impl<'w> ExplosionChunks<'w> {
    /// The chunks within `radius` blocks of `center`, horizontally.
    pub(crate) fn around(world: &'w World, center: Vector3<f64>, radius: f64) -> Self {
        let chunk_of = |v: f64| (v.floor() as i32) >> 4;
        let (min_x, max_x) = (chunk_of(center.x - radius), chunk_of(center.x + radius));
        let (min_z, max_z) = (chunk_of(center.z - radius), chunk_of(center.z + radius));
        let (width, depth) = (max_x - min_x + 1, max_z - min_z + 1);
        let mut chunks = Vec::with_capacity((width * depth).max(0) as usize);
        for z in min_z..=max_z {
            for x in min_x..=max_x {
                chunks.push(
                    world
                        .level
                        .read_chunk_sync(&Vector2::new(x, z), std::clone::Clone::clone),
                );
            }
        }
        Self {
            world,
            min_x,
            min_z,
            width,
            depth,
            chunks,
            cache: BlockCache::acquire(center, radius),
        }
    }

    /// Large explosions sample only the chunks each ray reaches.
    const fn sparse(world: &'w World) -> Self {
        Self {
            world,
            min_x: 0,
            min_z: 0,
            width: 0,
            depth: 0,
            chunks: Vec::new(),
            cache: None,
        }
    }

    /// Starts a pass: blocks may have changed since the previous one, so none of its reads
    /// are reused.
    fn next_pass(&self) {
        if let Some(cache) = &self.cache {
            cache.next_pass();
        }
    }

    /// Returns true if every block in the cube at world `y` is `BlockStateId::AIR`.
    fn is_y_layer_air(&self, y: i32) -> bool {
        let Some(cache) = &self.cache else {
            return false;
        };
        let ly = y - cache.origin[1];
        if !(0..cache.side).contains(&ly) {
            return false;
        }
        match cache.y_layer_air[ly as usize].load(Relaxed) {
            LAYER_ALL_AIR => return true,
            LAYER_HAS_BLOCK => return false,
            _ => {}
        }
        // Fast check: if every chunk in the explosion's footprint has a homogeneous AIR section
        // containing `y`, mark all covered Y layers of that section as air in O(1).
        let mut all_sections_air = true;
        for chunk in self.chunks.iter().flatten() {
            let rel_y = y - chunk.section.min_y;
            if rel_y < 0 {
                continue;
            }
            let sec_idx = (rel_y >> 4) as usize;
            let guard = chunk
                .section
                .block_sections
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(palette) = guard.get(sec_idx)
                && !matches!(
                    palette,
                    pumpkin_world::chunk::palette::BlockPalette::Homogeneous(id)
                        if *id == BlockStateId::AIR
                )
            {
                all_sections_air = false;
                break;
            }
        }
        if all_sections_air {
            let sec_base = y & !15;
            for sy in sec_base..(sec_base + 16) {
                let sly = sy - cache.origin[1];
                if (0..cache.side).contains(&sly) {
                    cache.y_layer_air[sly as usize].store(LAYER_ALL_AIR, Relaxed);
                }
            }
            return true;
        }
        let x0 = cache.origin[0];
        let z0 = cache.origin[2];
        for dz in 0..cache.side {
            for dx in 0..cache.side {
                if self.state_id(&BlockPos::new(x0 + dx, y, z0 + dz)) != BlockStateId::AIR {
                    cache.y_layer_air[ly as usize].store(LAYER_HAS_BLOCK, Relaxed);
                    return false;
                }
            }
        }
        cache.y_layer_air[ly as usize].store(LAYER_ALL_AIR, Relaxed);
        true
    }

    /// Returns true if the entire `[min_x..=max_x, min_y..=max_y, min_z..=max_z]` box lies
    /// inside `BlockCache` and every Y layer in `min_y..=max_y` is all `BlockStateId::AIR`.
    fn are_box_layers_air(
        &self,
        min_x: i32,
        max_x: i32,
        min_y: i32,
        max_y: i32,
        min_z: i32,
        max_z: i32,
    ) -> bool {
        let Some(cache) = &self.cache else {
            return false;
        };
        if min_x < cache.origin[0]
            || max_x >= cache.origin[0] + cache.side
            || min_y < cache.origin[1]
            || max_y >= cache.origin[1] + cache.side
            || min_z < cache.origin[2]
            || max_z >= cache.origin[2] + cache.side
        {
            return false;
        }
        for y in min_y..=max_y {
            if !self.is_y_layer_air(y) {
                return false;
            }
        }
        true
    }

    /// The block state at `position`, air outside the build limit and in unloaded chunks,
    /// like `World::get_block_state_id`.
    fn state_id(&self, position: &BlockPos) -> BlockStateId {
        let Some((cache, cell)) = self
            .cache
            .as_ref()
            .and_then(|cache| Some((cache, cache.cell(position)?)))
        else {
            return self.read_state_id(position);
        };
        let stamp = cache.stamp.load(Relaxed);
        let cached = cell.load(Relaxed);
        if cached >> 16 == stamp {
            return BlockStateId::new_or_air(cached as u16);
        }
        let id = self.read_state_id(position);
        cell.store(stamp << 16 | u32::from(id.as_u16()), Relaxed);
        id
    }

    fn read_state_id(&self, position: &BlockPos) -> BlockStateId {
        if !self.world.is_in_build_limit(*position) {
            return Block::AIR.default_state.id;
        }
        let (chunk, relative) = position.chunk_and_chunk_relative_position();
        let (dx, dz) = (chunk.x - self.min_x, chunk.y - self.min_z);
        if !(0..self.width).contains(&dx) || !(0..self.depth).contains(&dz) {
            return self.world.get_block_state_id(position);
        }
        self.chunks[(dz * self.width + dx) as usize]
            .as_ref()
            .and_then(|chunk| {
                chunk.section.get_block_absolute_y(
                    relative.x as usize,
                    position.0.y,
                    relative.z as usize,
                )
            })
            .unwrap_or(Block::AIR.default_state.id)
    }
}

impl BlockAccessor for ExplosionChunks<'_> {
    fn get_block(&self, position: &BlockPos) -> &'static Block {
        Block::from_state_id(self.state_id(position))
    }

    fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        BlockState::from_id(self.state_id(position))
    }

    fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.state_id(position)
    }

    fn get_block_and_state(&self, position: &BlockPos) -> (&'static Block, &'static BlockState) {
        BlockState::from_id_with_block(self.state_id(position))
    }
}

/// How a block slows a ray down.
#[derive(Clone, Copy)]
enum RayResistance {
    /// Air without fluid: the ray only pays its step; collect for fire-enabled blasts.
    Empty,
    /// A block the calculator gives no resistance: free, but it can explode.
    Free,
    Resists(f32),
    Stop,
}

/// What a ray learned about the block it is in, reused while its steps stay in that block.
struct RayCell {
    pos: BlockPos,
    block: &'static Block,
    resistance: RayResistance,
    protects_rail: bool,
    collect: bool,
    collect_terminal: bool,
    /// Already in the exploded positions, from an earlier step of this ray.
    added: bool,
}

impl RayCell {
    const fn stopped(pos: BlockPos, block: &'static Block) -> Self {
        Self {
            pos,
            block,
            resistance: RayResistance::Stop,
            protects_rail: false,
            collect: false,
            collect_terminal: false,
            added: false,
        }
    }

    fn collects(&self, power: f32) -> bool {
        (power > 0.0 || self.collect_terminal) && self.collect && !self.added && !self.protects_rail
    }
}

#[test]
fn fluid_transparent_cells_preserve_water_and_collect_only_dry_terminal_cells() {
    let pos = BlockPos::new(0, 64, 0);
    let dry = RayCell {
        pos,
        block: &Block::STONE,
        resistance: RayResistance::Resists(6.0),
        protects_rail: false,
        collect: true,
        collect_terminal: true,
        added: false,
    };
    assert!(dry.collects(-0.01));
    assert!(
        !RayCell {
            collect_terminal: false,
            ..dry
        }
        .collects(-0.01)
    );
    let wet = RayCell {
        block: &Block::WATER,
        resistance: RayResistance::Free,
        collect: false,
        collect_terminal: false,
        ..dry
    };
    assert!(!wet.collects(2.0));
    let stop = RayCell::stopped(pos, &Block::BEDROCK);
    assert!(matches!(stop.resistance, RayResistance::Stop));
    assert!(!stop.collects(2.0));
}

pub struct Explosion<'a> {
    power: f32,
    pos: Vector3<f64>,
    block_interaction: BlockInteraction,
    damage_calculator: Option<Arc<dyn ExplosionDamageCalculator>>,
    fluid_transparent_stops: Option<FxHashSet<BlockId>>,
    preserve_rails: bool,
    source: Option<&'a dyn EntityBase>,
    /// The entity credited with the explosion when it isn't the source itself.
    indirect_source: Option<Arc<dyn EntityBase>>,
    source_is_indirect: bool,
    damage_type: Option<DamageType>,
    small_particle: Particle,
    large_particle: Particle,
    sound: Sound,
    from_wind_charge: bool,
    fire: bool,
}

impl<'a> Explosion<'a> {
    #[must_use]
    pub const fn new(power: f32, pos: Vector3<f64>, block_interaction: BlockInteraction) -> Self {
        Self {
            power,
            pos,
            block_interaction,
            damage_calculator: None,
            fluid_transparent_stops: None,
            preserve_rails: false,
            source: None,
            indirect_source: None,
            source_is_indirect: false,
            damage_type: None,
            small_particle: Particle::Explosion,
            large_particle: Particle::ExplosionEmitter,
            sound: Sound::EntityGenericExplode,
            from_wind_charge: false,
            fire: false,
        }
    }

    /// Apply the explosion callback of one already-selected loaded block. The
    /// explosion is callback context only: no ray march, entity effects, event
    /// broadcast, fire spread or loose block loot is requested here.
    pub fn affect_exact_cell_without_loot(
        &self,
        world: &Arc<World>,
        position: &BlockPos,
        expected: BlockStateId,
    ) -> bool {
        if expected.to_state().is_air()
            || world.get_block_state_id_if_loaded(position) != Some(expected)
            || super::is_protected_cell(expected)
        {
            return false;
        }
        if let Some(filter) = EXPLOSION_BLOCK_FILTER.get() {
            let mut cells = vec![*position];
            filter(world, self.source, &mut cells);
            if !cells.contains(position) {
                return false;
            }
        }
        if super::has_non_player_break_hook(expected) {
            match super::dispatch_non_player_break(&super::NonPlayerBreakRequest {
                world,
                position: *position,
                state: expected,
                drop_items: false,
                explosion: true,
                loot: LootContextParameters {
                    this_entity: self.source,
                    ..Default::default()
                },
            }) {
                super::NonPlayerBreakOutcome::Broken => return true,
                super::NonPlayerBreakOutcome::Denied => return false,
                super::NonPlayerBreakOutcome::Pass => {}
            }
        }
        let block = Block::from_state_id(expected);
        if world
            .set_block_state_if(
                position,
                BlockStateId::AIR,
                BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_DROPS,
                |live| live == expected,
            )
            .is_none()
        {
            return false;
        }
        world.close_container_screens_at(position);
        if let Some(behavior) = world.block_registry.get_pumpkin_block(block.id) {
            behavior.explode(ExplodeArgs {
                world,
                block,
                position,
                explosion: self,
            });
        }
        true
    }

    /// Vanilla `ServerExplosion`'s fire flag, independent of block interaction.
    #[must_use]
    pub const fn with_fire(mut self, fire: bool) -> Self {
        self.fire = fire;
        self
    }

    #[must_use]
    pub fn with_damage_calculator(
        mut self,
        calculator: Arc<dyn ExplosionDamageCalculator>,
    ) -> Self {
        self.damage_calculator = Some(calculator);
        self
    }

    /// Keep fluid-bearing cells intact and let rays cross them without a
    /// block-resistance deduction. A dry terminal cell can still be collected.
    /// Stops and ordinary world protection remain authoritative.
    #[must_use]
    pub fn with_fluid_transparent_rays(mut self, stops: impl IntoIterator<Item = BlockId>) -> Self {
        self.fluid_transparent_stops = Some(stops.into_iter().collect());
        self
    }

    #[must_use]
    pub const fn preserving_rails(mut self) -> Self {
        self.preserve_rails = true;
        self
    }

    /// Sets the entity that exploded and who gets the credit for it:
    /// primed TNT credits whoever lit it, a living entity itself and a projectile its living owner.
    #[must_use]
    pub fn with_source(mut self, source: &'a dyn EntityBase) -> Self {
        self.source = Some(source);
        self.source_is_indirect = source.get_living_entity().is_some();
        self.indirect_source = if self.source_is_indirect {
            None
        } else {
            let world = source.get_entity().world.load();
            let owner = source.cast_any().downcast_ref::<TNTEntity>().map_or_else(
                || {
                    source
                        .get_projectile_owner()
                        .and_then(|owner| owner.get(&world))
                },
                |tnt| tnt.owner.get(&world),
            );
            owner.filter(|owner| owner.get_living_entity().is_some())
        };
        self
    }

    /// Credits the explosion to `cause` instead of the source's owner, for sources that pass their own damage source.
    #[must_use]
    pub fn with_indirect_source(mut self, cause: Option<Arc<dyn EntityBase>>) -> Self {
        self.source_is_indirect = false;
        self.indirect_source = cause;
        self
    }

    #[must_use]
    pub const fn with_damage_type(mut self, damage_type: DamageType) -> Self {
        self.damage_type = Some(damage_type);
        self
    }

    #[must_use]
    pub const fn center(&self) -> Vector3<f64> {
        self.pos
    }

    #[must_use]
    pub const fn power(&self) -> f32 {
        self.power
    }

    #[must_use]
    pub const fn source(&self) -> Option<&'a dyn EntityBase> {
        self.source
    }

    #[must_use]
    pub fn indirect_source(&self) -> Option<&dyn EntityBase> {
        if self.source_is_indirect {
            self.source
        } else {
            self.indirect_source.as_deref()
        }
    }

    /// Credited explosions with a source deal `player_explosion` damage, which changes the death message.
    #[must_use]
    pub fn damage_type(&self) -> DamageType {
        self.damage_type.unwrap_or(
            if self.source.is_some() && self.indirect_source().is_some() {
                DamageType::PLAYER_EXPLOSION
            } else {
                DamageType::EXPLOSION
            },
        )
    }

    #[must_use]
    pub const fn with_particles_and_sound(
        mut self,
        small_particle: Particle,
        large_particle: Particle,
        sound: Sound,
    ) -> Self {
        self.small_particle = small_particle;
        self.large_particle = large_particle;
        self.sound = sound;
        self
    }

    #[must_use]
    pub const fn from_wind_charge(mut self) -> Self {
        self.from_wind_charge = true;
        self
    }

    /// Mirrors `ServerExplosion.isSmall`.
    #[must_use]
    pub const fn is_small(&self) -> bool {
        self.power < 2.0 || matches!(self.block_interaction, BlockInteraction::Keep)
    }

    #[must_use]
    pub const fn particle(&self) -> Particle {
        if self.is_small() {
            self.small_particle
        } else {
            self.large_particle
        }
    }

    #[must_use]
    pub const fn sound(&self) -> Sound {
        self.sound
    }

    fn protects_rail(&self, world: &World, pos: &BlockPos, block: &Block) -> bool {
        self.preserve_rails && (Self::is_rail(block) || Self::is_rail(world.get_block(&pos.up())))
    }

    fn is_rail(block: &Block) -> bool {
        block.id == Block::RAIL.id
            || block.id == Block::POWERED_RAIL.id
            || block.id == Block::DETECTOR_RAIL.id
            || block.id == Block::ACTIVATOR_RAIL.id
    }

    /// Vanilla `calculateExplodedPositions`, shuffled like `interactWithBlocks`.
    fn get_blocks_to_destroy(&self, world: &World, blocks: &ExplosionChunks<'_>) -> Vec<BlockPos> {
        // TODO: vanilla rolls from `level.random`; same odds, not seed-reproducible.
        let positions = self.exploded_positions(world, blocks, rand::random::<f32>);
        let mut positions: Vec<_> = positions.into_iter().collect();
        // TODO: vanilla shuffles with `level.random`, same odds, not seed-reproducible.
        positions.shuffle(&mut rand::rng());
        positions
    }

    /// The ray march of `calculateExplodedPositions`; `ray_roll` gives each ray's random draw.
    ///
    /// A ray takes steps of 0.3, about three per block. A step in the block the previous step
    /// was in costs what that one did (blocks don't change while rays march), so the block,
    /// its fluid and its resistance are read once per block, not once per step, as in Horizon.
    fn exploded_positions(
        &self,
        world: &World,
        blocks: &ExplosionChunks<'_>,
        mut ray_roll: impl FnMut() -> f32,
    ) -> FxHashSet<BlockPos> {
        let mut positions = FxHashSet::default();
        let resistance = explosion_resistance(world);
        let default_calc = DefaultExplosionDamageCalculator;
        let calc = self.damage_calculator.as_deref().unwrap_or(&default_calc);
        blocks.next_pass();
        for dir in explosion_rays() {
            self.march_ray(
                world,
                blocks,
                calc,
                &resistance,
                dir,
                ray_roll(),
                &mut positions,
            );
        }
        positions
    }

    #[allow(clippy::too_many_arguments)]
    fn march_ray(
        &self,
        world: &World,
        blocks: &ExplosionChunks<'_>,
        calc: &dyn ExplosionDamageCalculator,
        resistance: &FxHashMap<BlockPos, f32>,
        [dir_x, dir_y, dir_z]: [f64; 3],
        roll: f32,
        positions: &mut FxHashSet<BlockPos>,
    ) {
        let mut pos_x = self.pos.x;
        let mut pos_y = self.pos.y;
        let mut pos_z = self.pos.z;

        let mut h = self.power * roll.mul_add(0.6, 0.7);
        if !self.fire && h > 0.0 && blocks.cache.is_some() {
            let max_steps = (f64::from(h) / 0.225_000_01).ceil() + 1.0;
            let max_reach = max_steps * 0.3;
            let end_y = self.pos.y + dir_y * max_reach;
            let (min_y, max_y) = if dir_y >= 0.0 {
                (self.pos.y.floor() as i32, end_y.floor() as i32)
            } else {
                (end_y.floor() as i32, self.pos.y.floor() as i32)
            };
            let end_x = self.pos.x + dir_x * max_reach;
            let end_z = self.pos.z + dir_z * max_reach;
            if blocks.are_box_layers_air(
                self.pos.x.min(end_x).floor() as i32,
                self.pos.x.max(end_x).floor() as i32,
                min_y,
                max_y,
                self.pos.z.min(end_z).floor() as i32,
                self.pos.z.max(end_z).floor() as i32,
            ) {
                return;
            }
        }
        let mut cell: Option<RayCell> = None;

        while h > 0.0 {
            let block_pos = BlockPos::floored(pos_x, pos_y, pos_z);

            if !world.is_in_build_limit(block_pos) {
                break;
            }

            if cell.as_ref().is_some_and(|cell| cell.pos != block_pos) {
                cell = None;
            }
            let cell = cell.get_or_insert_with(|| {
                self.explosion_cell(
                    world,
                    blocks,
                    calc,
                    block_pos,
                    resistance.get(&block_pos).copied(),
                )
            });

            if matches!(cell.resistance, RayResistance::Stop) {
                break;
            }
            if self.fire || !matches!(cell.resistance, RayResistance::Empty) {
                if let RayResistance::Resists(resistance) = cell.resistance {
                    h -= (resistance + 0.3) * 0.3;
                }

                if cell.collects(h)
                    && calc.should_block_explode(self, world, &block_pos, cell.block, h)
                {
                    positions.insert(block_pos);
                    cell.added = true;
                }
            }

            pos_x += dir_x * 0.3;
            pos_y += dir_y * 0.3;
            pos_z += dir_z * 0.3;
            h -= 0.225_000_01;
        }
    }

    /// Reads the block a ray step is in: its resistance to this explosion and whether the
    /// rails rule spares it.
    fn explosion_cell(
        &self,
        world: &World,
        blocks: &ExplosionChunks<'_>,
        calc: &dyn ExplosionDamageCalculator,
        block_pos: BlockPos,
        additional_resistance: Option<f32>,
    ) -> RayCell {
        let fluid_transparent = self.fluid_transparent_stops.as_ref();
        // Unlike stock sampling, this profile stops at an unavailable chunk,
        // rather than treating a gap in the loaded world as transparent air.
        let state_id = if fluid_transparent.is_some() {
            let Some(id) = world.get_block_state_id_if_loaded(&block_pos) else {
                return RayCell::stopped(block_pos, &Block::AIR);
            };
            id
        } else {
            blocks.state_id(&block_pos)
        };
        if fluid_transparent.is_some_and(|stops| stops.contains(&Block::from_state_id(state_id).id))
        {
            return RayCell::stopped(block_pos, Block::from_state_id(state_id));
        }
        if state_id == BlockStateId::AIR {
            return RayCell {
                pos: block_pos,
                block: &Block::AIR,
                resistance: RayResistance::Empty,
                protects_rail: false,
                collect: true,
                collect_terminal: false,
                added: false,
            };
        }
        let (block, state) = BlockState::from_id_with_block(state_id);
        let (_fluid, fluid_state) = Fluid::fluid_state_of(state_id);

        if state.is_air() && fluid_state.is_empty {
            return RayCell {
                pos: block_pos,
                block,
                resistance: RayResistance::Empty,
                protects_rail: false,
                collect: true,
                collect_terminal: false,
                added: false,
            };
        }

        let protects_rail = self.protects_rail(world, &block_pos, block);
        let preserve_fluid = fluid_transparent.is_some() && !fluid_state.is_empty;
        let resistance = if preserve_fluid {
            None
        } else if protects_rail {
            Some(0.0)
        } else {
            calc.get_block_explosion_resistance(self, world, &block_pos, block, &fluid_state)
        };

        // The exploding entity adjusts resistance
        // unless the explosion brought its own calculator.
        let resistance = match (self.source, &self.damage_calculator) {
            (Some(source), None) => {
                resistance.map(|r| source.get_block_explosion_resistance(block, r))
            }
            _ => resistance,
        };
        let resistance = additional_resistance.map_or(resistance, |additional| {
            Some(resistance.map_or(additional, |native| native.max(additional)))
        });
        RayCell {
            pos: block_pos,
            block,
            resistance: resistance.map_or(RayResistance::Free, RayResistance::Resists),
            protects_rail,
            collect: !preserve_fluid,
            collect_terminal: fluid_transparent.is_some()
                && !preserve_fluid
                && additional_resistance.is_none(),
            added: false,
        }
    }

    fn entity_bounds(&self) -> BoundingBox {
        let radius = self.power as f64 * 2.0;
        let min_x = (self.pos.x - radius - 1.0).floor() as i32;
        let max_x = (self.pos.x + radius + 1.0).floor() as i32;
        let min_y = (self.pos.y - radius - 1.0).floor() as i32;
        let max_y = (self.pos.y + radius + 1.0).floor() as i32;
        let min_z = (self.pos.z - radius - 1.0).floor() as i32;
        let max_z = (self.pos.z + radius + 1.0).floor() as i32;

        BoundingBox::new(
            Vector3::new(min_x as f64, min_y as f64, min_z as f64),
            Vector3::new(max_x as f64, max_y as f64, max_z as f64),
        )
    }

    fn damage_entities(&self, world: &Arc<World>, blocks: &ExplosionChunks<'_>) {
        if self.power < 1.0e-5 {
            return;
        }
        let bounds = self.entity_bounds();
        self.damage_entities_in(
            world,
            blocks,
            &bounds,
            world.get_all_at_box(&bounds),
            world.multipart_entities_at_box(&bounds),
        );
    }

    #[expect(clippy::too_many_lines)]
    fn damage_entities_in(
        &self,
        world: &Arc<World>,
        blocks: &ExplosionChunks<'_>,
        search_box: &BoundingBox,
        entities: impl IntoIterator<Item = Arc<dyn EntityBase>>,
        multipart: impl IntoIterator<Item = Arc<dyn EntityBase>>,
    ) {
        let radius = f64::from(self.power) * 2.0;
        let default_calc = DefaultExplosionDamageCalculator;
        let calc: &dyn ExplosionDamageCalculator = match &self.damage_calculator {
            Some(c) => c.as_ref(),
            None => &default_calc,
        };

        // TODO vanilla also skips the source entity, checks `doTeamsAllowDamage`, gives redirectable projectiles
        // the damage source's owner and calls `onExplosionHit`. `Explosion` has no source yet.
        let mut last_block_gen = world.block_change_gen.load(Relaxed);
        let mut exposure_cache: FxHashMap<[u64; 6], f64> = FxHashMap::default();
        for entity_base in entities {
            if entity_base.is_immune_to_explosion() {
                continue;
            }

            // Skip spectators (no damage, no knockback)
            if entity_base.is_spectator() {
                continue;
            }

            let entity = entity_base.get_entity();
            if self
                .source
                .is_some_and(|source| source.get_entity().entity_id == entity.entity_id)
            {
                continue;
            }

            let dist_sq = entity.pos.load().squared_distance_to_vec(&self.pos);
            if dist_sq > radius * radius {
                continue;
            }
            let distance = dist_sq.sqrt() / radius;

            let should_damage = calc.should_damage_entity(self, entity_base.as_ref());
            let knockback_multiplier = calc.get_knockback_multiplier(entity_base.as_ref()) as f64;

            let exposure = if !should_damage && knockback_multiplier == 0.0 {
                0.0
            } else {
                // Only invalidate cached block reads and exposure when a prior entity actually mutated a block.
                let current_gen = world.block_change_gen.load(Relaxed);
                if current_gen != last_block_gen {
                    blocks.next_pass();
                    exposure_cache.clear();
                    last_block_gen = current_gen;
                }
                let bbox = entity.bounding_box.load();
                let min_x = bbox.min.x.min(self.pos.x).floor() as i32;
                let max_x = (bbox.max.x + 1.0).max(self.pos.x).floor() as i32;
                let min_y = bbox.min.y.min(self.pos.y).floor() as i32;
                let max_y = bbox.max.y.max(self.pos.y).floor() as i32;
                let min_z = bbox.min.z.min(self.pos.z).floor() as i32;
                let max_z = (bbox.max.z + 1.0).max(self.pos.z).floor() as i32;
                if blocks.are_box_layers_air(min_x, max_x, min_y, max_y, min_z, max_z) {
                    1.0
                } else {
                    let bbox_key = [
                        bbox.min.x.to_bits(),
                        bbox.min.y.to_bits(),
                        bbox.min.z.to_bits(),
                        bbox.max.x.to_bits(),
                        bbox.max.y.to_bits(),
                        bbox.max.z.to_bits(),
                    ];
                    *exposure_cache.entry(bbox_key).or_insert_with(|| {
                        Self::calculate_exposure_box(&self.pos, bbox, blocks) as f64
                    })
                }
            };

            // No exposure still deals the formula's flat 1 damage, like vanilla.
            if should_damage
                && entity.entity_type != &EntityType::ENDER_DRAGON
                && self
                    .source
                    .is_none_or(|source| source.do_teams_allow_damage(entity_base.as_ref()))
            {
                let damage =
                    calc.get_entity_damage_amount(self, entity_base.as_ref(), exposure as f32);
                entity_base.damage_with_context(
                    entity_base.as_ref(),
                    damage,
                    self.damage_type(),
                    None,
                    self.source,
                    self.indirect_source(),
                );
            }

            // Calculate and apply knockback
            let dir_pos = if entity.entity_type == &EntityType::TNT {
                entity.pos.load()
            } else {
                entity.get_eye_pos()
            };
            let direction = (dir_pos - self.pos).normalize();

            // Vanilla's `RangedAttribute` keeps this in 0..=1, Pumpkin's attribute values are unclamped.
            let knockback_resistance = entity_base.get_living_entity().map_or(0.0, |living| {
                living
                    .get_attribute_value(&Attributes::EXPLOSION_KNOCKBACK_RESISTANCE)
                    .clamp(0.0, 1.0)
            });
            let knockback_power =
                (1.0 - distance) * exposure * knockback_multiplier * (1.0 - knockback_resistance);
            let knockback = direction * knockback_power;
            // Vanilla `ServerExplosion.hurtEntities`: creative flyers get no knockback packet.
            if !entity_base
                .get_player()
                .is_some_and(|player| player.is_creative() && player.is_flying())
            {
                // A living entity's goes through `EntityKnockbackEvent`
                let knockback = if entity_base.get_living_entity().is_some() {
                    entity.fire_knockback_events(knockback_power, knockback, None)
                } else {
                    Some(knockback)
                };
                if let Some(knockback) = knockback {
                    // TODO vanilla sends a player's knockback in `ClientboundExplodePacket`, added to the client's
                    // motion. Setting the motion here starts from the server's stale copy of a player's velocity.
                    entity.add_velocity(knockback);
                }
            }

            self.on_explosion_hit(entity_base.as_ref());
        }

        self.damage_multipart(world, search_box, radius, calc, multipart);
    }

    fn damage_multipart(
        &self,
        world: &Arc<World>,
        search_box: &BoundingBox,
        radius: f64,
        calc: &dyn ExplosionDamageCalculator,
        multipart: impl IntoIterator<Item = Arc<dyn EntityBase>>,
    ) {
        // Generic entity queries in the original multipart implementation append
        // the independently damageable parts after ordinary entities. They are
        // not pushable; forward only damage to the parent with the part multiplier.
        for parent in multipart {
            let entity = parent.get_entity();
            if !entity.is_alive()
                || self
                    .source
                    .is_some_and(|source| source.get_entity().entity_id == entity.entity_id)
                || !calc.should_damage_entity(self, parent.as_ref())
                || self
                    .source
                    .is_some_and(|source| !source.do_teams_allow_damage(parent.as_ref()))
            {
                continue;
            }
            let position = entity.pos.load();
            let parts = entity
                .multipart_regions()
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            for (region, (relative, multiplier)) in parts.into_iter().enumerate() {
                if !entity.is_alive() {
                    break;
                }
                let bounds = BoundingBox::new(relative.min + position, relative.max + position);
                if !bounds.intersects(search_box) {
                    continue;
                }
                let part_pos = Vector3::new(
                    f64::midpoint(bounds.min.x, bounds.max.x),
                    bounds.min.y,
                    f64::midpoint(bounds.min.z, bounds.max.z),
                );
                let distance = part_pos.squared_distance_to_vec(&self.pos).sqrt() / radius;
                if distance > 1.0 {
                    continue;
                }
                let exposure =
                    Self::calculate_exposure_box(&self.pos, bounds, world.as_ref()) as f64;
                let impact = (1.0 - distance) * exposure;
                let damage = (f64::midpoint(impact * impact, impact) * 7.0 * radius + 1.0) as f32;
                parent.damage_with_region(
                    parent.as_ref(),
                    damage * multiplier,
                    self.damage_type(),
                    None,
                    self.source,
                    self.indirect_source(),
                    Some(region),
                );
            }
        }
    }

    /// A pushed redirectable projectile now belongs to whoever caused the explosion, and a player remembers the
    /// impulse for fall damage.
    fn on_explosion_hit(&self, entity_base: &dyn EntityBase) {
        if is_redirectable(entity_base.get_entity())
            && let Some(owner) = entity_base.get_projectile_owner()
        {
            owner.set_uuid(
                self.indirect_source()
                    .map(|cause| cause.get_entity().entity_uuid),
            );
        } else if let Some(player) = entity_base.get_player() {
            // Vanilla `ServerPlayer.onExplosionHit`: wind-charge explosions skip fall damage.
            player
                .living_entity
                .set_ignore_fall_damage_from_current_impulse(
                    self.from_wind_charge,
                    player.position(),
                );
        }
    }

    fn calculate_exposure_box(
        explosion_pos: &Vector3<f64>,
        bbox: BoundingBox,
        blocks: &(impl BlockAccessor + ?Sized),
    ) -> f32 {
        let step_x = 1.0 / ((bbox.max.x - bbox.min.x) * 2.0 + 1.0);
        let step_y = 1.0 / ((bbox.max.y - bbox.min.y) * 2.0 + 1.0);
        let step_z = 1.0 / ((bbox.max.z - bbox.min.z) * 2.0 + 1.0);

        if step_x < 0.0 || step_y < 0.0 || step_z < 0.0 {
            return 0.0;
        }

        let offset_x = (1.0 - (1.0 / step_x).floor() * step_x) / 2.0;
        let offset_z = (1.0 - (1.0 / step_z).floor() * step_z) / 2.0;

        let mut visible_points = 0;
        let mut total_points = 0;

        let mut k = 0.0;
        while k <= 1.0 {
            let mut l = 0.0;
            while l <= 1.0 {
                let mut m = 0.0;
                while m <= 1.0 {
                    let n = bbox.min.x + (bbox.max.x - bbox.min.x) * k;
                    let o = bbox.min.y + (bbox.max.y - bbox.min.y) * l;
                    let p = bbox.min.z + (bbox.max.z - bbox.min.z) * m;

                    let vec3d = Vector3::new(n + offset_x, o, p + offset_z);

                    if pumpkin_world::clip::is_unobstructed(blocks, vec3d, *explosion_pos) {
                        visible_points += 1;
                    }

                    total_points += 1;
                    m += step_z;
                }
                l += step_y;
            }
            k += step_x;
        }

        if total_points == 0 {
            return 0.0;
        }

        visible_points as f32 / total_points as f32
    }

    /// Vanilla `ServerExplosion.explode`: returns the count of affected positions, also for `Keep`.
    pub fn explode(&self, world: &Arc<World>) -> u32 {
        // TODO vanilla passes the source entity with the event. `Explosion` has no source yet.
        world.emit_game_event(
            pumpkin_data::game_event::GameEvent::Explode.name(),
            self.pos,
        );
        // Vanilla collects the positions before `hurtEntities`: a crystal set off by the damage
        // must not change which blocks this explosion breaks. `Keep` counts them too, for the packet.
        // Covers the rays (at most 1.74 × power long) and the entity search box (2 × power + 1).
        let chunks = ExplosionChunks::around(world, self.pos, f64::from(self.power) * 2.0 + 2.0);
        let mut blocks = self.get_blocks_to_destroy(world, &chunks);
        self.damage_entities(world, &chunks);
        drop(chunks);
        if let Some(filter) = EXPLOSION_BLOCK_FILTER.get() {
            filter(world, self.source(), &mut blocks);
        }

        if !self.allow_block_damage(world) {
            return 0;
        }
        let count = self.interact_with_blocks(world, &blocks);
        if self.fire {
            Self::create_fire(world, &blocks);
        }
        count
    }


    /// Apply only the authored terrain profile and its one caller-provided
    /// entity-effect phase. It has no ordinary blast damage, cue or block hit callback.
    pub(super) fn explode_flat_mob_terrain(
        &self,
        world: &Arc<World>,
        profile: &FlatMobTerrainProfile,
        effect: impl FnOnce() -> bool,
    ) -> bool {
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        let Some(source) = self.source() else {
            return false;
        };
        let base = source.get_entity();
        let source_current = || {
            !base.is_removed()
                && Arc::ptr_eq(&base.world.load_full(), world)
                && world
                    .get_entity_by_id(base.entity_id)
                    .is_some_and(|live| std::ptr::eq(live.get_entity(), base))
        };
        let current = || {
            source_current() && server.datapack_manager.generation() == profile.generation
        };
        if !current() {
            return false;
        }
        world.emit_game_event_kind_with_context(
            pumpkin_data::game_event::GameEvent::Explode,
            self.pos,
            &super::game_event::GameEventContext {
                source_entity: self.source,
            },
        );
        if !current() {
            return false;
        }
        let mut cache = FxHashMap::default();
        let mut plan = FxHashMap::default();
        for direction in FLAT_MOB_RAY_DIRS.iter().copied() {
            let energy = self.power * (0.7 + world.next_gameplay_float() * 0.6);
            march_flat_mob_ray(
                [self.pos.x, self.pos.y, self.pos.z],
                direction,
                energy,
                |pos| {
                    *cache.entry(pos).or_insert_with(|| {
                        let state = world.get_block_state_id_if_loaded(&pos)?;
                        let block = state.to_block();
                        if profile.stops.contains(&block.id) {
                            return None;
                        }
                        let wet = !Fluid::fluid_state_of(state).1.is_empty;
                        Some(FlatRaySample {
                            state,
                            charge: flat_ray_charge(block.blast_resistance, wet)?,
                        })
                    })
                },
                |pos, state| {
                    plan.entry(pos).or_insert(state);
                },
            );
        }

        // The original entity effect sees the pre-impact terrain. Do not write
        // blocks if admission or the synchronous authored effect failed.
        if !current() || !effect() || !current() {
            return false;
        }
        let mut positions: Vec<_> = plan.keys().copied().collect();
        positions.sort_unstable_by_key(|pos| (pos.0.x, pos.0.y, pos.0.z));
        if let Some(filter) = EXPLOSION_BLOCK_FILTER.get() {
            filter(world, self.source(), &mut positions);
        }
        let mut seen = FxHashSet::default();
        positions.retain(|pos| plan.contains_key(pos) && seen.insert(*pos));
        if !current() {
            return false;
        }
        if !self.allow_block_damage(world) {
            return current();
        }
        if !current() {
            return false;
        }

        let mut changed = FxHashMap::default();
        if matches!(
            self.block_interaction,
            BlockInteraction::Destroy | BlockInteraction::DestroyWithDecay
        ) {
            // Released finalization shuffles only for the block-interaction phase.
            for index in (1..positions.len()).rev() {
                let Some(next) = i32::try_from(index + 1)
                    .ok()
                    .and_then(|bound| world.next_gameplay_int(bound))
                    .and_then(|roll| usize::try_from(roll).ok())
                else {
                    return false;
                };
                positions.swap(index, next);
            }
            let base_params = LootContextParameters {
                explosion_radius: (self.block_interaction == BlockInteraction::DestroyWithDecay)
                    .then_some(self.power),
                world_time: world.level_info.load().day_time as u64,
                is_raining: Some(world.is_raining()),
                is_thundering: Some(world.is_thundering()),
                this_entity: self.source,
                tool: Some(ItemStack::EMPTY.clone()),
                ..Default::default()
            };
            let mut drops = Vec::new();
            for pos in &positions {
                if !current() {
                    break;
                }
                let Some(expected) = plan.get(pos).copied() else {
                    continue;
                };
                if world.get_block_state_id_if_loaded(pos) != Some(expected)
                    || expected.to_state().is_air()
                    || super::is_protected_cell(expected)
                    || !Fluid::fluid_state_of(expected).1.is_empty
                {
                    continue;
                }
                let block = expected.to_block();
                if profile.stops.contains(&block.id)
                    || block.id == profile.replacement.to_block().id
                {
                    continue;
                }
                if profile.regenerates.contains(&block.id) {
                    // The tagged replacement pays no ordinary loot and must not
                    // bypass a protected block-entity/non-player transaction.
                    if expected.to_state().has_block_entity()
                        || super::has_non_player_break_hook(expected)
                        || !crate::block::registry::entity_block_placement_allowed(
                            world,
                            self.source(),
                            *pos,
                            profile.replacement,
                        )
                    {
                        continue;
                    }
                    if !current() {
                        break;
                    }
                    let _ = world.set_block_state_if(
                        pos,
                        profile.replacement,
                        BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_DROPS,
                        |live| live == expected,
                    );
                    continue;
                }

                let state = expected.to_state();
                let params = LootContextParameters {
                    block_state: Some(state),
                    position: Some(pos.to_centered_f64()),
                    ..base_params.clone()
                };
                if super::has_non_player_break_hook(expected) {
                    let outcome = super::dispatch_non_player_break(&super::NonPlayerBreakRequest {
                        world,
                        position: *pos,
                        state: expected,
                        drop_items: true,
                        explosion: true,
                        loot: params.clone(),
                    });
                    if outcome != super::NonPlayerBreakOutcome::Pass
                        || world.get_block_state_id_if_loaded(pos) != Some(expected)
                    {
                        continue;
                    }
                }
                if !current() {
                    break;
                }
                // Ordinary drop context is the authored direct source and empty tool.
                // The released profile removes the cell without its vanilla on-explosion hit.
                let items = collect_loot(world, block, pos, &params);
                if !current() {
                    break;
                }
                if world
                    .set_block_state_if(
                        pos,
                        BlockStateId::AIR,
                        BlockFlags::NOTIFY_ALL,
                        |live| live == expected,
                    )
                    .is_none()
                {
                    continue;
                }
                changed.insert(*pos, BlockStateId::AIR);
                world.close_container_screens_at(pos);
                for item in items {
                    add_or_append_stack(&mut drops, item, *pos);
                }
            }
            for (pos, stack) in drops {
                world.drop_stack(&pos, stack);
            }
        }

        // Released fire is independent of KEEP, but still constrained to the
        // admitted, filtered terrain and native solid-render support rule.
        let mut rng = rand::rng();
        for pos in &positions {
            if !current() {
                break;
            }
            if rng.random_range(0..3) != 0 {
                continue;
            }
            let Some(expected) = changed.get(pos).or_else(|| plan.get(pos)).copied() else {
                continue;
            };
            if world.get_block_state_id_if_loaded(pos) != Some(expected)
                || !expected.to_state().is_air()
                || !world
                    .get_block_state_id_if_loaded(&pos.down())
                    .is_some_and(BlockStateId::is_solid_render)
            {
                continue;
            }
            let block = FireBlockBase::get_fire_type(world, pos);
            let fire = if block.id == Block::SOUL_FIRE.id {
                block.default_state.id
            } else {
                FireBlock.get_state_for_position(world, &block, pos)
            };
            if !current() {
                break;
            }
            let _ = world.set_block_state_if(pos, fire, BlockFlags::NOTIFY_ALL, |live| {
                live == expected
            });
        }
        current()
    }

    fn allow_block_damage(&self, world: &World) -> bool {
        if matches!(
            self.block_interaction,
            BlockInteraction::Destroy | BlockInteraction::DestroyWithDecay
        ) {
            let center_pos = BlockPos::floored(self.pos.x, self.pos.y, self.pos.z);
            let yield_rate = if self.power > 0.0 {
                1.0 / self.power
            } else {
                1.0
            };
            if world.cancelled_by_plugin(|| {
                crate::plugin::api::events::block::block_explode::BlockExplodeEvent::new(
                    center_pos, yield_rate,
                )
            }) {
                return false;
            }
        }
        true
    }

    fn interact_with_blocks(&self, world: &Arc<World>, blocks: &[BlockPos]) -> u32 {
        match self.block_interaction {
            BlockInteraction::Keep => blocks.len() as u32,
            BlockInteraction::TriggerBlock => {
                for pos in blocks {
                    // Vanilla `interactWithBlocks` reads the live state.
                    let block = world.get_block(pos);
                    if let Some(pumpkin_block) = world.block_registry.get_pumpkin_block(block.id) {
                        pumpkin_block.explode(ExplodeArgs {
                            world,
                            block,
                            position: pos,
                            explosion: self,
                        });
                    }
                }
                blocks.len() as u32
            }
            BlockInteraction::Destroy | BlockInteraction::DestroyWithDecay => {
                let decay_drops = self.block_interaction == BlockInteraction::DestroyWithDecay;
                let base_params = LootContextParameters {
                    explosion_radius: decay_drops.then_some(self.power),
                    world_time: world.level_info.load().day_time as u64,
                    is_raining: Some(world.is_raining()),
                    is_thundering: Some(world.is_thundering()),
                    // Vanilla `THIS_ENTITY` is the explosion's direct source.
                    this_entity: self.source,
                    ..Default::default()
                };
                let mut drops: Vec<(BlockPos, ItemStack)> = Vec::new();

                for pos in blocks {
                    // Vanilla reads the live state: updates from earlier blocks may have broken or replaced this one.
                    let (block, state) = if let Some(stops) = &self.fluid_transparent_stops {
                        let Some(id) = world.get_block_state_id_if_loaded(pos) else {
                            continue;
                        };
                        let (block, state) = BlockState::from_id_with_block(id);
                        if stops.contains(&block.id) || !Fluid::fluid_state_of(id).1.is_empty {
                            continue;
                        }
                        (block, state)
                    } else {
                        world.get_block_and_state(pos)
                    };
                    if state.is_air() {
                        continue;
                    }
                    if super::is_protected_cell(state.id) {
                        world.break_block_naturally(pos, None, false, BlockFlags::NOTIFY_ALL);
                        continue;
                    }
                    let pumpkin_block = world.block_registry.get_pumpkin_block(block.id);

                    if super::has_non_player_break_hook(state.id) {
                        let outcome =
                            super::dispatch_non_player_break(&super::NonPlayerBreakRequest {
                                world,
                                position: *pos,
                                state: state.id,
                                drop_items: pumpkin_block
                                    .is_none_or(|s| s.should_drop_items_on_explosion()),
                                explosion: true,
                                loot: base_params.clone(),
                            });
                        if outcome != super::NonPlayerBreakOutcome::Pass
                            || world.get_block_state_id_if_loaded(pos) != Some(state.id)
                        {
                            continue;
                        }
                    }

                    // TODO vanilla `onExplosionHit`: blocks drop XP (`spawnAfterBreak`) when the indirect source is a player.
                    if pumpkin_block.is_none_or(|s| s.should_drop_items_on_explosion()) {
                        let params = LootContextParameters {
                            block_state: Some(state),
                            // Vanilla `ORIGIN` is `Vec3.atCenterOf(pos)`.
                            position: Some(pos.to_centered_f64()),
                            ..base_params.clone()
                        };
                        for stack in collect_loot(world, block, pos, &params) {
                            add_or_append_stack(&mut drops, stack, *pos);
                        }
                    }

                    world.set_block_state(pos, BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
                    world.close_container_screens_at(pos);

                    if let Some(pumpkin_block) = pumpkin_block {
                        pumpkin_block.explode(ExplodeArgs {
                            world,
                            block,
                            position: pos,
                            explosion: self,
                        });
                    }
                }
                for (pos, stack) in drops {
                    world.drop_stack(&pos, stack);
                }
                blocks.len() as u32
            }
        }
    }

    /// Vanilla ServerExplosion.createFire: one roll per affected position,
    /// after block interaction, only over solid-render support.
    fn create_fire(world: &Arc<World>, blocks: &[BlockPos]) {
        let mut rng = rand::rng();
        for pos in blocks {
            if rng.random_range(0..3) != 0 {
                continue;
            }
            let Some(state) = world.get_block_state_id_if_loaded(pos) else {
                continue;
            };
            if !state.to_state().is_air()
                || !world
                    .get_block_state_id_if_loaded(&pos.down())
                    .is_some_and(BlockStateId::is_solid_render)
            {
                continue;
            }
            let block = FireBlockBase::get_fire_type(world, pos);
            let fire = if block.id == Block::SOUL_FIRE.id {
                block.default_state.id
            } else {
                FireBlock.get_state_for_position(world, &block, pos)
            };
            world.set_block_state_if(pos, fire, BlockFlags::NOTIFY_ALL, |now| now == state);
        }
    }
}

fn explosion_resistance(world: &World) -> FxHashMap<BlockPos, f32> {
    let mut resistance = FxHashMap::default();
    if let Some(hook) = EXPLOSION_RESISTANCE.get() {
        hook(world, &mut resistance);
    }
    resistance
}

static EXPLOSION_RAY_DIRS: LazyLock<[[f64; 3]; RAY_COUNT]> = LazyLock::new(|| {
    let mut dirs = [[0.0; 3]; RAY_COUNT];
    let mut idx = 0;
    for x in 0..16 {
        for y in 0..16 {
            for z in 0..16 {
                if x > 0 && x < 15 && y > 0 && y < 15 && z > 0 && z < 15 {
                    continue;
                }
                let [fx, fy, fz] = [x, y, z].map(|axis| f64::from(axis) / 7.5 - 1.0);
                let length = (fx * fx + fy * fy + fz * fz).sqrt();
                dirs[idx] = [fx / length, fy / length, fz / length];
                idx += 1;
            }
        }
    }
    dirs
});

fn explosion_rays() -> impl Iterator<Item = [f64; 3]> {
    EXPLOSION_RAY_DIRS.iter().copied()
}

const MAX_QUEUED_POWER: f32 = 1453.0;
const LARGE_EXPLOSION_QUEUE_LIMIT: usize = 4;
const RAY_STEP_BUDGET: usize = 48_000;
const ENTITY_BUDGET: usize = 12;
const BLOCK_BUDGET: usize = 256;
const RAY_COUNT: usize = 16 * 16 * 16 - 14 * 14 * 14;

pub(super) struct ExplosionQueue {
    directory: std::path::PathBuf,
    jobs: Mutex<QueueState>,
}

#[derive(Default)]
struct QueueState {
    pending: VecDeque<QueuedExplosion>,
    completed: Vec<(uuid::Uuid, BlastRequest)>,
    active: Option<uuid::Uuid>,
}

struct QueuedExplosion {
    id: uuid::Uuid,
    request: BlastRequest,
    phase: BlastPhase,
}

enum BlastPhase {
    Rays {
        next: usize,
        resistance: FxHashMap<BlockPos, f32>,
        positions: FxHashSet<BlockPos>,
    },
    Entities {
        positions: Vec<BlockPos>,
        ordinary: VecDeque<uuid::Uuid>,
        multipart: VecDeque<uuid::Uuid>,
    },
    Terrain {
        positions: Vec<BlockPos>,
        next: usize,
    },
    Fire {
        positions: Vec<BlockPos>,
        next: usize,
    },
}

impl ExplosionQueue {
    pub fn open(dimension: &std::path::Path) -> Self {
        let directory = dimension.join("data").join("pumpkin_blasts");
        let jobs = QueueState {
            pending: persisted::recover(&directory),
            ..QueueState::default()
        };
        Self {
            directory,
            jobs: Mutex::new(jobs),
        }
    }

    pub fn queue(&self, id: uuid::Uuid, request: BlastRequest) -> bool {
        if id.is_nil() || !request.valid() {
            return false;
        }
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let path = persisted::job_path(&self.directory, id);
        match persisted::read(&path) {
            Ok(snapshot) => {
                if !snapshot.request.valid() {
                    return false;
                }
                let known = jobs.active == Some(id)
                    || jobs.pending.iter().any(|job| job.id == id)
                    || jobs.completed.iter().any(|(completed, _)| *completed == id);
                if !known && !matches!(snapshot.phase, SnapshotPhase::Finished) {
                    let Some(job) = snapshot.into_job(id) else {
                        return false;
                    };
                    jobs.pending.push_back(job);
                }
                return true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::error!("Cannot read queued blast {id}: {error}");
                return false;
            }
        }
        if jobs.pending.len() + usize::from(jobs.active.is_some()) >= LARGE_EXPLOSION_QUEUE_LIMIT {
            return false;
        }
        let snapshot = BlastSnapshot {
            request,
            phase: SnapshotPhase::Start,
        };
        if let Err(error) = persisted::write(&path, &snapshot) {
            tracing::error!("Cannot persist queued blast {id}: {error}");
            return false;
        }
        let Some(job) = snapshot.into_job(id) else {
            return false;
        };
        jobs.pending.push_back(job);
        true
    }

    pub fn tick(&self, world: &Arc<World>) {
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(index) = jobs.pending.iter().position(|job| {
            let [x, y, z] = job.request.center;
            world.is_loaded(&BlockPos::floored(x, y, z))
        }) else {
            return;
        };
        let Some(mut job) = jobs.pending.remove(index) else {
            return;
        };
        jobs.active = Some(job.id);
        drop(jobs);
        let finished = job.step(world);
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        jobs.active = None;
        if finished {
            jobs.completed.push((job.id, job.request));
        } else {
            jobs.pending.insert(index, job);
        }
    }

    /// Called once ticks have stopped and the level has written its final state.
    pub fn checkpoint_after_shutdown(&self) {
        let jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshots = jobs
            .pending
            .iter()
            .map(|job| (job.id, job.snapshot()))
            .chain(jobs.completed.iter().map(|&(id, request)| {
                (
                    id,
                    BlastSnapshot {
                        request,
                        phase: SnapshotPhase::Finished,
                    },
                )
            }));
        for (id, snapshot) in snapshots {
            let path = persisted::job_path(&self.directory, id);
            if let Err(error) = persisted::write(&path, &snapshot) {
                tracing::error!("Cannot checkpoint queued blast {id}: {error}");
            }
        }
    }
}

fn loaded_entity(world: &World, uuid: uuid::Uuid) -> Option<Arc<dyn EntityBase>> {
    world
        .get_entity_by_uuid(uuid)
        .or_else(|| {
            world
                .get_player_by_uuid(uuid)
                .map(|player| player as Arc<dyn EntityBase>)
        })
        .filter(|entity| entity.get_entity().is_alive())
}

fn rays_per_tick(power: f32) -> usize {
    let worst_case = (power * 1.3 / 0.225_000_01).ceil() as usize + 1;
    RAY_STEP_BUDGET / worst_case
}

impl QueuedExplosion {
    fn collect_entities(
        world: &World,
        blast: &Explosion<'_>,
        positions: FxHashSet<BlockPos>,
    ) -> BlastPhase {
        let mut positions: Vec<_> = positions.into_iter().collect();
        positions.shuffle(&mut rand::rng());
        let bounds = blast.entity_bounds();
        BlastPhase::Entities {
            positions,
            ordinary: world
                .get_all_at_box(&bounds)
                .iter()
                .map(|entity| entity.get_entity().entity_uuid)
                .collect(),
            multipart: world
                .multipart_entities_at_box(&bounds)
                .iter()
                .map(|entity| entity.get_entity().entity_uuid)
                .collect(),
        }
    }

    /// True once all phases have completed or the native event canceled the operation.
    #[allow(
        clippy::too_many_lines,
        reason = "one match defines the four ordered blast phases"
    )]
    fn step(&mut self, world: &Arc<World>) -> bool {
        let source = self.request.source.and_then(|id| loaded_entity(world, id));
        let [x, y, z] = self.request.center;
        let center = Vector3::new(x, y, z);
        let blast = Explosion::new(self.request.power, center, self.request.interaction)
            .with_fire(self.request.fire);
        let blast = match source.as_deref() {
            Some(source) => blast.with_source(source),
            None => blast,
        };
        let blocks = ExplosionChunks::sparse(world);
        match &mut self.phase {
            BlastPhase::Rays {
                next,
                resistance,
                positions,
            } => {
                if *next == 0 {
                    if !world.allow_explosion(&blast) {
                        return true;
                    }
                    world.emit_game_event(
                        pumpkin_data::game_event::GameEvent::Explode.name(),
                        center,
                    );
                    *resistance = explosion_resistance(world);
                }
                let count = rays_per_tick(self.request.power).min(RAY_COUNT - *next);
                for dir in explosion_rays().skip(*next).take(count) {
                    blast.march_ray(
                        world,
                        &blocks,
                        &DefaultExplosionDamageCalculator,
                        resistance,
                        dir,
                        rand::random(),
                        positions,
                    );
                }
                *next += count;
                if *next == RAY_COUNT {
                    self.phase = Self::collect_entities(world, &blast, std::mem::take(positions));
                }
            }
            BlastPhase::Entities {
                positions,
                ordinary,
                multipart,
            } => {
                let ordinary_count = ENTITY_BUDGET.min(ordinary.len());
                let multipart_count = (ENTITY_BUDGET - ordinary_count).min(multipart.len());
                blast.damage_entities_in(
                    world,
                    &blocks,
                    &blast.entity_bounds(),
                    ordinary
                        .drain(..ordinary_count)
                        .filter_map(|id| loaded_entity(world, id)),
                    multipart
                        .drain(..multipart_count)
                        .filter_map(|id| loaded_entity(world, id)),
                );
                if ordinary.is_empty() && multipart.is_empty() {
                    if let Some(filter) = EXPLOSION_BLOCK_FILTER.get() {
                        filter(world, blast.source(), positions);
                    }
                    if !blast.allow_block_damage(world) {
                        world.send_explosion(&blast, 0);
                        return true;
                    }
                    self.phase = BlastPhase::Terrain {
                        positions: std::mem::take(positions),
                        next: 0,
                    };
                }
            }
            BlastPhase::Terrain { positions, next } => {
                if blast.block_interaction != BlockInteraction::Keep {
                    let end = (*next + BLOCK_BUDGET).min(positions.len());
                    let _ = blast.interact_with_blocks(world, &positions[*next..end]);
                    *next = end;
                    if end < positions.len() {
                        return false;
                    }
                }
                if self.request.fire {
                    self.phase = BlastPhase::Fire {
                        positions: std::mem::take(positions),
                        next: 0,
                    };
                } else {
                    world.send_explosion(&blast, positions.len() as u32);
                    return true;
                }
            }
            BlastPhase::Fire { positions, next } => {
                let end = (*next + BLOCK_BUDGET).min(positions.len());
                Explosion::create_fire(world, &positions[*next..end]);
                *next = end;
                if end == positions.len() {
                    world.send_explosion(&blast, positions.len() as u32);
                    return true;
                }
            }
        }
        false
    }
}

/// Vanilla `ServerExplosion.addOrAppendStack`: explosion drops merge into piles of up to 16
/// before they spawn, each pile at the first block that dropped it.
fn add_or_append_stack(
    drops: &mut Vec<(BlockPos, ItemStack)>,
    mut stack: ItemStack,
    pos: BlockPos,
) {
    // Vanilla reads an empty stack as air: it never merges and spawns nothing.
    if stack.is_empty() {
        return;
    }
    for (_, pile) in drops.iter_mut() {
        if ItemEntity::are_mergeable(pile, &stack) {
            ItemEntity::merge(pile, &mut stack, 16);
        }
        if stack.is_empty() {
            return;
        }
    }
    drops.push((pos, stack));
}

#[cfg(test)]
mod flat_mob_terrain_tests {
    use super::*;

    #[test]
    fn flattened_ray_directions_and_terminal_resistance() {
        assert_eq!(FLAT_MOB_RAY_DIRS.len(), RAY_COUNT);
        let [x, y, z] = FLAT_MOB_RAY_DIRS[0];
        assert_eq!(x, z);
        assert_eq!(y, x * 0.5);
        let mut visited = Vec::new();
        march_flat_mob_ray(
            [0.5, 0.5, 0.5],
            [1.0, 0.0, 0.0],
            0.3,
            |_| {
                Some(FlatRaySample {
                    state: BlockStateId::AIR,
                    charge: 1_000.0,
                })
            },
            |pos, _| visited.push(pos),
        );
        assert_eq!(visited, [BlockPos::new(0, 0, 0)]);

        visited.clear();
        march_flat_mob_ray(
            [0.5, 0.5, 0.5],
            [1.0, 0.0, 0.0],
            0.3,
            |_| None,
            |pos, _| visited.push(pos),
        );
        assert!(visited.is_empty());
    }

    #[test]
    fn wet_cells_cost_no_block_resistance_but_dry_air_does() -> Result<(), &'static str> {
        let dry = flat_ray_charge(0.0, false).ok_or("dry block resistance")?;
        let wet = flat_ray_charge(1_200.0, true).ok_or("transparent fluid")?;
        assert_eq!(dry, 0.3f32 * 0.3f32);
        assert_eq!(wet, 0.0);
        let trace = |charge| {
            let mut visited = Vec::new();
            march_flat_mob_ray(
                [0.1, 0.5, 0.5],
                [1.0, 0.0, 0.0],
                3.0,
                |_| {
                    Some(FlatRaySample {
                        state: BlockStateId::AIR,
                        charge,
                    })
                },
                |pos, _| visited.push(pos),
            );
            visited
        };
        assert!(trace(wet).len() > trace(dry).len());
        Ok(())
    }
}
