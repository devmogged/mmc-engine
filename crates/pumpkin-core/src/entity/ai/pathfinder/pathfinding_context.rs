use pumpkin_data::BlockStateId;
use pumpkin_data::{
    Block, BlockState,
    fluid::Fluid,
    tag::{self, Taggable},
};
use pumpkin_util::math::{
    boundingbox::BoundingBox, position::BlockPos, vector2::Vector2, vector3::Vector3,
};

use crate::{
    entity::ai::pathfinder::{
        node::{Coordinate, PathComputationType, PathType},
        path_type_cache::PathTypeCache,
    },
    world::World,
};

use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::sync::Arc;

const MAX_RETAINED_COLLISION_CAP: usize = 512;

const PATH_TYPE_LUT_LEN: usize = 32768;

struct PathTypeLut {
    registry_ptr: usize,
    overlay_gen: u64,
    /// 0 = uncomputed, otherwise `(PathType as u8) + 1`.
    entries: Vec<u8>,
}

impl PathTypeLut {
    const fn empty() -> Self {
        Self {
            registry_ptr: 0,
            overlay_gen: 0,
            entries: Vec::new(),
        }
    }

    #[inline]
    fn ensure_fresh(&mut self, registry_ptr: usize, overlay_gen: u64) {
        if self.registry_ptr != registry_ptr || self.overlay_gen != overlay_gen {
            self.registry_ptr = registry_ptr;
            self.overlay_gen = overlay_gen;
            if self.entries.len() == PATH_TYPE_LUT_LEN {
                self.entries.fill(0);
            } else {
                self.entries = vec![0u8; PATH_TYPE_LUT_LEN];
            }
        }
    }
}

#[inline]
const fn path_type_from_u8(v: u8) -> PathType {
    match v {
        0 => PathType::Blocked,
        1 => PathType::Open,
        2 => PathType::Walkable,
        3 => PathType::WalkableDoor,
        4 => PathType::Trapdoor,
        5 => PathType::PowderSnow,
        6 => PathType::DangerPowderSnow,
        7 => PathType::Fence,
        8 => PathType::Lava,
        9 => PathType::Water,
        10 => PathType::WaterBorder,
        11 => PathType::Rail,
        12 => PathType::UnpassableRail,
        13 => PathType::DangerFire,
        14 => PathType::DamageFire,
        15 => PathType::DangerOther,
        16 => PathType::DamageOther,
        17 => PathType::DoorOpen,
        18 => PathType::DoorWoodClosed,
        19 => PathType::DoorIronClosed,
        20 => PathType::Breach,
        21 => PathType::Leaves,
        22 => PathType::StickyHoney,
        23 => PathType::Cocoa,
        24 => PathType::DamageCautious,
        25 => PathType::DangerTrapdoor,
        _ => PathType::BigMobsCloseToDanger,
    }
}

#[inline]
const fn is_neighbor_danger(pt: PathType) -> bool {
    matches!(
        pt,
        PathType::DamageOther
            | PathType::DamageFire
            | PathType::Lava
            | PathType::Water
            | PathType::DamageCautious
    )
}

#[inline]
const fn map_neighbor_danger(pt: PathType) -> Option<PathType> {
    match pt {
        PathType::DamageOther => Some(PathType::DangerOther),
        PathType::DamageFire | PathType::Lava => Some(PathType::DangerFire),
        PathType::Water => Some(PathType::WaterBorder),
        PathType::DamageCautious => Some(PathType::DamageCautious),
        _ => None,
    }
}

thread_local! {
    static COLLISION_CACHE_SCRATCH: RefCell<FxHashMap<[u64; 6], bool>> =
        RefCell::new(FxHashMap::default());
    static STATE_PATH_TYPE_LUT: RefCell<PathTypeLut> =
        const { RefCell::new(PathTypeLut::empty()) };
}

fn take_collision_cache_scratch() -> FxHashMap<[u64; 6], bool> {
    COLLISION_CACHE_SCRATCH.with(|cell| {
        let mut map = std::mem::take(&mut *cell.borrow_mut());
        map.clear();
        map
    })
}

