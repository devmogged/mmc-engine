//! Bounded native structure starts and chunk-local generation pieces.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock},
};

use pumpkin_data::{BlockStateId, chunk::Biome, fluid::Fluid, structures::StructureKeys};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::{
    math::{block_box::BlockBox, position::BlockPos, vector3::Vector3},
    random::{RandomGenerator, RandomImpl},
};

use crate::{
    ProtoChunk,
    generation::{
        native_features::{initialize_native_entity, replace_native_state},
        proto_chunk::GenerationCache,
        structure::{
            piece::StructurePieceType,
            structures::{
                StructureGeneratorContext, StructurePiece, StructurePieceBase,
                StructurePiecesCollector, StructurePosition,
            },
        },
    },
    world::WorldPortalExt,
};

const MAX_PIECES: usize = 2_048;
const MAX_PIECE_BYTES: usize = 4_096;
const MAX_PAYLOAD_BYTES: usize = 256 * 1024;
// The structure reference scheduler visits eight chunks in each direction.
const REFERENCE_RADIUS: u32 = 8;

pub trait Handler: Send + Sync {
    fn start(&self, context: &mut Context<'_, '_>, pieces: &mut Pieces) -> Option<BlockPos>;
    fn place(&self, region: &mut Region<'_>, payload: &[u8]);
}

pub type Registry = BTreeMap<String, Box<dyn Handler>>;
static STRUCTURES: OnceLock<Registry> = OnceLock::new();

pub fn install(structures: Registry) -> Result<(), &'static str> {
    STRUCTURES
        .set(structures)
        .map_err(|_| "native structure handlers already installed")
}

pub(super) fn get(key: StructureKeys) -> Option<&'static dyn Handler> {
    STRUCTURES.get()?.get(key.to_name()).map(Box::as_ref)
}

pub struct Context<'a, 'noise> {
    pub generation: StructureGeneratorContext<'a>,
    biome: &'noise mut dyn FnMut([i32; 3]) -> Option<&'static Biome>,
    samples_left: usize,
}

impl Context<'_, '_> {
    pub fn biome_at(&mut self, quart: [i32; 3]) -> Option<&'static Biome> {
        let [x, y, z] = quart;
        if x.unsigned_abs() > 7_500_000 || z.unsigned_abs() > 7_500_000 || y.unsigned_abs() > 512 {
            return None;
        }
        self.samples_left = self.samples_left.checked_sub(1)?;
        (self.biome)(quart)
    }
}

pub struct Pieces {
    collector: StructurePiecesCollector,
    handler: &'static dyn Handler,
    chunk_x: i32,
    chunk_z: i32,
    bottom_y: i32,
    top_y: i32,
    payload_bytes: usize,
}

impl Pieces {
    pub fn add(&mut self, bounds: BlockBox, payload: &[u8]) -> bool {
        if self.collector.pieces.len() >= MAX_PIECES
            || payload.len() > MAX_PIECE_BYTES
            || self.payload_bytes.saturating_add(payload.len()) > MAX_PAYLOAD_BYTES
            || bounds.min.x > bounds.max.x
            || bounds.min.y > bounds.max.y
            || bounds.min.z > bounds.max.z
            || bounds.min.y < self.bottom_y
            || bounds.max.y >= self.top_y
            || [bounds.min.x, bounds.max.x]
                .into_iter()
                .any(|x| self.chunk_x.abs_diff(x >> 4) > REFERENCE_RADIUS)
            || [bounds.min.z, bounds.max.z]
                .into_iter()
                .any(|z| self.chunk_z.abs_diff(z >> 4) > REFERENCE_RADIUS)
        {
            return false;
        }
        self.collector.add_piece(Box::new(Piece {
            metadata: StructurePiece::new(StructurePieceType::Native, bounds, 0),
            floor: None,
            payload: payload.to_vec(),
            handler: self.handler,
        }));
        self.payload_bytes += payload.len();
        true
    }
}

pub(super) fn find_start(
    handler: &'static dyn Handler,
    generation: StructureGeneratorContext<'_>,
    biome: &mut dyn FnMut([i32; 3]) -> Option<&'static Biome>,
) -> Option<StructurePosition> {
    let mut pieces = Pieces {
        collector: StructurePiecesCollector::new(),
        handler,
        chunk_x: generation.chunk_x,
        chunk_z: generation.chunk_z,
        bottom_y: generation.min_y,
        top_y: generation.min_y + i32::from(generation.height),
        payload_bytes: 0,
    };
    let start_pos = handler.start(
        &mut Context {
            generation,
            biome,
            samples_left: 2_048,
        },
        &mut pieces,
    )?;
    (!pieces.collector.pieces.is_empty()
        && start_pos.0.x >> 4 == pieces.chunk_x
        && start_pos.0.z >> 4 == pieces.chunk_z
        && (pieces.bottom_y..pieces.top_y).contains(&start_pos.0.y))
    .then(|| StructurePosition {
        start_pos,
        collector: Arc::new(Mutex::new(pieces.collector)),
    })
}

