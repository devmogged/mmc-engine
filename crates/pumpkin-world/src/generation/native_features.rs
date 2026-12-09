//! Startup-registered, chunk-clipped native decoration callbacks. These run
//! alongside vanilla decoration, never against a live world or a completed chunk.
pub mod configured;

use std::sync::OnceLock;

use pumpkin_data::{
    BlockStateId,
    block_properties::BLOCK_ENTITY_TYPES,
    chunk::Biome,
    structure_registry,
    tag::{RegistryKey, get_tag_ids},
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::vector3::Vector3;

use super::{
    generator::VanillaGenerator,
    noise::router::multi_noise_sampler::MultiNoiseSampler,
    proto_chunk::{GenerationCache, ProtoChunk},
    structure::{height_sampler::NoiseHeightSampler, structures::HeightSampler},
};
use crate::{biome::BiomeSupplier, chunk_system::StagedChunkEnum};

pub const MAX_RADIUS: u16 = 128;
pub const MAX_SOURCES: usize = 64;
pub const STEPS: usize = 11;

#[derive(Clone, Copy, Debug)]
pub struct Source {
    pub world_seed: u64,
    pub seed: u64,
    pub chunk_x: i32,
    pub chunk_z: i32,
    pub bottom_y: i32,
    pub top_y: i32,
}

#[derive(Clone, Copy, Debug)]
pub struct Placement {
    pub source: Source,
    pub anchor: Vector3<i32>,
    pub target_seed: u64,
    pub chunk_x: i32,
    pub chunk_z: i32,
}

pub trait Handler: Send + Sync {
    fn sources(&self, source: Source) -> Vec<Vector3<i32>>;
    fn generate(&self, region: &mut Region<'_>, placement: Placement);
}

pub struct Feature {
    pub id: String,
    pub step: u8,
    pub order: i32,
    pub radius: u16,
    pub dimensions: Vec<String>,
    /// Alternative biome IDs or datapack tag references.
    pub biomes: Vec<String>,
    /// Sample the anchor's column at the top of the dimension instead of its Y.
    pub column_biome: bool,
    /// Reject anchors above the deterministic noise-generated base surface.
    pub below_base_surface: bool,
    pub handler: Box<dyn Handler>,
}

static FEATURES: OnceLock<[Vec<Feature>; STEPS]> = OnceLock::new();

/// Install once after all startup registrations commit, before world generation.
pub fn install(features: Vec<Feature>) -> Result<(), &'static str> {
    FEATURES
        .set(ordered_steps(features)?)
        .map_err(|_| "native features already installed")
}

fn ordered_steps(mut features: Vec<Feature>) -> Result<[Vec<Feature>; STEPS], &'static str> {
    if features
        .iter()
        .any(|f| usize::from(f.step) >= STEPS || f.radius > MAX_RADIUS)
    {
        return Err("invalid native feature stage or radius");
    }
    features.sort_by(|a, b| (a.step, a.order, &a.id).cmp(&(b.step, b.order, &b.id)));
    let mut ids = rustc_hash::FxHashSet::default();
    if !features.iter().all(|f| ids.insert(f.id.as_str())) {
        return Err("duplicate native feature id");
    }
    let mut steps: [Vec<Feature>; STEPS] = Default::default();
    for feature in features {
        steps[usize::from(feature.step)].push(feature);
    }
    Ok(steps)
}

/// A borrowed generation region. Reads are limited to available carver-or-later
/// chunks in the 3x3 neighborhood; writes are clipped to the fresh center.
pub struct Region<'a> {
    cache: &'a mut dyn GenerationCache,
    noise_biome: &'a mut dyn FnMut(Vector3<i32>) -> &'static Biome,
    anchor: Vector3<i32>,
    radius: u16,
    center_x: i32,
    center_z: i32,
}

