use crate::generation::noise::router::chunk_noise_router::{
    ChunkNoiseFunctionComponent, MutableChunkNoiseFunctionComponentImpl,
};
use crate::generation::noise::router::density_volume::DensityVolume;
pub use pumpkin_data::structures::TerrainAdaptation;
use pumpkin_util::math::{block_box::BlockBox, vector3::Vector3};
use std::sync::OnceLock;

use super::{NoiseFunctionComponentRange, StaticIndependentChunkNoiseFunctionComponentImpl};

pub const BEARD_KERNEL_RADIUS: i32 = 12;
pub const BEARD_KERNEL_SIZE: i32 = 24;

static BEARD_KERNEL: OnceLock<[f32; 13824]> = OnceLock::new();

#[expect(clippy::large_stack_arrays)]
fn get_beard_kernel() -> &'static [f32; 13824] {
    BEARD_KERNEL.get_or_init(|| {
        let mut kernel = [0.0; 13824];
        for zi in 0..BEARD_KERNEL_SIZE {
            for xi in 0..BEARD_KERNEL_SIZE {
                for yi in 0..BEARD_KERNEL_SIZE {
                    kernel[(zi * 24 * 24 + xi * 24 + yi) as usize] =
                        compute_beard_contribution_kernel(
                            xi - BEARD_KERNEL_RADIUS,
                            yi - BEARD_KERNEL_RADIUS,
                            zi - BEARD_KERNEL_RADIUS,
                        ) as f32;
                }
            }
        }
        kernel
    })
}

fn compute_beard_contribution_kernel(dx: i32, dy: i32, dz: i32) -> f64 {
    compute_beard_contribution(dx, dy as f64 + 0.5, dz)
}

fn compute_beard_contribution(dx: i32, dy: f64, dz: i32) -> f64 {
    let dx = dx as f64;
    let dz = dz as f64;
    let distance_sqr = dx * dx + dy * dy + dz * dz;
    std::f64::consts::E.powf(-distance_sqr / 16.0)
}

fn get_bury_contribution(dx: f32, dy: f32, dz: f32) -> f32 {
    let distance_sq = dx * dx + dy * dy + dz * dz;
    if distance_sq >= 36.0 {
        0.0
    } else {
        1.0 - distance_sq.sqrt() / 6.0
    }
}

fn get_beard_contribution(dx: i32, dy: i32, dz: i32, y_to_ground: i32) -> f32 {
    let xi = dx + BEARD_KERNEL_RADIUS;
    let yi = dy + BEARD_KERNEL_RADIUS;
    let zi = dz + BEARD_KERNEL_RADIUS;

    if is_in_kernel_range(xi) && is_in_kernel_range(yi) && is_in_kernel_range(zi) {
        let dy_with_offset = y_to_ground as f32 + 0.5;
        let distance_sqr =
            (dx as f32) * (dx as f32) + dy_with_offset * dy_with_offset + (dz as f32) * (dz as f32);
        let value = -dy_with_offset
            * (pumpkin_util::math::fast_inv_sqrt((distance_sqr / 2.0) as f64) as f32)
            / 2.0;
        let kernel = get_beard_kernel();
        value * kernel[(zi * 24 * 24 + xi * 24 + yi) as usize]
    } else {
        0.0
    }
}

