use pumpkin_data::{Block, BlockId, BlockState, block_properties::blocks_movement};
use pumpkin_util::math::vector3::Vector3;
use rustc_hash::FxHashMap;

use crate::generation::{
    generator::VanillaGenerator,
    noise::{
        aquifer_sampler::{
            AquiferSamplerImpl, FluidLevel, FluidLevelSamplerImpl, WorldAquiferSampler,
        },
        router::{
            chunk_density_function::ChunkNoiseFunctionBuilderOptions,
            chunk_noise_router::ChunkNoiseRouter,
            density_volume::{DensityBuffer, DensityVolume},
            surface_height_sampler::{
                SurfaceHeightEstimateSampler, SurfaceHeightSamplerBuilderOptions,
            },
        },
    },
    proto_chunk::StandardChunkFluidLevelSampler,
    section_coords,
};

use super::structures::HeightSampler;

pub struct NoiseHeightSampler<'a> {
    generator: &'a VanillaGenerator,
    router: Option<ChunkNoiseRouter<'a>>,
    preliminary: Option<SurfaceHeightEstimateSampler<'a>>,
    aquifer: Option<((i32, i32), WorldAquiferSampler)>,
    fluid_sampler: StandardChunkFluidLevelSampler,
    default_fluid_is_air: bool,
    heights: FxHashMap<(i32, i32), i32>,
    ocean_floor_heights: FxHashMap<(i32, i32), i32>,
    columns: FxHashMap<(i32, i32), (i32, Vec<&'static BlockState>)>,
}

impl<'a> NoiseHeightSampler<'a> {
    pub fn new(generator: &'a VanillaGenerator) -> Self {
        let settings = generator.settings;
        let default_fluid = Block::from_state_id(settings.default_fluid.id);
        let fluid_sampler = StandardChunkFluidLevelSampler::new(
            FluidLevel::new(settings.sea_level, default_fluid),
            FluidLevel::new(-54, &Block::LAVA),
        );
        Self {
            generator,
            router: None,
            preliminary: None,
            aquifer: None,
            fluid_sampler,
            default_fluid_is_air: default_fluid.default_state.is_air(),
            heights: FxHashMap::default(),
            ocean_floor_heights: FxHashMap::default(),
            columns: FxHashMap::default(),
        }
    }

