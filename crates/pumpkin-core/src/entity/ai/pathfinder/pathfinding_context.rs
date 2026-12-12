use pumpkin_data::{
    Block, BlockState, BlockStateId,
    fluid::Fluid,
    tag::{self, Taggable},
};
use pumpkin_util::math::{
    boundingbox::BoundingBox, position::BlockPos, vector2::Vector2, vector3::Vector3,
};
use pumpkin_world::chunk::palette::{BlockPalette, PalettedContainer};

use crate::{
    block::registry::BlockRegistry,
    entity::ai::pathfinder::{
        node::{Coordinate, PathComputationType, PathType},
        path_type_cache::PathTypeCache,
    },
    world::World,
};

use rustc_hash::FxHashMap;
use std::sync::{Arc, PoisonError};

#[inline]
const fn is_neighbor_hazard(pt: PathType) -> bool {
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
const fn neighbor_hazard_to_result(pt: PathType) -> Option<PathType> {
    match pt {
        PathType::DamageOther => Some(PathType::DangerOther),
        PathType::DamageFire | PathType::Lava => Some(PathType::DangerFire),
        PathType::Water => Some(PathType::WaterBorder),
        PathType::DamageCautious => Some(PathType::DamageCautious),
        _ => None,
    }
}

#[inline]
fn lookup_raw_path_type(
    lut: &[PathType],
    registry: &BlockRegistry,
    state_id: BlockStateId,
) -> PathType {
    lut.get(usize::from(state_id.as_u16()))
        .copied()
        .unwrap_or_else(|| compute_raw_path_type(registry, state_id))
}

#[must_use]
pub(crate) fn compute_raw_path_type(
    block_registry: &BlockRegistry,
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
    if block.has_tag(&tag::Block::MINECRAFT_RAILS) {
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
    if !block_registry.is_pathfindable(block, state, PathComputationType::Land) {
        return PathType::Blocked;
    }
    if fluid.is_some_and(|f| f.has_tag(&tag::Fluid::MINECRAFT_WATER)) {
        return PathType::Water;
    }
    PathType::Open
}

#[inline]
fn section_state_at(
    sections: &[BlockPalette],
    min_y: i32,
    rx: usize,
    y: i32,
    rz: usize,
) -> BlockStateId {
    if y < min_y {
        return Block::AIR.default_state.id;
    }
    let rel_y = (y - min_y) as usize;
    sections
        .get(rel_y >> 4)
        .map_or(Block::AIR.default_state.id, |s| s.get(rx, rel_y & 15, rz))
}

#[inline]
#[expect(clippy::too_many_arguments)]
fn scan_interior_neighbors(
    sections: &[BlockPalette],
    min_y: i32,
    rx: usize,
    y: i32,
    rz: usize,
    lut: &[PathType],
    registry: &BlockRegistry,
    fallback: PathType,
) -> PathType {
    let mut cached_sec_idx = usize::MAX;
    let mut cached_has_hazard = false;
    for dy in -1..=1i32 {
        let ny = y + dy;
        if ny < min_y {
            continue;
        }
        let rel_y = (ny - min_y) as usize;
        let sec_idx = rel_y >> 4;
        let Some(section) = sections.get(sec_idx) else {
            continue;
        };
        if sec_idx != cached_sec_idx {
            cached_sec_idx = sec_idx;
            cached_has_hazard = section.any_palette_entry(|id| {
                is_neighbor_hazard(lookup_raw_path_type(lut, registry, id))
            });
        }
        if !cached_has_hazard {
            continue;
        }
        if let PalettedContainer::Homogeneous(id) = section {
            if let Some(res) = neighbor_hazard_to_result(lookup_raw_path_type(lut, registry, *id)) {
                return res;
            }
            continue;
        }
        let ry = rel_y & 15;
        for dx in -1..=1isize {
            let nx = (rx as isize + dx) as usize;
            for dz in -1..=1isize {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let nz = (rz as isize + dz) as usize;
                if let Some(res) = neighbor_hazard_to_result(lookup_raw_path_type(
                    lut,
                    registry,
                    section.get(nx, ry, nz),
                )) {
                    return res;
                }
            }
        }
    }
    fallback
}

pub struct PathfindingContext {
    use_cache: bool,
    path_type_cache: Option<PathTypeCache>,
    mob_position: Vector3<i32>,
    world: Arc<World>,
    collision_cache: FxHashMap<[u64; 6], bool>,
}

impl PathfindingContext {
    #[must_use]
    pub fn new(mob_position: Vector3<i32>, world: Arc<World>) -> Self {
        Self {
            use_cache: true,
            path_type_cache: None,
            mob_position,
            world,
            collision_cache: FxHashMap::default(),
        }
    }

    #[must_use]
    pub fn without_cache(mob_position: Vector3<i32>, world: Arc<World>) -> Self {
        Self {
            use_cache: false,
            path_type_cache: None,
            mob_position,
            world,
            collision_cache: FxHashMap::default(),
        }
    }

    #[must_use]
    pub fn with_cache(mob_position: Vector3<i32>, world: Arc<World>, cache: PathTypeCache) -> Self {
        Self {
            use_cache: true,
            path_type_cache: Some(cache),
            mob_position,
            world,
            collision_cache: FxHashMap::default(),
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
        if self.use_cache {
            if let Some(ref cache) = self.path_type_cache
                && let Some(pt) = cache.get(pos)
            {
                return pt;
            }
            let pt = self.compute_path_type_from_state(pos);
            self.path_type_cache
                .get_or_insert_with(PathTypeCache::new)
                .insert(pos, pt);
            return pt;
        }
        self.compute_path_type_from_state(pos)
    }

    #[must_use]
    pub fn compute_path_type_from_state(&self, pos: Vector3<i32>) -> PathType {
        let state_id = self.world.get_block_state_id(&pos.as_blockpos());
        self.world.block_registry.raw_path_type(state_id)
    }

    pub fn get_land_node_type(&mut self, pos: Vector3<i32>) -> PathType {
        let rx = (pos.x & 15) as usize;
        let rz = (pos.z & 15) as usize;
        let min_y = self.min_y();
        if (1..=14).contains(&rx) && (1..=14).contains(&rz) {
            let chunk_coord = Vector2::new(pos.x >> 4, pos.z >> 4);
            let registry = &self.world.block_registry;
            let lut = registry.raw_path_type_lut();
            return self
                .world
                .with_cached_chunk(&chunk_coord, |chunk| {
                    let sections = chunk
                        .section
                        .block_sections
                        .read()
                        .unwrap_or_else(PoisonError::into_inner);
                    let sec_min_y = chunk.section.min_y;
                    let raw_type = lookup_raw_path_type(
                        lut,
                        registry,
                        section_state_at(&sections, sec_min_y, rx, pos.y, rz),
                    );
                    if raw_type == PathType::Open && pos.y > min_y {
                        let below_type = lookup_raw_path_type(
                            lut,
                            registry,
                            section_state_at(&sections, sec_min_y, rx, pos.y - 1, rz),
                        );
                        return match below_type {
                            PathType::Open
                            | PathType::Water
                            | PathType::Lava
                            | PathType::Walkable => PathType::Open,
                            PathType::DamageFire => PathType::DamageFire,
                            PathType::DamageOther => PathType::DamageOther,
                            PathType::StickyHoney => PathType::StickyHoney,
                            PathType::PowderSnow => PathType::DangerPowderSnow,
                            PathType::DamageCautious => PathType::DamageCautious,
                            PathType::Trapdoor => PathType::DangerTrapdoor,
                            _ => scan_interior_neighbors(
                                &sections,
                                sec_min_y,
                                rx,
                                pos.y,
                                rz,
                                lut,
                                registry,
                                PathType::Walkable,
                            ),
                        };
                    }
                    raw_type
                })
                .unwrap_or(PathType::Open);
        }

        let raw_type = self.get_path_type_from_state(pos);
        if raw_type == PathType::Open && pos.y > min_y {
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
        if (1..=14).contains(&rx) && (1..=14).contains(&rz) {
            let chunk_coord = Vector2::new(pos.x >> 4, pos.z >> 4);
            let registry = &self.world.block_registry;
            let lut = registry.raw_path_type_lut();
            return self
                .world
                .with_cached_chunk(&chunk_coord, |chunk| {
                    let sections = chunk
                        .section
                        .block_sections
                        .read()
                        .unwrap_or_else(PoisonError::into_inner);
                    scan_interior_neighbors(
                        &sections,
                        chunk.section.min_y,
                        rx,
                        pos.y,
                        rz,
                        lut,
                        registry,
                        fallback,
                    )
                })
                .unwrap_or(fallback);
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
                    if let Some(res) = neighbor_hazard_to_result(neighbor_type) {
                        return res;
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
                if shape.at_pos(pos).intersects(bb) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::registry::default_registry;

    #[test]
    fn raw_path_type_lut_matches_reference_for_all_vanilla_states() {
        let registry = default_registry();
        let lut = registry.raw_path_type_lut();
        assert_eq!(lut.len(), usize::from(BlockStateId::COUNT));
        for raw_id in 0..BlockStateId::COUNT {
            let state_id = BlockStateId::new_or_air(raw_id);
            assert_eq!(
                registry.raw_path_type(state_id),
                compute_raw_path_type(&registry, state_id),
                "PathType mismatch for BlockStateId({raw_id})"
            );
        }
    }

    #[test]
    fn scan_interior_neighbors_matches_scalar_loop_across_sections() {
        let registry = default_registry();
        let lut = registry.raw_path_type_lut();
        let mut sections = vec![
            BlockPalette::Homogeneous(Block::STONE.default_state.id),
            BlockPalette::Homogeneous(Block::AIR.default_state.id),
            BlockPalette::Homogeneous(Block::AIR.default_state.id),
        ];
        sections[1].set(5, 0, 4, Block::LAVA.default_state.id);
        sections[2].set(10, 1, 10, Block::WATER.default_state.id);

        assert_eq!(
            scan_interior_neighbors(&sections, -16, 2, 0, 2, lut, &registry, PathType::Walkable),
            PathType::Walkable
        );
        assert_eq!(
            scan_interior_neighbors(&sections, -16, 5, 0, 5, lut, &registry, PathType::Walkable),
            PathType::DangerFire
        );
        assert_eq!(
            scan_interior_neighbors(
                &sections,
                -16,
                10,
                16,
                11,
                lut,
                &registry,
                PathType::Walkable
            ),
            PathType::WaterBorder
        );
    }
}
