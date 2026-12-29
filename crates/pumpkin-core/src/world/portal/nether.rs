use super::poi;
use pumpkin_data::{
    Block, BlockDirection, BlockState,
    block_properties::{HorizontalAxis, NetherPortalLikeProperties},
    tag,
    tag::Taggable,
};
use pumpkin_util::math::{
    boundingbox::{BoundingBox, EntityDimensions},
    position::BlockPos,
    vector2::Vector2,
    vector3::Vector3,
};
use pumpkin_world::{chunk::ChunkHeightmapType, world::BlockFlags};
use std::sync::{Arc, LazyLock};

use crate::world::World;

const SEARCH_RADIUS_NETHER: i32 = 16;
const SEARCH_RADIUS_OVERWORLD: i32 = 128;

/// Precomputed `(dx, dz, dx^2 + dz^2)` offsets for the `[-32, 32] x [-32, 32]` portal
/// placement search, ordered by ascending horizontal squared distance so the search can
/// terminate as soon as `dx^2 + dz^2 >= best_ideal_dist_sq`.
static PORTAL_SEARCH_OFFSETS: LazyLock<Vec<(i32, i32, i64)>> = LazyLock::new(|| {
    let mut offsets = Vec::with_capacity(65 * 65);
    for dx in -32..=32 {
        for dz in -32..=32 {
            let horiz_dist_sq = i64::from(dx) * i64::from(dx) + i64::from(dz) * i64::from(dz);
            offsets.push((dx, dz, horiz_dist_sq));
        }
    }
    offsets.sort_unstable_by_key(|&(dx, dz, horiz_dist_sq)| (horiz_dist_sq, dx, dz));
    offsets
});

#[derive(Clone, Copy)]
struct BorderBounds {
    center_x: f64,
    center_z: f64,
    half_diameter: f64,
}

impl BorderBounds {
    fn from_world(world: &World) -> Self {
        let border = world
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self {
            center_x: border.center_x,
            center_z: border.center_z,
            half_diameter: border.new_diameter / 2.0,
        }
    }

    #[inline]
    fn contains_block(self, x: i32, z: i32) -> bool {
        let min_x = self.center_x - self.half_diameter;
        let max_x = self.center_x + self.half_diameter;
        let min_z = self.center_z - self.half_diameter;
        let max_z = self.center_z + self.half_diameter;
        let fx = f64::from(x);
        let fz = f64::from(z);
        let fx1 = f64::from(x + 1);
        let fz1 = f64::from(z + 1);
        fx >= min_x
            && fx < max_x
            && fz >= min_z
            && fz < max_z
            && fx1 >= min_x
            && fx1 < max_x
            && fz1 >= min_z
            && fz1 < max_z
    }

    #[inline]
    fn clamp_block(self, x: i32, z: i32) -> (i32, i32) {
        let min_x = (self.center_x - self.half_diameter).floor() as i32;
        let max_x = ((self.center_x + self.half_diameter).floor() as i32 - 1).max(min_x);
        let min_z = (self.center_z - self.half_diameter).floor() as i32;
        let max_z = ((self.center_z + self.half_diameter).floor() as i32 - 1).max(min_z);
        (x.clamp(min_x, max_x), z.clamp(min_z, max_z))
    }
}

#[derive(Debug, Clone)]
pub struct PortalSearchResult {
    pub lower_corner: BlockPos,
    pub axis: HorizontalAxis,
    pub width: u32,
    pub height: u32,
}

impl PortalSearchResult {
    #[must_use]
    pub fn get_teleport_position(&self) -> Vector3<f64> {
        let x = f64::from(self.lower_corner.0.x);
        let y = f64::from(self.lower_corner.0.y);
        let z = f64::from(self.lower_corner.0.z);

        match self.axis {
            HorizontalAxis::X => Vector3::new(x + f64::from(self.width) / 2.0, y, z + 0.5),
            HorizontalAxis::Z => Vector3::new(x + 0.5, y, z + f64::from(self.width) / 2.0),
        }
    }

    /// The yaw turn when teleporting from a portal on `source_axis` to this one.
    /// Vanilla `createDimensionTransition` turns by 90 for either change of axis.
    #[must_use]
    pub fn teleport_yaw_turn(&self, source_axis: HorizontalAxis) -> f32 {
        if source_axis == self.axis { 0.0 } else { 90.0 }
    }