impl Region<'_> {
    fn sample_chunk(&self, x: i32, z: i32) -> Option<&ProtoChunk> {
        let (cx, cz) = (x >> 4, z >> 4);
        if cx.abs_diff(self.center_x) > 1 || cz.abs_diff(self.center_z) > 1 {
            return None;
        }
        self.cache
            .get_chunk(cx, cz)
            .filter(|chunk| chunk.stage >= StagedChunkEnum::Carvers)
    }

    #[must_use]
    pub fn read(&self, pos: Vector3<i32>) -> Option<BlockStateId> {
        if (pos.x >> 4).abs_diff(self.center_x) > 1 || (pos.z >> 4).abs_diff(self.center_z) > 1 {
            return None;
        }
        self.cache.native_feature_state(&pos)
    }

    /// Frozen post-carver world-surface height (exclusive) for available columns.
    #[must_use]
    pub fn surface_height(&self, x: i32, z: i32) -> Option<i32> {
        self.sample_chunk(x, z)
            .map(|chunk| chunk.top_block_wg_height_exclusive(x, z))
    }

    /// Frozen post-carver ocean-floor height (exclusive) for available columns.
    #[must_use]
    pub fn ocean_floor_height(&self, x: i32, z: i32) -> Option<i32> {
        self.sample_chunk(x, z)
            .map(|chunk| chunk.ocean_floor_wg_height_exclusive(x, z))
    }

    /// Live motion-blocking height in an already available generation column.
    #[must_use]
    pub fn motion_blocking_height(&self, x: i32, z: i32) -> Option<i32> {
        self.read(Vector3::new(
            x,
            i32::from(self.cache.get_center_chunk().bottom_y()),
            z,
        ))?;
        Some(self.cache.top_motion_blocking_block_height_exclusive(x, z))
    }

    /// Terrain-generation biome at an available block position.
    #[must_use]
    pub fn biome_at(&self, pos: Vector3<i32>) -> Option<&'static Biome> {
        self.read(pos)?;
        Some(self.cache.get_biome_for_terrain_gen(pos.x, pos.y, pos.z))
    }

    /// Sample the generator's undecorated biome without loading a chunk.
    #[must_use]
    pub fn noise_biome_at(&mut self, pos: Vector3<i32>) -> Option<&'static Biome> {
        let center = self.cache.get_center_chunk();
        let bottom = i32::from(center.bottom_y());
        let top = bottom + i32::from(center.height());
        if !(bottom..top).contains(&pos.y)
            || !intersects_chunk(pos.x, self.center_x, self.radius)
            || !intersects_chunk(pos.z, self.center_z, self.radius)
        {
            return None;
        }
        Some((self.noise_biome)(pos))
    }

    fn checked_replacement(
        &self,
        pos: Vector3<i32>,
        expected: u32,
        next: u32,
    ) -> Option<(BlockStateId, BlockStateId)> {
        if pos.x >> 4 != self.center_x
            || pos.z >> 4 != self.center_z
            || pos.x.abs_diff(self.anchor.x) > u32::from(self.radius)
            || pos.z.abs_diff(self.anchor.z) > u32::from(self.radius)
            || self.cache.get_center_chunk().stage != StagedChunkEnum::Carvers
        {
            return None;
        }
        let (Some(old), Some(new)) = (
            BlockStateId::from_runtime_id(expected),
            BlockStateId::from_runtime_id(next),
        ) else {
            return None;
        };
        if self.read(pos) != Some(old) {
            return None;
        }
        Some((old, new))
    }

    /// Exact state comparison, including native runtime IDs. Native content
    /// entities are initialized with default NBT; vanilla entities are protected.
    pub fn replace(&mut self, pos: Vector3<i32>, expected: u32, next: u32) -> bool {
        let Some((old, new)) = self.checked_replacement(pos, expected, next) else {
            return false;
        };
        replace_native_state(self.cache.get_center_chunk_mut(), &pos, old, new)
    }

    /// Initialize a new block entity in the fresh center chunk. The state
    /// supplies its entity type and the position supplies its coordinates.
    /// Neither an existing entity nor a pending entity record may be replaced.
    pub fn replace_with_block_entity(
        &mut self,
        pos: Vector3<i32>,
        expected: u32,
        next: u32,
        mut payload: NbtCompound,
    ) -> bool {
        let Some((old, new)) = self.checked_replacement(pos, expected, next) else {
            return false;
        };
        if old.to_state().has_block_entity()
            || pumpkin_data::content::state(old.as_u32())
                .is_some_and(|entry| entry.entity.is_some())
        {
            return false;
        }
        let id = pumpkin_data::content::state(new.as_u32()).map_or_else(
            || {
                BLOCK_ENTITY_TYPES
                    .get(new.to_state().block_entity_type as usize)
                    .map(|name| format!("minecraft:{name}"))
            },
            |entry| entry.entity.map(str::to_owned),
        );
        let Some(id) = id else {
            return false;
        };
        let chunk = self.cache.get_center_chunk_mut();
        if chunk.pending_block_entities.iter().any(|nbt| {
            nbt.get_int("x") == Some(pos.x)
                && nbt.get_int("y") == Some(pos.y)
                && nbt.get_int("z") == Some(pos.z)
        }) {
            return false;
        }
        payload.put_string("id", id);
        payload.put_int("x", pos.x);
        payload.put_int("y", pos.y);
        payload.put_int("z", pos.z);
        chunk.set_generation_block_state(&pos, new.to_state());
        chunk.add_block_entity(payload);
        true
    }
}

