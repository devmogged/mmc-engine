//! Terrain queries for callers with collision boxes independent of an entity.

use pumpkin_data::{BlockStateId, fluid::Fluid};
use pumpkin_util::math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3};

use super::World;

/// Block collision and water intersecting one world-space box.
#[derive(Debug, Default)]
pub struct LoadedVolume {
    pub blocked: bool,
    pub water_volume: f64,
    pub water_surface: Option<f64>,
}

const MAX_SCAN_CELLS: i64 = 32_768;

impl World {
    /// Query native collision shapes and fluid heights without loading chunks.
    /// None means the box is invalid, excessive, or touches unavailable terrain.
    /// The predicate excludes selected blocks from collision only, not water.
    pub fn loaded_volume(
        &self,
        bounds: BoundingBox,
        ignore_collision: impl Fn(BlockStateId) -> bool,
    ) -> Option<LoadedVolume> {
        self.loaded_rotated_volume(bounds, 0.0, ignore_collision)
    }

    /// Like `loaded_volume`, with the box rotated around its vertical center axis.
    pub fn loaded_rotated_volume(
        &self,
        bounds: BoundingBox,
        yaw_degrees: f64,
        ignore_collision: impl Fn(BlockStateId) -> bool,
    ) -> Option<LoadedVolume> {
        let footprint = Footprint::new(&bounds, yaw_degrees)?;
        let envelope = footprint.envelope(&bounds);
        let (min, max) = self.loaded_scan_bounds(&envelope)?;
        let mut result = LoadedVolume::default();
        for pos in BlockPos::iterate(min, max) {
            let id = self.get_block_state_id_if_loaded(&pos)?;
            if !result.blocked && !ignore_collision(id) {
                result.blocked = id
                    .to_state()
                    .get_block_collision_shapes_at(&pos)
                    .any(|shape| footprint.overlap(&bounds, &shape.at_pos(pos)) > 0.0);
            }
            let origin = Vector3::new(f64::from(pos.0.x), f64::from(pos.0.y), f64::from(pos.0.z));
            let cell = BoundingBox {
                min: origin,
                max: origin.add_raw(1.0, 1.0, 1.0),
            };
            if !cell.intersects(&envelope) {
                continue;
            }
            let (fluid, state) = Fluid::fluid_state_of(id);
            if state.is_empty || !fluid.matches_type(&Fluid::WATER) {
                continue;
            }
            let above = if pos.0.y == self.get_top_y() {
                false
            } else {
                let above = self.get_block_state_id_if_loaded(&pos.up())?;
                fluid.matches_type(Fluid::of_block_state(above))
            };
            let surface = origin.y + if above { 1.0 } else { f64::from(state.height) };
            let water = BoundingBox {
                min: origin,
                max: Vector3::new(cell.max.x, surface, cell.max.z),
            };
            let volume = footprint.overlap(&bounds, &water);
            if volume > 0.0 {
                result.water_volume += volume;
                result.water_surface =
                    Some(result.water_surface.map_or(surface, |old| old.max(surface)));
            }
        }
        Some(result)
    }

    /// Return matching loaded block cells with positive-volume overlap.
    /// This is cell geometry, so plants without collision shapes are included.
    pub fn loaded_rotated_cells(
        &self,
        bounds: BoundingBox,
        yaw_degrees: f64,
        matches: impl Fn(BlockStateId) -> bool,
    ) -> Option<Vec<(BlockPos, BlockStateId)>> {
        let footprint = Footprint::new(&bounds, yaw_degrees)?;
        let envelope = footprint.envelope(&bounds);
        let (min, max) = self.loaded_scan_bounds(&envelope)?;
        let mut result = Vec::new();
        for pos in BlockPos::iterate(min, max) {
            let id = self.get_block_state_id_if_loaded(&pos)?;
            if !matches(id) {
                continue;
            }
            let origin = Vector3::new(f64::from(pos.0.x), f64::from(pos.0.y), f64::from(pos.0.z));
            let cell = BoundingBox {
                min: origin,
                max: origin.add_raw(1.0, 1.0, 1.0),
            };
            if footprint.overlap(&bounds, &cell) > 0.0 {
                result.push((pos, id));
            }
        }
        Some(result)
    }

