use pumpkin_data::BlockState;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::material_rule::MaterialRule;
use pumpkin_data::noise_router::BaseNoiseRouters;
use pumpkin_data::noise_settings::NoiseSettings;

use super::noise::router::proto_noise_router::ProtoNoiseRouters;
use crate::generation::proto_chunk::TerrainCache;
use crate::generation::{GlobalRandomConfig, Seed};

pub mod biome_finder;
pub mod structure_finder;

pub trait GeneratorInit {
    fn new(seed: Seed, dimension: Dimension) -> Self;
}

use pumpkin_data::structures::{StructureKeys, StructurePlacementCalculator, StructureSet};
use rustc_hash::{FxHashMap, FxHashSet};

use std::sync::Arc;

static DISABLED_STRUCTURE_SETS: std::sync::LazyLock<std::sync::RwLock<FxHashSet<String>>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(FxHashSet::default()));

/// Startup mod registration may exclude a set without changing its registry identity.
pub fn disable_structure_set(id: &str) {
    let id = id.strip_prefix("minecraft:").unwrap_or(id);
    DISABLED_STRUCTURE_SETS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(id.to_owned());
}

use crate::chunk_system::StagedChunkEnum;
use crate::generation::proto_chunk::ProtoChunk;

pub mod flat;

#[derive(Clone, Debug)]
pub struct FlatLayer {
    pub block: String,
    pub height: i32,
}

pub trait CustomChunkGenerator: Send + Sync {
    fn dimension(&self) -> &Dimension;
    fn seed(&self) -> u64;
    fn default_block(&self) -> &'static BlockState {
        pumpkin_data::Block::AIR.default_state
    }
    fn biome_mixer_seed(&self) -> i64 {
        0
    }
    fn global_structure_cache(
        &self,
    ) -> Option<&crate::generation::structure::placement::GlobalStructureCache> {
        None
    }

    fn step_to_biomes(&self, chunk: &mut ProtoChunk) {
        chunk.stage = StagedChunkEnum::Biomes;
    }

    fn step_to_noise(&self, chunk: &mut ProtoChunk) {
        chunk.stage = StagedChunkEnum::Noise;
    }

    fn step_to_surface(&self, chunk: &mut ProtoChunk) {
        chunk.stage = StagedChunkEnum::Surface;
    }

    fn step_to_carvers(&self, chunk: &mut ProtoChunk) {
        chunk.snapshot_wg_heightmaps();
        chunk.stage = StagedChunkEnum::Carvers;
    }

    fn step_to_features(
        &self,
        cache: &mut crate::chunk_system::generation_cache::Cache,
        _block_registry: &dyn crate::world::WorldPortalExt,
    ) {
        let mid = ((cache.size * cache.size) >> 1) as usize;
        cache.chunks[mid].get_proto_chunk_mut().stage = StagedChunkEnum::Features;
    }

    fn set_structure_starts(&self, _chunk: &mut ProtoChunk) {}
    fn set_structure_references(&self, _chunk: &mut ProtoChunk) {}
}

pub enum WorldGenerator {
    Noise(Box<VanillaGenerator>),
    Flat(Box<flat::FlatGenerator>),
    Custom(Arc<dyn CustomChunkGenerator>),
}

impl WorldGenerator {
    #[must_use]
    pub fn dimension(&self) -> &Dimension {
        match self {
            Self::Noise(noise_gen) => &noise_gen.dimension,
            Self::Flat(flat_gen) => &flat_gen.dimension,
            Self::Custom(custom_gen) => custom_gen.dimension(),
        }
    }

    /// Clears transient worldgen caches (structure starts) when generation is idle.
    pub fn clear_transient_caches(&self) {
        if let Self::Noise(noise_gen) = self {
            noise_gen.global_structure_cache.clear_structure_starts();
        }
    }

    #[must_use]
    pub fn seed(&self) -> u64 {
        match self {
            Self::Noise(noise_gen) => noise_gen.random_config.seed,
            Self::Flat(flat_gen) => flat_gen.seed,
            Self::Custom(custom_gen) => custom_gen.seed(),
        }
    }

    /// First Y above the highest matching block in an ungenerated noise column.
    #[must_use]
    pub fn noise_column_top(&self, x: i32, z: i32, block: &pumpkin_data::Block) -> Option<i32> {
        let Self::Noise(generator) = self else {
            return None;
        };
        super::structure::height_sampler::NoiseHeightSampler::highest_block_direct(
            generator, x, z, block,
        )
    }

    #[must_use]
    pub fn biome_mixer_seed(&self) -> i64 {
        match self {
            Self::Noise(generator) => generator.biome_mixer_seed,
            Self::Flat(generator) => crate::biome::hash_seed(generator.seed),
            Self::Custom(generator) => generator.biome_mixer_seed(),
        }
    }