    #[must_use]
    pub fn entity_pos_in_portal(
        &self,
        entity_pos: Vector3<f64>,
        dimensions: &EntityDimensions,
    ) -> Vector3<f64> {
        let portal_width = f64::from(self.width) - f64::from(dimensions.width);
        let portal_height = f64::from(self.height) - f64::from(dimensions.height);
        let lower = self.lower_corner.0;

        let axis_progress = if portal_width > 0.0 {
            let axis_coord = match self.axis {
                HorizontalAxis::X => entity_pos.x,
                HorizontalAxis::Z => entity_pos.z,
            };
            let lower_axis = match self.axis {
                HorizontalAxis::X => f64::from(lower.x),
                HorizontalAxis::Z => f64::from(lower.z),
            };
            let offset = axis_coord - (lower_axis + f64::from(dimensions.width) / 2.0);
            (offset / portal_width).clamp(0.0, 1.0)
        } else {
            0.5
        };

        let y_progress = if portal_height > 0.0 {
            let offset = entity_pos.y - f64::from(lower.y);
            (offset / portal_height).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let perp_offset = match self.axis {
            HorizontalAxis::X => entity_pos.z - (f64::from(lower.z) + 0.5),
            HorizontalAxis::Z => entity_pos.x - (f64::from(lower.x) + 0.5),
        };
        // Clamp perpendicular offset to keep exit position within portal bounds
        // (prevents spawning inside solid blocks next to the portal)
        let perp_offset = perp_offset.clamp(-0.5, 0.5);

        Vector3::new(axis_progress, y_progress, perp_offset)
    }

    #[must_use]
    pub fn calculate_exit_position(
        &self,
        relative_pos: Vector3<f64>,
        dimensions: &EntityDimensions,
    ) -> Vector3<f64> {
        let portal_width = f64::from(self.width) - f64::from(dimensions.width);
        let portal_height = f64::from(self.height) - f64::from(dimensions.height);
        let lower = self.lower_corner.0;

        let axis_offset = if portal_width > 0.0 {
            relative_pos
                .x
                .mul_add(portal_width, f64::from(dimensions.width) / 2.0)
        } else {
            f64::from(self.width) / 2.0
        };

        let y_offset = if portal_height > 0.0 {
            relative_pos.y * portal_height
        } else {
            0.0
        };

        match self.axis {
            HorizontalAxis::X => Vector3::new(
                f64::from(lower.x) + axis_offset,
                f64::from(lower.y) + y_offset,
                f64::from(lower.z) + 0.5 + relative_pos.z,
            ),
            HorizontalAxis::Z => Vector3::new(
                f64::from(lower.x) + 0.5 + relative_pos.z,
                f64::from(lower.y) + y_offset,
                f64::from(lower.z) + axis_offset,
            ),
        }
    }

    pub fn find_open_position(
        &self,
        world: &Arc<World>,
        fallback: Vector3<f64>,
        dimensions: &EntityDimensions,
    ) -> Vector3<f64> {
        self.try_find_open_position(world, fallback, dimensions)
            .unwrap_or(fallback)
    }

    /// A portal may still be lit with a wall against both faces. A queued
    /// transfer must be cancelled when the traveler cannot fit on either side.
    pub(super) fn try_find_open_position(
        &self,
        world: &World,
        target: Vector3<f64>,
        dimensions: &EntityDimensions,
    ) -> Option<Vector3<f64>> {
        let clear = |pos: Vector3<f64>| {
            let bounds = BoundingBox::new_from_pos(pos.x, pos.y, pos.z, dimensions);
            world.is_space_empty(bounds.contract_all(1.0E-7))
        };
        if clear(target) {
            return Some(target);
        }
        if dimensions.width > 4.0 || dimensions.height > 4.0 {
            return None;
        }

        // A fractional entry offset can put the traveler against a wall.
        // Half-block steps alone can miss the only clear plane between two walls.
        let mut centered = target;
        match self.axis {
            HorizontalAxis::X => centered.z = f64::from(self.lower_corner.0.z) + 0.5,
            HorizontalAxis::Z => centered.x = f64::from(self.lower_corner.0.x) + 0.5,
        }
        if centered != target && clear(centered) {
            return Some(centered);
        }

        let mut best = None;
        let mut distance = i32::MAX;
        for dx in -2..=2 {
            for dz in -2..=2 {
                let squared = dx * dx + dz * dz;
                if squared == 0 || squared >= distance {
                    continue;
                }
                let pos = target.add_raw(f64::from(dx) * 0.5, 0.0, f64::from(dz) * 0.5);
                if clear(pos) {
                    best = Some(pos);
                    distance = squared;
                }
            }
        }
        best
    }
}

pub struct NetherPortal {
    axis: HorizontalAxis,
    found_portal_blocks: u32,
    negative_direction: BlockDirection,
    lower_conor: BlockPos,
    width: u32,
    height: u32,
}

impl NetherPortal {
    const MIN_WIDTH: u32 = 2;
    const MAX_WIDTH: u32 = 21;
    const MAX_HEIGHT: u32 = 21;
    const MIN_HEIGHT: u32 = 3;
    const FRAME_BLOCK: Block = Block::OBSIDIAN;

    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.width >= Self::MIN_WIDTH
            && self.width <= Self::MAX_WIDTH
            && self.height >= Self::MIN_HEIGHT
            && self.height <= Self::MAX_HEIGHT
    }

    #[must_use]
    pub const fn was_already_valid(&self) -> bool {
        self.is_valid() && self.found_portal_blocks == self.width * self.height
    }

    #[must_use]
    pub const fn lower_corner(&self) -> BlockPos {
        self.lower_conor
    }

    #[must_use]
    pub const fn axis(&self) -> HorizontalAxis {
        self.axis
    }

    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    pub fn create(&self, world: &Arc<World>) {
        let mut props = NetherPortalLikeProperties::default(&Block::NETHER_PORTAL);
        props.axis = self.axis;
        let state = props.to_state_id(&Block::NETHER_PORTAL);
        let blocks = BlockPos::iterate(
            self.lower_conor,
            self.lower_conor
                .offset_dir(BlockDirection::Up.to_offset(), self.height as i32 - 1)
                .offset_dir(self.negative_direction.to_offset(), self.width as i32 - 1),
        );

        for pos in blocks {
            world.set_block_state(
                &pos,
                state,
                BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
            );
            world
                .portal_poi
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .add_portal(pos);
        }
    }

