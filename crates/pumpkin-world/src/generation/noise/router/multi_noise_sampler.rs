use pumpkin_data::noise_router::WrapperType;
use pumpkin_util::math::vector3::Vector3;

use crate::{
    biome::multi_noise::{NoiseValuePoint, to_long},
    generation::biome_coords,
};

use super::{
    chunk_density_function::{Cache, ChunkSpecificNoiseFunctionComponent},
    chunk_noise_router::ChunkNoiseFunctionComponent,
    density_function::{NoiseFunctionComponentRange, PassThrough, spline::proto_is_y_invariant},
    density_volume::{DensityBuffer, DensityVolume},
    proto_noise_router::{
        BEARDIFIER_ZERO_CONSTANT, IndependentProtoNoiseFunctionComponent, ProtoMultiNoiseRouter,
        ProtoNoiseFunctionComponent,
    },
};

fn proto_constant_value(stack: &[ProtoNoiseFunctionComponent], mut index: usize) -> Option<f32> {
    loop {
        match &stack[index] {
            ProtoNoiseFunctionComponent::Independent(
                IndependentProtoNoiseFunctionComponent::Constant(c),
            ) => return Some(c.min()),
            ProtoNoiseFunctionComponent::Wrapper(w) => index = w.input_index,
            ProtoNoiseFunctionComponent::PassThrough(pt) => index = pt.input_index(),
            _ => return None,
        }
    }
}

enum SampledParameter {
    Constant(i64),
    Column2D([i64; 16]),
    Volume3D(DensityBuffer),
}

impl SampledParameter {
    #[inline]
    fn get(&self, index: usize, col_index: usize) -> i64 {
        match self {
            Self::Constant(val) => *val,
            Self::Column2D(cols) => cols[col_index],
            Self::Volume3D(buf) => to_long(buf[index]),
        }
    }
}

pub(crate) struct Column2DWithDepth<'a> {
    pub size_x: usize,
    pub size_y: usize,
    pub size_z: usize,
    /// Five 2D/constant parameters per `(x, z)` column (`col_idx = x + z * size_x`):
    /// `[temperature, humidity, continentalness, erosion, weirdness]`.
    pub cols: [[i64; 5]; 16],
    /// Contiguous 3D depth values indexed by `y + (x + z * size_x) * size_y`.
    pub depth: &'a [f32],
}

pub struct MultiNoiseSampler<'a> {
    temperature: usize,
    humidity: usize,
    continentalness: usize,
    erosion: usize,
    depth: usize,
    // AKA: Weirdness
    ridges: usize,
    base: &'a ProtoMultiNoiseRouter,
    component_stack: Option<Box<[ChunkNoiseFunctionComponent<'a>]>>,
    volume: Option<DensityVolume>,
    buffers: Option<[SampledParameter; 6]>,
}

impl<'a> MultiNoiseSampler<'a> {
    fn ensure_stack(&mut self) -> &mut [ChunkNoiseFunctionComponent<'a>] {
        let base = self.base;
        self.component_stack
            .get_or_insert_with(|| Self::build_component_stack(base))
    }