const fn is_in_kernel_range(xi: i32) -> bool {
    xi >= 0 && xi < BEARD_KERNEL_SIZE
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BeardifierJunction {
    pub x: i32,
    pub ground_y: i32,
    pub z: i32,
}

// Corresponds to Beardifier.Rigid in Java
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BeardifierStructure {
    pub bounding_box: BlockBox,
    pub terrain_adaptation: TerrainAdaptation,
    pub ground_level_delta: i32,
}

pub type BeardifierRigid = BeardifierStructure;

#[derive(Clone, Debug)]
pub struct Beardifier {
    pub structures: Vec<BeardifierStructure>,
    pub junctions: Vec<BeardifierJunction>,
    pub affected_box: Option<BlockBox>,
}

impl Beardifier {
    pub const EMPTY: Self = Self {
        structures: Vec::new(),
        junctions: Vec::new(),
        affected_box: None,
    };

    #[must_use]
    pub const fn new(
        structures: Vec<BeardifierStructure>,
        junctions: Vec<BeardifierJunction>,
        affected_box: Option<BlockBox>,
    ) -> Self {
        Self {
            structures,
            junctions,
            affected_box,
        }
    }

    #[must_use]
    pub const fn empty() -> Self {
        Self::EMPTY
    }

    #[must_use]
    pub fn sample_value_unchecked(&self, block_x: i32, block_y: i32, block_z: i32) -> f32 {
        let mut noise_value = 0.0;

        for structure in &self.structures {
            let box_min_x = structure.bounding_box.min.x;
            let box_min_y = structure.bounding_box.min.y;
            let box_min_z = structure.bounding_box.min.z;
            let box_max_x = structure.bounding_box.max.x;
            let box_max_y = structure.bounding_box.max.y;
            let box_max_z = structure.bounding_box.max.z;

            let ground_level_delta = structure.ground_level_delta;

            let dx = 0.max((box_min_x - block_x).max(block_x - box_max_x));
            let dz = 0.max((box_min_z - block_z).max(block_z - box_max_z));
            let ground_y = box_min_y + ground_level_delta;
            let dy_to_ground = block_y - ground_y;

            let dy = match structure.terrain_adaptation {
                TerrainAdaptation::None => 0,
                TerrainAdaptation::Bury | TerrainAdaptation::BeardThin => dy_to_ground,
                TerrainAdaptation::BeardBox => 0.max((ground_y - block_y).max(block_y - box_max_y)),
                TerrainAdaptation::Encapsulate => {
                    0.max((box_min_y - block_y).max(block_y - box_max_y))
                }
            };

            let contrib = match structure.terrain_adaptation {
                TerrainAdaptation::None => 0.0,
                TerrainAdaptation::Bury => {
                    get_bury_contribution(dx as f32, dy as f32 / 2.0, dz as f32)
                }
                TerrainAdaptation::BeardThin | TerrainAdaptation::BeardBox => {
                    get_beard_contribution(dx, dy, dz, dy_to_ground) * 0.8
                }
                TerrainAdaptation::Encapsulate => {
                    get_bury_contribution(dx as f32 / 2.0, dy as f32 / 2.0, dz as f32 / 2.0) * 0.8
                }
            };
            noise_value += contrib;
        }

        for junction in &self.junctions {
            let j_dx = block_x - junction.x;
            let j_dy = block_y - junction.ground_y;
            let j_dz = block_z - junction.z;

            noise_value += get_beard_contribution(j_dx, j_dy, j_dz, j_dy) * 0.4;
        }

        noise_value
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for Beardifier {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        let Some(affected_box) = self.affected_box else {
            return 0.0;
        };

        let block_x = pos.x;
        let block_y = pos.y;
        let block_z = pos.z;

        if !affected_box.contains(block_x, block_y, block_z) {
            return 0.0;
        }

        self.sample_value_unchecked(block_x, block_y, block_z)
    }

    fn sample_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        self.fill_volume(buffer, volume);
    }
}

impl MutableChunkNoiseFunctionComponentImpl for Beardifier {
    fn sample(
        &mut self,
        _component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        StaticIndependentChunkNoiseFunctionComponentImpl::sample(self, pos)
    }

    fn sample_volume(
        &mut self,
        _component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        self.fill_volume(buffer, volume);
    }
}

impl Beardifier {
    #[inline]
    fn clip_axis(lo: i32, hi: i32, min_b: i32, step: i32, size: usize) -> Option<(i32, i32)> {
        if hi < min_b {
            return None;
        }
        let start = if lo <= min_b {
            0
        } else {
            (lo - min_b + step - 1).div_euclid(step)
        };
        let end = (size as i32 - 1).min((hi - min_b).div_euclid(step));
        (start <= end).then_some((start, end))
    }

    fn fill_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        buffer.fill(0.0);
        let Some(affected_box) = self.affected_box else {
            return;
        };
        if affected_box.min.x > volume.max_block_x()
            || affected_box.max.x < volume.min_block_x
            || affected_box.min.y > volume.max_block_y()
            || affected_box.max.y < volume.min_block_y
            || affected_box.min.z > volume.max_block_z()
            || affected_box.max.z < volume.min_block_z
        {
            return;
        }
        let kernel = get_beard_kernel();
        for structure in &self.structures {
            Self::add_structure_to_volume(structure, &affected_box, kernel, buffer, volume);
        }
        for junction in &self.junctions {
            Self::add_junction_to_volume(junction, &affected_box, kernel, buffer, volume);
        }
    }

    fn add_structure_to_volume(
        structure: &BeardifierStructure,
        affected_box: &BlockBox,
        kernel: &[f32],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        let adaptation = structure.terrain_adaptation;
        let (bmin, bmax) = (structure.bounding_box.min, structure.bounding_box.max);
        let ground_y = bmin.y + structure.ground_level_delta;
        let (xz_pad, y_lo, y_hi) = match adaptation {
            TerrainAdaptation::None => return,
            TerrainAdaptation::Bury => (5, ground_y - 11, ground_y + 11),
            TerrainAdaptation::Encapsulate => (11, bmin.y - 11, bmax.y + 11),
            TerrainAdaptation::BeardThin => (11, ground_y - 12, ground_y + 11),
            TerrainAdaptation::BeardBox => (11, ground_y - 11, bmax.y + 11),
        };
        let Some((min_z, max_z)) = Self::clip_axis(
            (bmin.z - xz_pad).max(affected_box.min.z),
            (bmax.z + xz_pad).min(affected_box.max.z),
            volume.min_block_z,
            volume.step_block_z,
            volume.size_z,
        ) else {
            return;
        };
        let Some((min_x, max_x)) = Self::clip_axis(
            (bmin.x - xz_pad).max(affected_box.min.x),
            (bmax.x + xz_pad).min(affected_box.max.x),
            volume.min_block_x,
            volume.step_block_x,
            volume.size_x,
        ) else {
            return;
        };
        let Some((min_y, max_y)) = Self::clip_axis(
            y_lo.max(affected_box.min.y),
            y_hi.min(affected_box.max.y),
            volume.min_block_y,
            volume.step_block_y,
            volume.size_y,
        ) else {
            return;
        };
        for z in min_z..=max_z {
            let block_z = volume.block_z(z as usize);
            let dz = 0.max((bmin.z - block_z).max(block_z - bmax.z));
            let zi = dz + BEARD_KERNEL_RADIUS;
            let dz_f = dz as f32;
            let dz_sq = dz_f * dz_f;
            for x in min_x..=max_x {
                let block_x = volume.block_x(x as usize);
                let dx = 0.max((bmin.x - block_x).max(block_x - bmax.x));
                let xi = dx + BEARD_KERNEL_RADIUS;
                let dx_f = dx as f32;
                let xz_sq = dx_f * dx_f + dz_sq;
                let base_idx = volume.index_unchecked(x as usize, min_y as usize, z as usize);
                let kernel_xz = (zi * 24 * 24 + xi * 24) as usize;
                for (offset, y) in (min_y..=max_y).enumerate() {
                    let block_y = volume.block_y(y as usize);
                    let dy_to_ground = block_y - ground_y;
                    let contrib = match adaptation {
                        TerrainAdaptation::None => 0.0,
                        TerrainAdaptation::Bury => {
                            get_bury_contribution(dx_f, dy_to_ground as f32 / 2.0, dz_f)
                        }
                        TerrainAdaptation::Encapsulate => {
                            let dy = 0.max((bmin.y - block_y).max(block_y - bmax.y));
                            get_bury_contribution(dx_f / 2.0, dy as f32 / 2.0, dz_f / 2.0) * 0.8
                        }
                        TerrainAdaptation::BeardThin | TerrainAdaptation::BeardBox => {
                            let dy = if matches!(adaptation, TerrainAdaptation::BeardThin) {
                                dy_to_ground
                            } else {
                                0.max((ground_y - block_y).max(block_y - bmax.y))
                            };
                            let yi = dy + BEARD_KERNEL_RADIUS;
                            if is_in_kernel_range(xi)
                                && is_in_kernel_range(yi)
                                && is_in_kernel_range(zi)
                            {
                                let dy_o = dy_to_ground as f32 + 0.5;
                                let dsq = xz_sq + dy_o * dy_o;
                                let val = -dy_o
                                    * (pumpkin_util::math::fast_inv_sqrt((dsq / 2.0) as f64)
                                        as f32)
                                    / 2.0;
                                val * kernel[kernel_xz + yi as usize] * 0.8
                            } else {
                                0.0
                            }
                        }
                    };
                    buffer[base_idx + offset] += contrib;
                }
            }
        }
    }

    fn add_junction_to_volume(
        junction: &BeardifierJunction,
        affected_box: &BlockBox,
        kernel: &[f32],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        let Some((min_z, max_z)) = Self::clip_axis(
            (junction.z - BEARD_KERNEL_RADIUS).max(affected_box.min.z),
            (junction.z + BEARD_KERNEL_RADIUS - 1).min(affected_box.max.z),
            volume.min_block_z,
            volume.step_block_z,
            volume.size_z,
        ) else {
            return;
        };
        let Some((min_x, max_x)) = Self::clip_axis(
            (junction.x - BEARD_KERNEL_RADIUS).max(affected_box.min.x),
            (junction.x + BEARD_KERNEL_RADIUS - 1).min(affected_box.max.x),
            volume.min_block_x,
            volume.step_block_x,
            volume.size_x,
        ) else {
            return;
        };
        let Some((min_y, max_y)) = Self::clip_axis(
            (junction.ground_y - BEARD_KERNEL_RADIUS).max(affected_box.min.y),
            (junction.ground_y + BEARD_KERNEL_RADIUS - 1).min(affected_box.max.y),
            volume.min_block_y,
            volume.step_block_y,
            volume.size_y,
        ) else {
            return;
        };
        for z in min_z..=max_z {
            let j_dz = volume.block_z(z as usize) - junction.z;
            let zi = j_dz + BEARD_KERNEL_RADIUS;
            let j_dz_sq = (j_dz as f32) * (j_dz as f32);
            for x in min_x..=max_x {
                let j_dx = volume.block_x(x as usize) - junction.x;
                let xi = j_dx + BEARD_KERNEL_RADIUS;
                let xz_sq = (j_dx as f32) * (j_dx as f32) + j_dz_sq;
                let base_idx = volume.index_unchecked(x as usize, min_y as usize, z as usize);
                let kernel_xz = (zi * 24 * 24 + xi * 24) as usize;
                for (offset, y) in (min_y..=max_y).enumerate() {
                    let j_dy = volume.block_y(y as usize) - junction.ground_y;
                    let yi = j_dy + BEARD_KERNEL_RADIUS;
                    let dy_o = j_dy as f32 + 0.5;
                    let dsq = xz_sq + dy_o * dy_o;
                    let val = -dy_o
                        * (pumpkin_util::math::fast_inv_sqrt((dsq / 2.0) as f64) as f32)
                        / 2.0;
                    buffer[base_idx + offset] += val * kernel[kernel_xz + yi as usize] * 0.4;
                }
            }
        }
    }
}