    pub fn get_new_portal(
        world: &World,
        pos: &BlockPos,
        first_axis: HorizontalAxis,
    ) -> Option<Self> {
        if let Some(portal) = Self::get_on_axis(world, pos, first_axis)
            && portal.is_valid()
            && portal.found_portal_blocks == 0
        {
            return Some(portal);
        }
        let next_axis = if first_axis == HorizontalAxis::X {
            HorizontalAxis::Z
        } else {
            HorizontalAxis::X
        };
        if let Some(portal) = Self::get_on_axis(world, pos, next_axis)
            && portal.is_valid()
            && portal.found_portal_blocks == 0
        {
            return Some(portal);
        }
        None
    }

    pub fn get_on_axis(world: &World, pos: &BlockPos, axis: HorizontalAxis) -> Option<Self> {
        let (block, state) = world.get_block_and_state(pos);
        if block == &Block::NETHER_PORTAL {
            let props = NetherPortalLikeProperties::from_state_id(state.id);
            if props.axis != axis {
                return None;
            }
        }
        let direction = if axis == HorizontalAxis::X {
            BlockDirection::East
        } else {
            BlockDirection::South
        };
        let cornor = Self::get_lower_cornor(world, direction, pos, axis)?;
        let width = Self::get_width(world, &cornor, direction, axis);
        if !(Self::MIN_WIDTH..=Self::MAX_WIDTH).contains(&width) {
            return None;
        }
        let mut found_portal_blocks = 0;
        let height = Self::get_height(
            world,
            &cornor,
            direction,
            width,
            &mut found_portal_blocks,
            axis,
        )?;
        Some(Self {
            axis,
            found_portal_blocks,
            negative_direction: direction,
            lower_conor: cornor,
            width,
            height,
        })
    }

    fn get_lower_cornor(
        world: &World,
        direction: BlockDirection,
        pos: &BlockPos,
        axis: HorizontalAxis,
    ) -> Option<BlockPos> {
        let limit_y = pos.0.y - Self::MAX_HEIGHT as i32;
        let mut pos = *pos;
        while pos.0.y > limit_y {
            let (block, state) = world.get_block_and_state(&pos.down());
            if !Self::valid_state_inside_portal(block, state, axis) {
                break;
            }
            pos = pos.down();
        }
        let neg_dir = direction.opposite();
        let width = (Self::get_width(world, &pos, neg_dir, axis) as i32) - 1;
        if width < 0 {
            return None;
        }
        Some(pos.offset_dir(neg_dir.to_offset(), width))
    }

    fn get_width(
        world: &World,
        original_lower_corner: &BlockPos,
        negative_dir: BlockDirection,
        axis: HorizontalAxis,
    ) -> u32 {
        let mut lower_corner;
        for i in 0..=Self::MAX_WIDTH {
            lower_corner = original_lower_corner.offset_dir(negative_dir.to_offset(), i as i32);
            let (block, block_state) = world.get_block_and_state(&lower_corner);
            if !Self::valid_state_inside_portal(block, block_state, axis) {
                if &Self::FRAME_BLOCK != block {
                    break;
                }
                return i;
            }
            let block = world.get_block(&lower_corner.down());
            if &Self::FRAME_BLOCK != block {
                break;
            }
        }
        0
    }

    fn get_height(
        world: &World,
        lower_corner: &BlockPos,
        negative_dir: BlockDirection,
        width: u32,
        found_portal_blocks: &mut u32,
        axis: HorizontalAxis,
    ) -> Option<u32> {
        let height = Self::get_potential_height(
            world,
            lower_corner,
            negative_dir,
            width,
            found_portal_blocks,
            axis,
        );
        if !(Self::MIN_HEIGHT..=Self::MAX_HEIGHT).contains(&height)
            || !Self::is_horizontal_frame_valid(world, lower_corner, negative_dir, width, height)
        {
            return None;
        }
        Some(height)
    }

    fn get_potential_height(
        world: &World,
        lower_corner: &BlockPos,
        negative_dir: BlockDirection,
        width: u32,
        found_portal_blocks: &mut u32,
        axis: HorizontalAxis,
    ) -> u32 {
        for i in 0..Self::MAX_HEIGHT as i32 {
            let mut pos = lower_corner
                .offset_dir(BlockDirection::Up.to_offset(), i)
                .offset_dir(negative_dir.to_offset(), -1);
            if world.get_block(&pos) != &Self::FRAME_BLOCK {
                return i as u32;
            }

            pos = lower_corner
                .offset_dir(BlockDirection::Up.to_offset(), i)
                .offset_dir(negative_dir.to_offset(), width as i32);
            if world.get_block(&pos) != &Self::FRAME_BLOCK {
                return i as u32;
            }

            for j in 0..width {
                pos = lower_corner
                    .offset_dir(BlockDirection::Up.to_offset(), i)
                    .offset_dir(negative_dir.to_offset(), j as i32);
                let (block, block_state) = world.get_block_and_state(&pos);
                if !Self::valid_state_inside_portal(block, block_state, axis) {
                    return i as u32;
                }
                if block == &Block::NETHER_PORTAL {
                    *found_portal_blocks += 1;
                }
            }
        }
        21
    }