pub(crate) fn replace_native_state(
    chunk: &mut crate::ProtoChunk,
    pos: &Vector3<i32>,
    old: BlockStateId,
    new: BlockStateId,
) -> bool {
    if old == new {
        return false;
    }
    let old_entity = pumpkin_data::content::state(old.as_u32()).and_then(|entry| entry.entity);
    let new_entity = pumpkin_data::content::state(new.as_u32()).and_then(|entry| entry.entity);
    if (old.to_state().has_block_entity() && old_entity.is_none())
        || (new.to_state().has_block_entity() && new_entity.is_none())
    {
        return false;
    }
    if old_entity.is_some() && old_entity != new_entity {
        chunk.pending_block_entities.retain(|nbt| {
            nbt.get_int("x") != Some(pos.x)
                || nbt.get_int("y") != Some(pos.y)
                || nbt.get_int("z") != Some(pos.z)
        });
    }
    if let Some(id) = new_entity
        && old_entity != new_entity
    {
        let mut nbt = NbtCompound::new();
        nbt.put_string("id", id.to_owned());
        nbt.put_int("x", pos.x);
        nbt.put_int("y", pos.y);
        nbt.put_int("z", pos.z);
        chunk.add_block_entity(nbt);
    }
    chunk.set_generation_block_state(pos, new.to_state());
    true
}

