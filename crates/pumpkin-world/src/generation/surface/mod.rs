use pumpkin_data::{
    Block, BlockStateId,
    chunk::Biome,
    material_rule::{
        AboveYMaterialCondition, MaterialCondition, NoiseThresholdMaterialCondition,
        NotMaterialCondition, StoneDepthMaterialCondition, VerticalGradientMaterialCondition,
        WaterMaterialCondition,
    },
};
use pumpkin_util::{
    math::{lerp2, vertical_surface_type::VerticalSurfaceType},
    random::{RandomImpl, xoroshiro128::XoroshiroSplitter},
};

use terrain::SurfaceTerrainBuilder;

use crate::{
    ProtoChunk,
    generation::{positions::chunk_pos, section_coords},
};

use super::{
    noise::perlin::DoublePerlinNoiseSampler,
    noise::router::{
        chunk_noise_router::ChunkVeinRouter,
        density_volume::{DensityBuffer, DensityVolume},
        proto_noise_router::DoublePerlinNoiseBuilder,
        surface_height_sampler::SurfaceHeightEstimateSampler,
    },
};

pub mod rule;
pub mod terrain;

const DIMENSION_MIN_Y: i32 = -2032;
const WAY_BELOW_MIN_Y: i32 = DIMENSION_MIN_Y << 4;

pub struct MaterialRuleContext<'a> {
    pub min_y: i8,
    pub height: u16,
    pub random_deriver: &'a XoroshiroSplitter,
    pub legacy_random_source: bool,
    pub world_seed: u64,
    pub(super) fluid_height: i32,
    pub block_pos_x: i32,
    pub block_pos_y: i32,
    pub block_pos_z: i32,
    pub biome: Option<&'static Biome>,
    pub(crate) surface_biomes:
        Option<&'a crate::chunk_system::generation_cache::SurfaceBiomeNeighborhood>,
    pub run_depth: i32,
    pub secondary_depth: f32,
    packed_chunk_pos: i64,
    estimated_surface_heights: [i32; 4],
    last_unique_horizontal_pos_value: i64,
    last_est_heiht_unique_horizontal_pos_value: i64,
    unique_horizontal_pos_value: i64,
    surface_min_y: i32,
    pub surface_noise: &'a DoublePerlinNoiseSampler,
    pub secondary_noise: &'a DoublePerlinNoiseSampler,
    pub stone_depth_below: i32,
    pub stone_depth_above: i32,
    ceiling_min: i32,
    pub(crate) default_block_id: BlockStateId,
    pub(crate) default_is_solid: bool,
    pub terrain_builder: &'a SurfaceTerrainBuilder,
    pub sea_level: i32,
    pub(super) steep_material_condition: Option<bool>,
    pub(super) computed_steep_condition: Option<bool>,
    pub(super) column_temperature_noise: Option<f32>,
    pub(super) column_frozen_ocean_warm: Option<bool>,
    /// Noise samplers built by [`test_noise_threshold`], keyed by noise parameter id.
    ///
    /// Building one is expensive and only depends on `random_deriver`, so they are
    /// reused for the lifetime of the context. Surface rules reference very few
    /// distinct noises, so a linear scan beats hashing here.
    noise_threshold_samplers: Vec<NoiseThresholdSampler>,
    /// Cached `XoroshiroSplitter` instances for `VerticalGradientMaterialCondition`,
    /// keyed by `(random_lo, random_hi)`. Overworld uses only 2 (bedrock & deepslate).
    vertical_gradient_splitters: Vec<(u64, u64, XoroshiroSplitter)>,
    pub vein_context: Option<&'a mut VeinContext<'a>>,
}

struct NoiseThresholdSampler {
    id: usize,
    sampler: DoublePerlinNoiseSampler,
    position: [i32; 3],
    value: f32,
}

pub struct VeinContext<'a> {
    pub volume: DensityVolume,
    pub vein_toggle: DensityBuffer,
    pub vein_ridged: Option<DensityBuffer>,
    pub router: ChunkVeinRouter<'a>,
    pub ore_random_deriver: &'a XoroshiroSplitter,
    /// Per-column bitmask over `y - volume.min_block_y` where `vein_toggle` passes
    /// the copper (`0..50`) or iron (`-60..-8`) density threshold.
    pub col_vein_mask: [u128; 256],
}