    fn is_horizontal_frame_valid(
        world: &World,
        lower_corner: &BlockPos,
        dir: BlockDirection,
        width: u32,
        height: u32,
    ) -> bool {
        let mut pos;
        for i in 0..width {
            pos = lower_corner
                .offset_dir(BlockDirection::Up.to_offset(), height as i32)
                .offset_dir(dir.to_offset(), i as i32);
            if &Self::FRAME_BLOCK != world.get_block(&pos) {
                return false;
            }
        }
        true
    }

    fn valid_state_inside_portal(block: &Block, state: &BlockState, axis: HorizontalAxis) -> bool {
        if block == &Block::NETHER_PORTAL {
            let props = NetherPortalLikeProperties::from_state_id(state.id);
            props.axis == axis
        } else {
            state.is_air() || block.has_tag(&tag::Block::MINECRAFT_FIRE)
        }
    }

    pub(super) async fn resolve_exit(
        world: &Arc<World>,
        target: BlockPos,
        source_axis: HorizontalAxis,
        chunks: &mut super::PortalChunks,
    ) -> Option<PortalSearchResult> {
        // An unreadable candidate must not be mistaken for an empty search.
        let positions = Self::load_candidates(world, target, chunks).await?;
        let (corner, axis, width, build) = if let Some(exit) =
            Self::nearest_portal(world, target, positions)
        {
            (exit.lower_corner, exit.axis, exit.width, None)
        } else {
            chunks
                .load_area(world, target.add(-16, 0, -16), target.add(16, 0, 16))
                .await?;
            let (corner, axis, fallback) = Self::find_safe_location(world, target, source_axis)?;
            (corner, axis, Self::MIN_WIDTH, Some(fallback))
        };

        // The selected frame and the space on both sides can cross the
        // boundary of the initial search area, especially at negative X/Z.
        let width = i32::try_from(width).ok()?;
        let far = match axis {
            HorizontalAxis::X => corner.add(width, 0, 1),
            HorizontalAxis::Z => corner.add(1, 0, width),
        };
        chunks.load_area(world, corner.add(-1, 0, -1), far).await?;
        if let Some(fallback) = build {
            Self::build_portal_frame(world, corner, axis, fallback);
        }

        // A rejected write or a stale POI must never teleport into solid terrain.
        let portal = Self::get_on_axis(world, &corner, axis)?;
        portal.was_already_valid().then_some(PortalSearchResult {
            lower_corner: portal.lower_conor,
            axis,
            width: portal.width,
            height: portal.height,
        })
    }

    pub async fn search_for_portal(
        world: &Arc<World>,
        target_pos: BlockPos,
    ) -> Option<PortalSearchResult> {
        let mut chunks = super::PortalChunks::default();
        let positions = Self::load_candidates(world, target_pos, &mut chunks).await?;
        Self::nearest_portal(world, target_pos, positions)
    }

    async fn load_candidates(
        world: &Arc<World>,
        target_pos: BlockPos,
        chunks: &mut super::PortalChunks,
    ) -> Option<Vec<BlockPos>> {
        tracing::debug!(
            "Searching for portal in {:?} around {:?}",
            world.dimension.minecraft_name,
            target_pos
        );

        let search_radius = if world.dimension.has_ceiling {
            SEARCH_RADIUS_NETHER
        } else {
            SEARCH_RADIUS_OVERWORLD
        };

        let portal_positions = {
            let mut poi_storage = world
                .portal_poi
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            poi_storage.get_in_square(target_pos, search_radius, Some(poi::POI_TYPE_NETHER_PORTAL))
        };

        let mut candidate_chunks: Vec<Vector2<i32>> = Vec::new();
        for pos in &portal_positions {
            let chunk = Vector2::new(pos.0.x >> 4, pos.0.z >> 4);
            if !candidate_chunks.contains(&chunk) {
                candidate_chunks.push(chunk);
            }
        }
        for chunk in &candidate_chunks {
            for dx in -1..=1 {
                for dz in -1..=1 {
                    chunks
                        .load(world, Vector2::new(chunk.x + dx, chunk.y + dz))
                        .await?;
                }
            }
        }

        Some(portal_positions)
    }

    fn nearest_portal(
        world: &World,
        target_pos: BlockPos,
        portal_positions: Vec<BlockPos>,
    ) -> Option<PortalSearchResult> {
        let min_y = world.min_y;
        let max_y = min_y + world.dimension.height - 1;
        let worldborder = world
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut best: Option<(PortalSearchResult, f64, i32)> = None;

        for pos in portal_positions {
            if pos.0.y < min_y || pos.0.y > max_y {
                continue;
            }

            if !worldborder.contains_block(pos.0.x, pos.0.z) {
                continue;
            }

            let (block, state) = world.get_block_and_state(&pos);
            if block != &Block::NETHER_PORTAL {
                continue;
            }
            let props = NetherPortalLikeProperties::from_state_id(state.id);
            let axis = props.axis;

            if let Some(portal) = Self::get_on_axis(world, &pos, axis)
                && portal.was_already_valid()
            {
                // Use POI position for distance calculation (matches vanilla behavior)
                let dist = f64::from(target_pos.0.squared_distance_to(pos.0.x, pos.0.y, pos.0.z));
                let y = portal.lower_conor.0.y;

                let is_better = match &best {
                    None => true,
                    Some((_, best_dist, best_y)) => {
                        dist < *best_dist
                            || ((dist - *best_dist).abs() < f64::EPSILON && y < *best_y)
                    }
                };

                if is_better {
                    best = Some((
                        PortalSearchResult {
                            lower_corner: portal.lower_conor,
                            axis: portal.axis,
                            width: portal.width,
                            height: portal.height,
                        },
                        dist,
                        y,
                    ));
                }
            }
        }

        best.map(|(result, _, _)| result)
    }

