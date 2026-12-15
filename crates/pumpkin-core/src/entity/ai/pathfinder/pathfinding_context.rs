use pumpkin_data::{
    Block, BlockState, BlockStateId,
    fluid::Fluid,
    tag::{self, Taggable},
};
use pumpkin_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};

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

struct StatePathTypeCache {
    generation: u64,
    registry_ptr: usize,
    vanilla: Vec<Option<PathType>>,
    custom: FxHashMap<u32, PathType>,
}

impl StatePathTypeCache {
    fn new() -> Self {
        Self {
            generation: u64::MAX,
            registry_ptr: 0,
            vanilla: Vec::new(),
            custom: FxHashMap::default(),
        }
    }

    fn ensure_valid(&mut self, generation: u64, registry_ptr: usize) {
        if self.generation != generation || self.registry_ptr != registry_ptr {
            self.generation = generation;
            self.registry_ptr = registry_ptr;
            if self.vanilla.is_empty() {
                self.vanilla.resize(usize::from(BlockStateId::COUNT), None);
            } else {
                self.vanilla.fill(None);
            }
            self.custom.clear();
        }
    }
}

thread_local! {
    static COLLISION_CACHE_SCRATCH: RefCell<FxHashMap<[u64; 6], bool>> =
        RefCell::new(FxHashMap::default());
    static PATH_TYPE_CACHE_SCRATCH: RefCell<Option<PathTypeCache>> =
        const { RefCell::new(None) };
    static STATE_PATH_TYPE_CACHE: RefCell<StatePathTypeCache> =
        RefCell::new(StatePathTypeCache::new());
}

fn take_collision_cache_scratch() -> FxHashMap<[u64; 6], bool> {
    COLLISION_CACHE_SCRATCH.with(|cell| {
        let mut map = std::mem::take(&mut *cell.borrow_mut());
        map.clear();
        map
    })
}

fn take_path_type_cache_scratch() -> PathTypeCache {
    PATH_TYPE_CACHE_SCRATCH.with(|cell| {
        cell.borrow_mut()
            .take()
            .map_or_else(PathTypeCache::new, |mut cache| {
                cache.clear();
                cache
            })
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
            path_type_cache: Some(take_path_type_cache_scratch()),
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

    #[must_use]
    pub fn compute_path_type_from_state(&self, pos: Vector3<i32>) -> PathType {
        let block_pos = pos.as_blockpos();
        let state_id = self.world.get_block_state_id(&block_pos);
        let generation = pumpkin_data::tag_overlay::generation();
        let registry_ptr = std::ptr::from_ref(self.world.block_registry.as_ref()) as usize;
        STATE_PATH_TYPE_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            cache.ensure_valid(generation, registry_ptr);
            let raw = state_id.as_u32();
            if let Some(slot) = cache.vanilla.get(raw as usize) {
                if let Some(pt) = *slot {
                    return pt;
                }
                let pt = self.classify_path_type(state_id);
                cache.vanilla[raw as usize] = Some(pt);
                pt
            } else if let Some(&pt) = cache.custom.get(&raw) {
                pt
            } else {
                let pt = self.classify_path_type(state_id);
                cache.custom.insert(raw, pt);
                pt
            }
        })
    }

    #[must_use]
    fn classify_path_type(&self, state_id: BlockStateId) -> PathType {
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

                    if neighbor_type == PathType::DamageOther {
                        return PathType::DangerOther;
                    }
                    if neighbor_type == PathType::DamageFire || neighbor_type == PathType::Lava {
                        return PathType::DangerFire;
                    }
                    if neighbor_type == PathType::Water {
                        return PathType::WaterBorder;
                    }
                    if neighbor_type == PathType::DamageCautious {
                        return PathType::DamageCautious;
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
        if let Some(cache) = self.path_type_cache.take() {
            let _ = PATH_TYPE_CACHE_SCRATCH.try_with(|cell| {
                let mut slot = cell.borrow_mut();
                if slot.is_none() {
                    *slot = Some(cache);
                }
            });
        }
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