    fn make_router(generator: &VanillaGenerator) -> ChunkNoiseRouter<'_> {
        if generator.settings.aquifers_enabled {
            let empty_options = ChunkNoiseFunctionBuilderOptions::new(Vec::new(), Vec::new(), None);
            ChunkNoiseRouter::generate_without_veins(&generator.base_router.noise, &empty_options)
        } else {
            ChunkNoiseRouter::generate_final_density_only(&generator.base_router.noise)
        }
    }

    fn make_preliminary(generator: &VanillaGenerator) -> SurfaceHeightEstimateSampler<'_> {
        let shape = &generator.settings.shape;
        SurfaceHeightEstimateSampler::generate(
            &generator.base_router.surface_estimator,
            &SurfaceHeightSamplerBuilderOptions::new(
                i32::from(shape.min_y),
                i32::from(shape.max_y()),
                shape.vertical_cell_block_count() as usize,
            ),
        )
    }

    fn make_aquifer(generator: &VanillaGenerator, x: i32, z: i32) -> WorldAquiferSampler {
        let settings = generator.settings;
        let shape = &settings.shape;
        let fluid_sampler = StandardChunkFluidLevelSampler::new(
            FluidLevel::new(
                settings.sea_level,
                Block::from_state_id(settings.default_fluid.id),
            ),
            FluidLevel::new(-54, &Block::LAVA),
        );
        WorldAquiferSampler::new(
            section_coords::block_to_section(x),
            section_coords::block_to_section(z),
            &generator.random_config.aquifer_random_deriver,
            shape.min_y,
            shape.height,
            fluid_sampler,
        )
    }

    fn ensure_aquifer_for(&mut self, x: i32, z: i32) -> i32 {
        let section_key = (
            section_coords::block_to_section(x),
            section_coords::block_to_section(z),
        );
        let generator = self.generator;
        let aquifer = match self.aquifer.as_mut() {
            Some((k, aq)) if *k == section_key => aq,
            _ => {
                &mut self
                    .aquifer
                    .insert((section_key, Self::make_aquifer(generator, x, z)))
                    .1
            }
        };
        let preliminary = self
            .preliminary
            .get_or_insert_with(|| Self::make_preliminary(generator));
        aquifer.skip_sampling_above_y_cached(preliminary)
    }

    #[expect(clippy::too_many_arguments)]
    #[inline]
    fn sample_state_with_parts<'b>(
        default_block: &'static BlockState,
        fluid_sampler: &StandardChunkFluidLevelSampler,
        router: &mut ChunkNoiseRouter<'b>,
        aquifer: Option<(
            &mut WorldAquiferSampler,
            &mut SurfaceHeightEstimateSampler<'b>,
        )>,
        skip_above_y: i32,
        x: i32,
        y: i32,
        z: i32,
        density: f32,
    ) -> &'static BlockState {
        if density > 0.0 {
            return default_block;
        }
        if y > skip_above_y {
            return fluid_sampler
                .get_fluid_level(x, y, z)
                .get_block(y)
                .default_state;
        }
        if let Some((aquifer, preliminary)) = aquifer {
            aquifer
                .apply(router, &Vector3::new(x, y, z), density, preliminary)
                .0
                .unwrap_or(default_block)
        } else {
            fluid_sampler
                .get_fluid_level(x, y, z)
                .get_block(y)
                .default_state
        }
    }

    fn ensure_column_sampled(&mut self, x: i32, z: i32) {
        if self.columns.contains_key(&(x, z)) {
            return;
        }

        let generator = self.generator;
        let settings = generator.settings;
        let shape = &settings.shape;
        let min_y = i32::from(shape.min_y);
        let skip_above_y = if settings.aquifers_enabled {
            self.ensure_aquifer_for(x, z)
        } else {
            i32::MIN
        };

        let volume = DensityVolume::with_block_step(1, shape.height as usize, 1, x, min_y, z);
        let router = self
            .router
            .get_or_insert_with(|| Self::make_router(generator));
        let mut density = DensityBuffer::acquire(&volume);
        router.final_density_volume(&mut density, &volume);

        let mut aquifer_parts = if settings.aquifers_enabled {
            self.aquifer
                .as_mut()
                .map(|(_, aq)| aq)
                .zip(self.preliminary.as_mut())
        } else {
            None
        };

        let mut blocks = Vec::with_capacity(volume.size_y);
        for y in 0..volume.size_y {
            let block_y = volume.block_y(y);
            let index = volume.index_unchecked(0, y, 0);
            blocks.push(Self::sample_state_with_parts(
                generator.default_block,
                &self.fluid_sampler,
                router,
                aquifer_parts.as_mut().map(|(a, p)| (&mut **a, &mut **p)),
                skip_above_y,
                x,
                block_y,
                z,
                density[index],
            ));
        }
        self.columns.insert((x, z), (min_y, blocks));
    }

    fn sample_column(&mut self, x: i32, z: i32, ocean_floor: bool) -> i32 {
        if let Some((min_y, blocks)) = self.columns.get(&(x, z)) {
            let min_y = *min_y;
            for (idx, &state) in blocks.iter().enumerate().rev() {
                let block_y = min_y + idx as i32;
                if if ocean_floor {
                    blocks_movement(state, BlockId::from_state_id(state.id))
                } else {
                    !state.is_air()
                } {
                    return block_y + 1;
                }
            }
            return min_y;
        }

        let generator = self.generator;
        let settings = generator.settings;
        let shape = &settings.shape;
        let min_y = i32::from(shape.min_y);
        let max_y_excl = min_y + i32::from(shape.height);
        let sea_level = settings.sea_level.clamp(min_y, max_y_excl);
        let skip_above_y = if settings.aquifers_enabled {
            self.ensure_aquifer_for(x, z)
        } else {
            i32::MIN
        };

        // When aquifers cannot alter blocks at `sea_level - 1`, `default_fluid` is guaranteed
        // non-air at `sea_level - 1`, so WORLD_SURFACE_WG cannot go below `sea_level`.
        let stop_y = if !ocean_floor && !self.default_fluid_is_air && skip_above_y < sea_level - 1 {
            sea_level
        } else {
            min_y
        };

        let router = self
            .router
            .get_or_insert_with(|| Self::make_router(generator));
        let mut aquifer_parts = if settings.aquifers_enabled {
            self.aquifer
                .as_mut()
                .map(|(_, aq)| aq)
                .zip(self.preliminary.as_mut())
        } else {
            None
        };

        let band_height = (i32::from(shape.vertical_cell_block_count()) * 4).max(1);
        let mut band_top = max_y_excl;
        let mut first_non_air: Option<i32> = None;

        while band_top > stop_y {
            let band_start = (band_top - band_height).max(stop_y);
            let span_y = (band_top - band_start) as usize;
            let volume = DensityVolume::with_block_step(1, span_y, 1, x, band_start, z);
            let mut density = DensityBuffer::acquire(&volume);
            router.final_density_volume(&mut density, &volume);

            for idx in (0..span_y).rev() {
                let block_y = band_start + idx as i32;
                let state = Self::sample_state_with_parts(
                    generator.default_block,
                    &self.fluid_sampler,
                    router,
                    aquifer_parts.as_mut().map(|(a, p)| (&mut **a, &mut **p)),
                    skip_above_y,
                    x,
                    block_y,
                    z,
                    density[idx],
                );
                let non_air = !state.is_air();
                if !non_air {
                    continue;
                }
                let solid = blocks_movement(state, BlockId::from_state_id(state.id));
                if !ocean_floor {
                    if solid {
                        self.ocean_floor_heights.entry((x, z)).or_insert(block_y);
                    }
                    return block_y + 1;
                }
                first_non_air.get_or_insert(block_y + 1);
                if solid {
                    self.heights
                        .entry((x, z))
                        .or_insert(first_non_air.unwrap_or(block_y + 1));
                    return block_y + 1;
                }
            }
            band_top = band_start;
        }

        if !ocean_floor && stop_y > min_y {
            return stop_y;
        }
        if ocean_floor && let Some(surface) = first_non_air {
            self.heights.entry((x, z)).or_insert(surface);
        }
        min_y
    }

    pub fn highest_block(&mut self, x: i32, z: i32, block: &Block) -> Option<i32> {
        self.ensure_column_sampled(x, z);
        let (min_y, states) = self.columns.get(&(x, z))?;
        states
            .iter()
            .rposition(|state| Block::from_state_id(state.id).id == block.id)
            .map(|index| min_y + index as i32 + 1)
    }

    /// One-shot top-down column scan for [`crate::generation::generator::WorldGenerator::noise_column_top`].
    /// Stops at the first matching block without storing the full column.
    #[must_use]
    pub fn highest_block_direct(
        generator: &VanillaGenerator,
        x: i32,
        z: i32,
        block: &Block,
    ) -> Option<i32> {
        let settings = generator.settings;
        let shape = &settings.shape;
        let fluid_sampler = StandardChunkFluidLevelSampler::new(
            FluidLevel::new(
                settings.sea_level,
                Block::from_state_id(settings.default_fluid.id),
            ),
            FluidLevel::new(-54, &Block::LAVA),
        );
        let mut router = Self::make_router(generator);
        let mut preliminary = settings
            .aquifers_enabled
            .then(|| Self::make_preliminary(generator));
        let mut aquifer = settings
            .aquifers_enabled
            .then(|| Self::make_aquifer(generator, x, z));
        let skip_above_y = match (&mut aquifer, &mut preliminary) {
            (Some(aq), Some(pre)) => aq.skip_sampling_above_y_cached(pre),
            _ => i32::MIN,
        };

        let min_y = i32::from(shape.min_y);
        let max_y_excl = min_y + i32::from(shape.height);
        let band_height = (i32::from(shape.vertical_cell_block_count()) * 4).max(1);
        let mut band_top = max_y_excl;

        while band_top > min_y {
            let band_start = (band_top - band_height).max(min_y);
            let span_y = (band_top - band_start) as usize;
            let volume = DensityVolume::with_block_step(1, span_y, 1, x, band_start, z);
            let mut density = DensityBuffer::acquire(&volume);
            router.final_density_volume(&mut density, &volume);

            for idx in (0..span_y).rev() {
                let block_y = band_start + idx as i32;
                let state = Self::sample_state_with_parts(
                    generator.default_block,
                    &fluid_sampler,
                    &mut router,
                    aquifer.as_mut().zip(preliminary.as_mut()),
                    skip_above_y,
                    x,
                    block_y,
                    z,
                    density[idx],
                );
                if Block::from_state_id(state.id).id == block.id {
                    return Some(block_y + 1);
                }
            }
            band_top = band_start;
        }
        None
    }
}