struct Piece {
    metadata: StructurePiece,
    floor: Option<i32>,
    payload: Vec<u8>,
    handler: &'static dyn Handler,
}

impl StructurePieceBase for Piece {
    fn get_structure_piece(&self) -> &StructurePiece {
        &self.metadata
    }

    fn get_structure_piece_mut(&mut self) -> &mut StructurePiece {
        &mut self.metadata
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn place(
        &mut self,
        chunk: &mut ProtoChunk,
        block_registry: &dyn WorldPortalExt,
        random: &mut RandomGenerator,
        seed: i64,
        chunk_box: &BlockBox,
    ) {
        self.place_in_cache(chunk, block_registry, random, seed, chunk_box);
    }

    fn place_in_cache(
        &mut self,
        cache: &mut dyn GenerationCache,
        _block_registry: &dyn WorldPortalExt,
        random: &mut RandomGenerator,
        seed: i64,
        chunk_box: &BlockBox,
    ) {
        let mut region = Region {
            cache,
            bounds: self.metadata.bounding_box,
            floor: None,
            chunk_box: *chunk_box,
            random,
            seed,
        };
        if let Some(y) = self.floor {
            region.align_floor(y);
        }
        self.handler.place(&mut region, &self.payload);
        self.floor = region.floor;
    }
}

pub struct Region<'a> {
    cache: &'a mut dyn GenerationCache,
    floor: Option<i32>,
    pub bounds: BlockBox,
    pub chunk_box: BlockBox,
    random: &'a mut RandomGenerator,
    pub seed: i64,
}

impl Region<'_> {
    fn in_footprint(&self, x: i32, z: i32) -> bool {
        (self.bounds.min.x..=self.bounds.max.x).contains(&x)
            && (self.bounds.min.z..=self.bounds.max.z).contains(&z)
    }

    /// Inspect generated terrain under this piece without widening the write bounds.
    #[must_use]
    pub fn terrain(&self, pos: Vector3<i32>) -> Option<BlockStateId> {
        if !self.in_footprint(pos.x, pos.z) {
            return None;
        }
        self.cache.native_feature_state(&pos)
    }

    #[must_use]
    pub fn ocean_floor(&self, x: i32, z: i32) -> Option<i32> {
        if !self.in_footprint(x, z) {
            return None;
        }
        self.cache.native_feature_ocean_floor_height(x, z)
    }

    #[must_use]
    pub const fn floor(&self) -> Option<i32> {
        self.floor
    }

    /// Resolve the vertical offset once for every chunk sharing this piece.
    pub fn align_floor(&mut self, y: i32) -> bool {
        if let Some(floor) = self.floor {
            return y == floor;
        }
        let Some(top) = y.checked_add(self.bounds.max.y - self.bounds.min.y) else {
            return false;
        };
        let chunk = self.cache.get_center_chunk();
        let bottom = i32::from(chunk.bottom_y());
        if y < bottom || top >= bottom + i32::from(chunk.height()) {
            return false;
        }
        self.bounds.min.y = y;
        self.bounds.max.y = top;
        self.floor = Some(y);
        true
    }

    #[must_use]
    pub fn read(&self, pos: Vector3<i32>) -> Option<BlockStateId> {
        (self.bounds.contains_pos(&pos) && self.chunk_box.contains_pos(&pos))
            .then(|| self.cache.get_center_chunk().get_block_state(&pos))
    }

    #[must_use]
    pub fn has_fluid(&self, pos: Vector3<i32>) -> bool {
        self.read(pos)
            .is_some_and(|id| Fluid::fluid_state_of(id).0 != &Fluid::EMPTY)
    }

    fn checked_replacement(
        &self,
        pos: Vector3<i32>,
        expected: u32,
        next: u32,
    ) -> Option<(BlockStateId, BlockStateId)> {
        let old = self.read(pos).filter(|id| id.as_u32() == expected)?;
        Some((old, BlockStateId::from_runtime_id(next)?))
    }

    pub fn replace(&mut self, pos: Vector3<i32>, expected: u32, next: u32) -> bool {
        let Some((old, new)) = self.checked_replacement(pos, expected, next) else {
            return false;
        };
        replace_native_state(self.cache.get_center_chunk_mut(), &pos, old, new)
    }

    /// Initialize a fresh block entity inside both the piece and the current chunk.
    pub fn replace_with_block_entity(
        &mut self,
        pos: Vector3<i32>,
        expected: u32,
        next: u32,
        payload: NbtCompound,
    ) -> bool {
        let Some((old, new)) = self.checked_replacement(pos, expected, next) else {
            return false;
        };
        initialize_native_entity(self.cache.get_center_chunk_mut(), pos, old, new, payload)
    }

    pub fn next_i64(&mut self) -> i64 {
        self.random.next_i64()
    }

    /// Fill the biome palettes of chunk sections intersecting the inclusive Y interval.
    pub fn fill_biome_sections(&mut self, min_y: i32, max_y: i32, biome: &'static Biome) -> bool {
        let chunk = self.cache.get_center_chunk_mut();
        let bottom = i32::from(chunk.bottom_y());
        let height = i32::from(chunk.height());
        if min_y < bottom || max_y >= bottom + height || min_y > max_y {
            return false;
        }

        let first_quart = (min_y - bottom) / 16 * 4;
        let last_quart = ((max_y - bottom) / 16 + 1) * 4;
        let biome_height = height as usize / 4;
        // Each X slice stores four contiguous Z cells per quart Y.
        for column in chunk.ensure_biome_map().chunks_exact_mut(biome_height * 4) {
            column[first_quart as usize * 4..last_quart as usize * 4].fill(biome.id);
        }
        true
    }

    pub fn next_int(&mut self, exclusive: i32) -> Option<i32> {
        (exclusive > 0).then(|| self.random.next_bounded_i32(exclusive))
    }
}