    /// See [`VanillaGenerator::can_locate_structure`]. Other generators keep every structure.
    #[must_use]
    pub fn can_locate_structure(&self, set_index: usize, key: StructureKeys) -> bool {
        match self {
            Self::Noise(noise_gen) => noise_gen.can_locate_structure(set_index, key),
            Self::Flat(_) | Self::Custom(_) => true,
        }
    }

    /// Whether a piece of one of the `wanted` structures covers `pos`. Only noise worlds
    /// generate structures.
    #[must_use]
    pub fn has_structure_piece_at(
        &self,
        pos: pumpkin_util::math::position::BlockPos,
        wanted: &[StructureKeys],
    ) -> bool {
        match self {
            Self::Noise(noise_gen) => noise_gen.has_structure_piece_at(pos, wanted),
            Self::Flat(_) | Self::Custom(_) => false,
        }
    }

    #[must_use]
    pub fn global_structure_cache(
        &self,
    ) -> Option<&crate::generation::structure::placement::GlobalStructureCache> {
        match self {
            Self::Noise(noise_gen) => Some(&noise_gen.global_structure_cache),
            Self::Flat(_) => None,
            Self::Custom(custom_gen) => custom_gen.global_structure_cache(),
        }
    }

    #[must_use]
    pub fn find_spawn_position(&self) -> pumpkin_util::math::position::BlockPos {
        match self {
            Self::Noise(noise_gen) => noise_gen.find_spawn_position(),
            _ => pumpkin_util::math::position::BlockPos::ZERO,
        }
    }
}

pub struct VanillaGenerator {
    pub random_config: GlobalRandomConfig,
    pub base_router: ProtoNoiseRouters,
    pub dimension: Dimension,
    pub settings: &'static NoiseSettings,
    pub surface_rule: &'static MaterialRule,
    pub biome_supplier: crate::biome::ActiveBiomeSupplier,
    pub biome_mixer_seed: i64,

    pub terrain_cache: TerrainCache,

    pub default_block: &'static BlockState,

    pub global_structure_cache: crate::generation::structure::placement::GlobalStructureCache,
    pub structure_calculator: StructurePlacementCalculator,
    pub structure_allowed_biomes: FxHashMap<usize, Vec<u16>>,
    pub enabled_structure_sets: FxHashSet<usize>,
    pub uniform_carvers: Option<&'static [&'static pumpkin_data::carver::CarverConfig]>,
    carver_biome_cache: Option<Box<[std::sync::atomic::AtomicU64]>>,
    pub possible_biomes: FxHashSet<u16>,
    pub(crate) feature_order: Option<super::feature_order::FeatureOrder>,
    pub(crate) native_surface_rules: Option<super::native_biomes::SurfaceRules>,
}

impl VanillaGenerator {
    /// Whether `/locate` may look for `key` through the set at `set_index`, like vanilla
    /// `ChunkGeneratorStructureState.getPlacementsForStructure`: the set has to generate in
    /// this dimension and one of the structure's own biomes has to be possible here.
    #[must_use]
    pub fn can_locate_structure(&self, set_index: usize, key: StructureKeys) -> bool {
        self.enabled_structure_sets.contains(&set_index)
            && ProtoChunk::structure_biomes(key)
                .iter()
                .any(|biome| self.possible_biomes.contains(biome))
    }

    /// Whether a piece of one of the `wanted` structures covers `pos`.
    #[must_use]
    pub fn has_structure_piece_at(
        &self,
        pos: pumpkin_util::math::position::BlockPos,
        wanted: &[StructureKeys],
    ) -> bool {
        let dimension = &self.dimension;
        let bottom_y = dimension.min_y as i8;
        let shape = self
            .settings
            .shape
            .trim_height(bottom_y, (dimension.min_y + dimension.height) as u16);
        let min_y = i32::from(shape.min_y.max(bottom_y));
        let height = shape.height.min(dimension.height as u16);
        ProtoChunk::structure_references_in_chunk(
            self,
            pos.0.x >> 4,
            pos.0.z >> 4,
            min_y,
            height,
            |key| wanted.contains(&key),
        )
        .iter()
        .any(|(_, collector)| {
            collector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pieces
                .iter()
                .any(|piece| piece.bounding_box().contains_pos(&pos.0))
        })
    }