impl HeightSampler for NoiseHeightSampler<'_> {
    fn estimate_height(&mut self, block_x: i32, block_z: i32) -> i32 {
        let key = (block_x, block_z);
        if let Some(height) = self.heights.get(&key) {
            return *height;
        }
        let height = self.sample_column(block_x, block_z, false);
        self.heights.insert(key, height);
        height
    }

    fn estimate_ocean_floor_height(&mut self, block_x: i32, block_z: i32) -> i32 {
        let key = (block_x, block_z);
        if let Some(height) = self.ocean_floor_heights.get(&key) {
            return *height;
        }
        // Vanilla's structure helper asks for the highest occupied block, while
        // heightmaps store the first free block above it.
        let height = self.sample_column(block_x, block_z, true) - 1;
        self.ocean_floor_heights.insert(key, height);
        height
    }

    fn sample_column_block(
        &mut self,
        block_x: i32,
        block_z: i32,
        y: i32,
    ) -> Option<&'static BlockState> {
        self.ensure_column_sampled(block_x, block_z);
        let (min_y, blocks) = self.columns.get(&(block_x, block_z))?;
        let idx = y - *min_y;
        if idx >= 0 && (idx as usize) < blocks.len() {
            Some(blocks[idx as usize])
        } else {
            Some(Block::AIR.default_state)
        }
    }
}