    #[allow(clippy::too_many_lines)]
    pub fn find_safe_location(
        world: &Arc<World>,
        target_pos: BlockPos,
        axis: HorizontalAxis,
    ) -> Option<(BlockPos, HorizontalAxis, bool)> {
        tracing::debug!(
            "Finding safe location for portal in {:?} around {:?}",
            world.dimension.minecraft_name,
            target_pos
        );
        let min_y = world.min_y;
        let max_y = min_y + world.dimension.height - 1;
        // Snapshot border bounds and release the worldborder lock before scanning columns.
        let border = BorderBounds::from_world(world);

        let top_y_limit = if world.dimension.has_ceiling {
            (min_y + world.dimension.logical_height - 1).min(max_y)
        } else {
            max_y
        };

        let direction = if axis == HorizontalAxis::X {
            BlockDirection::East
        } else {
            BlockDirection::South // Fixed: positive Z direction
        };
        let dir_offset = direction.to_offset();

        let mut ideal_pos: Option<(BlockPos, HorizontalAxis, i64)> = None;
        let mut acceptable_pos: Option<(BlockPos, HorizontalAxis, i64)> = None;
        let mut candidate_floors: Vec<i32> = Vec::with_capacity(8);

        for &(offset_x, offset_z, horiz_dist_sq) in PORTAL_SEARCH_OFFSETS.iter() {
            if let Some((_, _, best_ideal_sq)) = ideal_pos
                && horiz_dist_sq >= best_ideal_sq
            {
                // All remaining columns have horizontal squared distance >= best_ideal_sq,
                // so no remaining 3D position can beat the current ideal portal.
                break;
            }

            let check_x = target_pos.0.x + offset_x;
            let check_z = target_pos.0.z + offset_z;

            if !border.contains_block(check_x, check_z) {
                continue;
            }

            if !border.contains_block(check_x + dir_offset.x, check_z + dir_offset.z) {
                continue;
            }

            let (y_cap, y_floor_bound) = if let Some((_, _, best_ideal_sq)) = ideal_pos {
                let max_dy_sq = best_ideal_sq - horiz_dist_sq - 1;
                let max_dy = (max_dy_sq as f64).sqrt().floor() as i32;
                (
                    top_y_limit.min(target_pos.0.y.saturating_add(max_dy).saturating_add(3)),
                    min_y.max(target_pos.0.y.saturating_sub(max_dy)),
                )
            } else {
                (top_y_limit, min_y)
            };

            candidate_floors.clear();
            let chunk_pos = Vector2::new(check_x >> 4, check_z >> 4);
            let rel_x = (check_x & 15) as usize;
            let rel_z = (check_z & 15) as usize;

            world.with_cached_chunk(&chunk_pos, |chunk| {
                let heightmap_y = chunk
                    .heightmap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(ChunkHeightmapType::MotionBlocking, check_x, check_z, min_y);
                let mut y = heightmap_y.min(y_cap);
                let air_id = Block::AIR.default_state.id;

                while y >= y_floor_bound {
                    let state_id = chunk
                        .section
                        .get_block_absolute_y(rel_x, y, rel_z)
                        .unwrap_or(air_id);
                    let state = BlockState::from_id(state_id);

                    if Self::is_valid_portal_air(state) {
                        let mut bottom_y = y;
                        let mut hit_below_budget = false;
                        while bottom_y > min_y {
                            let below_id = chunk
                                .section
                                .get_block_absolute_y(rel_x, bottom_y - 1, rel_z)
                                .unwrap_or(air_id);
                            if !Self::is_valid_portal_air(BlockState::from_id(below_id)) {
                                break;
                            }
                            bottom_y -= 1;
                            if bottom_y < y_floor_bound {
                                hit_below_budget = true;
                                break;
                            }
                        }
                        if hit_below_budget {
                            break;
                        }

                        let air_height = y - bottom_y;
                        if air_height >= 3 && bottom_y + 4 <= top_y_limit {
                            candidate_floors.push(bottom_y);
                        }
                        y = bottom_y - 1;
                    } else {
                        y -= 1;
                    }
                }
            });

            for &bottom_y in &candidate_floors {
                let dy = i64::from(bottom_y - target_pos.0.y);
                let dist_sq = horiz_dist_sq + dy * dy;
                if ideal_pos.is_some_and(|(_, _, best)| dist_sq >= best) {
                    continue;
                }

                let floor_pos = BlockPos(Vector3::new(check_x, bottom_y, check_z));

                for check_axis in [HorizontalAxis::X, HorizontalAxis::Z] {
                    if Self::is_valid_portal_pos(world, floor_pos, check_axis, 0) {
                        let is_ideal = Self::is_valid_portal_pos(world, floor_pos, check_axis, -1)
                            && Self::is_valid_portal_pos(world, floor_pos, check_axis, 1);

                        if is_ideal {
                            if ideal_pos.as_ref().is_none_or(|p| dist_sq < p.2) {
                                ideal_pos = Some((floor_pos, check_axis, dist_sq));
                            }
                        } else if ideal_pos.is_none()
                            && acceptable_pos.as_ref().is_none_or(|p| dist_sq < p.2)
                        {
                            acceptable_pos = Some((floor_pos, check_axis, dist_sq));
                        }
                    }
                }
            }
        }

        if let Some((pos, result_axis, _)) = ideal_pos {
            return Some((pos, result_axis, false));
        }
        if let Some((pos, result_axis, _)) = acceptable_pos {
            return Some((pos, result_axis, false));
        }

        // Vanilla: clamp between max(bottomY, 70) and topYLimit - 9
        let fallback_y = target_pos.0.y.clamp(min_y.max(70), top_y_limit - 9);
        let fallback_pos = BlockPos(Vector3::new(
            target_pos.0.x - dir_offset.x,
            fallback_y,
            target_pos.0.z - dir_offset.z,
        ));
        let clamped_pos = border.clamp_block(fallback_pos.0.x, fallback_pos.0.z);
        Some((
            BlockPos(Vector3::new(clamped_pos.0, fallback_y, clamped_pos.1)),
            axis,
            true,
        ))
    }