impl VeinContext<'_> {
    #[inline]
    #[must_use]
    pub const fn col_mask(&self, local_x: i32, local_z: i32) -> u128 {
        self.col_vein_mask[(local_x as usize) + (local_z as usize) * 16]
    }
}

impl VeinContext<'_> {
    pub fn get_density(&mut self, is_iron: bool, x: i32, y: i32, z: i32) -> f32 {
        let Some(index) = self.volume.index_of_block(x, y, z) else {
            return -1.0;
        };
        let toggle = self.vein_toggle[index];
        let input = if is_iron {
            if !(-60..-8).contains(&y) {
                return -1.0;
            }
            let closest_to_bound = (-8 - y).min(y - -60) as f32;
            let edge_roundoff = (closest_to_bound.clamp(0.0, 20.0) * 0.01) - 0.2;
            -toggle - 0.4 + edge_roundoff
        } else {
            if !(0..50).contains(&y) {
                return -1.0;
            }
            let closest_to_bound = (50 - y).min(y) as f32;
            let edge_roundoff = (closest_to_bound.clamp(0.0, 20.0) * 0.01) - 0.2;
            toggle - 0.4 + edge_roundoff
        };
        if input < 0.0 {
            return -1.0;
        }
        let vein_ridged = self.vein_ridged.get_or_insert_with(|| {
            let mut ridged = DensityBuffer::acquire(&self.volume);
            self.router.vein_ridged_volume(&mut ridged, &self.volume);
            ridged
        });
        if vein_ridged[index] < 0.0 {
            return -1.0;
        }
        0.7
    }

    #[must_use]
    pub fn get_richness(&self, x: i32, y: i32, z: i32) -> f32 {
        let Some(index) = self.volume.index_of_block(x, y, z) else {
            return 0.0;
        };
        let toggle = self.vein_toggle[index];
        toggle.abs().clamp(0.4, 0.6) - 0.3
    }

    pub fn get_filler_gap(&mut self, x: i32, y: i32, z: i32) -> f32 {
        self.router
            .vein_gap(&pumpkin_util::math::vector3::Vector3::new(x, y, z))
    }
}

impl<'a> MaterialRuleContext<'a> {
    #[expect(clippy::too_many_arguments)]
    pub const fn new(
        min_y: i8,
        height: u16,
        random_deriver: &'a XoroshiroSplitter,
        legacy_random_source: bool,
        world_seed: u64,
        terrain_builder: &'a SurfaceTerrainBuilder,
        surface_noise: &'a DoublePerlinNoiseSampler,
        secondary_noise: &'a DoublePerlinNoiseSampler,
        sea_level: i32,
    ) -> Self {
        const HORIZONTAL_POS: i64 = -i64::MAX; // Vanilla
        Self {
            min_y,
            height,
            estimated_surface_heights: [0, 0, 0, 0],
            surface_min_y: 0,
            packed_chunk_pos: i64::MAX,
            unique_horizontal_pos_value: HORIZONTAL_POS - 1, // Because pre increment
            last_unique_horizontal_pos_value: HORIZONTAL_POS - 1,
            last_est_heiht_unique_horizontal_pos_value: HORIZONTAL_POS - 1,
            random_deriver,
            legacy_random_source,
            world_seed,
            terrain_builder,
            fluid_height: 0,
            block_pos_x: 0,
            block_pos_y: 0,
            block_pos_z: 0,
            biome: None,
            surface_biomes: None,
            run_depth: 0,
            secondary_depth: 0.0,
            surface_noise,
            secondary_noise,
            stone_depth_below: 0,
            stone_depth_above: 0,
            ceiling_min: i32::MAX,
            default_block_id: BlockStateId::AIR,
            default_is_solid: false,
            sea_level,
            steep_material_condition: None,
            computed_steep_condition: None,
            column_temperature_noise: None,
            column_frozen_ocean_warm: None,
            noise_threshold_samplers: Vec::new(),
            vertical_gradient_splitters: Vec::new(),
            vein_context: None,
        }
    }

    pub fn try_apply_ore_vein(
        &mut self,
        rule: &pumpkin_data::material_rule::OreVeinMaterialRule,
    ) -> Option<&'static pumpkin_data::BlockState> {
        let block_y = self.block_pos_y;
        if block_y < rule.min_y || block_y >= rule.max_y {
            return None;
        }