#[cfg(test)]
mod tests {
    use pumpkin_data::{
        Block, BlockId, block_properties::blocks_movement, chunk::Biome, dimension::Dimension,
    };
    use pumpkin_util::math::vector3::Vector3;

    use crate::{
        biome::{BiomeSupplier, MultiNoiseBiomeSupplier},
        generation::{
            Seed, biome_coords,
            generator::{GeneratorInit, VanillaGenerator},
            noise::{
                ChunkNoiseGenerator,
                aquifer_sampler::FluidLevel,
                router::{
                    density_volume::DensityVolume,
                    multi_noise_sampler::MultiNoiseSampler,
                    surface_height_sampler::{
                        SurfaceHeightEstimateSampler, SurfaceHeightSamplerBuilderOptions,
                    },
                },
            },
            proto_chunk::StandardChunkFluidLevelSampler,
            structure::{height_sampler::NoiseHeightSampler, structures::HeightSampler},
        },
    };

    fn reference_column_heights(generator: &VanillaGenerator, x: i32, z: i32) -> (i32, i32) {
        let settings = generator.settings;
        let shape = &settings.shape;
        let mut preliminary = SurfaceHeightEstimateSampler::generate(
            &generator.base_router.surface_estimator,
            &SurfaceHeightSamplerBuilderOptions::new(
                i32::from(shape.min_y),
                i32::from(shape.max_y()),
                shape.vertical_cell_block_count() as usize,
            ),
        );
        let fluid_sampler = StandardChunkFluidLevelSampler::new(
            FluidLevel::new(
                settings.sea_level,
                Block::from_state_id(settings.default_fluid.id),
            ),
            FluidLevel::new(-54, &Block::LAVA),
        );
        let min_y = i32::from(shape.min_y);
        let volume = DensityVolume::with_block_step(1, shape.height as usize, 1, x, min_y, z);
        let mut noise = ChunkNoiseGenerator::new(
            &generator.base_router.noise,
            &generator.random_config,
            volume,
            shape,
            fluid_sampler,
            settings.aquifers_enabled,
            false,
            Vec::new(),
            Vec::new(),
            None,
        );
        let densities = noise.sample_density();
        let mut surface = min_y;
        let mut ocean_floor = min_y - 1;
        let mut found_surface = false;
        let mut found_floor = false;
        for y in (0..volume.size_y).rev() {
            let block_y = volume.block_y(y);
            let index = volume.index_unchecked(0, y, 0);
            let state = noise
                .sample_block_state(
                    &generator.random_config.ore_random_deriver,
                    &Vector3::new(x, block_y, z),
                    densities.density[index],
                    densities.vein_sample(index).as_ref(),
                    &mut preliminary,
                )
                .0
                .unwrap_or(generator.default_block);
            if !found_surface && !state.is_air() {
                surface = block_y + 1;
                found_surface = true;
            }
            if !found_floor && blocks_movement(state, BlockId::from_state_id(state.id)) {
                ocean_floor = block_y;
                found_floor = true;
            }
            if found_surface && found_floor {
                break;
            }
        }
        (surface, ocean_floor)
    }

