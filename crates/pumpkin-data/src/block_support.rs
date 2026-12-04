//! Java block support geometry is distinct from collision and selection geometry.
use crate::{BlockDirection, BlockState, BlockStateId};
use pumpkin_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};

#[rustfmt::skip]
#[path = "generated/block_support_shapes.rs"]
mod extracted;

const _: () = assert!(extracted::STATES.len() == BlockStateId::COUNT as usize);
const EPSILON: f64 = 1.0e-7;

fn record(id: BlockStateId) -> (u16, u8, bool) {
    extracted::RECORDS[usize::from(extracted::STATES[id.as_u16() as usize])]
}

/// The support shape of the exact physical state, in block-local coordinates.
#[must_use]
pub fn support_shape(state: &BlockState, pos: &BlockPos) -> Vec<BoundingBox> {
    let mut template = state.id;
    #[cfg(feature = "item")]
    if !state.id.is_vanilla()
        && let Some(entry) = crate::content::state(state.id.as_u32())
    {
        if entry.outline_shape.is_some() || !entry.shape.is_empty() {
            // An explicitly registered native collision shape is its support
            // geometry; vanilla templates retain their independent support shape.
            return state.get_block_collision_shapes_at(pos).collect();
        }
        template = entry.physical_state;
    }
    let (shape, _, offset) = record(template);
    let delta = if offset {
        template.to_block().shape_offset_delta(pos)
    } else {
        Vector3::new(0.0, 0.0, 0.0)
    };
    extracted::SHAPES[usize::from(shape)]
        .iter()
        .map(|&[x0, y0, z0, x1, y1, z1]| {
            BoundingBox::new(Vector3::new(x0, y0, z0), Vector3::new(x1, y1, z1)).shift(delta)
        })
        .collect()
}

/// Vanilla VoxelShape.getFaceShape: take the slice just inside the chosen
/// boundary and extrude it along the normal axis across the unit block.
#[must_use]
pub fn face_shape(boxes: &[BoundingBox], face: BlockDirection) -> Vec<BoundingBox> {
    let (axis, positive) = face_axis(face);
    let sample = if positive { 1.0 - EPSILON } else { EPSILON };
    boxes
        .iter()
        .filter_map(|shape| {
            let mut min = [shape.min.x, shape.min.y, shape.min.z];
            let mut max = [shape.max.x, shape.max.y, shape.max.z];
            if min[axis] > sample || max[axis] <= sample {
                return None;
            }
            min[axis] = 0.0;
            max[axis] = 1.0;
            Some(BoundingBox::new(
                Vector3::new(min[0], min[1], min[2]),
                Vector3::new(max[0], max[1], max[2]),
            ))
        })
        .collect()
}

const fn face_axis(face: BlockDirection) -> (usize, bool) {
    match face {
        BlockDirection::Down => (1, false),
        BlockDirection::Up => (1, true),
        BlockDirection::North => (2, false),
        BlockDirection::South => (2, true),
        BlockDirection::West => (0, false),
        BlockDirection::East => (0, true),
    }
}

/// SupportType.CENTER tests the union, not just an individual box.
#[must_use]
pub fn face_covers_center(boxes: &[BoundingBox], face: BlockDirection) -> bool {
    let (axis, _) = face_axis(face);
    let [a, b] = match axis {
        0 => [1, 2],
        1 => [0, 2],
        _ => [0, 1],
    };
    // Java Block.column(2, 0, 10), projected onto the two tangential axes.
    let target_min = [7.0 / 16.0, 0.0, 7.0 / 16.0];
    let target_max = [9.0 / 16.0, 10.0 / 16.0, 9.0 / 16.0];
    let rects: Vec<_> = boxes
        .iter()
        .map(|s| {
            let lo = [s.min.x, s.min.y, s.min.z];
            let hi = [s.max.x, s.max.y, s.max.z];
            [lo[a], lo[b], hi[a], hi[b]]
        })
        .collect();
    let mut xs = vec![target_min[a], target_max[a]];
    let mut ys = vec![target_min[b], target_max[b]];
    for &[x0, y0, x1, y1] in &rects {
        xs.extend([x0, x1].map(|x| x.clamp(target_min[a], target_max[a])));
        ys.extend([y0, y1].map(|y| y.clamp(target_min[b], target_max[b])));
    }
    xs.sort_by(f64::total_cmp);
    ys.sort_by(f64::total_cmp);
    xs.windows(2).all(|x| {
        x[1] - x[0] <= EPSILON
            || ys.windows(2).all(|y| {
                y[1] - y[0] <= EPSILON
                    || rects.iter().any(|&[x0, y0, x1, y1]| {
                        x0 <= x[0] + EPSILON
                            && x1 >= x[1] - EPSILON
                            && y0 <= y[0] + EPSILON
                            && y1 >= y[1] - EPSILON
                    })
            })
    })
}

/// Exact static CENTER predicate, using geometry for coordinate-dependent and
/// explicitly shaped registered blocks. Existing FULL/vertical overrides stay valid.
#[must_use]
pub fn center_support(state: &BlockState, pos: &BlockPos, face: BlockDirection) -> bool {
    let mut template = state.id;
    #[cfg(feature = "item")]
    if !state.id.is_vanilla()
        && let Some(entry) = crate::content::state(state.id.as_u32())
    {
        if entry.face_support.is_some()
            && (state.is_side_solid(face)
                || matches!(face, BlockDirection::Down | BlockDirection::Up))
        {
            return state.is_center_solid(face);
        }
        if entry.outline_shape.is_some() || !entry.shape.is_empty() {
            return face_covers_center(&face_shape(&support_shape(state, pos), face), face);
        }
        template = entry.physical_state;
    }
    let (_, mask, offset) = record(template);
    if offset {
        return face_covers_center(&face_shape(&support_shape(state, pos), face), face);
    }
    mask & (1 << face.to_index()) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vanilla_center_geometry_matches_extracted_predicate() {
        let pos = BlockPos::new(0, 0, 0);
        for raw in 0..BlockStateId::COUNT {
            let id = BlockStateId::new(raw).unwrap();
            let state = id.to_state();
            let shape = support_shape(state, &pos);
            let (_, mask, _) = record(id);
            for face in BlockDirection::all() {
                assert_eq!(
                    face_covers_center(&face_shape(&shape, face), face),
                    mask & (1 << face.to_index()) != 0,
                    "state {raw}, {face:?}"
                );
            }
        }
    }
}
