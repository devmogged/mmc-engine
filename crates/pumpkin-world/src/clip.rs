use pumpkin_data::block_properties::{FacingHopper, HopperLikeProperties};
use pumpkin_data::fluid::Fluid;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Block, BlockDirection, BlockId, BlockState};
use pumpkin_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};

use crate::world::BlockAccessor;

/// Block shape selection mode for [`ClipContext`], matching vanilla `ClipContext.Block`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipBlock {
    /// Tests physical collision shapes (`BlockState::collision_shapes`).
    Collider,
    /// Tests outline selection shapes (`BlockState::outline_shapes`).
    Outline,
    /// Tests visual occlusion shapes (`BlockState::visual_shapes`) for line-of-sight.
    Visual,
    /// Tests full block shape for blocks in `#minecraft:fall_damage_resetting`.
    FallDamageResetting,
}

/// Fluid selection mode for [`ClipContext`], matching vanilla `ClipContext.Fluid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipFluid {
    /// Ignores all fluids.
    None,
    /// Hits source fluid blocks and waterlogged blocks.
    SourceOnly,
    /// Hits any non-empty fluid.
    Any,
    /// Hits water (source or flowing) and waterlogged blocks.
    Water,
}

/// Context for raycasting / line segment clipping against the world, matching vanilla `ClipContext`.
#[derive(Clone, Debug)]
pub struct ClipContext {
    pub from: Vector3<f64>,
    pub to: Vector3<f64>,
    pub block: ClipBlock,
    pub fluid: ClipFluid,
}

impl ClipContext {
    #[must_use]
    pub const fn new(
        from: Vector3<f64>,
        to: Vector3<f64>,
        block: ClipBlock,
        fluid: ClipFluid,
    ) -> Self {
        Self {
            from,
            to,
            block,
            fluid,
        }
    }
}

/// Result of clipping a ray against blocks and fluids in the world, matching vanilla `BlockHitResult`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlockHitResult {
    /// The exact world coordinate of the hit, or the end position if the ray missed.
    pub location: Vector3<f64>,
    /// The block face that was hit, or the nearest face to the incoming ray if missed.
    pub direction: BlockDirection,
    /// The coordinates of the block that was hit, or the block containing the end position if missed.
    pub block_pos: BlockPos,
    /// True if no block or fluid was hit along the ray.
    pub is_miss: bool,
    /// True if the ray began inside the shape.
    pub is_inside: bool,
}

impl BlockHitResult {
    #[must_use]
    pub const fn hit(
        location: Vector3<f64>,
        direction: BlockDirection,
        block_pos: BlockPos,
        is_inside: bool,
    ) -> Self {
        Self {
            location,
            direction,
            block_pos,
            is_miss: false,
            is_inside,
        }
    }

    #[must_use]
    pub const fn miss(
        location: Vector3<f64>,
        direction: BlockDirection,
        block_pos: BlockPos,
    ) -> Self {
        Self {
            location,
            direction,
            block_pos,
            is_miss: true,
            is_inside: false,
        }
    }

    #[inline]
    #[must_use]
    pub const fn is_miss(&self) -> bool {
        self.is_miss
    }

    #[inline]
    #[must_use]
    pub const fn is_hit(&self) -> bool {
        !self.is_miss
    }

    /// Returns the cursor position within the block `[0.0, 1.0]`, matching vanilla.
    #[must_use]
    pub fn cursor_pos(&self) -> Vector3<f32> {
        Vector3::new(
            (self.location.x - f64::from(self.block_pos.0.x)) as f32,
            (self.location.y - f64::from(self.block_pos.0.y)) as f32,
            (self.location.z - f64::from(self.block_pos.0.z)) as f32,
        )
    }

    /// Vanilla `withDirection`: returns a copy of this result with an overridden face direction.
    #[must_use]
    pub const fn with_direction(mut self, direction: BlockDirection) -> Self {
        self.direction = direction;
        self
    }
}