    /// Return loaded entities whose native physical boxes overlap this cuboid.
    /// Multipart or mod-owned geometry must be tested separately by its owner.
    pub fn loaded_rotated_entities(
        &self,
        bounds: BoundingBox,
        yaw_degrees: f64,
        except: i32,
    ) -> Option<Vec<i32>> {
        let footprint = Footprint::new(&bounds, yaw_degrees)?;
        let envelope = footprint.envelope(&bounds);
        self.loaded_scan_bounds(&envelope)?;
        let mut result = Vec::new();
        for entity in self.get_all_at_box(&envelope) {
            let body = entity.get_entity();
            if body.entity_id != except
                && !entity.is_spectator()
                && body.is_alive()
                && footprint.overlap(&bounds, &body.bounding_box.load()) > 0.0
            {
                result.push(body.entity_id);
            }
        }
        result.sort_unstable();
        result.dedup();
        Some(result)
    }

    pub(super) fn loaded_scan_bounds(&self, bounds: &BoundingBox) -> Option<(BlockPos, BlockPos)> {
        let (min, max) = scan_bounds(bounds)?;
        if bounds.min.y < f64::from(self.get_bottom_y())
            || bounds.max.y > f64::from(self.get_top_y()) + 1.0
            || !self.has_chunks_at(min.0.x, min.0.z, max.0.x, max.0.z)
        {
            return None;
        }
        Some((
            BlockPos::new(min.0.x, min.0.y.max(self.get_bottom_y()), min.0.z),
            BlockPos::new(max.0.x, max.0.y.min(self.get_top_y()), max.0.z),
        ))
    }
}

/// The horizontal projection of a yaw-rotated cuboid. Clipping the convex
/// footprint against each native shape avoids false collisions in AABB corners.
struct Footprint([[f64; 2]; 4]);

impl Footprint {
    fn new(bounds: &BoundingBox, yaw: f64) -> Option<Self> {
        scan_bounds(bounds)?;
        if !yaw.is_finite() {
            return None;
        }
        let (sin, cos) = yaw.rem_euclid(360.0).to_radians().sin_cos();
        let cx = f64::midpoint(bounds.min.x, bounds.max.x);
        let cz = f64::midpoint(bounds.min.z, bounds.max.z);
        let corners = [
            [bounds.min.x, bounds.min.z],
            [bounds.max.x, bounds.min.z],
            [bounds.max.x, bounds.max.z],
            [bounds.min.x, bounds.max.z],
        ];
        Some(Self(corners.map(|[x, z]| {
            let (x, z) = (x - cx, z - cz);
            [cx + x * cos - z * sin, cz + x * sin + z * cos]
        })))
    }

    fn envelope(&self, bounds: &BoundingBox) -> BoundingBox {
        let mut min = Vector3::new(f64::INFINITY, bounds.min.y, f64::INFINITY);
        let mut max = Vector3::new(f64::NEG_INFINITY, bounds.max.y, f64::NEG_INFINITY);
        for [x, z] in self.0 {
            min.x = min.x.min(x);
            min.z = min.z.min(z);
            max.x = max.x.max(x);
            max.z = max.z.max(z);
        }
        BoundingBox { min, max }
    }

    fn overlap(&self, bounds: &BoundingBox, other: &BoundingBox) -> f64 {
        let height = (bounds.max.y.min(other.max.y) - bounds.min.y.max(other.min.y)).max(0.0);
        if height == 0.0 {
            return 0.0;
        }
        // Convex rectangle clipping adds at most one vertex per plane.
        // Keep the scratch buffers on the stack for per-cell queries.
        let mut polygon = [[0.0; 2]; 8];
        polygon[..4].copy_from_slice(&self.0);
        let mut len = 4;
        for (axis, limit, lower) in [
            (0, other.min.x, true),
            (0, other.max.x, false),
            (1, other.min.z, true),
            (1, other.max.z, false),
        ] {
            let inside = |p: [f64; 2]| {
                if lower {
                    p[axis] >= limit
                } else {
                    p[axis] <= limit
                }
            };
            let Some(mut prev) = polygon[..len].last().copied() else {
                return 0.0;
            };
            let mut clipped = [[0.0; 2]; 8];
            let mut count = 0;
            for &point in &polygon[..len] {
                // An endpoint on the plane is already emitted as a vertex.
                if inside(prev) != inside(point) && prev[axis] != limit && point[axis] != limit {
                    let t = (limit - prev[axis]) / (point[axis] - prev[axis]);
                    let mut crossing = [
                        prev[0] + t * (point[0] - prev[0]),
                        prev[1] + t * (point[1] - prev[1]),
                    ];
                    crossing[axis] = limit;
                    clipped[count] = crossing;
                    count += 1;
                }
                if inside(point) {
                    clipped[count] = point;
                    count += 1;
                }
                prev = point;
            }
            polygon = clipped;
            len = count;
        }
        if len < 3 {
            return 0.0;
        }
        // Translate to a local origin before the shoelace sum: world
        // coordinates near the border otherwise lose small intersections.
        let [ox, oz] = polygon[0];
        let area: f64 = polygon[..len]
            .windows(2)
            .map(|pair| {
                (pair[0][0] - ox) * (pair[1][1] - oz) - (pair[0][1] - oz) * (pair[1][0] - ox)
            })
            .sum();
        area.abs() * 0.5 * height
    }
}

