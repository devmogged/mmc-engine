use pumpkin_data::noise_router::WrapperType;
use pumpkin_util::math::vector3::Vector3;
use rustc_hash::FxHashMap;

use crate::generation::{biome_coords, positions::chunk_pos};

use super::{
    chunk_density_function::{Cache, ChunkSpecificNoiseFunctionComponent},
    chunk_noise_router::ChunkNoiseFunctionComponent,
    density_function::{NoiseFunctionComponentRange, PassThrough},
    density_volume::DensityVolume,
    proto_noise_router::{
        BEARDIFIER_ZERO_CONSTANT, DependentProtoNoiseFunctionComponent,
        ProtoNoiseFunctionComponent, ProtoSurfaceEstimator,
    },
};

pub struct SurfaceHeightSamplerBuilderOptions {
    // Minimum y level to check
    minimum_y: i32,
    // Maximum y level to check
    maximum_y: i32,
    y_level_step_count: usize,
}

impl SurfaceHeightSamplerBuilderOptions {
    #[must_use]
    pub const fn new(minimum_y: i32, maximum_y: i32, y_level_step_count: usize) -> Self {
        Self {
            minimum_y,
            maximum_y,
            y_level_step_count,
        }
    }
}

pub struct SurfaceHeightEstimateSampler<'a> {
    minimum_y: i32,
    maximum_y: i32,
    y_level_step_count: usize,

    base: &'a ProtoSurfaceEstimator,
    component_stack: Option<Box<[ChunkNoiseFunctionComponent<'a>]>>,

    // TODO: Can this be a flat map? I think the aquifer sampler samples outside of the chunk
    cache: FxHashMap<u64, i32>,
}

impl<'a> SurfaceHeightEstimateSampler<'a> {
    pub fn estimate_height(&mut self, block_x: i32, block_z: i32) -> i32 {
        let biome_aligned_x = biome_coords::to_block(biome_coords::from_block(block_x));
        let biome_aligned_z = biome_coords::to_block(biome_coords::from_block(block_z));

        let packed_column = chunk_pos::packed(biome_aligned_x as u64, biome_aligned_z as u64);
        if let Some(&estimate) = self.cache.get(&packed_column) {
            return estimate;
        }

        let estimate = self.calculate_height_estimate(biome_aligned_x, biome_aligned_z);
        self.cache.insert(packed_column, estimate);
        estimate
    }

    /// Estimates and caches the 4 chunk corners `(x, z)`, `(x+16, z)`, `(x, z+16)`, `(x+16, z+16)`
    /// in one vectorized `sample_volume_from_stack` pass when any corner is missing from the cache.
    pub fn estimate_chunk_corners(&mut self, block_x: i32, block_z: i32) -> [i32; 4] {
        let bx = biome_coords::to_block(biome_coords::from_block(block_x));
        let bz = biome_coords::to_block(biome_coords::from_block(block_z));
        let keys = [
            chunk_pos::packed(bx as u64, bz as u64),
            chunk_pos::packed((bx + 16) as u64, bz as u64),
            chunk_pos::packed(bx as u64, (bz + 16) as u64),
            chunk_pos::packed((bx + 16) as u64, (bz + 16) as u64),
        ];
        if let (Some(&c0), Some(&c1), Some(&c2), Some(&c3)) = (
            self.cache.get(&keys[0]),
            self.cache.get(&keys[1]),
            self.cache.get(&keys[2]),
            self.cache.get(&keys[3]),
        ) {
            return [c0, c1, c2, c3];
        }

        let base = self.base;
        let minimum_y = self.minimum_y;
        let component_stack = self
            .component_stack
            .get_or_insert_with(|| Self::build_component_stack(base));
        let can_batch = match component_stack.last() {
            Some(ChunkNoiseFunctionComponent::Dependent(
                DependentProtoNoiseFunctionComponent::FindTopSurface(fts),
            )) => fts.lower_bound() == minimum_y && fts.cell_height() > 0,
            Some(_) => true,
            None => false,
        };
        if can_batch {
            let volume = DensityVolume::new(2, 1, 2, bx, 0, bz, 16, 1, 16);
            let mut out = [0.0f32; 4];
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                component_stack,
                &mut out,
                &volume,
            );
            let results = out.map(|v| v.floor() as i32);
            for (key, val) in keys.into_iter().zip(results) {
                self.cache.insert(key, val);
            }
            return results;
        }