    /// Computes the world spawn position using only the dimension's multi-noise router,
    /// avoiding full `VanillaGenerator` construction (terrain noise, surface rules, structure caches).
    #[must_use]
    pub fn find_spawn_position_for_seed(
        seed: Seed,
        dimension: &Dimension,
    ) -> pumpkin_util::math::position::BlockPos {
        let settings = NoiseSettings::from_dimension(dimension);
        if settings.spawn_target.is_empty() {
            return pumpkin_util::math::position::BlockPos::ZERO;
        }
        let random_config = GlobalRandomConfig::new(seed.0, settings.legacy_random_source);
        let base = BaseNoiseRouters::from_dimension(dimension);
        let multi_noise = ProtoNoiseRouters::generate_multi_noise(base, &random_config);
        let mut sampler =
            crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler::generate(
                &multi_noise,
            );
        crate::biome::position_finder::SpawnFinder::find_spawn_position(
            settings.spawn_target,
            &mut sampler,
        )
    }

    #[must_use]
    pub fn find_spawn_position(&self) -> pumpkin_util::math::position::BlockPos {
        if self.settings.spawn_target.is_empty() {
            return pumpkin_util::math::position::BlockPos::ZERO;
        }
        let mut sampler =
            crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler::generate(
                &self.base_router.multi_noise,
            );
        crate::biome::position_finder::SpawnFinder::find_spawn_position(
            self.settings.spawn_target,
            &mut sampler,
        )
    }

    #[must_use]
    pub fn new_with_settings(
        seed: Seed,
        dimension: Dimension,
        settings_name: Option<&str>,
    ) -> Self {
        Self::new_with_all_settings(seed, dimension, settings_name, None, None)
    }

    #[must_use]
    pub fn new_with_all_settings(
        seed: Seed,
        dimension: Dimension,
        settings_name: Option<&str>,
        biome_source: Option<&crate::world_info::BiomeSource>,
        structure_overrides: Option<&[String]>,
    ) -> Self {
        Self::new_with_runtime_settings(
            seed,
            dimension,
            settings_name,
            biome_source,
            structure_overrides,
            None,
        )
    }

    pub(crate) fn new_with_runtime_settings(
        seed: Seed,
        dimension: Dimension,
        settings_name: Option<&str>,
        biome_source: Option<&crate::world_info::BiomeSource>,
        structure_overrides: Option<&[String]>,
        runtime: Option<&super::worldgen_overrides::RuntimeNoiseSettings>,
    ) -> Self {
        let settings = runtime.map_or_else(
            || {
                settings_name
                    .and_then(NoiseSettings::from_name)
                    .unwrap_or_else(|| NoiseSettings::from_dimension(&dimension))
            },
            |runtime| runtime.settings,
        );
        let surface_rule = runtime
            .and_then(|runtime| runtime.surface_rule)
            .or_else(|| settings_name.and_then(MaterialRule::from_name))
            .unwrap_or_else(|| MaterialRule::from_dimension(&dimension));
        let biome_supplier =
            crate::biome::ActiveBiomeSupplier::from_biome_source(biome_source, &dimension)
                .with_native(seed.0, dimension.minecraft_name);
        let random_config = GlobalRandomConfig::new(seed.0, settings.legacy_random_source);

        let base = runtime.map_or_else(
            || {
                settings_name
                    .and_then(BaseNoiseRouters::from_name)
                    .unwrap_or_else(|| BaseNoiseRouters::from_dimension(&dimension))
            },
            |runtime| &runtime.router,
        );
        let terrain_cache = TerrainCache::from_random(&random_config);

        let base_router = ProtoNoiseRouters::generate(base, &random_config);

        let mut structure_allowed_biomes = FxHashMap::default();
        for (i, set) in StructureSet::all().iter().enumerate() {
            structure_allowed_biomes.insert(
                i,
                crate::generation::proto_chunk::ProtoChunk::get_allowed_biomes(set),
            );
        }

        let possible_biomes = biome_supplier.possible_biomes();
        let uniform_carvers = Self::uniform_carvers_for(&possible_biomes);
        let disabled = DISABLED_STRUCTURE_SETS
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let enabled_structure_sets = StructureSet::names()
            .iter()
            .enumerate()
            .filter_map(|(index, &name)| {
                let has_biomes = structure_allowed_biomes[&index]
                    .iter()
                    .any(|biome| possible_biomes.contains(biome));
                let selected = structure_overrides.is_none_or(|overrides| {
                    overrides
                        .iter()
                        .any(|value| value.strip_prefix("minecraft:").unwrap_or(value) == name)
                });
                (has_biomes && selected && !disabled.contains(name)).then_some(index)
            })
            .collect();

        let default_rings = (dimension == Dimension::OVERWORLD).then(|| {
            match &StructureSet::STRONGHOLDS.placement.placement_type {
                pumpkin_data::structures::StructurePlacementType::ConcentricRings(rings) => rings,
                pumpkin_data::structures::StructurePlacementType::RandomSpread(_) => unreachable!(),
            }
        });
        let global_structure_cache =
            crate::generation::structure::placement::GlobalStructureCache::for_generator(
                seed.0 as i64,
                default_rings,
                &base_router.multi_noise,
                biome_supplier,
            );

        Self {
            native_surface_rules: super::native_biomes::SurfaceRules::for_dimension(
                dimension.minecraft_name,
            ),
            random_config,
            base_router,
            dimension,
            settings,
            surface_rule,
            biome_supplier,
            biome_mixer_seed: crate::biome::hash_seed(seed.0),
            terrain_cache,
            default_block: settings.default_block,
            global_structure_cache,
            structure_calculator: StructurePlacementCalculator::new(seed.0 as i64),
            structure_allowed_biomes,
            enabled_structure_sets,
            carver_biome_cache: uniform_carvers.is_none().then(|| {
                (0..CARVER_BIOME_CACHE_LEN)
                    .map(|_| std::sync::atomic::AtomicU64::new(0))
                    .collect::<Vec<_>>()
                    .into_boxed_slice()
            }),
            uniform_carvers,
            feature_order: super::feature_order::FeatureOrder::for_source(
                &biome_supplier,
                biome_source,
                &possible_biomes,
            ),
            possible_biomes,
        }
    }