fn scan_bounds(bounds: &BoundingBox) -> Option<(BlockPos, BlockPos)> {
    let min = [bounds.min.x, bounds.min.y, bounds.min.z];
    let max = [bounds.max.x, bounds.max.y, bounds.max.z];
    if min.iter().zip(max).any(|(&lo, hi)| {
        !lo.is_finite() || !hi.is_finite() || lo >= hi || lo < -30_000_000.0 || hi > 30_000_000.0
    }) {
        return None;
    }
    // Match no_block_collision: a neighboring block can extend into the box.
    let min = bounds.min_block_pos().offset(Vector3::new(-1, -1, -1));
    let max = bounds.max_block_pos().offset(Vector3::new(1, 1, 1));
    let count = i64::from(max.0.x - min.0.x + 1)
        .checked_mul(i64::from(max.0.y - min.0.y + 1))?
        .checked_mul(i64::from(max.0.z - min.0.z + 1))?;
    (count <= MAX_SCAN_CELLS).then_some((min, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(min: [f64; 3], max: [f64; 3]) -> BoundingBox {
        BoundingBox {
            min: Vector3::new(min[0], min[1], min[2]),
            max: Vector3::new(max[0], max[1], max[2]),
        }
    }

    #[test]
    fn shallow_water_and_touching_faces() {
        let water = bounds([0.0, 0.0, 0.0], [1.0, 0.5, 1.0]);
        let hull = bounds([0.5, 0.25, 0.0], [1.5, 1.25, 1.0]);
        assert_eq!(
            Footprint::new(&hull, 0.0).unwrap().overlap(&hull, &water),
            0.125
        );
        let above = bounds([0.0, 0.5, 0.0], [1.0, 1.0, 1.0]);
        assert_eq!(
            Footprint::new(&above, 0.0).unwrap().overlap(&above, &water),
            0.0
        );
    }

    #[test]
    fn rotated_volume_excludes_envelope_corners_and_conserves_area() {
        let hull = bounds([-1.0, 0.0, -1.0], [1.0, 1.0, 1.0]);
        let footprint = Footprint::new(&hull, 45.0).unwrap();
        let corner = bounds([1.0, 0.0, 1.0], [1.5, 1.0, 1.5]);
        assert!(footprint.envelope(&hull).intersects(&corner));
        assert_eq!(footprint.overlap(&hull, &corner), 0.0);
        let mut total = 0.0;
        for x in -2..2 {
            for z in -2..2 {
                let cell = bounds(
                    [f64::from(x), 0.0, f64::from(z)],
                    [f64::from(x + 1), 1.0, f64::from(z + 1)],
                );
                total += footprint.overlap(&hull, &cell);
            }
        }
        assert!((total - 4.0).abs() < 1e-12);
    }

    #[test]
    fn bounds_cover_overhanging_blocks_and_reject_excessive_queries() {
        let mast = bounds([-0.25, 64.0, 15.75], [0.25, 76.0, 16.25]);
        let (min, max) = scan_bounds(&mast).unwrap();
        assert_eq!(min, BlockPos::new(-2, 63, 14));
        assert_eq!(max, BlockPos::new(1, 76, 17));
        assert!(scan_bounds(&bounds([0.0; 3], [1000.0; 3])).is_none());
        assert!(scan_bounds(&bounds([f64::NAN; 3], [1.0; 3])).is_none());
    }
}