    const fn is_valid_portal_air(state: &BlockState) -> bool {
        state.replaceable() && !state.is_liquid()
    }

    fn is_valid_portal_pos(
        world: &Arc<World>,
        floor_pos: BlockPos,
        axis: HorizontalAxis,
        perpendicular_offset: i32,
    ) -> bool {
        let direction = if axis == HorizontalAxis::X {
            BlockDirection::East
        } else {
            BlockDirection::South // Fixed: positive Z direction
        };
        let perpendicular = if axis == HorizontalAxis::X {
            BlockDirection::South // Fixed: East.rotateYClockwise()
        } else {
            BlockDirection::West // Fixed: South.rotateYClockwise()
        };

        for portal_dir in -1..3 {
            let floor_block_pos = floor_pos
                .offset_dir(direction.to_offset(), portal_dir)
                .offset_dir(perpendicular.to_offset(), perpendicular_offset)
                .offset_dir(BlockDirection::Up.to_offset(), -1);
            if !world.get_block_state(&floor_block_pos).is_solid_block() {
                return false;
            }
        }

        for portal_dir in -1..3 {
            for height in 0..4 {
                let pos = floor_pos
                    .offset_dir(direction.to_offset(), portal_dir)
                    .offset_dir(perpendicular.to_offset(), perpendicular_offset)
                    .offset_dir(BlockDirection::Up.to_offset(), height);

                if !Self::is_valid_portal_air(world.get_block_state(&pos)) {
                    return false;
                }
            }
        }

        true
    }