impl NoiseFunctionComponentRange for Beardifier {
    fn min(&self) -> f32 {
        f32::NEG_INFINITY
    }

    fn max(&self) -> f32 {
        f32::INFINITY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_volume_matches_point_sampling_bit_exact() {
        let structures = vec![
            BeardifierStructure {
                bounding_box: BlockBox::new(4, 60, 4, 10, 68, 12),
                terrain_adaptation: TerrainAdaptation::BeardThin,
                ground_level_delta: 2,
            },
            BeardifierStructure {
                bounding_box: BlockBox::new(-4, 52, 2, 3, 62, 9),
                terrain_adaptation: TerrainAdaptation::BeardBox,
                ground_level_delta: 0,
            },
            BeardifierStructure {
                bounding_box: BlockBox::new(8, 40, -2, 14, 48, 6),
                terrain_adaptation: TerrainAdaptation::Bury,
                ground_level_delta: 1,
            },
            BeardifierStructure {
                bounding_box: BlockBox::new(0, 70, 8, 6, 76, 15),
                terrain_adaptation: TerrainAdaptation::Encapsulate,
                ground_level_delta: 0,
            },
            BeardifierStructure {
                bounding_box: BlockBox::new(0, 60, 0, 16, 70, 16),
                terrain_adaptation: TerrainAdaptation::None,
                ground_level_delta: 0,
            },
        ];
        let junctions = vec![
            BeardifierJunction {
                x: 6,
                ground_y: 63,
                z: 8,
            },
            BeardifierJunction {
                x: 15,
                ground_y: 55,
                z: 2,
            },
        ];
        let mut beard = Beardifier::new(
            structures,
            junctions,
            Some(BlockBox::new(-16, 28, -14, 27, 88, 27)),
        );
        let volume = DensityVolume {
            min_block_x: 0,
            min_block_y: 32,
            min_block_z: 0,
            step_block_x: 4,
            step_block_y: 8,
            step_block_z: 4,
            size_x: 5,
            size_y: 8,
            size_z: 5,
        };
        let mut buf = vec![0.0f32; volume.size_x * volume.size_y * volume.size_z];
        let mut stack = [];
        MutableChunkNoiseFunctionComponentImpl::sample_volume(
            &mut beard, &mut stack, &mut buf, &volume,
        );
        for z in 0..volume.size_z {
            for x in 0..volume.size_x {
                for y in 0..volume.size_y {
                    let pos = Vector3::new(volume.block_x(x), volume.block_y(y), volume.block_z(z));
                    let expected =
                        StaticIndependentChunkNoiseFunctionComponentImpl::sample(&beard, &pos);
                    let actual = buf[volume.index_unchecked(x, y, z)];
                    assert_eq!(actual.to_bits(), expected.to_bits(), "mismatch at {pos:?}");
                }
            }
        }
    }
}