        [
            self.estimate_height(bx, bz),
            self.estimate_height(bx + 16, bz),
            self.estimate_height(bx, bz + 16),
            self.estimate_height(bx + 16, bz + 16),
        ]
    }

    /// Estimates and caches all biome-aligned columns in `[min_x..=max_x] x [min_z..=max_z]`
    /// (stepping by 4 blocks) in one vectorized `sample_volume_from_stack` pass, returning
    /// the maximum surface height across the grid.
    pub fn estimate_max_height_in_grid(
        &mut self,
        min_x: i32,
        min_z: i32,
        max_x: i32,
        max_z: i32,
    ) -> i32 {
        if min_x > max_x || min_z > max_z {
            return i32::MIN;
        }
        let min_bx = biome_coords::to_block(biome_coords::from_block(min_x));
        let min_bz = biome_coords::to_block(biome_coords::from_block(min_z));
        let size_x = ((max_x - min_x) / 4 + 1) as usize;
        let size_z = ((max_z - min_z) / 4 + 1) as usize;
        let cols = size_x * size_z;

        let base = self.base;
        let minimum_y = self.minimum_y;
        let component_stack = self
            .component_stack
            .get_or_insert_with(|| Self::build_component_stack(base));
        let can_batch = match component_stack.last() {
            Some(ChunkNoiseFunctionComponent::Dependent(
                DependentProtoNoiseFunctionComponent::FindTopSurface(fts),
            )) => fts.lower_bound() == minimum_y && fts.cell_height() > 0,
            Some(_) => true,
            None => false,
        };
        if can_batch && cols > 1 {
            let volume = DensityVolume::new(size_x, 1, size_z, min_bx, 0, min_bz, 4, 1, 4);
            let mut stack_buf = [0.0f32; 256];
            let mut heap_buf = Vec::new();
            let out: &mut [f32] = if cols <= stack_buf.len() {
                &mut stack_buf[..cols]
            } else {
                heap_buf.resize(cols, 0.0);
                &mut heap_buf
            };
            ChunkNoiseFunctionComponent::sample_volume_from_stack(component_stack, out, &volume);

            self.cache.reserve(cols);
            let mut max_surface_level = i32::MIN;
            let mut idx = 0;
            for z_idx in 0..size_z {
                let bz = min_bz + (z_idx as i32) * 4;
                for x_idx in 0..size_x {
                    let bx = min_bx + (x_idx as i32) * 4;
                    let level = out[idx].floor() as i32;
                    idx += 1;
                    self.cache
                        .insert(chunk_pos::packed(bx as u64, bz as u64), level);
                    if level > max_surface_level {
                        max_surface_level = level;
                    }
                }
            }
            return max_surface_level;
        }

        let mut max_surface_level = i32::MIN;
        let mut z = min_z;
        while z <= max_z {
            let mut x = min_x;
            while x <= max_x {
                let level = self.estimate_height(x, z);
                if level > max_surface_level {
                    max_surface_level = level;
                }
                x += 4;
            }
            z += 4;
        }
        max_surface_level
    }

    /// Samples an `nx x nz` grid of surface heights starting at `(origin_x, origin_z)` with
    /// block stride `step` (rounded up to a positive multiple of 4) into row-major `out`
    /// (`out[z * nx + x]`) in a single vectorized `sample_volume_from_stack` pass when supported.
    pub fn estimate_grid_strided(
        &mut self,
        origin_x: i32,
        origin_z: i32,
        nx: usize,
        nz: usize,
        step: i32,
        out: &mut [i32],
    ) {
        let cols = nx * nz;
        debug_assert!(out.len() >= cols);
        if cols == 0 {
            return;
        }
        let step = (step.max(4) + 3) & !3;
        let min_bx = biome_coords::to_block(biome_coords::from_block(origin_x));
        let min_bz = biome_coords::to_block(biome_coords::from_block(origin_z));

        let base = self.base;
        let minimum_y = self.minimum_y;
        let component_stack = self
            .component_stack
            .get_or_insert_with(|| Self::build_component_stack(base));
        let can_batch = match component_stack.last() {
            Some(ChunkNoiseFunctionComponent::Dependent(
                DependentProtoNoiseFunctionComponent::FindTopSurface(fts),
            )) => fts.lower_bound() == minimum_y && fts.cell_height() > 0,
            Some(_) => true,
            None => false,
        };
        if can_batch {
            let volume = DensityVolume::new(nx, 1, nz, min_bx, 0, min_bz, step, 1, step);
            let mut raw = vec![0.0f32; cols];
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                component_stack,
                &mut raw,
                &volume,
            );
            for (dst, &val) in out.iter_mut().take(cols).zip(&raw) {
                *dst = val.floor() as i32;
            }
            return;
        }

        let mut idx = 0;
        for z_idx in 0..nz {
            let bz = min_bz + (z_idx as i32) * step;
            for x_idx in 0..nx {
                let bx = min_bx + (x_idx as i32) * step;
                out[idx] = self.calculate_height_estimate(bx, bz);
                idx += 1;
            }
        }
    }

    fn calculate_height_estimate(&mut self, aligned_x: i32, aligned_z: i32) -> i32 {
        const BAND_STEPS: i32 = 8;

        let pos = Vector3::new(aligned_x, 0, aligned_z);
        let base = self.base;
        let component_stack = self
            .component_stack
            .get_or_insert_with(|| Self::build_component_stack(base));

        if let Some(ChunkNoiseFunctionComponent::Dependent(
            DependentProtoNoiseFunctionComponent::FindTopSurface(fts),
        )) = component_stack.last()
        {
            let upper_bound_index = fts.upper_bound_index();
            let density_index = fts.density_index();
            let cell_height = fts.cell_height();
            let upper = ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=upper_bound_index],
                &pos,
            );

            let mut top_y = (upper / cell_height as f32).floor() as i32 * cell_height;
            if cell_height <= 0 {
                while top_y >= self.minimum_y {
                    let density = ChunkNoiseFunctionComponent::sample_from_stack(
                        &mut component_stack[..=density_index],
                        &Vector3::new(aligned_x, top_y, aligned_z),
                    );
                    if density > 0.0 {
                        return top_y;
                    }
                    top_y -= cell_height;
                }
                return self.minimum_y;
            }

            let mut band_buf = [0.0f32; BAND_STEPS as usize];
            while top_y >= self.minimum_y {
                let steps_available = ((top_y - self.minimum_y) / cell_height) + 1;
                let count = steps_available.min(BAND_STEPS) as usize;
                let band_min_y = top_y - (count as i32 - 1) * cell_height;
                let band_volume = DensityVolume::new(
                    1,
                    count,
                    1,
                    aligned_x,
                    band_min_y,
                    aligned_z,
                    1,
                    cell_height,
                    1,
                );
                ChunkNoiseFunctionComponent::sample_volume_from_stack(
                    &mut component_stack[..=density_index],
                    &mut band_buf[..count],
                    &band_volume,
                );
                for rev in (0..count).rev() {
                    if band_buf[rev] > 0.0 {
                        return band_min_y + (rev as i32) * cell_height;
                    }
                }
                top_y = band_min_y - cell_height;
            }

            return self.minimum_y;
        }

        let surface_y = ChunkNoiseFunctionComponent::sample_from_stack(component_stack, &pos);
        surface_y.floor() as i32
    }

    #[must_use]
    pub fn generate(
        base: &'a ProtoSurfaceEstimator,
        build_options: &SurfaceHeightSamplerBuilderOptions,
    ) -> Self {
        Self::generate_with_cache(base, build_options, FxHashMap::default())
    }

    #[must_use]
    pub const fn generate_with_cache(
        base: &'a ProtoSurfaceEstimator,
        build_options: &SurfaceHeightSamplerBuilderOptions,
        cache: FxHashMap<u64, i32>,
    ) -> Self {
        Self {
            base,
            component_stack: None,

            maximum_y: build_options.maximum_y,
            minimum_y: build_options.minimum_y,
            y_level_step_count: build_options.y_level_step_count,

            cache,
        }
    }

    fn build_component_stack(
        base: &'a ProtoSurfaceEstimator,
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

    #[must_use]
    pub fn into_cache(self) -> FxHashMap<u64, i32> {
        self.cache
    }
}