/// Intersects a ray segment from `from` to `to` with an AABB defined by `min` and `max`.
///
/// Returns `Some((t, hit_direction, hit_pos, is_inside))` where `t` is in `[0.0, 1.0]`,
/// or `None` if the ray does not intersect the box.
#[must_use]
pub fn intersects_aabb_with_hit(
    from: Vector3<f64>,
    to: Vector3<f64>,
    min: Vector3<f64>,
    max: Vector3<f64>,
) -> Option<(f64, BlockDirection, Vector3<f64>, bool)> {
    let dir = to.sub(&from);
    let mut tmin: f64 = 0.0;
    let mut tmax: f64 = 1.0;

    let mut hit_axis = None;
    let mut hit_is_min = false;

    let is_inside = from.x >= min.x
        && from.x <= max.x
        && from.y >= min.y
        && from.y <= max.y
        && from.z >= min.z
        && from.z <= max.z;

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

    let direction = if is_inside {
        BlockDirection::get_nearest(-dir.x, -dir.y, -dir.z)
    } else {
        match (hit_axis, hit_is_min) {
            (Some("x"), true) => BlockDirection::West,
            (Some("x"), false) => BlockDirection::East,
            (Some("y"), true) => BlockDirection::Down,
            (Some("y"), false) => BlockDirection::Up,
            (Some("z"), true) => BlockDirection::North,
            (Some("z"), false) => BlockDirection::South,
            _ => BlockDirection::get_nearest(-dir.x, -dir.y, -dir.z),
        }
    };

    let t_hit = tmin.max(0.0);
    let hit_pos = from + dir * t_hit;
    Some((t_hit, direction, hit_pos, is_inside))
}

fn clip_block_shapes(
    shapes: impl Iterator<Item = BoundingBox>,
    _state: &BlockState,
    block_pos: &BlockPos,
    from: Vector3<f64>,
    to: Vector3<f64>,
) -> Option<(f64, BlockDirection, Vector3<f64>, bool)> {
    let mut closest_hit: Option<(f64, BlockDirection, Vector3<f64>, bool)> = None;

    for shape in shapes {
        let world_min = shape.min.add(&block_pos.0.to_f64());
        let world_max = shape.max.add(&block_pos.0.to_f64());

        if let Some((t, dir, hit_pos, is_inside)) =
            intersects_aabb_with_hit(from, to, world_min, world_max)
            && closest_hit
                .as_ref()
                .is_none_or(|(closest_t, _, _, _)| t < *closest_t)
        {
            closest_hit = Some((t, dir, hit_pos, is_inside));
        }
    }

    closest_hit
}

fn clip_fluid(
    state: &BlockState,
    block_pos: &BlockPos,
    from: Vector3<f64>,
    to: Vector3<f64>,
    fluid_mode: ClipFluid,
) -> Option<(f64, BlockDirection, Vector3<f64>, bool)> {
    let should_clip = match fluid_mode {
        ClipFluid::None => false,
        ClipFluid::SourceOnly => {
            state.is_waterlogged()
                || Fluid::from_state_id(state.id).is_some_and(|fluid| fluid.is_source(state.id))
        }
        ClipFluid::Any => {
            state.is_waterlogged()
                || Fluid::from_state_id(state.id).is_some_and(|f| f != &Fluid::EMPTY)
        }
        ClipFluid::Water => {
            state.is_waterlogged()
                || Fluid::from_state_id(state.id).is_some_and(|f| f.matches_type(&Fluid::WATER))
        }
    };

    if !should_clip {
        return None;
    }

    let world_min = block_pos.0.to_f64();
    let world_max = world_min.add_raw(1.0, 1.0, 1.0);
    intersects_aabb_with_hit(from, to, world_min, world_max)
}

fn check_block(
    accessor: &(impl BlockAccessor + ?Sized),
    block_pos: &BlockPos,
    from: Vector3<f64>,
    to: Vector3<f64>,
    context: &ClipContext,
) -> Option<BlockHitResult> {
    let state = accessor.get_block_state(block_pos);

    let block_hit = match context.block {
        ClipBlock::Collider | ClipBlock::Visual => clip_block_shapes(
            state.get_block_collision_shapes_at(block_pos),
            state,
            block_pos,
            from,
            to,
        ),
        ClipBlock::Outline => clip_block_shapes(
            state.get_block_outline_shapes_at(block_pos),
            state,
            block_pos,
            from,
            to,
        ),
        ClipBlock::FallDamageResetting => {
            if Block::from_state_id(state.id)
                .has_tag(&pumpkin_data::tag::Block::MINECRAFT_FALL_DAMAGE_RESETTING)
            {
                let world_min = block_pos.0.to_f64();
                let world_max = world_min.add_raw(1.0, 1.0, 1.0);
                intersects_aabb_with_hit(from, to, world_min, world_max)
            } else {
                None
            }
        }
    };

    let fluid_hit = clip_fluid(state, block_pos, from, to, context.fluid);

    match (block_hit, fluid_hit) {
        (Some((bt, bdir, bpos, binside)), Some((ft, fdir, fpos, finside))) => {
            if bt <= ft {
                Some(BlockHitResult::hit(bpos, bdir, *block_pos, binside))
            } else {
                Some(BlockHitResult::hit(fpos, fdir, *block_pos, finside))
            }
        }
        (Some((_, bdir, bpos, binside)), None) => {
            Some(BlockHitResult::hit(bpos, bdir, *block_pos, binside))
        }
        (None, Some((_, fdir, fpos, finside))) => {
            Some(BlockHitResult::hit(fpos, fdir, *block_pos, finside))
        }
        (None, None) => None,
    }
}

