pub mod aquifer_sampler;
pub mod ore_sampler;
pub mod perlin;
pub mod router;

use pumpkin_data::{Block, BlockState, noise_settings::GenerationShapeConfig};
use pumpkin_util::{math::vector3::Vector3, random::xoroshiro128::XoroshiroSplitter};

use crate::generation::{
    noise::{
        aquifer_sampler::{
            AquiferSampler, AquiferSamplerImpl, SeaLevelAquiferSampler, WorldAquiferSampler,
        },
        ore_sampler::OreVeinSampler,
    },
    proto_chunk::StandardChunkFluidLevelSampler,
    section_coords,
};

use super::{
    GlobalRandomConfig,
    noise::router::{
        chunk_density_function::ChunkNoiseFunctionBuilderOptions,
        chunk_noise_router::ChunkNoiseRouter,
        density_volume::{DensityBuffer, DensityVolume},
        proto_noise_router::ProtoNoiseRouter,
        surface_height_sampler::SurfaceHeightEstimateSampler,
    },
};

pub const LAVA_BLOCK: Block = Block::LAVA;
pub const WATER_BLOCK: Block = Block::WATER;

pub const CHUNK_DIM: u8 = 16;

pub struct VeinSample {
    pub toggle: f32,
    pub ridged: f32,
}

pub struct ChunkDensities {
    pub density: DensityBuffer,
    veins: Option<[DensityBuffer; 2]>,
}

impl ChunkDensities {
    #[inline]
    #[must_use]
    pub const fn has_veins(&self) -> bool {
        self.veins.is_some()
    }

    #[must_use]
    pub fn vein_sample(&self, index: usize) -> Option<VeinSample> {
        self.veins.as_ref().map(|[toggle, ridged]| VeinSample {
            toggle: toggle[index],
            ridged: ridged[index],
        })
    }
}

pub enum BlockStateSampler {
    Aquifer(AquiferSampler),
    Ore(OreVeinSampler),
}

impl BlockStateSampler {
    pub fn sample(
        &mut self,
        router: &mut ChunkNoiseRouter,
        ore_random_deriver: &XoroshiroSplitter,
        pos: &Vector3<i32>,
        density: f32,
        veins: Option<&VeinSample>,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> (Option<&'static BlockState>, bool) {
        match self {
            Self::Aquifer(aquifer) => aquifer.apply(router, pos, density, height_estimator),
            Self::Ore(ore) => (
                veins.and_then(|veins| ore.sample(router, ore_random_deriver, pos, veins)),
                false,
            ),
        }
    }
}

pub struct ChainedBlockStateSampler {
    pub(crate) samplers: Box<[BlockStateSampler]>,
}

impl ChainedBlockStateSampler {
    #[must_use]
    pub const fn new(samplers: Box<[BlockStateSampler]>) -> Self {
        Self { samplers }
    }

    fn sample(
        &mut self,
        router: &mut ChunkNoiseRouter,
        ore_random_deriver: &XoroshiroSplitter,
        pos: &Vector3<i32>,
        density: f32,
        veins: Option<&VeinSample>,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> (Option<&'static BlockState>, bool) {
        for sampler in &mut self.samplers {
            let result = sampler.sample(
                router,
                ore_random_deriver,
                pos,
                density,
                veins,
                height_estimator,
            );
            if result.0.is_some() {
                return result;
            }
        }
        (None, false)
    }
}

pub struct ChunkNoiseGenerator<'a> {
    pub state_sampler: ChainedBlockStateSampler,
    generation_shape: &'a GenerationShapeConfig,
    volume: DensityVolume,
    ore_veins: bool,
    pub router: ChunkNoiseRouter<'a>,
}

impl<'a> ChunkNoiseGenerator<'a> {
    #[expect(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        noise_router_base: &'a ProtoNoiseRouter,
        random_config: &GlobalRandomConfig,
        volume: DensityVolume,
        generation_shape: &'a GenerationShapeConfig,
        level_sampler: StandardChunkFluidLevelSampler,
        aquifers: bool,
        ore_veins: bool,
        beardifier_structures: Vec<
            crate::generation::noise::router::density_function::beardifier::BeardifierStructure,
        >,
        beardifier_junctions: Vec<
            crate::generation::noise::router::density_function::beardifier::BeardifierJunction,
        >,
        affected_box: Option<pumpkin_util::math::block_box::BlockBox>,
    ) -> Self {
        let builder_options = ChunkNoiseFunctionBuilderOptions::new(
            beardifier_structures,
            beardifier_junctions,
            affected_box,
        );

        let aquifer_sampler = if aquifers {
            let section_x = section_coords::block_to_section(volume.min_block_x);
            let section_z = section_coords::block_to_section(volume.min_block_z);
            AquiferSampler::Aquifer(WorldAquiferSampler::new(
                section_x,
                section_z,
                &random_config.aquifer_random_deriver,
                generation_shape.min_y,
                generation_shape.height,
                level_sampler,
            ))
        } else {
            AquiferSampler::SeaLevel(SeaLevelAquiferSampler::new(level_sampler))
        };

        let samplers: Box<[BlockStateSampler]> = if ore_veins {
            Box::new([
                BlockStateSampler::Aquifer(aquifer_sampler),
                BlockStateSampler::Ore(OreVeinSampler),
            ])
        } else {
            Box::new([BlockStateSampler::Aquifer(aquifer_sampler)])
        };
        let state_sampler = ChainedBlockStateSampler::new(samplers);

        let router = if ore_veins {
            ChunkNoiseRouter::generate(noise_router_base, &builder_options)
        } else {
            ChunkNoiseRouter::generate_without_veins(noise_router_base, &builder_options)
        };

        Self {
            state_sampler,
            generation_shape,
            volume,
            ore_veins,
            router,
        }
    }