#[test]
fn structure_entities_respect_chunk_bounds_and_preserve_loot() {
    use crate::generation::generator::{GeneratorInit, VanillaGenerator, WorldGenerator};
    use pumpkin_data::{Block, dimension::Dimension};
    use pumpkin_util::{random::legacy_rand::LegacyRand, world_seed::Seed};

    let generator = WorldGenerator::Noise(std::sync::Arc::new(VanillaGenerator::new(
        Seed(42),
        Dimension::OVERWORLD,
    )));
    let mut chunk = ProtoChunk::new(0, 0, &generator);
    chunk.stage = crate::chunk_system::StagedChunkEnum::Carvers;
    let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(42));
    let mut region = Region {
        cache: &mut chunk,
        floor: None,
        bounds: BlockBox::new(1, 0, 1, 17, 4, 4),
        chunk_box: BlockBox::new(0, 0, 0, 15, 4, 15),
        random: &mut random,
        seed: 42,
    };
    assert!(region.terrain(Vector3::new(1, 10, 1)).is_some());
    assert!(region.terrain(Vector3::new(0, 10, 1)).is_none());
    assert!(region.terrain(Vector3::new(17, 10, 1)).is_none());
    assert!(!region.align_floor(i32::MAX));
    assert!(region.align_floor(1));
    assert_eq!(region.bounds.max.y, 5);
    assert!(region.read(Vector3::new(1, 0, 1)).is_none());
    assert!(!region.align_floor(2));
    let air = Block::AIR.default_state.id.as_u32();
    let barrel = Block::BARREL.default_state.id.as_u32();
    let pos = Vector3::new(1, 1, 1);
    let mut payload = NbtCompound::new();
    payload.put_string("LootTable", "test:buried".into());
    payload.put_string("id", "minecraft:chest".into());
    payload.put_int("x", 17);
    for x in [0, 17] {
        assert!(!region.replace_with_block_entity(
            Vector3::new(x, 1, 1),
            air,
            barrel,
            payload.clone()
        ));
    }
    assert!(!region.replace_with_block_entity(pos, barrel, barrel, payload.clone()));
    assert!(region.replace_with_block_entity(pos, air, barrel, payload.clone()));
    assert!(!region.replace_with_block_entity(pos, barrel, barrel, payload));
    assert_eq!(region.read(pos), Some(Block::BARREL.default_state.id));
    assert_eq!(chunk.pending_block_entities.len(), 1);
    let saved = &chunk.pending_block_entities[0];
    assert_eq!(saved.get_string("id"), Some("minecraft:barrel"));
    assert_eq!(saved.get_int("x"), Some(1));
    assert_eq!(saved.get_string("LootTable"), Some("test:buried"));
}