pub struct PathfindingContext {
    path_type_cache: Option<PathTypeCache>,
    mob_position: Vector3<i32>,
    world: Arc<World>,
    collision_cache: FxHashMap<[u64; 6], bool>,
}

impl PathfindingContext {
    #[must_use]
    pub fn new(mob_position: Vector3<i32>, world: Arc<World>) -> Self {
        Self {
            path_type_cache: Some(PathTypeCache::new()),
            mob_position,
            world,
            collision_cache: take_collision_cache_scratch(),
        }
    }

    #[must_use]
    pub fn without_cache(mob_position: Vector3<i32>, world: Arc<World>) -> Self {
        Self {
            path_type_cache: None,
            mob_position,
            world,
            collision_cache: take_collision_cache_scratch(),
        }
    }

    #[must_use]
    pub fn with_cache(mob_position: Vector3<i32>, world: Arc<World>, cache: PathTypeCache) -> Self {
        Self {
            path_type_cache: Some(cache),
            mob_position,
            world,
            collision_cache: take_collision_cache_scratch(),
        }
    }

    #[must_use]
    pub const fn mob_position(&self) -> Vector3<i32> {
        self.mob_position
    }

    #[must_use]
    pub const fn world(&self) -> &Arc<World> {
        &self.world
    }

    #[must_use]
    pub fn min_y(&self) -> i32 {
        self.world.get_bottom_y()
    }

    #[must_use]
    pub fn sea_level(&self) -> i32 {
        self.world.sea_level
    }

    pub fn get_path_type_from_state(&mut self, pos: Vector3<i32>) -> PathType {
        if let Some(ref cache) = self.path_type_cache
            && let Some(pt) = cache.get(pos)
        {
            return pt;
        }

        let pt = self.compute_path_type_from_state(pos);

        if let Some(ref mut cache) = self.path_type_cache {
            cache.insert(pos, pt);
        }

        pt
    }

    #[inline]
    #[must_use]
    pub fn path_type_for_state(&self, state_id: BlockStateId) -> PathType {
        let idx = state_id.as_u32() as usize;
        if idx >= PATH_TYPE_LUT_LEN {
            return self.compute_path_type_from_state_id(state_id);
        }
        let registry_ptr = std::ptr::from_ref(self.world.block_registry.as_ref()) as usize;
        let overlay_gen = pumpkin_data::tag_overlay::generation();
        STATE_PATH_TYPE_LUT.with(|cell| {
            let mut lut = cell.borrow_mut();
            lut.ensure_fresh(registry_ptr, overlay_gen);
            let cached = lut.entries[idx];
            if cached != 0 {
                return path_type_from_u8(cached - 1);
            }
            let pt = self.compute_path_type_from_state_id(state_id);
            lut.entries[idx] = (pt as u8) + 1;
            pt
        })
    }

    #[must_use]
    pub fn compute_path_type_from_state(&self, pos: Vector3<i32>) -> PathType {
        let block_pos = pos.as_blockpos();
        let state_id = self.world.get_block_state_id(&block_pos);
        self.path_type_for_state(state_id)
    }