        let vein_context = self.vein_context.as_deref_mut()?;
        let density =
            vein_context.get_density(rule.is_iron, self.block_pos_x, block_y, self.block_pos_z);
        if density <= 0.0 {
            return None;
        }

        let mut random =
            vein_context
                .ore_random_deriver
                .split_pos(self.block_pos_x, block_y, self.block_pos_z);
        if random.next_f32() > density {
            return None;
        }

        let richness = vein_context.get_richness(self.block_pos_x, block_y, self.block_pos_z);
        if random.next_f32() < richness
            && vein_context.get_filler_gap(self.block_pos_x, block_y, self.block_pos_z) < 0.0
        {
            Some(if random.next_f32() < rule.raw_ore_chance {
                rule.raw_ore_block
            } else {
                rule.ore_block
            })
        } else {
            Some(rule.filler_block)
        }
    }

    fn sample_run_depth(&self) -> i32 {
        let noise = f64::from(self.surface_noise.sample(
            self.block_pos_x as f64,
            0.0,
            self.block_pos_z as f64,
        ));
        let rand_val = if self.legacy_random_source {
            use pumpkin_util::random::{RandomImpl, hash_block_pos, legacy_rand::LegacyRand};
            let mut root = LegacyRand::from_seed(self.world_seed);
            let factory_seed = root.next_i64() as u64;
            let pos_seed = hash_block_pos(self.block_pos_x, 0, self.block_pos_z) as u64;
            let mut rand = LegacyRand::from_seed(pos_seed ^ factory_seed);
            rand.next_f64()
        } else {
            self.random_deriver
                .split_pos(self.block_pos_x, 0, self.block_pos_z)
                .next_f64()
        };
        (noise * 2.75 + 3.0 + rand_val * 0.25) as i32
    }

    pub fn init_horizontal(&mut self, x: i32, z: i32) {
        self.unique_horizontal_pos_value += 1;
        self.block_pos_x = x;
        self.block_pos_z = z;
        self.computed_steep_condition = None;
        self.column_temperature_noise = None;
        self.column_frozen_ocean_warm = None;
        self.ceiling_min = i32::MAX;
        self.run_depth = self.sample_run_depth();
    }

    pub const fn init_vertical(
        &mut self,
        stone_depth_above: i32,
        stone_depth_below: i32,
        y: i32,
        fluid_height: i32,
    ) {
        self.block_pos_y = y;
        self.fluid_height = fluid_height;
        self.stone_depth_below = stone_depth_below;
        self.stone_depth_above = stone_depth_above;
        self.biome = None;
    }

    #[inline]
    pub(crate) const fn init_vertical_lazy_ceiling(
        &mut self,
        stone_depth_above: i32,
        y: i32,
        fluid_height: i32,
    ) {
        self.block_pos_y = y;
        self.fluid_height = fluid_height;
        self.stone_depth_below = i32::MIN;
        self.stone_depth_above = stone_depth_above;
        self.biome = None;
    }

    #[inline]
    pub(crate) fn stone_depth_below(&mut self, chunk: &ProtoChunk) -> i32 {
        if self.stone_depth_below != i32::MIN {
            return self.stone_depth_below;
        }
        self.compute_stone_depth_below(chunk)
    }

    #[cold]
    fn compute_stone_depth_below(&mut self, chunk: &ProtoChunk) -> i32 {
        let y = self.block_pos_y;
        let min_y_i32 = i32::from(self.min_y);
        if self.ceiling_min >= y {
            let local_x = self.block_pos_x & 15;
            let local_z = self.block_pos_z & 15;
            let default_block_id = self.default_block_id;
            let default_is_solid = self.default_is_solid;
            // Solid down to the floor means no ceiling, so the world bottom does not count as one.
            let mut min = WAY_BELOW_MIN_Y;
            for search_y in (min_y_i32..y).rev() {
                let search_state_id =
                    chunk.get_block_state_raw(local_x, search_y - min_y_i32, local_z);
                if default_is_solid && search_state_id == default_block_id {
                    continue;
                }
                if search_state_id == BlockStateId::AIR {
                    min = search_y + 1;
                    break;
                }
                let block_id = search_state_id.to_block_id();
                if block_id == Block::AIR.id
                    || block_id == Block::WATER.id
                    || block_id == Block::LAVA.id
                {
                    min = search_y + 1;
                    break;
                }
            }
            self.ceiling_min = min;
        }
        let depth = y - self.ceiling_min + 1;
        self.stone_depth_below = depth;
        depth
    }

    #[expect(
        clippy::panic,
        reason = "surface scheduling guarantees a complete 3x3 biome neighborhood"
    )]
    pub fn get_biome(&mut self, chunk: &ProtoChunk) -> &'static Biome {
        if let Some(biome) = self.biome {
            return biome;
        }
        let biome = if let Some(surface_biomes) = self.surface_biomes {
            if let Some(single_id) = surface_biomes.single_biome() {
                Biome::from_id(single_id).unwrap_or(&Biome::PLAINS)
            } else {
                let Some(biome_id) = chunk.get_terrain_gen_biome_id_from_neighborhood(
                    surface_biomes,
                    self.block_pos_x,
                    self.block_pos_y,
                    self.block_pos_z,
                ) else {
                    panic!("surface biome neighborhood must cover fuzzy biome lookup");
                };
                Biome::from_id(biome_id).unwrap_or(&Biome::PLAINS)
            }
        } else {
            chunk.get_terrain_gen_biome(self.block_pos_x, self.block_pos_y, self.block_pos_z)
        };
        self.biome = Some(biome);
        biome
    }

    pub fn get_secondary_depth(&mut self) -> f32 {
        if self.last_unique_horizontal_pos_value != self.unique_horizontal_pos_value {
            self.last_unique_horizontal_pos_value = self.unique_horizontal_pos_value;
            self.secondary_depth =
                self.secondary_noise
                    .sample(self.block_pos_x as f64, 0.0, self.block_pos_z as f64);
        }
        self.secondary_depth
    }

    pub const fn set_steep_material_condition(&mut self, steep: bool) {
        self.steep_material_condition = Some(steep);
    }
}