/// Traces a ray segment through the block grid from `context.from` to `context.to`,
/// testing voxel shapes and fluid shapes according to `context`.
/// Matches vanilla `BlockGetter.clip(ClipContext)`.
pub fn clip(accessor: &(impl BlockAccessor + ?Sized), context: &ClipContext) -> BlockHitResult {
    let from = context.from;
    let to = context.to;
    traverse_blocks(from, to, |block| {
        check_block(accessor, block, from, to, context)
    })
    .unwrap_or_else(|| {
        let miss_vec = from.sub(&to);
        let miss_dir = if from == to {
            BlockDirection::Up
        } else {
            BlockDirection::get_nearest(miss_vec.x, miss_vec.y, miss_vec.z)
        };
        BlockHitResult::miss(to, miss_dir, BlockPos::floored_v(to))
    })
}

/// Tests collision shapes only, ignoring fluids. An entry face at the endpoint
/// does not obstruct the segment (for example, the floor under a mob's feet).
#[must_use]
pub fn is_unobstructed(
    accessor: &(impl BlockAccessor + ?Sized),
    from: Vector3<f64>,
    to: Vector3<f64>,
) -> bool {
    traverse_blocks(from, to, |pos| {
        let state = accessor.get_block_state(pos);
        clip_selection(state.get_block_collision_shapes_at(pos), pos, from, to)
    })
    .is_none()
}

/// Vanilla VoxelShape.clip: probe slightly into the ray for an inside hit,
/// otherwise intersect only entry faces strictly before the endpoint.
fn clip_selection(
    shapes: impl Iterator<Item = BoundingBox>,
    pos: &BlockPos,
    from: Vector3<f64>,
    to: Vector3<f64>,
) -> Option<BlockHitResult> {
    let delta = to - from;
    if delta.length_squared() < 1.0e-7 {
        return None;
    }
    let origin = pos.0.to_f64();
    let probe = from + delta * 0.001;
    let start = [from.x, from.y, from.z];
    let step = [delta.x, delta.y, delta.z];
    let mut nearest = 1.0;
    let mut face = None;
    for shape in shapes {
        if shape.contains(probe - origin) {
            return Some(BlockHitResult::hit(
                probe,
                BlockDirection::get_nearest(delta.x, delta.y, delta.z).opposite(),
                *pos,
                true,
            ));
        }
        let min = shape.min + origin;
        let max = shape.max + origin;
        let min = [min.x, min.y, min.z];
        let max = [max.x, max.y, max.z];
        for axis in 0..3 {
            let (plane, direction) = match (axis, step[axis]) {
                (0, d) if d > 1.0e-7 => (min[0], BlockDirection::West),
                (0, d) if d < -1.0e-7 => (max[0], BlockDirection::East),
                (1, d) if d > 1.0e-7 => (min[1], BlockDirection::Down),
                (1, d) if d < -1.0e-7 => (max[1], BlockDirection::Up),
                (2, d) if d > 1.0e-7 => (min[2], BlockDirection::North),
                (2, d) if d < -1.0e-7 => (max[2], BlockDirection::South),
                _ => continue,
            };
            let t = (plane - start[axis]) / step[axis];
            if t <= 0.0 || t >= nearest {
                continue;
            }
            if (0..3).filter(|&i| i != axis).all(|i| {
                let p = start[i] + t * step[i];
                min[i] - 1.0e-7 < p && p < max[i] + 1.0e-7
            }) {
                nearest = t;
                face = Some(direction);
            }
        }
    }
    face.map(|face| BlockHitResult::hit(from + delta * nearest, face, *pos, false))
}

