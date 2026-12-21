//! Bounded native structure starts and chunk-local generation pieces.
#[doc(hidden)]
pub mod prepared;
pub(crate) mod raw;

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
    chunk_system::ChunkPos,
    generation::{
        native_features::{initialize_native_entity, replace_native_state},
        proto_chunk::GenerationCache,
        structure::{
            piece::StructurePieceType,
            structures::{
                StructureGeneratorContext, StructureInstance, StructurePiece, StructurePieceBase,
                StructurePiecesCollector, StructurePosition, create_chunk_random,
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

/// Read-only inputs for floor preparation, seeded at the structure's start.
pub struct FloorPlan<'a> {
    terrain: prepared::Terrain<'a>,
    random: RandomGenerator,
    /// Original, unaligned piece bounds.
    pub bounds: BlockBox,
    /// The dimension's seed.
    pub seed: i64,
}

impl FloorPlan<'_> {
    /// Reads a state from the piece's declared pre-Features sample bounds.
    #[must_use]
    pub fn terrain(&self, pos: Vector3<i32>) -> Option<BlockStateId> {
        self.terrain.state(pos)
    }

    /// The exclusive ocean floor height at this footprint column after Carvers.
    #[must_use]
    pub fn ocean_floor(&self, x: i32, z: i32) -> Option<i32> {
        self.terrain.ocean_floor(x, z)
    }

    /// Draws from the deterministic stream for this start and piece.
    pub fn next_int(&mut self, bound: i32) -> Option<i32> {
        (bound > 0).then(|| self.random.next_bounded_i32(bound))
    }
}

pub trait Handler: Send + Sync {
    /// Opt in to immutable, whole-footprint pre-Features inputs.
    fn prepares_floors(&self) -> bool {
        false
    }

    /// Allows the original chunk-local RAW producer to satisfy an explicit read dependency.
    fn raw_terrain_producer(&self) -> bool {
        false
    }

    /// Returns the aligned floor, or skips the entire piece. Does not have write access.
    fn prepare_floor(&self, _plan: &mut FloorPlan<'_>, _payload: &[u8]) -> Option<i32> {
        None
    }

    fn start(&self, context: &mut Context<'_, '_>, pieces: &mut Pieces) -> Option<BlockPos>;
    fn place(&self, region: &mut Region<'_>, payload: &[u8]);
}

pub type Registry = BTreeMap<String, Box<dyn Handler>>;
static STRUCTURES: OnceLock<Registry> = OnceLock::new();
static PREPARED_FLOORS_ENABLED: OnceLock<bool> = OnceLock::new();

pub fn install(structures: Registry) -> Result<(), &'static str> {
    let prepared = structures.values().any(|handler| handler.prepares_floors());
    STRUCTURES
        .set(structures)
        .map_err(|_| "native structure handlers already installed")?;
    PREPARED_FLOORS_ENABLED.get_or_init(|| prepared);
    Ok(())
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
    key: Option<StructureKeys>,
    prepared_samples: u32,
}

impl Pieces {
    pub fn add(&mut self, bounds: BlockBox, payload: &[u8]) -> bool {
        self.add_inner(bounds, payload, None)
    }

    /// Register a piece with an explicit inclusive read band for its immutable floor plan.
    pub fn add_prepared(
        &mut self,
        bounds: BlockBox,
        sample_y: [i32; 2],
        revision: u16,
        payload: &[u8],
    ) -> bool {
        self.add_inner(bounds, payload, Some((sample_y, revision, None)))
    }

    /// Require a named chunk-local producer at the normal RAW step before freezing samples.
    pub fn add_prepared_after_raw(
        &mut self,
        bounds: BlockBox,
        sample_y: [i32; 2],
        revision: u16,
        payload: &[u8],
        producer: StructureKeys,
    ) -> bool {
        use pumpkin_data::structures::Structure;
        let namespace = |key: StructureKeys| {
            key.to_name()
                .split_once(':')
                .map(|(namespace, _)| namespace)
        };
        if self
            .key
            .and_then(namespace)
            .zip(namespace(producer))
            .is_none_or(|(owner, raw)| owner != raw)
            || !get(producer).is_some_and(Handler::raw_terrain_producer)
            || Structure::get(&producer).step.ordinal() != 0
        {
            return false;
        }
        self.add_inner(bounds, payload, Some((sample_y, revision, Some(producer))))
    }

    fn add_inner(
        &mut self,
        bounds: BlockBox,
        payload: &[u8],
        preparation: Option<([i32; 2], u16, Option<StructureKeys>)>,
    ) -> bool {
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
        let (prepared, shared_payload) =
            if let Some(([bottom, top], revision, raw_terrain)) = preparation {
                let Some(key) = self.key.filter(|_| self.handler.prepares_floors()) else {
                    return false;
                };
                if !(self.bottom_y..self.top_y).contains(&bottom)
                    || !(self.bottom_y..self.top_y).contains(&top)
                {
                    return false;
                }
                let shared_payload: Arc<[u8]> = Arc::from(payload);
                let footprint = prepared::Footprint {
                    id: prepared::PieceId {
                        key,
                        start: ChunkPos::new(self.chunk_x, self.chunk_z),
                        ordinal: self.collector.pieces.len() as u16,
                    },
                    bounds,
                    bottom,
                    top,
                    revision,
                    raw_terrain,
                    payload: Arc::clone(&shared_payload),
                };
                let Some(total) = footprint
                    .sample_count()
                    .and_then(|count| self.prepared_samples.checked_add(count))
                else {
                    return false;
                };
                if total > prepared::MAX_TOTAL_SAMPLES {
                    return false;
                }
                self.prepared_samples = total;
                (Some(Arc::new(footprint)), shared_payload)
            } else {
                (None, Arc::from(payload))
            };
        self.payload_bytes += payload.len();
        self.collector.add_piece(Box::new(Piece {
            metadata: StructurePiece::new(StructurePieceType::Native, bounds, 0),
            floor: None,
            payload: shared_payload,
            placed: PlacedBounds::Unknown,
            prepared,
            handler: self.handler,
        }));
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
        key: generation.structure_key,
        prepared_samples: 0,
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

/// A native handler can decline placement, or align vertically after its scheduling
/// box has been registered. Keep lookup evidence separate from scheduling geometry.
#[derive(Default)]
enum PlacedBounds {
    #[default]
    Unknown,
    Known(BlockBox),
    Inconsistent,
}

impl PlacedBounds {
    fn record(&mut self, bounds: BlockBox) {
        match self {
            Self::Unknown => *self = Self::Known(bounds),
            Self::Known(previous) if *previous != bounds => *self = Self::Inconsistent,
            _ => {}
        }
    }
}

pub(crate) fn location_bounds(piece: &dyn StructurePieceBase) -> Option<BlockBox> {
    piece.as_any().downcast_ref::<Piece>().map_or_else(
        || Some(piece.bounding_box()),
        |native| match native.placed {
            PlacedBounds::Known(bounds) => Some(bounds),
            _ => None,
        },
    )
}

struct Piece {
    placed: PlacedBounds,
    metadata: StructurePiece,
    floor: Option<i32>,
    payload: Arc<[u8]>,
    prepared: Option<Arc<prepared::Footprint>>,
    handler: &'static dyn Handler,
}

pub(crate) fn prepared_floors_enabled() -> bool {
    PREPARED_FLOORS_ENABLED.get().copied().unwrap_or(false)
}

pub(crate) fn required_footprints(chunk: &ProtoChunk) -> Vec<Arc<prepared::Footprint>> {
    if !prepared_floors_enabled() {
        return Vec::new();
    }
    let starts = chunk.structure_starts.iter().map(|(key, instance)| {
        let collector = match instance {
            StructureInstance::Start(start) => &start.collector,
            StructureInstance::Reference(collector) => collector,
        };
        (*key, collector)
    });
    let references = chunk
        .structure_references
        .iter()
        .map(|(key, collector)| (*key, collector));
    let mut seen = rustc_hash::FxHashSet::default();
    let mut footprints = Vec::new();
    for (key, collector) in starts.chain(references) {
        if !get(key).is_some_and(Handler::prepares_floors) || !seen.insert(Arc::as_ptr(collector)) {
            continue;
        }
        let collector = collector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        footprints.extend(collector.pieces.iter().filter_map(|p| {
            let piece = p.as_any().downcast_ref::<Piece>()?;
            let footprint = piece.prepared.as_ref()?;
            footprint
                .includes_chunk(ChunkPos::new(chunk.x, chunk.z))
                .then(|| Arc::clone(footprint))
        }));
    }
    footprints
}

pub(crate) fn capture_floor_inputs(
    chunk: &mut ProtoChunk,
    footprints: Vec<Arc<prepared::Footprint>>,
) {
    if !footprints.is_empty() {
        chunk.prepared_terrain = Some(Box::new(prepared::PreparedChunk::capture(
            chunk, footprints,
        )));
    }
}

impl Piece {
    fn prepared_floor(
        &self,
        cache: &mut dyn GenerationCache,
        footprint: &Arc<prepared::Footprint>,
        seed: i64,
    ) -> Option<i32> {
        use prepared::PreparedInput;
        let floor = match cache.prepared_structure_floor(footprint.id)? {
            PreparedInput::Resolved(floor) => floor.y(),
            PreparedInput::Copied(fragments) => {
                let mut random =
                    create_chunk_random(seed, footprint.id.start.x, footprint.id.start.y);
                for _ in 0..footprint.id.ordinal {
                    random.next_i64();
                }
                let mut plan = FloorPlan {
                    terrain: prepared::Terrain {
                        footprint,
                        fragments,
                    },
                    random,
                    bounds: footprint.bounds,
                    seed,
                };
                self.handler.prepare_floor(&mut plan, &self.payload)
            }
        };
        let center = cache.get_center_chunk_mut();
        let bottom = i32::from(center.bottom_y());
        let span = footprint.bounds.max.y - footprint.bounds.min.y;
        let floor = floor.filter(|&y| {
            y >= bottom
                && y.checked_add(span)
                    .is_some_and(|top| top < bottom + i32::from(center.height()))
        });
        center
            .prepared_decisions
            .push(prepared::Decision::new(Arc::clone(footprint), floor));
        floor
    }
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
        let floor = if let Some(footprint) = self.prepared.as_ref() {
            let Some(y) = self.prepared_floor(cache, footprint, seed) else {
                return;
            };
            Some(y)
        } else {
            self.floor
        };
        let mut region = Region {
            cache,
            prepared: self.prepared.is_some(),
            bounds: self.metadata.bounding_box,
            wrote_blocks: false,
            before_alignment: None,
            floor: None,
            chunk_box: *chunk_box,
            random,
            seed,
        };
        if let Some(y) = floor {
            region.align_floor(y);
        }
        self.handler.place(&mut region, &self.payload);
        if let Some(earlier) = region.before_alignment {
            self.placed.record(earlier);
        }
        if region.wrote_blocks {
            self.placed.record(region.bounds);
        }
        if self.prepared.is_none() {
            self.floor = region.floor;
        }
    }
}

pub struct Region<'a> {
    cache: &'a mut dyn GenerationCache,
    wrote_blocks: bool,
    before_alignment: Option<BlockBox>,
    prepared: bool,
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
        if self.prepared || !self.in_footprint(pos.x, pos.z) {
            return None;
        }
        self.cache.native_feature_state(&pos)
    }

    #[must_use]
    pub fn ocean_floor(&self, x: i32, z: i32) -> Option<i32> {
        if self.prepared || !self.in_footprint(x, z) {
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
        if self.wrote_blocks && y != self.bounds.min.y {
            self.before_alignment = Some(self.bounds);
            self.wrote_blocks = false;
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
        let changed = replace_native_state(self.cache.get_center_chunk_mut(), &pos, old, new);
        self.wrote_blocks |= changed;
        changed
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
        let placed =
            initialize_native_entity(self.cache.get_center_chunk_mut(), pos, old, new, payload);
        self.wrote_blocks |= placed;
        placed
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

        chunk.native_biome_paint(min_y, max_y, biome);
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

    let generator = WorldGenerator::Noise(Box::new(VanillaGenerator::new(
        Seed(42),
        Dimension::OVERWORLD,
    )));
    let mut chunk = ProtoChunk::new(0, 0, &generator);
    chunk.stage = crate::chunk_system::StagedChunkEnum::Carvers;
    let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(42));
    let mut region = Region {
        cache: &mut chunk,
        wrote_blocks: false,
        before_alignment: None,
        prepared: false,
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
    // Real writes on both sides of the one permitted alignment do not produce
    // falsely precise membership. A second alignment cannot discard the first box.
    let air = Block::AIR.default_state.id.as_u32();
    let stone = Block::STONE.default_state.id.as_u32();
    let original = region.bounds;
    assert!(region.replace(Vector3::new(2, 0, 1), air, stone));
    assert!(region.align_floor(1));
    assert_eq!(region.before_alignment, Some(original));
    assert!(!region.wrote_blocks);
    assert!(!region.align_floor(2));
    assert!(region.replace(Vector3::new(2, 1, 1), air, stone));
    let mut observed = PlacedBounds::default();
    if let Some(earlier) = region.before_alignment {
        observed.record(earlier);
    }
    assert!(region.wrote_blocks);
    observed.record(region.bounds);
    assert!(matches!(observed, PlacedBounds::Inconsistent));
    assert_eq!(region.bounds.max.y, 5);
    assert!(region.read(Vector3::new(1, 0, 1)).is_none());
    assert!(!region.align_floor(2));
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