#[inline]
pub fn test_condition(
    condition: &MaterialCondition,
    chunk: &mut ProtoChunk,
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> bool {
    match condition {
        MaterialCondition::Biome(biome) => {
            BiomeMaterialCondition::test(biome.biome_is, chunk, context)
        }
        MaterialCondition::NoiseThreshold(noise_threshold) => {
            test_noise_threshold(noise_threshold, 0, context)
        }
        MaterialCondition::NoiseThreshold3d(noise_threshold) => {
            test_noise_threshold(noise_threshold, context.block_pos_y, context)
        }
        MaterialCondition::VerticalGradient(vertical_gradient) => {
            test_vertical_gradient(vertical_gradient, context)
        }
        MaterialCondition::YAbove(above_y) => test_above_y_material(above_y, context),
        MaterialCondition::Water(water) => test_water_material(water, context),
        MaterialCondition::Temperature => {
            let biome = context.get_biome(chunk);
            biome.weather.compute_temperature_cached(
                f64::from(context.block_pos_x),
                context.block_pos_y,
                f64::from(context.block_pos_z),
                context.sea_level,
                &mut context.column_temperature_noise,
                &mut context.column_frozen_ocean_warm,
            ) < 0.15f32
        }
        MaterialCondition::Steep => {
            if let Some(steep) = context.steep_material_condition {
                steep
            } else {
                *context.computed_steep_condition.get_or_insert_with(|| {
                    steep_material_condition(chunk, context.block_pos_x, context.block_pos_z)
                })
            }
        }
        MaterialCondition::Not(not) => {
            test_not_material(not, chunk, context, surface_height_estimate_sampler)
        }
        MaterialCondition::Hole(_hole) => HoleMaterialCondition::test(context),
        MaterialCondition::AbovePreliminarySurface(_above) => {
            SurfaceMaterialCondition::test(context, surface_height_estimate_sampler)
        }
        MaterialCondition::StoneDepth(stone_depth) => test_stone_depth(stone_depth, context),
    }
}

#[must_use]
pub fn steep_material_condition(chunk: &ProtoChunk, block_x: i32, block_z: i32) -> bool {
    let local_x = block_x & 15;
    let local_z = block_z & 15;

    let local_z_sub = 0.max(local_z - 1);
    let local_z_add = 15.min(local_z + 1);

    let sub_height = chunk.top_block_height_exclusive(local_x, local_z_sub);
    let add_height = chunk.top_block_height_exclusive(local_x, local_z_add);

    if add_height >= sub_height + 4 {
        return true;
    }

    let local_x_sub = 0.max(local_x - 1);
    let local_x_add = 15.min(local_x + 1);

    let sub_height = chunk.top_block_height_exclusive(local_x_sub, local_z);
    let add_height = chunk.top_block_height_exclusive(local_x_add, local_z);

    sub_height >= add_height + 4
}

pub struct HoleMaterialCondition;

impl HoleMaterialCondition {
    pub const fn test(context: &MaterialRuleContext) -> bool {
        context.run_depth <= 0
    }
}

#[inline]
pub const fn test_above_y_material(
    condition: &AboveYMaterialCondition,
    context: &MaterialRuleContext,
) -> bool {
    context.block_pos_y
        + if condition.add_stone_depth {
            context.stone_depth_above
        } else {
            0
        }
        >= condition
            .anchor
            .resolve_y(context.min_y as i16, context.height, context.sea_level)
            + context.run_depth * condition.surface_depth_multiplier
}

pub fn test_not_material(
    condition: &NotMaterialCondition,
    chunk: &mut ProtoChunk,
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> bool {
    !test_condition(
        condition.invert,
        chunk,
        context,
        surface_height_estimate_sampler,
    )
}

pub struct SurfaceMaterialCondition;

impl SurfaceMaterialCondition {
    pub fn test(
        context: &mut MaterialRuleContext,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) -> bool {
        context.block_pos_y >= estimate_surface_height(context, surface_height_estimate_sampler)
    }
}

pub fn estimate_surface_height(
    context: &mut MaterialRuleContext,
    surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
) -> i32 {
    if context.last_est_heiht_unique_horizontal_pos_value != context.unique_horizontal_pos_value {
        context.last_est_heiht_unique_horizontal_pos_value = context.unique_horizontal_pos_value;
        let x = section_coords::block_to_section(context.block_pos_x);
        let z = section_coords::block_to_section(context.block_pos_z);
        let packed = chunk_pos::packed(x as u64, z as u64) as i64;
        if context.packed_chunk_pos != packed {
            context.packed_chunk_pos = packed;
            context.estimated_surface_heights = surface_height_estimate_sampler
                .estimate_chunk_corners(
                    section_coords::section_to_block(x),
                    section_coords::section_to_block(z),
                );
        }
        let surface = lerp2(
            ((context.block_pos_x & 15) as f32 / 16.0) as f64,
            ((context.block_pos_z & 15) as f32 / 16.0) as f64,
            context.estimated_surface_heights[0] as f64,
            context.estimated_surface_heights[1] as f64,
            context.estimated_surface_heights[2] as f64,
            context.estimated_surface_heights[3] as f64,
        )
        .floor() as i32;
        context.surface_min_y = surface.saturating_add(context.run_depth) - 8;
    }
    context.surface_min_y
}

pub struct BiomeMaterialCondition;

impl BiomeMaterialCondition {
    #[inline]
    pub fn test(
        biome_is: &[&'static Biome],
        chunk: &ProtoChunk,
        context: &mut MaterialRuleContext,
    ) -> bool {
        if let Some(current) = context.biome {
            return biome_is.iter().any(|b| b.id == current.id);
        }
        if let Some(surface_biomes) = context.surface_biomes {
            if let Some(single_id) = surface_biomes.single_biome() {
                return biome_is.iter().any(|b| b.id == single_id);
            }
            if !biome_is.iter().any(|b| surface_biomes.contains_biome(b.id)) {
                return false;
            }
        }
        let current = context.get_biome(chunk);
        biome_is.iter().any(|b| b.id == current.id)
    }
}

pub(super) fn test_noise_threshold(
    condition: &NoiseThresholdMaterialCondition,
    y: i32,
    context: &mut MaterialRuleContext,
) -> bool {
    let position = [context.block_pos_x, y, context.block_pos_z];
    let [x, y, z] = position.map(f64::from);
    let cached = context
        .noise_threshold_samplers
        .iter()
        .position(|noise| noise.id == condition.noise.id);
    let index = cached.unwrap_or_else(|| {
        let sampler = DoublePerlinNoiseBuilder::get_noise_sampler(
            context.random_deriver,
            context.legacy_random_source,
            context.world_seed,
            condition.noise,
        );
        context
            .noise_threshold_samplers
            .push(NoiseThresholdSampler {
                id: condition.noise.id,
                value: sampler.sample(x, y, z),
                sampler,
                position,
            });
        context.noise_threshold_samplers.len() - 1
    });
    let cache = &mut context.noise_threshold_samplers[index];
    if cache.position != position {
        cache.value = cache.sampler.sample(x, y, z);
        cache.position = position;
    }
    let value = f64::from(cache.value);
    value >= condition.min_threshold && value <= condition.max_threshold
}

#[inline]
pub fn test_stone_depth(
    condition: &StoneDepthMaterialCondition,
    context: &mut MaterialRuleContext,
) -> bool {
    let stone_depth = match &condition.surface_type {
        VerticalSurfaceType::Ceiling => context.stone_depth_below,
        VerticalSurfaceType::Floor => context.stone_depth_above,
    };
    let depth = if condition.add_surface_depth {
        context.run_depth
    } else {
        0
    };
    let depth_range = if condition.secondary_depth_range == 0 {
        0
    } else {
        let sec = f64::from(context.get_secondary_depth());
        (f64::midpoint(sec, 1.0) * f64::from(condition.secondary_depth_range)) as i32
    };
    stone_depth <= 1 + condition.offset + depth + depth_range
}

#[inline]
pub const fn test_water_material(
    condition: &WaterMaterialCondition,
    context: &MaterialRuleContext,
) -> bool {
    context.fluid_height == i32::MIN
        || context.block_pos_y
            + (if condition.add_stone_depth {
                context.stone_depth_above
            } else {
                0
            })
            >= context.fluid_height
                + condition.offset
                + context.run_depth * condition.surface_depth_multiplier
}

// random_deriver: ThreadLocal<RefCell<LruCache<usize, RandomDeriver>>>,

#[inline]
pub fn test_vertical_gradient(
    condition: &VerticalGradientMaterialCondition,
    context: &mut MaterialRuleContext,
) -> bool {
    let true_at = condition.true_at_and_below.resolve_y(
        context.min_y as i16,
        context.height,
        context.sea_level,
    );
    let false_at = condition.false_at_and_above.resolve_y(
        context.min_y as i16,
        context.height,
        context.sea_level,
    );

    let block_y = context.block_pos_y;
    if block_y <= true_at {
        return true;
    }
    if block_y >= false_at {
        return false;
    }
    let mapped = 1.0 - f64::from(block_y - true_at) / f64::from(false_at - true_at);
    if context.legacy_random_source {
        use pumpkin_util::random::{RandomImpl, hash_block_pos, legacy_rand::LegacyRand};
        let mut root = LegacyRand::from_seed(context.world_seed);
        let root_seed = root.next_i64();
        let mut derived =
            LegacyRand::from_seed((i64::from(condition.random_hash) ^ root_seed) as u64);
        let derived_seed = derived.next_i64() as u64;
        let pos_seed = hash_block_pos(context.block_pos_x, block_y, context.block_pos_z) as u64;
        let mut block_rand = LegacyRand::from_seed(pos_seed ^ derived_seed);
        f64::from(block_rand.next_f32()) < mapped
    } else {
        let lo = condition.random_lo;
        let hi = condition.random_hi;
        let idx = if let Some(pos) = context
            .vertical_gradient_splitters
            .iter()
            .position(|(k_lo, k_hi, _)| *k_lo == lo && *k_hi == hi)
        {
            pos
        } else {
            let splitter = context
                .random_deriver
                .from_lo_and_hi(lo, hi)
                .next_splitter();
            context.vertical_gradient_splitters.push((lo, hi, splitter));
            context.vertical_gradient_splitters.len() - 1
        };
        let mut random = context.vertical_gradient_splitters[idx].2.split_pos(
            context.block_pos_x,
            block_y,
            context.block_pos_z,
        );
        f64::from(random.next_f32()) < mapped
    }
}