    #[must_use]
    pub const fn volume(&self) -> &DensityVolume {
        &self.volume
    }

    #[must_use]
    pub const fn vertical_cell_block_count(&self) -> u8 {
        self.generation_shape.vertical_cell_block_count()
    }

    pub fn sample_density(&mut self) -> ChunkDensities {
        let volume = self.volume;
        self.sample_density_volume(&volume)
    }

    pub fn sample_density_volume(&mut self, volume: &DensityVolume) -> ChunkDensities {
        let mut density = DensityBuffer::acquire(volume);
        self.router.final_density_volume(&mut density, volume);
        let veins = (self.ore_veins
            && volume.min_block_y <= crate::generation::noise::ore_sampler::vein_type::MAX_Y
            && volume.max_block_y() >= crate::generation::noise::ore_sampler::vein_type::MIN_Y)
            .then(|| {
                let mut toggle = DensityBuffer::acquire(volume);
                self.router.vein_toggle_volume(&mut toggle, volume);
                let has_vein = toggle.iter().any(|&v| v.abs() >= 0.4);
                has_vein.then(|| {
                    let mut ridged = DensityBuffer::acquire(volume);
                    self.router.vein_ridged_volume(&mut ridged, volume);
                    [toggle, ridged]
                })
            })
            .flatten();
        ChunkDensities { density, veins }
    }

    #[inline]
    #[must_use]
    pub fn always_air_above_y(
        &mut self,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> Option<i32> {
        let is_standard = self
            .state_sampler
            .samplers
            .iter()
            .all(|s| matches!(s, BlockStateSampler::Aquifer(_) | BlockStateSampler::Ore(_)));
        if !is_standard {
            return None;
        }
        match self.state_sampler.samplers.first_mut() {
            Some(BlockStateSampler::Aquifer(aq)) => Some(aq.always_air_above_y(height_estimator)),
            _ => None,
        }
    }

    #[inline]
    #[must_use]
    pub fn positive_density_is_default_without_veins(&self) -> bool {
        self.state_sampler
            .samplers
            .iter()
            .all(|s| matches!(s, BlockStateSampler::Aquifer(_) | BlockStateSampler::Ore(_)))
    }

    pub fn sample_block_state(
        &mut self,
        ore_random_deriver: &XoroshiroSplitter,
        pos: &Vector3<i32>,
        density: f32,
        veins: Option<&VeinSample>,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> (Option<&'static BlockState>, bool) {
        self.state_sampler.sample(
            &mut self.router,
            ore_random_deriver,
            pos,
            density,
            veins,
            height_estimator,
        )
    }

    #[inline]
    #[must_use]
    pub const fn min_y(&self) -> i8 {
        self.generation_shape.min_y
    }

    #[inline]
    #[must_use]
    pub const fn height(&self) -> u16 {
        self.generation_shape.height
    }

    #[must_use]
    pub fn into_aquifer(self) -> Option<Box<WorldAquiferSampler>> {
        for sampler in self.state_sampler.samplers {
            if let BlockStateSampler::Aquifer(AquiferSampler::Aquifer(aquifer)) = sampler {
                return Some(Box::new(aquifer));
            }
        }
        None
    }
}
