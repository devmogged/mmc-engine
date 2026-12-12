pub mod canyon;
pub mod cave;
pub mod mask;

use crate::ProtoChunk;
use crate::biome::BiomeSupplier;
use crate::generation::GlobalRandomConfig;
use crate::generation::generator::VanillaGenerator;
use crate::generation::noise::aquifer_sampler::CarverAquiferSampler;
use crate::generation::noise::perlin::DoublePerlinNoiseSampler;
use crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler;
use crate::generation::noise::router::surface_height_sampler::{
    SurfaceHeightEstimateSampler, SurfaceHeightSamplerBuilderOptions,
};
use crate::generation::surface::rule::try_apply_material_rule;
use crate::generation::surface::terrain::SurfaceTerrainBuilder;
use crate::generation::surface::{MaterialRuleContext, steep_material_condition};
use crate::generation::{biome_coords, section_coords};
use pumpkin_data::block_state::BlockState;
use pumpkin_data::carver::{CarverAdditionalConfig, CarverConfig};
#[cfg(test)]
use pumpkin_data::dimension::Dimension;
use pumpkin_data::material_rule::MaterialRule;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::random::{RandomGenerator, RandomImpl};

pub struct CarverBlockIds {
    pub air: &'static BlockState,
    pub cave_air: &'static BlockState,
    pub lava: &'static BlockState,
    pub dirt: &'static BlockState,
    pub grass_block: &'static BlockState,
    pub mycelium: &'static BlockState,
}

impl Default for CarverBlockIds {
    fn default() -> Self {
        Self::new()
    }
}

impl CarverBlockIds {
    #[must_use]
    pub fn new() -> Self {
        Self {
            air: pumpkin_data::Block::AIR.default_state,
            cave_air: pumpkin_data::Block::CAVE_AIR.default_state,
            lava: pumpkin_data::Block::LAVA.default_state,
            dirt: pumpkin_data::Block::DIRT.default_state,
            grass_block: pumpkin_data::Block::GRASS_BLOCK.default_state,
            mycelium: pumpkin_data::Block::MYCELIUM.default_state,
        }
    }
}

pub struct CarvingContext<'a> {
    pub min_y: i8,
    pub height: u16,
    pub random_config: &'a GlobalRandomConfig,
    pub surface_noise: &'a DoublePerlinNoiseSampler,
    pub secondary_noise: &'a DoublePerlinNoiseSampler,
    pub terrain_builder: &'a SurfaceTerrainBuilder,
    pub sea_level: i32,
    pub default_block: &'static BlockState,
    pub default_fluid: &'static BlockState,
    pub surface_rule: &'a MaterialRule,
    pub surface_height_sampler: SurfaceHeightEstimateSampler<'a>,
    pub carver_aquifer: Option<CarverAquiferSampler<'a>>,
}

pub struct CarveRun<'a, 'b> {
    pub ctx: &'a mut CarvingContext<'b>,
    pub chunk: &'a mut ProtoChunk,
    pub ids: CarverBlockIds,
}

impl CarvingContext<'_> {
    pub fn top_material(
        &mut self,
        chunk: &mut ProtoChunk,
        x: i32,
        y: i32,
        z: i32,
        under_fluid: bool,
        steep: bool,
    ) -> Option<&'static BlockState> {
        let mut context = MaterialRuleContext::new(
            self.min_y,
            self.height,
            &self.random_config.base_random_deriver,
            self.random_config.legacy_random_source,
            self.random_config.seed,
            self.terrain_builder,
            self.surface_noise,
            self.secondary_noise,
            self.sea_level,
        );
        context.init_horizontal(x, z);
        context.set_steep_material_condition(steep);
        context.init_vertical(1, 1, y, if under_fluid { y + 1 } else { i32::MIN });

        try_apply_material_rule(
            self.surface_rule,
            chunk,
            &mut context,
            &mut self.surface_height_sampler,
        )
    }
}

pub trait CarverOutput {
    fn carve(&mut self, x: usize, y: i32, z: usize);
    fn min_y(&self) -> i32;
    fn max_y(&self) -> i32;
}