    #[must_use]
    fn compute_path_type_from_state_id(&self, state_id: BlockStateId) -> PathType {
        let block = Block::from_state_id(state_id);
        let state = BlockState::from_id(state_id);

        if state.is_air() {
            return PathType::Open;
        }

        if block.has_tag(&tag::Block::MINECRAFT_TRAPDOORS)
            || block.id == Block::LILY_PAD.id
            || block.id == Block::BIG_DRIPLEAF.id
        {
            return PathType::Trapdoor;
        }

        if block.id == Block::POWDER_SNOW.id {
            return PathType::PowderSnow;
        }

        if block.id == Block::CACTUS.id || block.id == Block::SWEET_BERRY_BUSH.id {
            return PathType::DamageOther;
        }

        if block.id == Block::HONEY_BLOCK.id {
            return PathType::StickyHoney;
        }

        if block.id == Block::COCOA.id {
            return PathType::Cocoa;
        }

        if block.id == Block::WITHER_ROSE.id || block.id == Block::POINTED_DRIPSTONE.id {
            return PathType::DamageCautious;
        }

        let fluid = Fluid::from_state_id(state_id);
        if fluid.is_some_and(|f| f.has_tag(&tag::Fluid::MINECRAFT_LAVA)) {
            return PathType::Lava;
        }

        if block.id == Block::FIRE.id
            || block.id == Block::SOUL_FIRE.id
            || block.id == Block::MAGMA_BLOCK.id
            || block.id == Block::CAMPFIRE.id
            || block.id == Block::SOUL_CAMPFIRE.id
            || block.id == Block::LAVA_CAULDRON.id
        {
            return PathType::DamageFire;
        }

        if block.has_tag(&tag::Block::MINECRAFT_DOORS) {
            if state.collision_shapes.is_empty() {
                return PathType::DoorOpen;
            }

            return if block.id == Block::IRON_DOOR.id {
                PathType::DoorIronClosed
            } else {
                PathType::DoorWoodClosed
            };
        }

        if block.has_tag(&tag::Block::MINECRAFT_RAILS) {
            return PathType::Rail;
        }

        if block.has_tag(&tag::Block::MINECRAFT_LEAVES) {
            return PathType::Leaves;
        }

        if block.has_tag(&tag::Block::MINECRAFT_FENCES)
            || block.has_tag(&tag::Block::MINECRAFT_WALLS)
        {
            return PathType::Fence;
        }

        if block.has_tag(&tag::Block::MINECRAFT_FENCE_GATES) {
            return if state.collision_shapes.is_empty() {
                if fluid.is_some_and(|f| f.has_tag(&tag::Fluid::MINECRAFT_WATER)) {
                    PathType::Water
                } else {
                    PathType::Open
                }
            } else {
                PathType::Fence
            };
        }

        if !self
            .world
            .block_registry
            .is_pathfindable(block, state, PathComputationType::Land)
        {
            return PathType::Blocked;
        }

        if fluid.is_some_and(|f| f.has_tag(&tag::Fluid::MINECRAFT_WATER)) {
            return PathType::Water;
        }

        PathType::Open
    }

    pub fn get_land_node_type(&mut self, pos: Vector3<i32>) -> PathType {
        let raw_type = self.get_path_type_from_state(pos);

        if raw_type == PathType::Open && pos.y > self.min_y() {
            let below_type = self.get_path_type_from_state(Vector3::new(pos.x, pos.y - 1, pos.z));
            return match below_type {
                PathType::Open | PathType::Water | PathType::Lava | PathType::Walkable => {
                    PathType::Open
                }
                PathType::DamageFire => PathType::DamageFire,
                PathType::DamageOther => PathType::DamageOther,
                PathType::StickyHoney => PathType::StickyHoney,
                PathType::PowderSnow => PathType::DangerPowderSnow,
                PathType::DamageCautious => PathType::DamageCautious,
                PathType::Trapdoor => PathType::DangerTrapdoor,
                _ => self.get_node_type_from_neighbors(pos, PathType::Walkable),
            };
        }

        raw_type
    }

