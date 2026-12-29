use pumpkin_data::{
    Block, BlockState, BlockStateId,
    fluid::Fluid,
    tag::{self, Taggable},
};
use pumpkin_util::math::{
    boundingbox::BoundingBox, position::BlockPos, vector2::Vector2, vector3::Vector3,
};

use crate::{
    block::registry::BlockRegistry,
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

/// Epoch-validated lookup table from `BlockStateId` (vanilla + contiguous custom states) to static `PathType`.
pub struct PathTypeLut {
    pub(crate) epoch: u64,
    pub(crate) custom_slots: usize,
    pub(crate) table: Box<[PathType]>,
}

impl PathTypeLut {
    #[must_use]
    pub(crate) fn build(registry: &BlockRegistry, epoch: u64, custom_slots: usize) -> Self {
        let vanilla_count = usize::from(BlockStateId::COUNT);
        let mut table = Vec::with_capacity(vanilla_count + custom_slots);
        for raw in 0..BlockStateId::COUNT {
            let state_id = BlockStateId::new(raw).unwrap_or(BlockStateId::AIR);
            table.push(compute_path_type_for_state_id(registry, state_id));
        }
        let base = u32::from(BlockStateId::COUNT);
        for offset in 0..custom_slots {
            let raw = base + offset as u32;
            let pt = pumpkin_data::content::state(raw).map_or(PathType::Open, |entry| {
                compute_path_type_for_state_id(registry, entry.state.id)
            });
            table.push(pt);
        }
        Self {
            epoch,
            custom_slots,
            table: table.into_boxed_slice(),
        }
    }
}

/// Computes `PathType` purely from a block state ID and the world's `BlockRegistry`.
/// Used both to populate [`PathTypeLut`] for vanilla states and directly for custom mod states.
#[must_use]
pub(crate) fn compute_path_type_for_state_id(
    registry: &BlockRegistry,
    state_id: BlockStateId,
) -> PathType {
    let (block, state) = BlockState::from_id_with_block(state_id);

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

    // Some mod blocks block walking mobs like a rail without carrying minecarts.
    // Keep the path-only marker out of the vanilla rail tag's other consumers.
    if block.has_tag(&tag::Block::MINECRAFT_RAILS)
        || pumpkin_data::tag_overlay::contains_static(
            tag::RegistryKey::Block,
            block.id.as_u16(),
            "moddedmc:pathfinding_rails",
        )
    {
        return PathType::Rail;
    }

    if block.has_tag(&tag::Block::MINECRAFT_LEAVES) {
        return PathType::Leaves;
    }

    if block.has_tag(&tag::Block::MINECRAFT_FENCES) || block.has_tag(&tag::Block::MINECRAFT_WALLS) {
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

    if !registry.is_pathfindable(block, state, PathComputationType::Land) {
        return PathType::Blocked;
    }

    if fluid.is_some_and(|f| f.has_tag(&tag::Fluid::MINECRAFT_WATER)) {
        return PathType::Water;
    }

    PathType::Open
}

#[inline]
const fn neighbor_danger(neighbor_type: PathType) -> Option<PathType> {
    match neighbor_type {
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
    path_type_lut: Arc<PathTypeLut>,
    mob_position: Vector3<i32>,
    world: Arc<World>,
    collision_cache: FxHashMap<[u64; 6], bool>,
}

impl PathfindingContext {
    #[must_use]
    pub fn new(mob_position: Vector3<i32>, world: Arc<World>) -> Self {
        let path_type_lut = world.block_registry.path_type_lut();
        Self {
            path_type_cache: Some(PathTypeCache::new()),
            path_type_lut,
            mob_position,
            world,
            collision_cache: take_collision_cache_scratch(),
        }
    }

    #[must_use]
    pub fn without_cache(mob_position: Vector3<i32>, world: Arc<World>) -> Self {
        let path_type_lut = world.block_registry.path_type_lut();
        Self {
            path_type_cache: None,
            path_type_lut,
            mob_position,
            world,
            collision_cache: take_collision_cache_scratch(),
        }
    }

    #[must_use]
    pub fn with_cache(mob_position: Vector3<i32>, world: Arc<World>, cache: PathTypeCache) -> Self {
        let path_type_lut = world.block_registry.path_type_lut();
        Self {
            path_type_cache: Some(cache),
            path_type_lut,
            mob_position,
            world,
            collision_cache: take_collision_cache_scratch(),
        }
    }

    pub const fn take_path_type_cache(&mut self) -> Option<PathTypeCache> {
        self.path_type_cache.take()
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

    #[inline]
    fn path_type_for_state_id(&self, state_id: BlockStateId) -> PathType {
        if let Some(&pt) = self.path_type_lut.table.get(state_id.as_u32() as usize) {
            pt
        } else {
            compute_path_type_for_state_id(&self.world.block_registry, state_id)
        }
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
    pub fn compute_path_type_from_state(&self, pos: Vector3<i32>) -> PathType {
        let state_id = self.world.get_block_state_id(&pos.as_blockpos());
        self.path_type_for_state_id(state_id)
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
        let rx = (pos.x & 15) as usize;
        let rz = (pos.z & 15) as usize;
        let min_y = self.world.get_bottom_y();
        let top_y = self.world.get_top_y();

        // Fast path: all 24 neighbors lie inside a single chunk and within vertical build limits.
        // Acquires the chunk and section read lock once instead of 24 separate lookups.
        if (1..=14).contains(&rx) && (1..=14).contains(&rz) && pos.y > min_y && pos.y + 1 < top_y {
            let chunk_coord = Vector2::new(pos.x >> 4, pos.z >> 4);
            let lut = &self.path_type_lut.table;
            let registry = &self.world.block_registry;
            let hit = self
                .world
                .with_cached_chunk(&chunk_coord, |chunk| {
                    chunk
                        .section
                        .find_in_3x3x3_neighbors(rx, pos.y, rz, |state_id| {
                            let pt = if let Some(&pt) = lut.get(state_id.as_u32() as usize) {
                                pt
                            } else {
                                compute_path_type_for_state_id(registry, state_id)
                            };
                            neighbor_danger(pt)
                        })
                })
                .flatten();
            return hit.unwrap_or(fallback);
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

                    if let Some(danger) = neighbor_danger(neighbor_type) {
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

        // Expand min Y downward so 1.5-block colliders (fences, walls) below min.y are tested.
        let min = BlockPos::floored_v(bb.min.add_raw(0.0, -0.50001, 0.0));
        let max = bb.max_block_pos();
        let mut collided = false;

        let min_cx = min.0.x >> 4;
        let min_cz = min.0.z >> 4;
        if min_cx == (max.0.x >> 4)
            && min_cz == (max.0.z >> 4)
            && World::is_valid_horizontally(min)
            && World::is_valid_horizontally(max)
        {
            let chunk_coord = Vector2::new(min_cx, min_cz);
            let min_build_y = self.world.get_bottom_y();
            let top_build_y = self.world.get_top_y();
            collided = self
                .world
                .with_cached_chunk(&chunk_coord, |chunk| {
                    let sections = chunk
                        .section
                        .block_sections
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let chunk_min_y = chunk.section.min_y;
                    let y_lo = min.0.y.max(min_build_y);
                    let y_hi = max.0.y.min(top_build_y);
                    for y in y_lo..=y_hi {
                        let rel = y - chunk_min_y;
                        if rel < 0 {
                            continue;
                        }
                        let rel_y = rel as usize;
                        let Some(section) = sections.get(rel_y >> 4) else {
                            continue;
                        };
                        if section.non_air_block_count() == 0 {
                            continue;
                        }
                        let ly = rel_y & 15;
                        for x in min.0.x..=max.0.x {
                            let lx = (x & 15) as usize;
                            for z in min.0.z..=max.0.z {
                                let lz = (z & 15) as usize;
                                let state = BlockState::from_id(section.get(lx, ly, lz));
                                if state.is_air() {
                                    continue;
                                }
                                let pos = BlockPos::new(x, y, z);
                                for shape in state.get_block_collision_shapes_at(&pos) {
                                    if shape.at_pos(pos).intersects(bb) {
                                        return true;
                                    }
                                }
                            }
                        }
                    }
                    false
                })
                .unwrap_or(false);
        } else {
            for pos in BlockPos::iterate(min, max) {
                let state = self.world.get_block_state(&pos);
                if state.is_air() {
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
        let mut map = std::mem::take(&mut self.collision_cache);
        if map.capacity() == 0 || map.capacity() > MAX_RETAINED_COLLISION_CAP {
            return;
        }
        map.clear();
        let _ = COLLISION_CACHE_SCRATCH.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                *slot = map;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn path_type_lut_rebuilds_on_tag_overlay_epoch_change() {
        let registry = BlockRegistry::default();
        let lut_before = registry.path_type_lut();
        let stone_id = Block::STONE.default_state.id;
        assert_eq!(
            lut_before.table[stone_id.as_u32() as usize],
            compute_path_type_for_state_id(&registry, stone_id)
        );
        assert_eq!(
            lut_before.table[stone_id.as_u32() as usize],
            PathType::Blocked
        );

        let mut added = HashMap::new();
        added.insert(
            (
                pumpkin_data::tag::RegistryKey::Block,
                Block::STONE.id.as_u16(),
            ),
            vec!["minecraft:fences".into()],
        );
        pumpkin_data::tag_overlay::set(added, HashMap::new());

        let lut_after = registry.path_type_lut();
        assert_ne!(lut_after.epoch, lut_before.epoch);
        assert_eq!(lut_after.table[stone_id.as_u32() as usize], PathType::Fence);

        pumpkin_data::tag_overlay::set(HashMap::new(), HashMap::new());
        let lut_restored = registry.path_type_lut();
        assert_eq!(
            lut_restored.table[stone_id.as_u32() as usize],
            PathType::Blocked
        );
    }
}
