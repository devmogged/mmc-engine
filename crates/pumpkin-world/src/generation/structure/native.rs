//! Bounded native structure starts and chunk-local generation pieces.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock},
};

use pumpkin_data::{BlockStateId, chunk::Biome, fluid::Fluid, structures::StructureKeys};
use pumpkin_util::{
    math::{block_box::BlockBox, position::BlockPos, vector3::Vector3},
    random::{RandomGenerator, RandomImpl},
};

use crate::{
    ProtoChunk,
    generation::{
        native_features::replace_native_state,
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
        _block_registry: &dyn WorldPortalExt,
        random: &mut RandomGenerator,
        seed: i64,
        chunk_box: &BlockBox,
    ) {
        let bounds = self.metadata.bounding_box;
        self.handler.place(
            &mut Region {
                chunk,
                bounds,
                chunk_box: *chunk_box,
                random,
                seed,
            },
            &self.payload,
        );
    }
}

pub struct Region<'a> {
    chunk: &'a mut ProtoChunk,
    pub bounds: BlockBox,
    pub chunk_box: BlockBox,
    random: &'a mut RandomGenerator,
    pub seed: i64,
}

impl Region<'_> {
    #[must_use]
    pub fn read(&self, pos: Vector3<i32>) -> Option<BlockStateId> {
        (self.bounds.contains_pos(&pos) && self.chunk_box.contains_pos(&pos))
            .then(|| self.chunk.get_block_state(&pos))
    }

    #[must_use]
    pub fn has_fluid(&self, pos: Vector3<i32>) -> bool {
        self.read(pos)
            .is_some_and(|id| Fluid::fluid_state_of(id).0 != &Fluid::EMPTY)
    }

    pub fn replace(&mut self, pos: Vector3<i32>, expected: u32, next: u32) -> bool {
        let (Some(old), Some(new)) = (
            self.read(pos).filter(|id| id.as_u32() == expected),
            BlockStateId::from_runtime_id(next),
        ) else {
            return false;
        };
        replace_native_state(self.chunk, &pos, old, new)
    }

    /// Fill the biome palettes of chunk sections intersecting the inclusive Y interval.
    pub fn fill_biome_sections(&mut self, min_y: i32, max_y: i32, biome: &'static Biome) -> bool {
        let bottom = i32::from(self.chunk.bottom_y());
        let height = i32::from(self.chunk.height());
        if min_y < bottom || max_y >= bottom + height || min_y > max_y {
            return false;
        }

        let first_quart = (min_y - bottom) / 16 * 4;
        let last_quart = ((max_y - bottom) / 16 + 1) * 4;
        let biome_height = height as usize / 4;
        // Each X slice stores four contiguous Z cells per quart Y.
        for column in self.chunk.flat_biome_map.chunks_exact_mut(biome_height * 4) {
            column[first_quart as usize * 4..last_quart as usize * 4].fill(biome.id);
        }
        true
    }

    pub fn next_int(&mut self, exclusive: i32) -> Option<i32> {
        (exclusive > 0).then(|| self.random.next_bounded_i32(exclusive))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::{random::worldgen_random::WorldgenRandom, world_seed::Seed};

    #[test]
    fn filling_chunk_biomes_changes_complete_intersecting_sections() {
        let generator = crate::generation::get_world_gen(
            Seed(42),
            Dimension::OVERWORLD,
            false,
            Vec::new(),
            String::new(),
        );
        let mut chunk = ProtoChunk::new(0, 0, &generator);
        let mut random = RandomGenerator::Worldgen(WorldgenRandom::from_seed(42));
        let bounds = BlockBox::new(0, -3, 0, 15, 4, 15);
        let mut region = Region {
            chunk: &mut chunk,
            bounds,
            chunk_box: BlockBox::new(0, -64, 0, 15, 319, 15),
            random: &mut random,
            seed: 42,
        };
        assert!(!region.fill_biome_sections(-65, -15, &Biome::DESERT));
        assert!(region.fill_biome_sections(-3, 4, &Biome::FOREST));
        for x in 0..4 {
            for z in 0..4 {
                assert_eq!(chunk.get_biome_id(x, -5, z), Biome::PLAINS.id);
                assert_eq!(chunk.get_biome_id(x, -4, z), Biome::FOREST.id);
                assert_eq!(chunk.get_biome_id(x, 3, z), Biome::FOREST.id);
                assert_eq!(chunk.get_biome_id(x, 4, z), Biome::PLAINS.id);
            }
        }
    }
}