    pub fn get_node_type_from_neighbors(
        &mut self,
        pos: Vector3<i32>,
        fallback: PathType,
    ) -> PathType {
        let rx = pos.x & 15;
        let rz = pos.z & 15;
        if (1..=14).contains(&rx) && (1..=14).contains(&rz) {
            let chunk_coord = Vector2::new(pos.x >> 4, pos.z >> 4);
            if let Some(result) = self.world.with_cached_chunk(&chunk_coord, |chunk| {
                let min_y = chunk.section.min_y;
                let sections = chunk
                    .section
                    .block_sections
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let y_lo = pos.y - 1;
                let y_hi = pos.y + 1;
                if y_lo >= min_y {
                    let s_lo = ((y_lo - min_y) >> 4) as usize;
                    let s_hi = ((y_hi - min_y) >> 4) as usize;
                    if s_lo == s_hi {
                        let Some(section) = sections.get(s_lo) else {
                            return fallback;
                        };
                        if !section.any_palette_entry(|sid| {
                            is_neighbor_danger(self.path_type_for_state(sid))
                        }) {
                            return fallback;
                        }
                    }
                }
                for dy in -1..=1i32 {
                    let y = pos.y + dy;
                    if y < min_y {
                        continue;
                    }
                    let sec_idx = ((y - min_y) >> 4) as usize;
                    let Some(section) = sections.get(sec_idx) else {
                        continue;
                    };
                    if !section
                        .any_palette_entry(|sid| is_neighbor_danger(self.path_type_for_state(sid)))
                    {
                        continue;
                    }
                    let ry = ((y - min_y) & 15) as usize;
                    for dx in -1..=1i32 {
                        for dz in -1..=1i32 {
                            if dx == 0 && dz == 0 {
                                continue;
                            }
                            let sid = section.get((rx + dx) as usize, ry, (rz + dz) as usize);
                            if let Some(danger) = map_neighbor_danger(self.path_type_for_state(sid))
                            {
                                return danger;
                            }
                        }
                    }
                }
                fallback
            }) {
                return result;
            }
        }

        for dy in -1..=1i32 {
            for dx in -1..=1i32 {
                for dz in -1..=1i32 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }

                    let neighbor_type = self.get_path_type_from_state(Vector3::new(
                        pos.x + dx,
                        pos.y + dy,
                        pos.z + dz,
                    ));

                    if let Some(danger) = map_neighbor_danger(neighbor_type) {
                        return danger;
                    }
                }
            }
        }

        fallback
    }

    #[must_use]
    pub fn get_floor_level(&self, pos: &BlockPos) -> f64 {
        let target = pos.down();
        let state = self.world.get_block_state(&target);
        let max_y = state
            .get_block_collision_shapes_at(&target)
            .map(|s| s.max.y)
            .fold(0.0f64, f64::max);
        f64::from(target.0.y) + max_y
    }

    pub fn has_collision(&mut self, bb: &BoundingBox) -> bool {
        let key = [
            bb.min.x.to_bits(),
            bb.min.y.to_bits(),
            bb.min.z.to_bits(),
            bb.max.x.to_bits(),
            bb.max.y.to_bits(),
            bb.max.z.to_bits(),
        ];

        if let Some(&cached) = self.collision_cache.get(&key) {
            return cached;
        }

        let min = bb.min_block_pos();
        let max = bb.max_block_pos();
        let mut collided = false;

        for pos in BlockPos::iterate(min, max) {
            let state = self.world.get_block_state(&pos);
            if state.is_air() || !state.is_solid() {
                continue;
            }
            for shape in state.get_block_collision_shapes_at(&pos) {
                let world_shape = shape.at_pos(pos);
                if world_shape.intersects(bb) {
                    collided = true;
                    break;
                }
            }
            if collided {
                break;
            }
        }

        self.collision_cache.insert(key, collided);
        collided
    }

    #[must_use]
    pub fn is_water(&self, pos: &BlockPos) -> bool {
        self.world
            .get_fluid(pos)
            .has_tag(&tag::Fluid::MINECRAFT_WATER)
    }

    #[must_use]
    pub fn is_lava(&self, pos: &BlockPos) -> bool {
        self.world
            .get_fluid(pos)
            .has_tag(&tag::Fluid::MINECRAFT_LAVA)
    }

    #[must_use]
    pub fn is_air(&self, pos: &BlockPos) -> bool {
        self.world.get_block_state(pos).is_air()
    }

    #[must_use]
    pub fn get_block_state(&self, pos: &BlockPos) -> &'static BlockState {
        self.world.get_block_state(pos)
    }

    #[must_use]
    pub fn is_pathfindable(&self, pos: &BlockPos, computation_type: PathComputationType) -> bool {
        let (block, state) = self.world.get_block_and_state(pos);
        self.world
            .block_registry
            .is_pathfindable(block, state, computation_type)
    }

    pub fn clear_caches(&mut self) {
        if let Some(ref mut cache) = self.path_type_cache {
            cache.clear();
        }
        self.collision_cache.clear();
    }
}

impl Drop for PathfindingContext {
    fn drop(&mut self) {
        if self.collision_cache.capacity() > 0
            && self.collision_cache.capacity() <= MAX_RETAINED_COLLISION_CAP
        {
            let mut map = std::mem::take(&mut self.collision_cache);
            map.clear();
            let _ = COLLISION_CACHE_SCRATCH.try_with(|cell| {
                let mut slot = cell.borrow_mut();
                if slot.capacity() < map.capacity() {
                    *slot = map;
                }
            });
        }
    }
}