    pub fn fill_volume(&mut self, volume: DensityVolume) {
        // Return previously pooled buffers to thread-local storage before acquiring new ones.
        self.buffers = None;
        self.volume = None;
        let indices = [
            self.temperature,
            self.humidity,
            self.continentalness,
            self.erosion,
            self.depth,
            self.ridges,
        ];
        let cols_len = volume.size_x * volume.size_z;
        let proto_stack = &self.base.full_component_stack;
        let const_values = indices.map(|index| proto_constant_value(proto_stack, index));
        let is_2d = std::array::from_fn::<bool, 6, _>(|slot| {
            const_values[slot].is_none()
                && cols_len <= 16
                && proto_is_y_invariant(proto_stack, indices[slot])
        });

        let mut buffers = [const { SampledParameter::Constant(0) }; 6];
        let component_stack = self.ensure_stack();

        // Evaluate 3D parameters first (e.g. `depth`) so shared `Cache` nodes are populated
        // and subsequent 2D Y-invariant parameters can hit them via O(16) Y sub-slice reuse.
        for (slot, &index) in indices.iter().enumerate() {
            if const_values[slot].is_some() || is_2d[slot] {
                continue;
            }
            let mut buffer = DensityBuffer::acquire(&volume);
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=index],
                &mut buffer,
                &volume,
            );
            buffers[slot] = SampledParameter::Volume3D(buffer);
        }

        let volume_2d = DensityVolume::new(
            volume.size_x,
            1,
            volume.size_z,
            volume.min_block_x,
            volume.min_block_y,
            volume.min_block_z,
            volume.step_block_x,
            volume.step_block_y,
            volume.step_block_z,
        );
        for (slot, &index) in indices.iter().enumerate() {
            if let Some(val) = const_values[slot] {
                buffers[slot] = SampledParameter::Constant(to_long(val));
            } else if is_2d[slot] {
                let mut raw = [0.0f32; 16];
                ChunkNoiseFunctionComponent::sample_volume_from_stack(
                    &mut component_stack[..=index],
                    &mut raw[..cols_len],
                    &volume_2d,
                );
                buffers[slot] =
                    SampledParameter::Column2D(std::array::from_fn(|i| to_long(raw[i])));
            }
        }

        self.volume = Some(volume);
        self.buffers = Some(buffers);
    }

    #[must_use]
    pub(crate) fn column_2d_with_depth(
        &self,
        start_biome_x: i32,
        start_biome_z: i32,
        min_biome_y: i32,
        biomes_per_section: usize,
        total_y: usize,
    ) -> Option<Column2DWithDepth<'_>> {
        let volume = self.volume.as_ref()?;
        let buffers = self.buffers.as_ref()?;
        let step = biome_coords::to_block(1);
        if volume.size_x != biomes_per_section
            || volume.size_z != biomes_per_section
            || volume.size_y != total_y
            || volume.size_x * volume.size_z > 16
            || volume.step_block_x != step
            || volume.step_block_y != step
            || volume.step_block_z != step
            || volume.min_block_x != biome_coords::to_block(start_biome_x)
            || volume.min_block_z != biome_coords::to_block(start_biome_z)
            || volume.min_block_y != biome_coords::to_block(min_biome_y)
        {
            return None;
        }
        let SampledParameter::Volume3D(depth_buf) = &buffers[4] else {
            return None;
        };
        let get_2d = |param: &SampledParameter, col: usize| -> Option<i64> {
            match param {
                SampledParameter::Constant(v) => Some(*v),
                SampledParameter::Column2D(cols) => Some(cols[col]),
                SampledParameter::Volume3D(_) => None,
            }
        };
        let cols_len = volume.size_x * volume.size_z;
        let mut cols = [[0i64; 5]; 16];
        for (col_idx, col) in cols.iter_mut().take(cols_len).enumerate() {
            *col = [
                get_2d(&buffers[0], col_idx)?,
                get_2d(&buffers[1], col_idx)?,
                get_2d(&buffers[2], col_idx)?,
                get_2d(&buffers[3], col_idx)?,
                get_2d(&buffers[5], col_idx)?,
            ];
        }
        Some(Column2DWithDepth {
            size_x: volume.size_x,
            size_y: volume.size_y,
            size_z: volume.size_z,
            cols,
            depth: depth_buf,
        })
    }

    pub fn sample(&mut self, biome_x: i32, biome_y: i32, biome_z: i32) -> NoiseValuePoint {
        let block_x = biome_coords::to_block(biome_x);
        let block_y = biome_coords::to_block(biome_y);
        let block_z = biome_coords::to_block(biome_z);

        if let (Some(volume), Some(buffers)) = (&self.volume, &self.buffers)
            && let Some(index) = volume.index_of_block(block_x, block_y, block_z)
        {
            let col_index = index / volume.size_y;
            return NoiseValuePoint {
                temperature: buffers[0].get(index, col_index),
                humidity: buffers[1].get(index, col_index),
                continentalness: buffers[2].get(index, col_index),
                erosion: buffers[3].get(index, col_index),
                depth: buffers[4].get(index, col_index),
                weirdness: buffers[5].get(index, col_index),
            };
        }

        let pos = Vector3::new(block_x, block_y, block_z);
        let temperature_idx = self.temperature;
        let humidity_idx = self.humidity;
        let continentalness_idx = self.continentalness;
        let erosion_idx = self.erosion;
        let depth_idx = self.depth;
        let ridges_idx = self.ridges;
        let component_stack = self.ensure_stack();

        let temperature = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=temperature_idx],
            &pos,
        );

        let humidity = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=humidity_idx],
            &pos,
        );

        let continentalness = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=continentalness_idx],
            &pos,
        );

        let erosion = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=erosion_idx],
            &pos,
        );

        let depth = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=depth_idx],
            &pos,
        );

        let weirdness = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=ridges_idx],
            &pos,
        );

        NoiseValuePoint {
            temperature: to_long(temperature),
            humidity: to_long(humidity),
            continentalness: to_long(continentalness),
            erosion: to_long(erosion),
            depth: to_long(depth),
            weirdness: to_long(weirdness),
        }
    }

    /// Samples the 5 horizontal climate axes with `depth = 0` when all 5 are Y-invariant.
    ///
    /// Returns `None` if any non-depth axis depends on `y` (for example in the Nether).
    pub fn sample_surface_zero_depth(
        &mut self,
        biome_x: i32,
        biome_z: i32,
    ) -> Option<NoiseValuePoint> {
        let temperature_idx = self.temperature;
        let humidity_idx = self.humidity;
        let continentalness_idx = self.continentalness;
        let erosion_idx = self.erosion;
        let ridges_idx = self.ridges;
        let proto_stack = &self.base.full_component_stack;

        if ![
            temperature_idx,
            humidity_idx,
            continentalness_idx,
            erosion_idx,
            ridges_idx,
        ]
        .into_iter()
        .all(|idx| proto_is_y_invariant(proto_stack, idx))
        {
            return None;
        }
        let component_stack = self.ensure_stack();

        let pos = Vector3::new(
            biome_coords::to_block(biome_x),
            0,
            biome_coords::to_block(biome_z),
        );
        let temperature = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=temperature_idx],
            &pos,
        );
        let humidity = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=humidity_idx],
            &pos,
        );
        let continentalness = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=continentalness_idx],
            &pos,
        );
        let erosion = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=erosion_idx],
            &pos,
        );
        let weirdness = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=ridges_idx],
            &pos,
        );

        Some(NoiseValuePoint {
            temperature: to_long(temperature),
            humidity: to_long(humidity),
            continentalness: to_long(continentalness),
            erosion: to_long(erosion),
            depth: 0,
            weirdness: to_long(weirdness),
        })
    }

    pub fn sample_erosion(&mut self, block_x: i32, block_y: i32, block_z: i32) -> f32 {
        let pos = Vector3::new(block_x, block_y, block_z);
        let erosion_idx = self.erosion;
        let component_stack = self.ensure_stack();

        ChunkNoiseFunctionComponent::sample_from_stack(&mut component_stack[..=erosion_idx], &pos)
    }

    #[must_use]
    pub const fn generate(base: &'a ProtoMultiNoiseRouter) -> Self {
        Self {
            temperature: base.temperature,
            humidity: base.vegetation,
            continentalness: base.continents,
            depth: base.depth,
            erosion: base.erosion,
            ridges: base.ridges,
            base,
            component_stack: None,
            volume: None,
            buffers: None,
        }
    }

    fn build_component_stack(
        base: &'a ProtoMultiNoiseRouter,
    ) -> Box<[ChunkNoiseFunctionComponent<'a>]> {
        let mut component_stack =
            Vec::<ChunkNoiseFunctionComponent>::with_capacity(base.full_component_stack.len());
        for base_component in &base.full_component_stack {
            let chunk_component = match base_component {
                ProtoNoiseFunctionComponent::Dependent(dependent) => {
                    ChunkNoiseFunctionComponent::Dependent(dependent)
                }
                ProtoNoiseFunctionComponent::Independent(independent) => {
                    ChunkNoiseFunctionComponent::Independent(independent)
                }
                ProtoNoiseFunctionComponent::PassThrough(pass_through) => {
                    ChunkNoiseFunctionComponent::PassThrough(pass_through.clone())
                }
                ProtoNoiseFunctionComponent::Beardifier(_) => {
                    ChunkNoiseFunctionComponent::Independent(&BEARDIFIER_ZERO_CONSTANT)
                }
                ProtoNoiseFunctionComponent::Wrapper(wrapper) => {
                    //NOTE: Due to our previous invariant with the proto-function, it is guaranteed
                    // that the wrapped function is already on the stack
                    let min_value = component_stack[wrapper.input_index].min();
                    let max_value = component_stack[wrapper.input_index].max();

                    match wrapper.wrapper_type {
                        WrapperType::Cache => ChunkNoiseFunctionComponent::Chunk(
                            ChunkSpecificNoiseFunctionComponent::Cache(Cache::new(
                                wrapper.input_index,
                                min_value,
                                max_value,
                            )),
                        ),
                        WrapperType::Interpolated { .. } => {
                            ChunkNoiseFunctionComponent::PassThrough(PassThrough::new(
                                wrapper.input_index,
                                min_value,
                                max_value,
                            ))
                        }
                    }
                }
            };
            component_stack.push(chunk_component);
        }

        component_stack.into_boxed_slice()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::generator::{GeneratorInit, VanillaGenerator};
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::world_seed::Seed;

    /// The stronghold ring search fills one 57x57 quart grid at y = 0, far wider than a chunk.
    #[test]
    fn wide_flat_volume_matches_point_sampling() {
        let generator = VanillaGenerator::new(Seed(20_261_126), Dimension::OVERWORLD);
        let router = &generator.base_router.multi_noise;
        let mut filled = MultiNoiseSampler::generate(router);
        let mut point = MultiNoiseSampler::generate(router);
        let step = biome_coords::to_block(1);
        for (center_x, center_z) in [(2, 2), (-1_203, 877), (4_410, -3_366)] {
            filled.fill_volume(DensityVolume::new(
                57,
                1,
                57,
                biome_coords::to_block(center_x - 28),
                0,
                biome_coords::to_block(center_z - 28),
                step,
                step,
                step,
            ));
            for z in -28..=28 {
                for x in -28..=28 {
                    assert_eq!(
                        filled.sample(center_x + x, 0, center_z + z),
                        point.sample(center_x + x, 0, center_z + z),
                        "quart ({}, 0, {})",
                        center_x + x,
                        center_z + z
                    );
                }
            }
        }
    }
}