#[must_use]
pub fn can_reach(
    chunk_pos: &Vector2<i32>,
    x: f64,
    z: f64,
    current_step: i32,
    total_steps: i32,
    thickness: f32,
) -> bool {
    let x_mid = (chunk_pos.x << 4) as f64 + 8.0;
    let z_mid = (chunk_pos.y << 4) as f64 + 8.0;
    let xd = x - x_mid;
    let zd = z - z_mid;
    let remaining = (total_steps - current_step) as f64;
    let rr = (thickness + 2.0 + 16.0) as f64;
    (xd * xd + zd * zd) - (remaining * remaining) <= rr * rr
}

#[allow(clippy::too_many_arguments)]
pub fn carve_ellipsoid<O, S>(
    chunk_pos: &Vector2<i32>,
    x: f64,
    y: f64,
    z: f64,
    horizontal_radius: f64,
    vertical_radius: f64,
    output: &mut O,
    skip_checker: S,
) where
    O: CarverOutput + ?Sized,
    S: Fn(f64, f64, f64, i32) -> bool,
{
    let center_x = (chunk_pos.x << 4) as f64 + 8.0;
    let center_z = (chunk_pos.y << 4) as f64 + 8.0;
    let max_delta = 16.0 + horizontal_radius * 2.0;

    if (x - center_x).abs() > max_delta || (z - center_z).abs() > max_delta {
        return;
    }

    let chunk_min_x = chunk_pos.x << 4;
    let chunk_min_z = chunk_pos.y << 4;

    let raw_min_x = ((x - horizontal_radius).floor() as i32 - chunk_min_x) - 1;
    let raw_max_x = (x + horizontal_radius).floor() as i32 - chunk_min_x;
    if raw_max_x < 0 || raw_min_x > 15 {
        return;
    }
    let raw_min_z = ((z - horizontal_radius).floor() as i32 - chunk_min_z) - 1;
    let raw_max_z = (z + horizontal_radius).floor() as i32 - chunk_min_z;
    if raw_max_z < 0 || raw_min_z > 15 {
        return;
    }

    let min_y = ((y - vertical_radius).floor() as i32 - 1).max(output.min_y());
    let max_y = ((y + vertical_radius).floor() as i32 + 1).min(output.max_y());
    if min_y >= max_y {
        return;
    }

    let min_x_index = raw_min_x.max(0) as usize;
    let max_x_index = raw_max_x.min(15) as usize;
    let min_z_index = raw_min_z.max(0) as usize;
    let max_z_index = raw_max_z.min(15) as usize;

    let inv_hr = 1.0 / horizontal_radius;
    let inv_vr = 1.0 / vertical_radius;

    for x_index in min_x_index..=max_x_index {
        let world_x = chunk_min_x + x_index as i32;
        let xd = (world_x as f64 + 0.5 - x) * inv_hr;
        let xd2 = xd * xd;
        if xd2 >= 1.0 {
            continue;
        }

        for z_index in min_z_index..=max_z_index {
            let world_z = chunk_min_z + z_index as i32;
            let zd = (world_z as f64 + 0.5 - z) * inv_hr;

            if xd2 + zd * zd < 1.0 {
                for world_y in (min_y + 1..=max_y).rev() {
                    let yd = (world_y as f64 - 0.5 - y) * inv_vr;
                    if !skip_checker(xd, yd, zd, world_y) {
                        output.carve(x_index, world_y, z_index);
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn carve_cave_ellipsoid<O: CarverOutput + ?Sized>(
    chunk_pos: &Vector2<i32>,
    x: f64,
    y: f64,
    z: f64,
    horizontal_radius: f64,
    vertical_radius: f64,
    floor_level: f64,
    output: &mut O,
) {
    let center_x = (chunk_pos.x << 4) as f64 + 8.0;
    let center_z = (chunk_pos.y << 4) as f64 + 8.0;
    let max_delta = 16.0 + horizontal_radius * 2.0;

    if (x - center_x).abs() > max_delta || (z - center_z).abs() > max_delta {
        return;
    }

    let chunk_min_x = chunk_pos.x << 4;
    let chunk_min_z = chunk_pos.y << 4;

    let raw_min_x = ((x - horizontal_radius).floor() as i32 - chunk_min_x) - 1;
    let raw_max_x = (x + horizontal_radius).floor() as i32 - chunk_min_x;
    if raw_max_x < 0 || raw_min_x > 15 {
        return;
    }
    let raw_min_z = ((z - horizontal_radius).floor() as i32 - chunk_min_z) - 1;
    let raw_max_z = (z + horizontal_radius).floor() as i32 - chunk_min_z;
    if raw_max_z < 0 || raw_min_z > 15 {
        return;
    }

    let min_y = ((y - vertical_radius).floor() as i32 - 1).max(output.min_y());
    let max_y = ((y + vertical_radius).floor() as i32 + 1).min(output.max_y());
    if min_y >= max_y {
        return;
    }

    let min_x_index = raw_min_x.max(0) as usize;
    let max_x_index = raw_max_x.min(15) as usize;
    let min_z_index = raw_min_z.max(0) as usize;
    let max_z_index = raw_max_z.min(15) as usize;

    let inv_hr = 1.0 / horizontal_radius;
    let inv_vr = 1.0 / vertical_radius;
    let min_y_bound = min_y + 1;

    for x_index in min_x_index..=max_x_index {
        let world_x = chunk_min_x + x_index as i32;
        let xd = (world_x as f64 + 0.5 - x) * inv_hr;
        let xd2 = xd * xd;
        if xd2 >= 1.0 {
            continue;
        }

        for z_index in min_z_index..=max_z_index {
            let world_z = chunk_min_z + z_index as i32;
            let zd = (world_z as f64 + 0.5 - z) * inv_hr;
            let horiz2 = xd2 + zd * zd;

            if horiz2 < 1.0 {
                let max_yd = (1.0 - horiz2).sqrt();
                let yd_lo = floor_level.max(-max_yd);
                if yd_lo >= max_yd {
                    continue;
                }
                let col_min_y =
                    ((yd_lo * vertical_radius + y + 0.5).floor() as i32).max(min_y_bound);
                let col_max_y = ((max_yd * vertical_radius + y + 0.5).ceil() as i32).min(max_y);
                for world_y in (col_min_y..=col_max_y).rev() {
                    let yd = (world_y as f64 - 0.5 - y) * inv_vr;
                    if yd > floor_level && horiz2 + yd * yd < 1.0 {
                        output.carve(x_index, world_y, z_index);
                    }
                }
            }
        }
    }
}

pub trait Carver {
    #[allow(clippy::too_many_arguments)]
    fn carve<O: CarverOutput + ?Sized>(
        &self,
        config: &CarverConfig,
        output: &mut O,
        random: &mut RandomGenerator,
        chunk_pos: &Vector2<i32>,
        carver_chunk_pos: &Vector2<i32>,
        min_gen_y: i8,
        gen_depth: u16,
        sea_level: i32,
        legacy_random_source: bool,
    );
}

#[derive(Clone, Copy)]
struct LargeFeatureSeedScaler {
    seed: i64,
    x_scale: i64,
    z_scale: i64,
}

impl LargeFeatureSeedScaler {
    fn new(seed: u64) -> Self {
        let mut random = pumpkin_util::random::legacy_rand::LegacyRand::from_seed(seed);
        let x_scale = random.next_i64();
        let z_scale = random.next_i64();
        Self {
            seed: seed as i64,
            x_scale,
            z_scale,
        }
    }

    #[inline]
    const fn seed_for(self, chunk_x: i32, chunk_z: i32) -> u64 {
        ((chunk_x as i64).wrapping_mul(self.x_scale)
            ^ (chunk_z as i64).wrapping_mul(self.z_scale)
            ^ self.seed) as u64
    }
}

thread_local! {
    static CARVING_MASK_SCRATCH: std::cell::RefCell<mask::CarvingMask> =
        const { std::cell::RefCell::new(mask::CarvingMask::empty()) };
}

/// Releases the pooled carving mask buffer cached on the calling thread.
pub(crate) fn clear_thread_local_carving_mask() {
    let _ = CARVING_MASK_SCRATCH.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = mask::CarvingMask::empty();
        }
    });
}

#[allow(clippy::too_many_lines)]
pub fn carve(chunk: &mut ProtoChunk, generator: &VanillaGenerator) {
    let existing_height_cache = std::mem::take(&mut chunk.surface_height_cache);
    let existing_aquifer = chunk.aquifer_sampler.take();

    if let Some(uniform_carvers) = generator.uniform_carvers
        && uniform_carvers.is_empty()
    {
        return;
    }

    // Vanilla applyCarvers uses a range of 8 chunks (17x17 area)
    let radius = 8;
    let chunk_x = chunk.x;
    let chunk_z = chunk.z;
    let chunk_pos = Vector2::new(chunk_x, chunk_z);

    let supplier: &dyn BiomeSupplier = &generator.biome_supplier;
    let mut multi_noise_sampler = generator
        .uniform_carvers
        .is_none()
        .then(|| MultiNoiseSampler::generate(&generator.base_router.multi_noise));

    let generation_shape = &generator.settings.shape;
    let min_gen_y = generation_shape.min_y;
    let gen_depth = generation_shape.height;
    let protected_blocks_on_top = 7;
    let min_y = min_gen_y as i32 + 1;
    let max_y = (min_gen_y as i32 + gen_depth as i32 - 1) - protected_blocks_on_top;
    let mut mask = CARVING_MASK_SCRATCH.with(|cell| {
        let mut m = cell.borrow_mut();
        std::mem::replace(&mut *m, mask::CarvingMask::empty())
    });
    mask.reset(min_y, max_y);

    let cave_carver = cave::CaveCarver;
    let canyon_carver = canyon::CanyonCarver;
    // Precompute LCG multipliers for the first 4 carver indices (Overworld has 2-3 carvers),
    // avoiding 289 * N LegacyRand initializations per chunk.
    let base_seed = generator.random_config.seed;
    let seed_scalers = [
        LargeFeatureSeedScaler::new(base_seed),
        LargeFeatureSeedScaler::new(base_seed + 1),
        LargeFeatureSeedScaler::new(base_seed + 2),
        LargeFeatureSeedScaler::new(base_seed + 3),
    ];

    for dx in -radius..=radius {
        for dz in -radius..=radius {
            let carver_x = chunk_x + dx;
            let carver_z = chunk_z + dz;
            let carver_chunk_pos = Vector2::new(carver_x, carver_z);

            let carvers = generator.uniform_carvers.unwrap_or_else(|| {
                multi_noise_sampler.as_mut().map_or(&[][..], |sampler| {
                    supplier
                        .biome(
                            biome_coords::from_block(section_coords::section_to_block(carver_x)),
                            0,
                            biome_coords::from_block(section_coords::section_to_block(carver_z)),
                            sampler,
                        )
                        .carvers
                })
            });

            for (index, &config) in carvers.iter().enumerate() {
                let seed = seed_scalers.get(index).map_or_else(
                    || get_large_feature_seed(base_seed + index as u64, carver_x, carver_z),
                    |scaler| scaler.seed_for(carver_x, carver_z),
                );
                let mut carver_random =
                    new_carver_random(seed, generator.settings.legacy_random_source);

                if should_carve(config, &mut carver_random) {
                    match config.additional {
                        CarverAdditionalConfig::Cave(_) => {
                            cave_carver.carve(
                                config,
                                &mut mask,
                                &mut carver_random,
                                &chunk_pos,
                                &carver_chunk_pos,
                                min_gen_y,
                                gen_depth,
                                generator.settings.sea_level,
                                generator.settings.legacy_random_source,
                            );
                        }
                        CarverAdditionalConfig::Canyon(_) => {
                            canyon_carver.carve(
                                config,
                                &mut mask,
                                &mut carver_random,
                                &chunk_pos,
                                &carver_chunk_pos,
                                min_gen_y,
                                gen_depth,
                                generator.settings.sea_level,
                                generator.settings.legacy_random_source,
                            );
                        }
                    }
                }
            }
        }
    }

    if !mask.is_empty() {
        let surface_config = SurfaceHeightSamplerBuilderOptions::new(
            generation_shape.min_y as i32,
            generation_shape.max_y() as i32,
            generation_shape.vertical_cell_block_count() as usize,
        );
        let surface_height_sampler = SurfaceHeightEstimateSampler::generate_with_cache(
            &generator.base_router.surface_estimator,
            &surface_config,
            existing_height_cache,
        );
        let carver_aquifer = generator.settings.aquifers_enabled.then(|| {
            CarverAquiferSampler::new_for_carving(
                chunk_x,
                chunk_z,
                &generator.base_router,
                &generator.random_config,
                generator.settings,
                existing_aquifer,
            )
        });

        let mut context = CarvingContext {
            min_y: generator.dimension.min_y as i8,
            height: generator.dimension.logical_height as u16,
            random_config: &generator.random_config,
            surface_noise: &generator.terrain_cache.surface_noise,
            secondary_noise: &generator.terrain_cache.secondary_noise,
            terrain_builder: &generator.terrain_cache.terrain_builder,
            sea_level: generator.settings.sea_level,
            default_block: generator.settings.default_block,
            default_fluid: generator.settings.default_fluid,
            surface_rule: generator.surface_rule,
            surface_height_sampler,
            carver_aquifer,
        };

        let mut run = CarveRun {
            ctx: &mut context,
            chunk,
            ids: CarverBlockIds::new(),
        };

        apply_carving_mask(&mut run, &mask);
    }

    CARVING_MASK_SCRATCH.with(|cell| {
        *cell.borrow_mut() = mask;
    });
}

fn apply_carving_mask(run: &mut CarveRun, mask: &mask::CarvingMask) {
    let chunk_x = run.chunk.x;
    let chunk_z = run.chunk.z;
    let overworld = run.ctx.carver_aquifer.is_some();
    let bedrock_id = pumpkin_data::Block::BEDROCK.default_state.id;
    let grass_block_id = pumpkin_data::Block::GRASS_BLOCK.default_state.id;
    let mycelium_id = pumpkin_data::Block::MYCELIUM.default_state.id;

    mask.visit(|x, z, bottom_y, top_y| {
        let mut has_grass = false;
        let world_x = (chunk_x << 4) + x as i32;
        let world_z = (chunk_z << 4) + z as i32;
        for world_y in (bottom_y..=top_y).rev() {
            let current_state_id = run
                .chunk
                .get_block_state(&Vector3::new(world_x, world_y, world_z));
            if current_state_id == bedrock_id {
                continue;
            }
            if current_state_id == grass_block_id || current_state_id == mycelium_id {
                has_grass = true;
            }
            if let Some((state, should_schedule_fluid_update)) =
                overworld_carve_state(run, world_x, world_y, world_z)
            {
                place_carved_block(
                    run,
                    Vector3::new(world_x, world_y, world_z),
                    state,
                    should_schedule_fluid_update,
                    has_grass,
                    overworld,
                );
            }
        }
    });
}

fn should_carve(config: &CarverConfig, random: &mut RandomGenerator) -> bool {
    random.next_f32() <= config.probability
}

fn get_large_feature_seed(seed: u64, chunk_x: i32, chunk_z: i32) -> u64 {
    let mut random = pumpkin_util::random::legacy_rand::LegacyRand::from_seed(seed);
    let x_scale = random.next_i64();
    let z_scale = random.next_i64();
    let seed = seed as i64;
    let result =
        (chunk_x as i64).wrapping_mul(x_scale) ^ (chunk_z as i64).wrapping_mul(z_scale) ^ seed;
    result as u64
}

const fn new_carver_random(seed: u64, _non_vanilla_random: bool) -> RandomGenerator {
    RandomGenerator::Legacy(pumpkin_util::random::legacy_rand::LegacyRand::from_seed(
        seed,
    ))
}

fn carve_top_material(
    run: &mut CarveRun,
    x: i32,
    carved_y: i32,
    z: i32,
    carved_state: &'static BlockState,
    has_grass: bool,
    overworld: bool,
) {
    if !overworld || !has_grass {
        return;
    }

    let below_y = carved_y - 1;
    let below_state = run.chunk.get_block_state(&Vector3::new(x, below_y, z));
    if below_state != run.ids.dirt.id {
        return;
    }

    let steep = steep_material_condition(run.chunk, x, z);
    if let Some(top_material) =
        run.ctx
            .top_material(run.chunk, x, below_y, z, carved_state.is_liquid(), steep)
    {
        run.chunk.set_block_state(x, below_y, z, top_material);

        if top_material.is_liquid() || top_material.is_waterlogged() {
            run.chunk
                .mark_pos_for_post_processing(BlockPos::new(x, below_y, z));
        }
    }
}

fn overworld_carve_state(
    run: &mut CarveRun,
    x: i32,
    y: i32,
    z: i32,
) -> Option<(&'static BlockState, bool)> {
    if let Some(aquifer) = run.ctx.carver_aquifer.as_mut() {
        let result = aquifer.compute_with_estimator(
            &Vector3::new(x, y, z),
            0.0,
            &mut run.ctx.surface_height_sampler,
        );
        result
            .state
            .map(|state| (state, result.should_schedule_fluid_update))
    } else if y < run.ctx.sea_level {
        Some((run.ctx.default_fluid, false))
    } else {
        Some((run.ids.air, false))
    }
}

fn place_carved_block(
    run: &mut CarveRun,
    pos: Vector3<i32>,
    state: &'static BlockState,
    should_schedule_fluid_update: bool,
    has_grass: bool,
    overworld: bool,
) {
    run.chunk.set_block_state(pos.x, pos.y, pos.z, state);

    if overworld && should_schedule_fluid_update && state.is_liquid() {
        run.chunk.mark_pos_for_post_processing(BlockPos(pos));
    }

    carve_top_material(run, pos.x, pos.y, pos.z, state, has_grass, overworld);
}

#[cfg(test)]
fn with_carve_run<F>(dimension: Dimension, test: F)
where
    F: FnOnce(&mut CarveRun<'_, '_>),
{
    with_carve_run_options(dimension, None, true, test);
}

#[cfg(test)]
fn with_carve_run_options<F>(
    dimension: Dimension,
    surface_rule: Option<&MaterialRule>,
    use_carver_aquifer: bool,
    test: F,
) where
    F: FnOnce(&mut CarveRun<'_, '_>),
{
    use crate::generation::generator::{GeneratorInit, VanillaGenerator, WorldGenerator};
    use pumpkin_util::world_seed::Seed;

    let world_gen = WorldGenerator::Noise(Box::new(VanillaGenerator::new(Seed(42), dimension)));
    let WorldGenerator::Noise(generator) = &world_gen else {
        unreachable!()
    };
    let mut chunk = ProtoChunk::new(0, 0, &world_gen);

    let generation_shape = &generator.settings.shape;
    let surface_config = SurfaceHeightSamplerBuilderOptions::new(
        generation_shape.min_y as i32,
        generation_shape.max_y() as i32,
        generation_shape.vertical_cell_block_count() as usize,
    );
    let surface_height_sampler = SurfaceHeightEstimateSampler::generate(
        &generator.base_router.surface_estimator,
        &surface_config,
    );
    let carver_aquifer = use_carver_aquifer.then(|| {
        CarverAquiferSampler::new(
            chunk.x,
            chunk.z,
            &generator.base_router,
            &generator.random_config,
            generator.settings,
        )
    });
    let mut context = CarvingContext {
        min_y: generator.dimension.min_y as i8,
        height: generator.dimension.logical_height as u16,
        random_config: &generator.random_config,
        surface_noise: &generator.terrain_cache.surface_noise,
        secondary_noise: &generator.terrain_cache.secondary_noise,
        terrain_builder: &generator.terrain_cache.terrain_builder,
        sea_level: generator.settings.sea_level,
        default_block: generator.settings.default_block,
        default_fluid: generator.settings.default_fluid,
        surface_rule: surface_rule.unwrap_or(generator.surface_rule),
        surface_height_sampler,
        carver_aquifer,
    };
    let mut run = CarveRun {
        ctx: &mut context,
        chunk: &mut chunk,
        ids: CarverBlockIds::new(),
    };

    test(&mut run);
}