    #[test]
    fn fast_height_sampler_matches_full_column_scan() {
        for (seed, dimension) in [
            (0, Dimension::OVERWORLD),
            (12345, Dimension::OVERWORLD),
            (12345, Dimension::THE_NETHER),
            (12345, Dimension::THE_END),
        ] {
            let dim_name = dimension.minecraft_name;
            let generator = VanillaGenerator::new(Seed(seed), dimension);
            let mut fast = NoiseHeightSampler::new(&generator);

            for (x, z) in [
                (0, 0),
                (7, 7),
                (-1597, 1219),
                (64, -128),
                (-312, 419),
                (1024, -768),
                (2345, 1987),
                (-4096, -2048),
                (1760, -1360),
                (-2016, -1696),
            ] {
                let (ref_surface, ref_floor) = reference_column_heights(&generator, x, z);
                assert_eq!(
                    fast.estimate_height(x, z),
                    ref_surface,
                    "surface mismatch at ({x}, {z}) in {dim_name} seed {seed}"
                );
                assert_eq!(
                    fast.estimate_ocean_floor_height(x, z),
                    ref_floor,
                    "ocean floor mismatch at ({x}, {z}) in {dim_name} seed {seed}"
                );
                assert_eq!(
                    NoiseHeightSampler::highest_block_direct(&generator, x, z, &Block::STONE),
                    fast.highest_block(x, z, &Block::STONE),
                    "highest_block_direct mismatch at ({x}, {z}) in {dim_name} seed {seed}"
                );
            }
        }
    }

    #[test]
    fn overworld_column_biome_precheck_never_false_rejects() {
        let generator = VanillaGenerator::new(Seed(12345), Dimension::OVERWORLD);
        let mut sampler = MultiNoiseSampler::generate(&generator.base_router.multi_noise);
        let allowed_sets: [&[&Biome]; 5] = [
            &[&Biome::DARK_FOREST],
            &[&Biome::SWAMP],
            &[&Biome::PLAINS, &Biome::MEADOW],
            &[&Biome::DEEP_OCEAN, &Biome::DEEP_COLD_OCEAN],
            &[&Biome::DRIPSTONE_CAVES, &Biome::PLAINS],
        ];

        for bx in (-40..=40).step_by(7) {
            for bz in (-40..=40).step_by(7) {
                for allowed in allowed_sets {
                    let allowed_ids: Vec<u16> = allowed.iter().map(|b| u16::from(b.id)).collect();
                    let can_match = MultiNoiseBiomeSupplier::OVERWORLD.column_can_match_biomes(
                        bx,
                        bz,
                        &allowed_ids,
                        &mut sampler,
                    );
                    if can_match == Some(false) {
                        for block_y in (-64..=320).step_by(16) {
                            let biome = MultiNoiseBiomeSupplier::OVERWORLD.biome(
                                bx,
                                biome_coords::from_block(block_y),
                                bz,
                                &mut sampler,
                            );
                            assert!(
                                !allowed_ids.contains(&u16::from(biome.id)),
                                "false rejection at biome ({bx}, {bz}) y={block_y}: found {:?}",
                                biome.registry_id
                            );
                        }
                    }
                }
            }
        }
    }
}