    pub(crate) fn carver_biome_at<'a>(
        &'a self,
        carver_x: i32,
        carver_z: i32,
        sampler: &mut Option<
            crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler<'a>,
        >,
    ) -> &'static pumpkin_data::chunk::Biome {
        use std::sync::atomic::Ordering;
        use crate::biome::BiomeSupplier;
        use crate::generation::{biome_coords, section_coords};

        let in_range = carver_x.unsigned_abs() < CARVER_COORD_LIMIT
            && carver_z.unsigned_abs() < CARVER_COORD_LIMIT;
        let tag = if in_range {
            let ux = (i64::from(carver_x) & CARVER_COORD_MASK) as u64;
            let uz = (i64::from(carver_z) & CARVER_COORD_MASK) as u64;
            (ux << 36) | (uz << 9) | (1u64 << 8)
        } else {
            0
        };
        let slot = (((carver_x as usize) & CARVER_TILE_MASK) << CARVER_TILE_BITS)
            | ((carver_z as usize) & CARVER_TILE_MASK);

        if in_range
            && let Some(cache) = &self.carver_biome_cache
        {
            let entry = cache[slot].load(Ordering::Relaxed);
            if (entry & !0xFF) == tag
                && let Some(biome) = pumpkin_data::chunk::Biome::from_id(entry as u8)
            {
                return biome;
            }
        }

        let sampler = sampler.get_or_insert_with(|| {
            crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler::generate(
                &self.base_router.multi_noise,
            )
        });
        let biome = self.biome_supplier.biome(
            biome_coords::from_block(section_coords::section_to_block(carver_x)),
            0,
            biome_coords::from_block(section_coords::section_to_block(carver_z)),
            sampler,
        );
        if in_range
            && let Some(cache) = &self.carver_biome_cache
        {
            cache[slot].store(tag | u64::from(biome.id), Ordering::Relaxed);
        }
        biome
    }

    fn uniform_carvers_for(
        possible_biomes: &FxHashSet<u16>,
    ) -> Option<&'static [&'static pumpkin_data::carver::CarverConfig]> {
        let mut iter = possible_biomes
            .iter()
            .filter_map(|&id| pumpkin_data::chunk::Biome::from_id(id as u8).map(|b| b.carvers));
        iter.next().map_or(Some(&[][..]), |first| {
            iter.all(|carvers| {
                std::ptr::eq(first, carvers)
                    || (first.len() == carvers.len()
                        && first
                            .iter()
                            .zip(carvers.iter())
                            .all(|(&a, &b)| std::ptr::eq(a, b)))
            })
            .then_some(first)
        })
    }
}

impl GeneratorInit for VanillaGenerator {
    fn new(seed: Seed, dimension: Dimension) -> Self {
        Self::new_with_settings(seed, dimension, None)
    }
}

const CARVER_TILE_BITS: usize = 7;
const CARVER_TILE_MASK: usize = (1 << CARVER_TILE_BITS) - 1;
const CARVER_BIOME_CACHE_LEN: usize = 1 << (CARVER_TILE_BITS * 2);
const CARVER_COORD_LIMIT: u32 = 1 << 26;
const CARVER_COORD_MASK: i64 = (1i64 << 27) - 1;