/// Vanilla block interaction shapes. These may override the face of an
/// existing outline hit, but cannot introduce a hit or change its location.
fn interaction_boxes(state: &BlockState) -> [Option<BoundingBox>; 2] {
    let bounds = |min, max| Some(BoundingBox::new_array(min, max));
    match state.id.to_block().id {
        BlockId::COMPOSTER | BlockId::SCAFFOLDING => [bounds([0.0; 3], [1.0; 3]), None],
        BlockId::CAULDRON
        | BlockId::WATER_CAULDRON
        | BlockId::LAVA_CAULDRON
        | BlockId::POWDER_SNOW_CAULDRON => {
            [bounds([0.125, 0.25, 0.125], [0.875, 1.0, 0.875]), None]
        }
        BlockId::HOPPER => {
            let outlet = match HopperLikeProperties::from_state_id(state.id).facing {
                FacingHopper::Down => None,
                FacingHopper::North => bounds([0.375, 0.5, 0.0], [0.625, 0.625, 0.25]),
                FacingHopper::South => bounds([0.375, 0.5, 0.75], [0.625, 0.625, 1.0]),
                FacingHopper::West => bounds([0.0, 0.5, 0.375], [0.25, 0.625, 0.625]),
                FacingHopper::East => bounds([0.75, 0.5, 0.375], [1.0, 0.625, 0.625]),
            };
            [bounds([0.125, 0.6875, 0.125], [0.875, 1.0, 0.875]), outlet]
        }
        _ => [None, None],
    }
}

/// Vanilla BlockGetter.clipWithInteractionOverride using an empty selection context.
#[must_use]
pub fn clip_outline_with_interaction_override(
    state: &BlockState,
    pos: &BlockPos,
    from: Vector3<f64>,
    to: Vector3<f64>,
) -> Option<BlockHitResult> {
    let mut hit = clip_selection(state.get_block_selection_shapes_at(pos), pos, from, to)?;
    if let Some(override_hit) = clip_selection(
        interaction_boxes(state).into_iter().flatten(),
        pos,
        from,
        to,
    ) && (override_hit.location - from).length_squared() < (hit.location - from).length_squared()
    {
        hit.direction = override_hit.direction;
    }
    Some(hit)
}

pub fn traverse_blocks<T>(
    from: Vector3<f64>,
    to: Vector3<f64>,
    mut visit: impl FnMut(&BlockPos) -> Option<T>,
) -> Option<T> {
    // A non-finite end never advances the traversal and would loop forever.
    if from == to
        || ![from.x, from.y, from.z, to.x, to.y, to.z]
            .iter()
            .all(|value| value.is_finite())
    {
        return None;
    }

    let adjust = -1.0e-7f64;
    let d_to = to.lerp(&from, adjust);
    let d_from = from.lerp(&to, adjust);

    let mut block = BlockPos::floored(d_from.x, d_from.y, d_from.z);

    if let Some(hit) = visit(&block) {
        return Some(hit);
    }

    let difference = d_to.sub(&d_from);
    let step = difference.sign();

    let delta = Vector3::new(
        if step.x == 0 {
            f64::MAX
        } else {
            f64::from(step.x) / difference.x
        },
        if step.y == 0 {
            f64::MAX
        } else {
            f64::from(step.y) / difference.y
        },
        if step.z == 0 {
            f64::MAX
        } else {
            f64::from(step.z) / difference.z
        },
    );

    let mut next = Vector3::new(
        delta.x
            * if step.x > 0 {
                1.0 - (d_from.x - d_from.x.floor())
            } else {
                d_from.x - d_from.x.floor()
            },
        delta.y
            * if step.y > 0 {
                1.0 - (d_from.y - d_from.y.floor())
            } else {
                d_from.y - d_from.y.floor()
            },
        delta.z
            * if step.z > 0 {
                1.0 - (d_from.z - d_from.z.floor())
            } else {
                d_from.z - d_from.z.floor()
            },
    );

    while next.x <= 1.0 || next.y <= 1.0 || next.z <= 1.0 {
        if next.x < next.y {
            if next.x < next.z {
                block.0.x += step.x;
                next.x += delta.x;
            } else {
                block.0.z += step.z;
                next.z += delta.z;
            }
        } else if next.y < next.z {
            block.0.y += step.y;
            next.y += delta.y;
        } else {
            block.0.z += step.z;
            next.z += delta.z;
        }

        if let Some(hit) = visit(&block) {
            return Some(hit);
        }
    }

    None
}