/// Stable independent random stream; adding or reordering features never shifts
/// a previously registered feature's stream or any vanilla decoration seed.
fn feature_seed(world_seed: u64, id: &str, x: i32, z: i32) -> u64 {
    let salt = id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    });
    let mut seed = world_seed ^ salt ^ ((x as u32 as u64) << 32 | z as u32 as u64);
    seed = (seed ^ (seed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    seed = (seed ^ (seed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    seed ^ (seed >> 31)
}

fn matches_id(ids: &[String], actual: &str) -> bool {
    let actual = actual.strip_prefix("minecraft:").unwrap_or(actual);
    ids.is_empty()
        || ids
            .iter()
            .any(|id| id.strip_prefix("minecraft:").unwrap_or(id) == actual)
}

fn matches_biome(selectors: &[String], biome: &Biome) -> bool {
    selectors.is_empty()
        || selectors.iter().any(|selector| {
            selector.strip_prefix('#').map_or_else(
                || matches_id(std::slice::from_ref(selector), biome.registry_id),
                |tag| {
                    structure_registry::biome_tag(tag)
                        .or_else(|| get_tag_ids(RegistryKey::WorldgenBiome, tag))
                        .is_some_and(|ids| ids.contains(&u16::from(biome.id)))
                },
            )
        })
}

pub(crate) fn run_step(
    cache: &mut impl GenerationCache,
    generator: &VanillaGenerator,
    step: usize,
) {
    let Some(features) = FEATURES.get().map(|steps| steps[step].as_slice()) else {
        return;
    };
    run_features(cache, generator, features);
}

fn run_features(
    cache: &mut dyn GenerationCache,
    generator: &VanillaGenerator,
    features: &[Feature],
) {
    if features.is_empty() || cache.get_center_chunk().stage != StagedChunkEnum::Carvers {
        return;
    }
    let chunk = cache.get_center_chunk();
    let (cx, cz) = (chunk.x, chunk.z);
    let bottom_y = i32::from(chunk.bottom_y());
    let top_y = bottom_y + i32::from(chunk.height());
    let world_seed = generator.random_config.seed;
    let mut biome_sampler = MultiNoiseSampler::generate(&generator.base_router.multi_noise);
    let mut sample_biome = |pos: Vector3<i32>| {
        generator
            .biome_supplier
            .biome(pos.x >> 2, pos.y >> 2, pos.z >> 2, &mut biome_sampler)
    };
    let mut heights = None;
    for feature in features {
        if !matches_id(&feature.dimensions, generator.dimension.minecraft_name)
            || (!feature.biomes.is_empty()
                && !generator.possible_biomes.iter().any(|&id| {
                    u8::try_from(id)
                        .ok()
                        .and_then(Biome::from_id)
                        .is_some_and(|biome| matches_biome(&feature.biomes, biome))
                }))
        {
            continue;
        }
        let chunk_radius = i32::from(feature.radius.div_ceil(16));
        let target_seed = feature_seed(world_seed, &feature.id, cx, cz);
        for sx in cx - chunk_radius..=cx + chunk_radius {
            for sz in cz - chunk_radius..=cz + chunk_radius {
                let source = Source {
                    world_seed,
                    seed: feature_seed(world_seed, &feature.id, sx, sz),
                    chunk_x: sx,
                    chunk_z: sz,
                    bottom_y,
                    top_y,
                };
                let anchors = feature.handler.sources(source);
                if anchors.len() > MAX_SOURCES {
                    continue;
                }
                for anchor in anchors {
                    if anchor.x >> 4 != sx
                        || anchor.z >> 4 != sz
                        || !(bottom_y..top_y).contains(&anchor.y)
                        || !intersects_chunk(anchor.x, cx, feature.radius)
                        || !intersects_chunk(anchor.z, cz, feature.radius)
                    {
                        continue;
                    }
                    if !feature.biomes.is_empty() {
                        let y = if feature.column_biome {
                            top_y - 1
                        } else {
                            anchor.y
                        };
                        let biome = sample_biome(Vector3::new(anchor.x, y, anchor.z));
                        if !matches_biome(&feature.biomes, biome) {
                            continue;
                        }
                    }
                    if feature.below_base_surface
                        && heights
                            .get_or_insert_with(|| NoiseHeightSampler::new(generator))
                            .estimate_height(anchor.x, anchor.z)
                            < anchor.y
                    {
                        continue;
                    }
                    let mut region = Region {
                        cache,
                        noise_biome: &mut sample_biome,
                        anchor,
                        radius: feature.radius,
                        center_x: cx,
                        center_z: cz,
                    };
                    feature.handler.generate(
                        &mut region,
                        Placement {
                            source,
                            anchor,
                            target_seed,
                            chunk_x: cx,
                            chunk_z: cz,
                        },
                    );
                }
            }
        }
    }
}

fn intersects_chunk(block: i32, chunk: i32, radius: u16) -> bool {
    let start = chunk << 4;
    let distance = if block < start {
        block.abs_diff(start)
    } else {
        block.saturating_sub(start + 15).max(0) as u32
    };
    distance <= u32::from(radius)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{generation::generator::WorldGenerator, world_info::BiomeSource};
    use pumpkin_data::{Block, dimension::Dimension};
    use pumpkin_util::world_seed::Seed;
    use std::sync::{Arc, Mutex};

    struct ReplaceRow {
        expected: BlockStateId,
        next: BlockStateId,
        seen: Arc<Mutex<Vec<(i32, i32, u64)>>>,
    }

    impl Handler for ReplaceRow {
        fn sources(&self, source: Source) -> Vec<Vector3<i32>> {
            if source.chunk_x == 0 && source.chunk_z == 0 {
                // Invalid source-chunk and height candidates must never be passed
                // to the generation callback.
                vec![
                    Vector3::new(15, 10, 8),
                    Vector3::new(16, 10, 8),
                    Vector3::new(15, source.top_y, 8),
                ]
            } else {
                Vec::new()
            }
        }

        fn generate(&self, region: &mut Region<'_>, placement: Placement) {
            assert_eq!(placement.anchor, Vector3::new(15, 10, 8));
            self.seen.lock().unwrap().push((
                placement.chunk_x,
                placement.chunk_z,
                placement.source.seed,
            ));
            let start = placement.chunk_x << 4;
            let distant = Vector3::new(start + 48, 10, 8);
            assert!(region.read(distant).is_none());
            assert_eq!(region.noise_biome_at(distant), Some(&Biome::PLAINS));
            assert!(
                region
                    .noise_biome_at(Vector3::new(start + 16 + i32::from(region.radius), 10, 8))
                    .is_none()
            );
            assert!(
                region
                    .read(Vector3::new(start, placement.source.top_y, 8))
                    .is_none()
            );
            assert_eq!(region.surface_height(start, 8), Some(12));
            assert_eq!(region.ocean_floor_height(start, 8), Some(11));
            for x in start..start + 16 {
                let pos = Vector3::new(x, 10, 8);
                assert!(!region.replace(pos, u32::MAX, self.next.as_u32()));
                assert!(!region.replace(pos, self.expected.as_u32(), u32::MAX));
                assert!(!region.replace(
                    pos,
                    self.expected.as_u32(),
                    Block::CHEST.default_state.id.as_u32()
                ));
                assert!(region.replace(pos, self.expected.as_u32(), self.next.as_u32()));
                assert!(!region.replace(pos, self.expected.as_u32(), self.next.as_u32()));
            }
            assert!(!region.replace(
                Vector3::new(start + 16, 10, 8),
                self.expected.as_u32(),
                self.next.as_u32()
            ));
        }
    }

    fn feature(
        id: &str,
        expected: &Block,
        next: &Block,
        order: i32,
        seen: Arc<Mutex<Vec<(i32, i32, u64)>>>,
    ) -> Feature {
        Feature {
            id: id.into(),
            step: 7,
            order,
            radius: 94,
            dimensions: vec!["minecraft:overworld".into()],
            biomes: vec!["minecraft:plains".into()],
            column_biome: true,
            below_base_surface: false,
            handler: Box::new(ReplaceRow {
                expected: expected.default_state.id,
                next: next.default_state.id,
                seen,
            }),
        }
    }

    fn world() -> WorldGenerator {
        WorldGenerator::Noise(Box::new(VanillaGenerator::new_with_all_settings(
            Seed(12345),
            Dimension::OVERWORLD,
            None,
            Some(&BiomeSource::Fixed {
                biome: "minecraft:plains".into(),
                biome_type: "minecraft:fixed".into(),
            }),
            None,
        )))
    }

    fn chunk(world: &WorldGenerator, cx: i32) -> ProtoChunk {
        let mut chunk = ProtoChunk::new(cx, 0, world);
        for x in (cx << 4)..(cx << 4) + 16 {
            chunk.set_block_state(x, 10, 8, Block::STONE.default_state);
            chunk.set_block_state(x, 11, 8, Block::WATER.default_state);
        }
        chunk.prime_heightmaps();
        chunk.snapshot_wg_heightmaps();
        chunk.stage = StagedChunkEnum::Carvers;
        chunk
    }

    #[test]
    fn generated_block_entity_initialization_is_clipped_and_preserves_records() {
        let world = world();
        let mut chunk = chunk(&world, 0);
        let mut noise_biome = |_: Vector3<i32>| &Biome::PLAINS;
        let pos = Vector3::new(2, 10, 8);
        let stone = Block::STONE.default_state.id.as_u32();
        let chest = Block::CHEST.default_state.id.as_u32();
        let spawner = Block::SPAWNER.default_state.id.as_u32();
        let mut payload = NbtCompound::new();
        payload.put_string("id", "wrong:entity".into());
        payload.put_int("x", 99);
        payload.put_string("LootTable", "minecraft:chests/nether_bridge".into());
        {
            let mut region = Region {
                cache: &mut chunk,
                noise_biome: &mut noise_biome,
                anchor: pos,
                radius: 4,
                center_x: 0,
                center_z: 0,
            };
            assert!(!region.replace_with_block_entity(pos, stone, stone, payload.clone()));
            assert!(!region.replace_with_block_entity(pos, u32::MAX, chest, payload.clone()));
            assert!(!region.replace_with_block_entity(
                Vector3::new(16, 10, 8),
                stone,
                chest,
                payload.clone()
            ));
            assert!(region.replace_with_block_entity(pos, stone, chest, payload.clone()));
            assert!(!region.replace_with_block_entity(pos, stone, spawner, payload.clone()));
            assert!(!region.replace_with_block_entity(pos, chest, spawner, payload));
        }
        assert_eq!(chunk.get_block_state(&pos), Block::CHEST.default_state.id);
        assert_eq!(chunk.pending_block_entities.len(), 1);
        let saved = &chunk.pending_block_entities[0];
        assert_eq!(saved.get_string("id"), Some("minecraft:chest"));
        assert_eq!(saved.get_int("x"), Some(pos.x));
        assert_eq!(saved.get_int("y"), Some(pos.y));
        assert_eq!(saved.get_int("z"), Some(pos.z));
        assert_eq!(
            saved.get_string("LootTable"),
            Some("minecraft:chests/nether_bridge")
        );
    }

    #[test]
    fn ordered_sources_replay_across_distant_chunks_without_cross_chunk_writes() {
        let world = world();
        let WorldGenerator::Noise(generator) = &world else {
            unreachable!()
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let second = feature(
            "test:second",
            &Block::GOLD_BLOCK,
            &Block::DIAMOND_BLOCK,
            10,
            seen.clone(),
        );
        let first = feature(
            "test:first",
            &Block::STONE,
            &Block::GOLD_BLOCK,
            -10,
            seen.clone(),
        );
        let mut wrong = feature(
            "test:wrong",
            &Block::DIAMOND_BLOCK,
            &Block::EMERALD_BLOCK,
            20,
            seen.clone(),
        );
        wrong.biomes = vec!["minecraft:desert".into()];
        let mut wrong_dim = feature(
            "test:wrong_dim",
            &Block::DIAMOND_BLOCK,
            &Block::EMERALD_BLOCK,
            20,
            seen.clone(),
        );
        wrong_dim.dimensions = vec!["minecraft:the_end".into()];
        let steps = ordered_steps(vec![second, wrong, first, wrong_dim]).unwrap();
        assert!(steps[6].is_empty());
        for cx in [5, -4, 0, 5] {
            let mut chunk = chunk(&world, cx);
            run_features(&mut chunk, generator, &steps[7]);
            for x in (cx << 4)..(cx << 4) + 16 {
                assert_eq!(
                    chunk.get_block_state(&Vector3::new(x, 10, 8)),
                    Block::DIAMOND_BLOCK.default_state.id
                );
            }
            // Stage completion is an additional fail-closed guard.
            chunk.stage = StagedChunkEnum::Features;
            run_features(&mut chunk, generator, &steps[7]);
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 8);
        assert!(seen.iter().step_by(2).all(|entry| entry.2 == seen[0].2));
        assert!(
            seen.iter()
                .skip(1)
                .step_by(2)
                .all(|entry| entry.2 == seen[1].2)
        );
        assert_ne!(seen[0].2, seen[1].2);
        assert_ne!(
            feature_seed(12345, "test:first", 0, 0),
            feature_seed(12346, "test:first", 0, 0)
        );
    }

    #[test]
    fn biome_filters_match_tag_members_and_reject_unknown_tags() {
        let forest = vec!["#minecraft:is_forest".to_owned()];
        assert!(matches_biome(&forest, &Biome::FOREST));
        assert!(!matches_biome(&forest, &Biome::DESERT));
        assert!(!matches_biome(
            &["#test:missing".to_owned()],
            &Biome::FOREST
        ));
    }

    #[test]
    fn empty_or_excluded_features_leave_terrain_unchanged() {
        let world = world();
        let WorldGenerator::Noise(generator) = &world else {
            unreachable!()
        };
        let mut chunk = chunk(&world, 0);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut excluded = feature(
            "test:excluded",
            &Block::STONE,
            &Block::GOLD_BLOCK,
            0,
            seen.clone(),
        );
        excluded.biomes = vec!["minecraft:desert".into()];
        run_features(&mut chunk, generator, &[]);
        run_features(&mut chunk, generator, &[excluded]);
        assert!(seen.lock().unwrap().is_empty());
        for x in 0..16 {
            assert_eq!(
                chunk.get_block_state(&Vector3::new(x, 10, 8)),
                Block::STONE.default_state.id
            );
        }
        assert_eq!(chunk.top_block_wg_height_exclusive(0, 8), 12);
        assert_eq!(chunk.ocean_floor_wg_height_exclusive(0, 8), 11);
    }
}