    pub fn build_portal_frame(
        world: &Arc<World>,
        lower_corner: BlockPos,
        axis: HorizontalAxis,
        is_fallback: bool,
    ) {
        let direction = if axis == HorizontalAxis::X {
            BlockDirection::East
        } else {
            BlockDirection::South // Fixed: positive Z direction
        };
        let perpendicular = if axis == HorizontalAxis::X {
            BlockDirection::South // Fixed: East.rotateYClockwise()
        } else {
            BlockDirection::West // Fixed: South.rotateYClockwise()
        };

        let obsidian_state = Block::OBSIDIAN.default_state.id;
        let air_state = Block::AIR.default_state.id;

        if is_fallback {
            // Clear area around the portal matching vanilla exactly:
            // perpendicular: -1, 0, 1 (3 blocks)
            // portal_dir: 0, 1 (2 blocks - portal interior only)
            // height: -1, 0, 1, 2 (4 blocks)
            for perp in -1..2 {
                for portal_dir in 0..2 {
                    for height in -1..3 {
                        let pos = lower_corner
                            .offset_dir(direction.to_offset(), portal_dir)
                            .offset_dir(perpendicular.to_offset(), perp)
                            .offset_dir(BlockDirection::Up.to_offset(), height);

                        let state = if height < 0 {
                            obsidian_state
                        } else {
                            air_state
                        };
                        world.set_block_state(&pos, state, BlockFlags::NOTIFY_ALL);
                    }
                }
            }
        }

        for portal_dir in -1..3 {
            for height in -1..4 {
                if portal_dir == -1 || portal_dir == 2 || height == -1 || height == 3 {
                    let pos = lower_corner
                        .offset_dir(direction.to_offset(), portal_dir)
                        .offset_dir(BlockDirection::Up.to_offset(), height);
                    world.set_block_state(&pos, obsidian_state, BlockFlags::NOTIFY_ALL);
                }
            }
        }

        let mut props = NetherPortalLikeProperties::default(&Block::NETHER_PORTAL);
        props.axis = axis;
        let portal_state = props.to_state_id(&Block::NETHER_PORTAL);

        for x in 0..2 {
            for y in 0..3 {
                let pos = lower_corner
                    .offset_dir(direction.to_offset(), x)
                    .offset_dir(BlockDirection::Up.to_offset(), y);
                world.set_block_state(
                    &pos,
                    portal_state,
                    BlockFlags::NOTIFY_LISTENERS | BlockFlags::UPDATE_KNOWN_SHAPE,
                );
                world
                    .portal_poi
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .add_portal(pos);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::border::Worldborder;
    use pumpkin_util::math::boundingbox::EntityDimensions;
    use rustc_hash::FxHashSet;

    #[tokio::test]
    async fn portal_exit_holds_both_sides_of_the_chunk_boundary()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::ai::test_support::world_in_dimension;
        use crate::world::portal::PortalChunks;
        use pumpkin_data::dimension::Dimension;
        use pumpkin_world::{chunk::ChunkData, chunk_system::ChunkLoading};

        let folder = tempfile::tempdir()?;
        let world = world_in_dimension(&folder, Dimension::THE_NETHER);
        for x in -2..=1 {
            for z in -1..=1 {
                world
                    .level
                    .loaded_chunks
                    .insert(Vector2::new(x, z), ChunkData::empty_sync(x, z));
            }
        }

        // The fallback frame straddles x = 0, with its landing pad crossing z = 0.
        let target = BlockPos::new(0, 72, 0);
        let mut chunks = PortalChunks::default();
        let exit = NetherPortal::resolve_exit(&world, target, HorizontalAxis::X, &mut chunks)
            .await
            .ok_or("missing fallback exit")?;
        assert_eq!(exit.lower_corner, target.add(-1, 0, 0));
        for x in -1..=0 {
            for y in 0..3 {
                assert_eq!(world.get_block(&target.add(x, y, 0)), &Block::NETHER_PORTAL);
            }
        }

        let tickets = || {
            world
                .level
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ticket
                .clone()
        };
        let held = tickets();
        assert_eq!(held.len(), 4);
        for x in -1..=0 {
            for z in -1..=0 {
                assert_eq!(held[&Vector2::new(x, z)], [ChunkLoading::FULL_CHUNK_LEVEL]);
            }
        }

        // The entity can disappear between the lookup and the destination handoff.
        // Draining the queue must release these tickets and leave other owners alone.
        world.queue_portal_teleport(
            i32::MAX,
            crate::plugin::player::player_teleport::TeleportCause::NetherPortal,
            crate::world::portal::TeleportTransition::absolute(
                world.clone(),
                exit.get_teleport_position(),
                None,
                None,
            ),
            chunks,
        );
        assert_eq!(tickets(), held);
        let other = world.chunk_load_ticket(target.chunk_position(), false);
        world.drain_pending_portal_teleports();
        let remaining = tickets();
        assert_eq!(remaining.len(), 1);
        assert_eq!(
            remaining[&target.chunk_position()],
            [ChunkLoading::FULL_CHUNK_LEVEL]
        );
        drop(other);
        assert!(tickets().is_empty());

        // Approaching from a Z-axis portal must find the existing X-axis exit.
        let mut second = PortalChunks::default();
        let existing = NetherPortal::resolve_exit(&world, target, HorizontalAxis::Z, &mut second)
            .await
            .ok_or("missing existing exit")?;
        assert_eq!(existing.lower_corner, exit.lower_corner);
        assert_eq!(existing.axis, HorizontalAxis::X);
        assert_eq!(tickets(), held);
        drop(second);
        assert!(tickets().is_empty());
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn portal_exit_checks_the_travelers_box_against_both_faces()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::ai::test_support::world_in_dimension;
        use pumpkin_data::dimension::Dimension;
        use pumpkin_world::chunk::ChunkData;

        let folder = tempfile::tempdir()?;
        let world = world_in_dimension(&folder, Dimension::THE_NETHER);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let corner = BlockPos::new(7, 72, 7);
        NetherPortal::build_portal_frame(&world, corner, HorizontalAxis::X, true);
        let wall = |z, block: &Block| {
            for x in 0..2 {
                for y in 0..3 {
                    world.set_block_state(
                        &corner.add(x, y, z),
                        block.default_state.id,
                        BlockFlags::NOTIFY_ALL,
                    );
                }
            }
        };
        wall(-1, &Block::STONE);
        wall(1, &Block::STONE);
        let frame = NetherPortal::get_on_axis(&world, &corner, HorizontalAxis::X)
            .ok_or("missing portal")?;
        assert!(frame.was_already_valid());
        let exit = PortalSearchResult {
            lower_corner: corner,
            axis: HorizontalAxis::X,
            width: frame.width(),
            height: frame.height(),
        };
        let center = exit.get_teleport_position();
        // Touching the roof or walls exactly is not an intersection.
        let tight = EntityDimensions::new(1.0, 3.0, 1.6);
        assert_eq!(
            exit.try_find_open_position(&world, center, &tight),
            Some(center)
        );
        let offset = center.add_raw(0.0, 0.0, 0.25);
        assert_eq!(
            exit.try_find_open_position(&world, offset, &tight),
            Some(center)
        );
        let boat = EntityDimensions::new(1.375, 0.5625, 0.5);
        assert_eq!(exit.try_find_open_position(&world, center, &boat), None);
        wall(1, &Block::AIR);
        assert_eq!(
            exit.try_find_open_position(&world, center, &boat),
            Some(center.add_raw(0.0, 0.0, 0.5)),
        );
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn portal_teleport_position_x_axis() {
        let portal = PortalSearchResult {
            lower_corner: BlockPos::new(10, 64, 5),
            axis: HorizontalAxis::X,
            width: 2,
            height: 3,
        };
        let pos = portal.get_teleport_position();
        // Width is 2 along X, so center X is 10 + 1.0 = 11.0, Y is 64.0, Z is 5.5
        assert_eq!(pos, Vector3::new(11.0, 64.0, 5.5));
    }

    #[test]
    fn portal_teleport_position_z_axis() {
        let portal = PortalSearchResult {
            lower_corner: BlockPos::new(5, 64, 10),
            axis: HorizontalAxis::Z,
            width: 2,
            height: 3,
        };
        let pos = portal.get_teleport_position();
        // Width is 2 along Z, so center X is 5.5, Y is 64.0, Z is 10 + 1.0 = 11.0
        assert_eq!(pos, Vector3::new(5.5, 64.0, 11.0));
    }

    #[test]
    fn portal_relative_exit_position() {
        let src_portal = PortalSearchResult {
            lower_corner: BlockPos::new(100, 64, 200),
            axis: HorizontalAxis::X,
            width: 2,
            height: 3,
        };
        let dest_portal = PortalSearchResult {
            lower_corner: BlockPos::new(12, 70, 25),
            axis: HorizontalAxis::X,
            width: 2,
            height: 3,
        };
        let dimensions = EntityDimensions {
            width: 0.6,
            height: 1.8,
            eye_height: 1.62,
        };

        // Player is at the center of the source portal
        let player_pos = src_portal.get_teleport_position();
        let rel_pos = src_portal.entity_pos_in_portal(player_pos, &dimensions);
        let exit_pos = dest_portal.calculate_exit_position(rel_pos, &dimensions);

        // Should exit near the center of the destination portal
        assert!((exit_pos.x - 13.0).abs() < 0.01);
        assert!((exit_pos.y - 70.0).abs() < 0.01);
        assert!((exit_pos.z - 25.5).abs() < 0.01);
    }

    #[test]
    fn portal_cross_axis_x_to_z() {
        let src_portal = PortalSearchResult {
            lower_corner: BlockPos::new(100, 64, 200),
            axis: HorizontalAxis::X,
            width: 2,
            height: 3,
        };
        let dest_portal = PortalSearchResult {
            lower_corner: BlockPos::new(12, 70, 25),
            axis: HorizontalAxis::Z,
            width: 2,
            height: 3,
        };
        let dimensions = EntityDimensions {
            width: 0.6,
            height: 1.8,
            eye_height: 1.62,
        };

        // Player is at the center of the source X portal
        let player_pos = src_portal.get_teleport_position();
        let rel_pos = src_portal.entity_pos_in_portal(player_pos, &dimensions);
        let exit_pos = dest_portal.calculate_exit_position(rel_pos, &dimensions);

        // In Z portal: X is perpendicular (12 + 0.5 = 12.5), Z is along portal (25 + 1.0 = 26.0)
        assert!((exit_pos.x - 12.5).abs() < 0.01);
        assert!((exit_pos.y - 70.0).abs() < 0.01);
        assert!((exit_pos.z - 26.0).abs() < 0.01);
    }

    #[test]
    fn portal_yaw_rotation() {
        let x_portal = PortalSearchResult {
            lower_corner: BlockPos::new(0, 64, 0),
            axis: HorizontalAxis::X,
            width: 2,
            height: 3,
        };
        let z_portal = PortalSearchResult {
            lower_corner: BlockPos::new(0, 64, 0),
            axis: HorizontalAxis::Z,
            width: 2,
            height: 3,
        };

        // Same axis -> no rotation
        assert_eq!(x_portal.teleport_yaw_turn(HorizontalAxis::X), 0.0);
        assert_eq!(z_portal.teleport_yaw_turn(HorizontalAxis::Z), 0.0);

        // Cross axis -> vanilla turns by +90 either way
        assert_eq!(z_portal.teleport_yaw_turn(HorizontalAxis::X), 90.0);
        assert_eq!(x_portal.teleport_yaw_turn(HorizontalAxis::Z), 90.0);
    }

    #[test]
    fn portal_search_offsets_cover_square_in_ascending_horizontal_distance() {
        assert_eq!(PORTAL_SEARCH_OFFSETS.len(), 65 * 65);
        assert_eq!(PORTAL_SEARCH_OFFSETS[0], (0, 0, 0));

        let mut seen = FxHashSet::default();
        let mut prev_dist_sq = 0i64;
        for &(dx, dz, dist_sq) in PORTAL_SEARCH_OFFSETS.iter() {
            assert!((-32..=32).contains(&dx));
            assert!((-32..=32).contains(&dz));
            assert_eq!(
                dist_sq,
                i64::from(dx) * i64::from(dx) + i64::from(dz) * i64::from(dz)
            );
            assert!(dist_sq >= prev_dist_sq);
            prev_dist_sq = dist_sq;
            assert!(seen.insert((dx, dz)));
        }
        assert_eq!(seen.len(), 65 * 65);
    }

    #[test]
    fn border_bounds_snapshot_matches_worldborder_methods() {
        let border = Worldborder::new(12.5, -7.25, 40.0, 0, 5, 15);
        let bounds = BorderBounds {
            center_x: border.center_x,
            center_z: border.center_z,
            half_diameter: border.new_diameter / 2.0,
        };
        for x in -30..=50 {
            for z in -40..=30 {
                assert_eq!(
                    bounds.contains_block(x, z),
                    border.contains_block(x, z),
                    "contains_block mismatch at ({x}, {z})"
                );
                assert_eq!(
                    bounds.clamp_block(x, z),
                    border.clamp_block(x, z),
                    "clamp_block mismatch at ({x}, {z})"
                );
            }
        }
    }
}
