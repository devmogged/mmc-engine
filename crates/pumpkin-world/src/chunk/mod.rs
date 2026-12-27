use crate::chunk::format::LightContainer;
use crate::tick::scheduler::ChunkTickScheduler;
use palette::{BiomePalette, BlockPalette, has_random_ticking_fluid};
use pumpkin_data::chunk::ChunkStatus;
use pumpkin_data::fluid::Fluid;
use pumpkin_data::tag::Block::MINECRAFT_LEAVES;
use pumpkin_data::{Block, BlockState, BlockStateId};
use pumpkin_data::{
    block_properties::{blocks_movement, is_air},
    block_state::has_random_ticks,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use rustc_hash::{FxHashMap, FxHashSet};

use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use thiserror::Error;

pub mod format;
pub mod io;
pub(crate) mod layered_palette;
mod ordered_bed_save;
use ordered_bed_save::{SaveBeds, Write as BedWrite};
pub mod palette;

// TODO
pub const CHUNK_WIDTH: usize = BlockPalette::SIZE;
pub const CHUNK_AREA: usize = CHUNK_WIDTH * CHUNK_WIDTH;
pub const BIOME_VOLUME: usize = BiomePalette::VOLUME;
pub const SUBCHUNK_VOLUME: usize = CHUNK_AREA * CHUNK_WIDTH;

#[derive(Error, Debug)]
pub enum ChunkReadingError {
    #[error("Io error: {0}")]
    IoError(std::io::Error),
    #[error("Invalid header")]
    InvalidHeader,
    #[error("Region is invalid")]
    RegionIsInvalid,
    #[error("Compression error {0}")]
    Compression(CompressionError),
    #[error("Tried to read chunk which does not exist")]
    ChunkNotExist,
    #[error("Failed to parse chunk from bytes: {0}")]
    ParsingError(ChunkParsingError),
}

impl ChunkReadingError {
    #[must_use]
    pub const fn is_unsupported_data_version(&self) -> bool {
        matches!(
            self,
            Self::ParsingError(ChunkParsingError::UnsupportedDataVersion(_))
        )
    }
}

#[derive(Error, Debug)]
pub enum ChunkWritingError {
    #[error("Io error: {0}")]
    IoError(std::io::Error),
    #[error("Compression error {0}")]
    Compression(CompressionError),
    #[error("Chunk serializing error: {0}")]
    ChunkSerializingError(String),
}

#[derive(Error, Debug)]
pub enum CompressionError {
    #[error("Compression scheme not recognised")]
    UnknownCompression,
    #[error("Error while working with zlib compression: {0}")]
    ZlibError(std::io::Error),
    #[error("Error while working with Gzip compression: {0}")]
    GZipError(std::io::Error),
    #[error("Error while working with LZ4 compression: {0}")]
    LZ4Error(std::io::Error),
    #[error("Error while working with zstd compression: {0}")]
    ZstdError(std::io::Error),
}

pub mod post_processing;
mod structure_locations;

/// Persisted snapshot of generated structure starts referenced by a chunk.
pub const STRUCTURE_BOUNDS_TAG: &str = "PumpkinStructureBounds";

pub(crate) fn encode_structure_bounds<'a>(
    collectors: impl IntoIterator<
        Item = (
            pumpkin_data::structures::StructureKeys,
            &'a std::sync::Mutex<
                crate::generation::structure::structures::StructurePiecesCollector,
            >,
        ),
    >,
) -> Vec<pumpkin_nbt::tag::NbtTag> {
    use pumpkin_nbt::tag::NbtTag;
    use pumpkin_util::math::block_box::BlockBox;

    const fn coordinates(b: BlockBox) -> [i32; 6] {
        [b.min.x, b.min.y, b.min.z, b.max.x, b.max.y, b.max.z]
    }

    let mut seen = FxHashSet::default();
    let mut entries = Vec::new();
    for (key, collector) in collectors {
        let mut guard = collector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.pieces.is_empty() {
            continue;
        }
        let bounds = guard.get_adjusted_bounding_box(&key);
        if !seen.insert((key, bounds)) {
            continue;
        }
        let mut boxes = Vec::with_capacity((1 + guard.pieces.len()) * 6);
        boxes.extend_from_slice(&coordinates(bounds));
        for piece in &guard.pieces {
            boxes.extend_from_slice(&coordinates(piece.bounding_box()));
        }
        let mut entry = NbtCompound::new();
        entry.put_string("id", key.to_name().to_owned());
        if matches!(key, StructureKeys::Custom(_)) {
            // Old custom rows contain scheduling geometry only. Unchanged static pieces
            // can reuse the existing array; shifted or declined native pieces cannot.
            entry.put_bool("location_resolved", true);
            let locations = || {
                guard.pieces.iter().map(|piece| {
                    crate::generation::structure::native::location_bounds(piece.as_ref())
                })
            };
            if !locations()
                .zip(&guard.pieces)
                .all(|(actual, piece)| actual == Some(piece.bounding_box()))
            {
                let actual = locations().flatten().flat_map(coordinates).collect();
                entry.put("location_pieces", NbtTag::IntArray(actual));
            }
        }
        entry.put("boxes", NbtTag::IntArray(boxes));
        entries.push(NbtTag::Compound(entry));
    }
    entries
}

use pumpkin_data::structures::{Structure, StructureKeys};

static EMBEDDER_SPAWN_STRUCTURES: std::sync::OnceLock<fn(StructureKeys) -> bool> =
    std::sync::OnceLock::new();

/// Include these structures in the chunk's spawn bounds cache. Install before worlds load.
pub fn install_spawn_structure_filter(filter: fn(StructureKeys) -> bool) -> bool {
    EMBEDDER_SPAWN_STRUCTURES.set(filter).is_ok()
}

pub(crate) fn caches_spawn_bounds(key: StructureKeys) -> bool {
    !Structure::get(&key).spawn_overrides.is_empty()
        || EMBEDDER_SPAWN_STRUCTURES
            .get()
            .is_some_and(|filter| filter(key))
}

/// Cached structure and piece bounding boxes for spawn overrides intersecting a chunk.
#[derive(Clone, Debug)]
pub struct ChunkStructureBounds {
    pub structure: pumpkin_data::structures::StructureKeys,
    pub bounding_box: pumpkin_util::math::block_box::BlockBox,
    pub pieces: Box<[pumpkin_util::math::block_box::BlockBox]>,
}

impl ChunkStructureBounds {
    #[must_use]
    pub(crate) fn from_vanilla_collectors<'a>(
        chunk_x: i32,
        chunk_z: i32,
        collectors: impl IntoIterator<
            Item = (
                pumpkin_data::structures::StructureKeys,
                &'a std::sync::Mutex<
                    crate::generation::structure::structures::StructurePiecesCollector,
                >,
            ),
        >,
    ) -> Vec<Self> {
        let start_x = crate::generation::positions::chunk_pos::start_block_x(chunk_x);
        let start_z = crate::generation::positions::chunk_pos::start_block_z(chunk_z);
        let end_x = start_x + 15;
        let end_z = start_z + 15;

        let mut result: Vec<Self> = Vec::new();
        for (structure, collector) in collectors {
            if matches!(structure, StructureKeys::Custom(_)) || !caches_spawn_bounds(structure) {
                continue;
            }
            let mut guard = collector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.pieces.is_empty() {
                continue;
            }
            let bounding_box = guard.get_adjusted_bounding_box(&structure);
            if bounding_box.max.x < start_x
                || bounding_box.min.x > end_x
                || bounding_box.max.z < start_z
                || bounding_box.min.z > end_z
            {
                continue;
            }
            if result.iter().any(|existing| {
                existing.structure == structure && existing.bounding_box == bounding_box
            }) {
                continue;
            }
            let pieces: Box<[pumpkin_util::math::block_box::BlockBox]> = guard
                .pieces
                .iter()
                .map(|p| p.bounding_box())
                .filter(|b| {
                    b.max.x >= start_x && b.min.x <= end_x && b.max.z >= start_z && b.min.z <= end_z
                })
                .collect();
            result.push(Self {
                structure,
                bounding_box,
                pieces,
            });
        }
        result
    }
}

/// Cold, rarely populated per-chunk fields allocated on demand.
#[derive(Default)]
pub struct ChunkCold {
    pub post_processing: std::sync::Mutex<post_processing::PostProcessing>,
    pub custom_data: std::sync::Mutex<NbtCompound>,
    pub structure_spawn_bounds: std::sync::OnceLock<Box<[ChunkStructureBounds]>>,
}

// Clone here cause we want to clone a snapshot of the chunk so we don't block writing for too long
pub struct ChunkData {
    pub section: ChunkSections,
    /// See `https://minecraft.wiki/w/Heightmap` for more info
    pub heightmap: std::sync::Mutex<ChunkHeightmaps>,
    pub x: i32,
    pub z: i32,
    pub block_ticks: ChunkTickScheduler<&'static Block>,
    pub fluid_ticks: ChunkTickScheduler<&'static Fluid>,
    /// Incremented under the pending block entities lock when new live snapshots are installed.
    pub block_entity_snapshot_revision: AtomicU64,
    pub pending_block_entities: std::sync::Mutex<FxHashMap<BlockPos, NbtCompound>>,
    pub light_engine: std::sync::Mutex<ChunkLight>,
    pub light_populated: AtomicBool,
    pub status: ChunkStatus,
    pub blending_data: Option<Box<crate::generation::blender::blending_data::BlendingData>>,
    pub dirty: AtomicBool,
    /// Monotonic revision bumped whenever blocks, lighting, or block entities change.
    pub revision: AtomicU64,
    /// Whether this chunk was loaded from disk or modified after initial generation.
    /// Used when `LevelConfig::elide_untouched_chunks` is enabled so unmodified generated
    /// wilderness chunks are not written to disk while every touched chunk saves in full.
    pub modified_since_gen: AtomicBool,
    pub inhabited_time: AtomicU64,
    /// Root tags this server does not model, kept verbatim so a save does not
    /// strip them. A vanilla chunk carries `structures`, `PostProcessing`,
    /// `carving_mask` and others; writing the chunk back without them loses
    /// map data that nothing here can regenerate.
    pub preserved_tags: std::sync::Mutex<NbtCompound>,
    pub(crate) cold: std::sync::OnceLock<Box<ChunkCold>>,
}

pub struct ChunkEntityData {
    /// Chunk X
    pub x: i32,
    /// Chunk Z
    pub z: i32,
    pub data: std::sync::Mutex<Vec<NbtCompound>>,
    /// Whether the live entity list is authoritative. Activation consumes `data`, and
    /// unloading restores the saved records and clears this flag.
    pub live: AtomicBool,

    pub dirty: AtomicBool,
}

impl ChunkEntityData {
    /// Activation publishes entities under the data lock before setting the live flag.
    #[must_use]
    pub fn is_live_for_save(&self) -> bool {
        if self.live.load(std::sync::atomic::Ordering::Acquire) {
            return true;
        }
        let _data = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.live.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Represents pure block data for a chunk.
/// Subchunks are vertical portions of a chunk. They are 16 blocks tall.
/// There are currently 24 subchunks per chunk.
///
/// Inline bitset tracking which chunk sections contain random-ticking blocks or fluids.
/// Sections `0..64` live inline in `lo` with zero heap allocations; worlds taller than
/// 1,024 blocks spill into `overflow`.
pub struct RandomTickMask {
    lo: AtomicU64,
    overflow: Option<Box<[AtomicU64]>>,
}

impl RandomTickMask {
    #[must_use]
    pub fn new(section_count: usize) -> Self {
        let extra_words = section_count.saturating_sub(64).div_ceil(64);
        let overflow = (extra_words > 0).then(|| {
            (0..extra_words)
                .map(|_| AtomicU64::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        Self {
            lo: AtomicU64::new(0),
            overflow,
        }
    }

    #[inline]
    fn set_bit_mut(&mut self, section_index: usize) {
        if section_index < 64 {
            *self.lo.get_mut() |= 1u64 << section_index;
        } else if let Some(overflow) = self.overflow.as_mut() {
            let idx = (section_index - 64) / 64;
            if let Some(word) = overflow.get_mut(idx) {
                *word.get_mut() |= 1u64 << ((section_index - 64) % 64);
            }
        }
    }

    #[inline]
    fn update(&self, section_index: usize, ticking: bool) {
        let (word, bit) = if section_index < 64 {
            (&self.lo, 1u64 << section_index)
        } else if let Some(overflow) = self.overflow.as_deref() {
            let idx = (section_index - 64) / 64;
            let Some(word) = overflow.get(idx) else {
                return;
            };
            (word, 1u64 << ((section_index - 64) % 64))
        } else {
            return;
        };
        if ticking {
            word.fetch_or(bit, Ordering::Relaxed);
        } else {
            word.fetch_and(!bit, Ordering::Relaxed);
        }
    }

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        let lo_word = std::iter::once(&self.lo);
        let hi_words = self.overflow.as_deref().unwrap_or(&[]).iter();
        lo_word
            .chain(hi_words)
            .enumerate()
            .flat_map(|(word, mask)| {
                let mut bits = mask.load(Ordering::Relaxed);
                std::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let index = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    Some(word * 64 + index)
                })
            })
    }
}

pub struct ChunkSections {
    pub count: usize,
    pub block_sections: RwLock<Box<[BlockPalette]>>,
    pub random_tick_sections: RwLock<Option<Box<[RandomTickSectionCache]>>>,
    randomly_ticking_mask: RandomTickMask,
    save_beds: SaveBeds,
    pub(crate) contact_hazard_known: AtomicU64,
    pub(crate) contact_hazard_bits: AtomicU64,
    pub biome_sections: RwLock<Box<[BiomePalette]>>,
    pub min_y: i32,
}

#[derive(Default, Clone, Copy)]
pub struct RandomTickSectionCache {
    pub random_ticking_block_count: u16,
    pub random_ticking_fluid_count: u16,
}

impl RandomTickSectionCache {
    #[must_use]
    pub const fn is_randomly_ticking(&self) -> bool {
        self.random_ticking_block_count > 0 || self.random_ticking_fluid_count > 0
    }
}

impl ChunkSections {
    #[cfg(test)]
    #[must_use]
    pub fn dump_blocks(&self) -> Vec<BlockStateId> {
        self.block_sections
            .read()
            .unwrap()
            .iter()
            .flat_map(|section| section.iter())
            .collect()
    }

    #[cfg(test)]
    #[must_use]
    pub fn dump_biomes(&self) -> Vec<u8> {
        self.biome_sections
            .read()
            .unwrap()
            .iter()
            .flat_map(|section| section.iter())
            .collect()
    }
}

#[derive(Default, Clone)]
pub struct ChunkLight {
    pub sky_light: Box<[LightContainer]>,
    pub block_light: Box<[LightContainer]>,
    /// Runtime changes awaiting publication, separate from the chunk's save flag.
    pub pending_updates: LightUpdateSections,
}

impl ChunkLight {
    /// Compacts changed sections that returned to a uniform light level before wire encoding.
    pub fn compact_pending_sections(&mut self) {
        self.pending_updates.for_each_sky(|section| {
            if let Some(sec) = self.sky_light.get_mut(section) {
                sec.compact_if_uniform();
            }
        });
        self.pending_updates.for_each_block(|section| {
            if let Some(sec) = self.block_light.get_mut(section) {
                sec.compact_if_uniform();
            }
        });
    }
}

#[derive(Default, Clone)]
pub struct LightUpdateSections {
    /// Low 60 bits: dirty sky sections `0..60`.
    /// Top 4 bits (`60..64`): horizontal border faces (`BORDER_*`) touched by any pending light write.
    sky_lo: u64,
    block_lo: u64,
    overflow: Option<Box<(Vec<u64>, Vec<u64>)>>,
}

const _: () = assert!(std::mem::size_of::<LightUpdateSections>() == 24);

impl LightUpdateSections {
    const INLINE_SECTIONS: usize = 60;
    const INLINE_MASK: u64 = (1u64 << Self::INLINE_SECTIONS) - 1;
    const BORDER_SHIFT: u32 = 60;

    /// Chunk face `x == 0` (adjacent to `chunk_x - 1`).
    pub const BORDER_NEG_X: u8 = 1 << 0;
    /// Chunk face `x == 15` (adjacent to `chunk_x + 1`).
    pub const BORDER_POS_X: u8 = 1 << 1;
    /// Chunk face `z == 0` (adjacent to `chunk_z - 1`).
    pub const BORDER_NEG_Z: u8 = 1 << 2;
    /// Chunk face `z == 15` (adjacent to `chunk_z + 1`).
    pub const BORDER_POS_Z: u8 = 1 << 3;
    /// All four horizontal chunk faces.
    pub const BORDER_ALL: u8 =
        Self::BORDER_NEG_X | Self::BORDER_POS_X | Self::BORDER_NEG_Z | Self::BORDER_POS_Z;

    #[inline]
    #[must_use]
    pub const fn border_face_mask(local_x: usize, local_z: usize) -> u8 {
        let mut mask = 0u8;
        if local_x == 0 {
            mask |= Self::BORDER_NEG_X;
        } else if local_x == 15 {
            mask |= Self::BORDER_POS_X;
        }
        if local_z == 0 {
            mask |= Self::BORDER_NEG_Z;
        } else if local_z == 15 {
            mask |= Self::BORDER_POS_Z;
        }
        mask
    }

    #[inline]
    pub const fn record_border_faces(&mut self, faces: u8) {
        self.sky_lo |= ((faces & Self::BORDER_ALL) as u64) << Self::BORDER_SHIFT;
    }

    #[inline]
    pub const fn record_border_cell(&mut self, local_x: usize, local_z: usize) {
        self.record_border_faces(Self::border_face_mask(local_x, local_z));
    }

    #[inline]
    #[must_use]
    pub const fn border_faces(&self) -> u8 {
        ((self.sky_lo >> Self::BORDER_SHIFT) as u8) & Self::BORDER_ALL
    }

    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        (self.sky_lo & Self::INLINE_MASK) == 0 && self.block_lo == 0 && self.overflow.is_none()
    }

    /// Returns true when the chunk must be added to the publication queue.
    pub(crate) fn record(&mut self, section: usize, sky: bool) -> bool {
        let first = self.is_empty();
        if section < Self::INLINE_SECTIONS {
            let bit = 1u64 << section;
            if sky {
                self.sky_lo |= bit;
            } else {
                self.block_lo |= bit;
            }
            return first;
        }
        let overflow = self
            .overflow
            .get_or_insert_with(|| Box::new((Vec::new(), Vec::new())));
        let mask = if sky {
            &mut overflow.0
        } else {
            &mut overflow.1
        };
        let rem = section - Self::INLINE_SECTIONS;
        let word = rem / 64;
        if mask.len() <= word {
            mask.resize(word + 1, 0);
        }
        mask[word] |= 1u64 << (rem % 64);
        first
    }

    #[inline]
    pub fn for_each_sky(&self, f: impl FnMut(usize)) {
        Self::for_each_bits(
            self.sky_lo & Self::INLINE_MASK,
            self.overflow.as_deref().map_or(&[], |(s, _)| s.as_slice()),
            f,
        );
    }

    #[inline]
    pub fn for_each_block(&self, f: impl FnMut(usize)) {
        Self::for_each_bits(
            self.block_lo,
            self.overflow.as_deref().map_or(&[], |(_, b)| b.as_slice()),
            f,
        );
    }

    #[inline]
    fn for_each_bits(mut lo: u64, hi: &[u64], mut f: impl FnMut(usize)) {
        while lo != 0 {
            let bit = lo.trailing_zeros() as usize;
            lo &= lo - 1;
            f(bit);
        }
        for (word_idx, &word) in hi.iter().enumerate() {
            let mut bits = word;
            let base = Self::INLINE_SECTIONS + word_idx * 64;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                f(base + bit);
            }
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.sky_lo = 0;
        self.block_lo = 0;
        self.overflow = None;
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ChunkHeightmapType {
    WorldSurface = 0,
    MotionBlocking = 1,
    MotionBlockingNoLeaves = 2,
}
impl TryFrom<usize> for ChunkHeightmapType {
    type Error = &'static str;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::WorldSurface),
            1 => Ok(Self::MotionBlocking),
            2 => Ok(Self::MotionBlockingNoLeaves),
            _ => Err("Invalid usize value for ChunkHeightmapType. The value should be 0~2."),
        }
    }
}

impl ChunkHeightmapType {
    pub const ALL: [Self; 3] = [
        Self::WorldSurface,
        Self::MotionBlocking,
        Self::MotionBlockingNoLeaves,
    ];

    #[must_use]
    pub fn is_opaque(&self, block_state: &BlockState) -> bool {
        let block = block_state.id.to_block_id();
        match self {
            Self::WorldSurface => !block_state.is_air(),
            Self::MotionBlocking => blocks_movement(block_state, block) || block_state.is_liquid(),
            Self::MotionBlockingNoLeaves => {
                (blocks_movement(block_state, block) || block_state.is_liquid())
                    && !block.has_tag(MINECRAFT_LEAVES)
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChunkHeightmaps {
    pub world_surface: Option<Box<[i64; Self::LONGS]>>,
    pub motion_blocking: Option<Box<[i64; Self::LONGS]>>,
    pub motion_blocking_no_leaves: Option<Box<[i64; Self::LONGS]>>,
}

impl ChunkHeightmaps {
    /// Longs a heightmap occupies: 256 columns of 9 bits, 7 columns per long.
    pub const LONGS: usize = 37;

    pub fn set(&mut self, heightmap: ChunkHeightmapType, x: i32, z: i32, height: i32, min_y: i32) {
        let data = match heightmap {
            ChunkHeightmapType::WorldSurface => &mut self.world_surface,
            ChunkHeightmapType::MotionBlocking => &mut self.motion_blocking,
            ChunkHeightmapType::MotionBlockingNoLeaves => &mut self.motion_blocking_no_leaves,
        };

        let data = data.get_or_insert_with(|| Box::new([0; Self::LONGS]));

        let local_x = (x & 15) as usize;
        let local_z = (z & 15) as usize;
        let column_idx = local_z * 16 + local_x;

        // In Minecraft 1.16+, height is stored as (y - min_y + 1). 0 means below min_y.
        // It uses 9 bits per value, packed such that they do not cross u64 boundaries.
        // 64 / 9 = 7 values per u64.
        let val = (height - min_y + 1).max(0) as u64;

        let array_idx = column_idx / 7;
        let shift = (column_idx % 7) * 9;

        let mask = 0x1FFu64 << shift;

        let mut current = data[array_idx] as u64;
        current = (current & !mask) | ((val & 0x1FF) << shift);
        data[array_idx] = current as i64;
    }

    #[must_use]
    pub fn get(&self, heightmap: ChunkHeightmapType, x: i32, z: i32, min_y: i32) -> i32 {
        let data = match heightmap {
            ChunkHeightmapType::WorldSurface => &self.world_surface,
            ChunkHeightmapType::MotionBlocking => &self.motion_blocking,
            ChunkHeightmapType::MotionBlockingNoLeaves => &self.motion_blocking_no_leaves,
        };

        let Some(data) = data else {
            return min_y - 1;
        };

        let local_x = (x & 15) as usize;
        let local_z = (z & 15) as usize;
        let column_idx = local_z * 16 + local_x;

        let array_idx = column_idx / 7;
        let shift = (column_idx % 7) * 9;

        let current = data[array_idx] as u64;
        let val = (current >> shift) & 0x1FF;

        (val as i32) + min_y - 1
    }

    /// Whether both hold the same height in every column of every map. A missing map
    /// reads as all columns empty, so it equals an all-empty one.
    #[must_use]
    pub fn same_columns(&self, other: &Self, min_y: i32) -> bool {
        ChunkHeightmapType::ALL.iter().all(|&hm_type| {
            (0..16).all(|x| {
                (0..16).all(|z| self.get(hm_type, x, z, min_y) == other.get(hm_type, x, z, min_y))
            })
        })
    }

    /// Applies a block change to every heightmap in a single downward walk.
    ///
    /// Each map settles on its own predicate, so one walk reads and unpacks a column block
    /// once instead of once per map.
    pub fn update_all<F>(
        &mut self,
        local_x: i32,
        local_y: i32,
        local_z: i32,
        block_state: &BlockState,
        min_y: i32,
        get_block: F,
    ) where
        F: Fn(i32) -> &'static BlockState,
    {
        let mut searching = [None; ChunkHeightmapType::ALL.len()];
        let mut remaining = 0usize;

        for &heightmap_type in &ChunkHeightmapType::ALL {
            let first_available = self.get(heightmap_type, local_x, local_z, min_y) + 1;
            if local_y <= first_available - 2 {
                continue;
            }

            if heightmap_type.is_opaque(block_state) {
                if local_y >= first_available {
                    self.set(heightmap_type, local_x, local_z, local_y, min_y);
                }
            } else if first_available - 1 == local_y {
                searching[remaining] = Some(heightmap_type);
                remaining += 1;
            }
        }

        if remaining == 0 {
            return;
        }

        let mut open = remaining;
        for y in (min_y..local_y).rev() {
            let state = get_block(y);
            for slot in &mut searching[..remaining] {
                if let Some(heightmap_type) = *slot
                    && heightmap_type.is_opaque(state)
                {
                    self.set(heightmap_type, local_x, local_z, y, min_y);
                    *slot = None;
                    open -= 1;
                }
            }
            if open == 0 {
                return;
            }
        }

        // Nothing opaque below, so whatever is still searching bottoms out.
        for slot in searching[..remaining].iter().flatten() {
            self.set(*slot, local_x, local_z, min_y - 1, min_y);
        }
    }
}

/// The Heightmap for a completely empty chunk
impl Default for ChunkHeightmaps {
    fn default() -> Self {
        Self {
            motion_blocking: None,
            motion_blocking_no_leaves: None,
            world_surface: None,
        }
    }
}

impl ChunkSections {
    #[must_use]
    pub fn build_random_tick_sections_cache(
        block_sections: &[BlockPalette],
    ) -> (Option<Box<[RandomTickSectionCache]>>, RandomTickMask) {
        let mut mask = RandomTickMask::new(block_sections.len());
        let mut has_ticks = false;
        let cache = block_sections
            .iter()
            .enumerate()
            .map(|(i, section)| {
                let (random_ticking_block_count, random_ticking_fluid_count) =
                    section.random_ticking_counts();
                if random_ticking_block_count > 0 || random_ticking_fluid_count > 0 {
                    mask.set_bit_mut(i);
                    has_ticks = true;
                }
                RandomTickSectionCache {
                    random_ticking_block_count,
                    random_ticking_fluid_count,
                }
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();

        if has_ticks {
            (Some(cache), mask)
        } else {
            (None, mask)
        }
    }

    pub(crate) fn randomly_ticking_sections(&self) -> impl Iterator<Item = usize> + '_ {
        self.randomly_ticking_mask.iter()
    }

    fn update_random_tick_mask(&self, section_index: usize, ticking: bool) {
        self.randomly_ticking_mask.update(section_index, ticking);
    }

    #[inline]
    fn invalidate_contact_hazard_section(&self, section_index: usize) {
        if section_index < 64 {
            let bit = 1u64 << section_index;
            if (self.contact_hazard_known.load(Ordering::Relaxed) & bit) != 0 {
                self.contact_hazard_known.fetch_and(!bit, Ordering::Release);
            }
        }
    }

    /// Returns whether `section_index` contains any block matching `predicate`,
    /// caching the result per section until a block write invalidates that section.
    /// Callers must pass a consistent predicate over the chunk's lifetime.
    pub fn section_has_contact_hazard(
        &self,
        section_index: usize,
        predicate: impl Fn(BlockStateId) -> bool,
    ) -> bool {
        if section_index < 64 {
            let bit = 1u64 << section_index;
            if (self.contact_hazard_known.load(Ordering::Acquire) & bit) != 0 {
                return (self.contact_hazard_bits.load(Ordering::Acquire) & bit) != 0;
            }
            let blocks = self
                .block_sections
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let has = blocks
                .get(section_index)
                .is_none_or(|palette| palette.contains_matching(predicate));
            // Keep `blocks` read guard held while publishing so writers holding
            // `block_sections.write()` cannot race with invalidation.
            if has {
                self.contact_hazard_bits.fetch_or(bit, Ordering::Release);
            } else {
                self.contact_hazard_bits.fetch_and(!bit, Ordering::Release);
            }
            self.contact_hazard_known.fetch_or(bit, Ordering::Release);
            drop(blocks);
            has
        } else {
            let blocks = self
                .block_sections
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            blocks
                .get(section_index)
                .is_none_or(|palette| palette.contains_matching(predicate))
        }
    }

    #[must_use]
    pub fn new(num_sections: usize, min_y: i32) -> Self {
        let block_sections = vec![BlockPalette::default(); num_sections].into_boxed_slice();
        let (random_tick_sections, randomly_ticking_mask) =
            Self::build_random_tick_sections_cache(&block_sections);
        let biome_sections = vec![BiomePalette::default(); num_sections].into_boxed_slice();

        Self {
            count: num_sections,
            block_sections: RwLock::new(block_sections),
            save_beds: SaveBeds::default(),
            random_tick_sections: RwLock::new(random_tick_sections),
            randomly_ticking_mask,
            contact_hazard_known: AtomicU64::new(0),
            contact_hazard_bits: AtomicU64::new(0),
            biome_sections: RwLock::new(biome_sections),
            min_y,
        }
    }

    #[must_use]
    pub(crate) fn from_palettes(
        block_sections: Box<[BlockPalette]>,
        biome_sections: Box<[BiomePalette]>,
        min_y: i32,
    ) -> Self {
        assert_eq!(
            block_sections.len(),
            biome_sections.len(),
            "block and biome section counts must match"
        );
        let count = block_sections.len();
        let (random_tick_sections, randomly_ticking_mask) =
            Self::build_random_tick_sections_cache(&block_sections);

        Self {
            count,
            block_sections: RwLock::new(block_sections),
            save_beds: SaveBeds::default(),
            random_tick_sections: RwLock::new(random_tick_sections),
            randomly_ticking_mask,
            contact_hazard_known: AtomicU64::new(0),
            contact_hazard_bits: AtomicU64::new(0),
            biome_sections: RwLock::new(biome_sections),
            min_y,
        }
    }

    #[must_use]
    pub fn get_block_absolute_y(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
    ) -> Option<BlockStateId> {
        let y = y - self.min_y;
        if y < 0 {
            None
        } else {
            let relative_y = y as usize;
            self.get_relative_block(relative_x, relative_y, relative_z)
        }
    }

    /// Reads multiple `(relative_x, absolute_y, relative_z)` positions under a single
    /// `block_sections` read lock.
    pub fn get_blocks_absolute_y(
        &self,
        coords: &[(usize, i32, usize)],
        out: &mut [Option<BlockStateId>],
    ) {
        debug_assert_eq!(coords.len(), out.len());
        let sections = self
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let min_y = self.min_y;
        for (&(rx, y, rz), slot) in coords.iter().zip(out.iter_mut()) {
            let rel = y - min_y;
            *slot = if rel < 0 {
                None
            } else {
                let rel_y = rel as usize;
                let idx = rel_y >> 4;
                sections.get(idx).map(|s| s.get(rx, rel_y & 15, rz))
            };
        }
    }

    /// Reads `(y - 1, y, y + 1)` under a single `block_sections` read lock.
    #[must_use]
    pub fn get_block_column_3_absolute_y(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
    ) -> (
        Option<BlockStateId>,
        Option<BlockStateId>,
        Option<BlockStateId>,
    ) {
        let rel = y - self.min_y;
        let sections = self
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if rel > 0 {
            let u = rel as usize;
            let sec = u >> 4;
            let in_sec = u & 15;
            if in_sec > 0 && in_sec < 15 && sec < sections.len() {
                let palette = &sections[sec];
                return (
                    Some(palette.get(relative_x, in_sec - 1, relative_z)),
                    Some(palette.get(relative_x, in_sec, relative_z)),
                    Some(palette.get(relative_x, in_sec + 1, relative_z)),
                );
            }
        }
        let read_at = |ry: i32| -> Option<BlockStateId> {
            if ry < 0 {
                return None;
            }
            let u = ry as usize;
            sections
                .get(u >> 4)
                .map(|palette| palette.get(relative_x, u & 15, relative_z))
        };
        (read_at(rel - 1), read_at(rel), read_at(rel + 1))
    }

    /// Reads `(y, y + 1)` under a single `block_sections` read lock.
    #[must_use]
    pub fn get_block_pair_up_absolute_y(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
    ) -> (Option<BlockStateId>, Option<BlockStateId>) {
        let rel = y - self.min_y;
        let sections = self
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if rel >= 0 {
            let u = rel as usize;
            let sec = u >> 4;
            let in_sec = u & 15;
            if in_sec < 15 && sec < sections.len() {
                let palette = &sections[sec];
                return (
                    Some(palette.get(relative_x, in_sec, relative_z)),
                    Some(palette.get(relative_x, in_sec + 1, relative_z)),
                );
            }
        }
        let read_at = |ry: i32| -> Option<BlockStateId> {
            if ry < 0 {
                return None;
            }
            let u = ry as usize;
            sections
                .get(u >> 4)
                .map(|palette| palette.get(relative_x, u & 15, relative_z))
        };
        (read_at(rel), read_at(rel + 1))
    }

    /// Visit every block in a chunk-local `[min_rx..=max_rx, min_y..=max_y, min_rz..=max_rz]`
    /// box while holding `block_sections` read lock once, skipping homogeneous sections
    /// that match `skip_homogeneous`.
    pub fn visit_blocks_in_chunk_bounds(
        &self,
        min: (usize, i32, usize),
        max: (usize, i32, usize),
        skip_homogeneous: impl Fn(BlockStateId) -> bool,
        mut on_block: impl FnMut(usize, i32, usize, BlockStateId) -> std::ops::ControlFlow<()>,
    ) {
        let (min_rx, min_y, min_rz) = min;
        let (max_rx, max_y, max_rz) = max;
        if min_rx > max_rx || min_rz > max_rz || min_y > max_y {
            return;
        }
        let Some(max_rel_y) = max_y
            .checked_sub(self.min_y)
            .and_then(|v| usize::try_from(v).ok())
        else {
            return;
        };
        let min_rel_y = min_y
            .checked_sub(self.min_y)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);

        let sections = self
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sections.is_empty() {
            return;
        }
        let min_sec = min_rel_y / BlockPalette::SIZE;
        let max_sec = (max_rel_y / BlockPalette::SIZE).min(sections.len() - 1);
        if min_sec > max_sec {
            return;
        }

        for (sec_offset, section) in sections[min_sec..=max_sec].iter().enumerate() {
            if let BlockPalette::Homogeneous(state_id) = section
                && skip_homogeneous(*state_id)
            {
                continue;
            }
            let sec_idx = min_sec + sec_offset;
            let sec_base_rel_y = sec_idx * BlockPalette::SIZE;
            let ry_start = min_rel_y.saturating_sub(sec_base_rel_y);
            let ry_end = (max_rel_y - sec_base_rel_y).min(BlockPalette::SIZE - 1);
            for ry in ry_start..=ry_end {
                let abs_y = self.min_y + i32::try_from(sec_base_rel_y + ry).unwrap_or(0);
                for rz in min_rz..=max_rz {
                    for rx in min_rx..=max_rx {
                        let state_id = section.get(rx, ry, rz);
                        if on_block(rx, abs_y, rz, state_id).is_break() {
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Scan the 24 neighbors in the 3x3x3 cube around `(rx, abs_y, rz)` (`dy in -1..=1`,
    /// `dx in -1..=1`, `dz in -1..=1`, skipping `dx == 0 && dz == 0`) while holding the
    /// `block_sections` read lock once, preserving exact `(dy, dx, dz)` iteration order.
    /// Homogeneous sections are classified once per `dy` slice instead of 8 times.
    /// Caller guarantees `1 <= rx <= 14`, `1 <= rz <= 14`, and `abs_y - 1 >= self.min_y`.
    pub fn find_in_3x3x3_neighbors<R>(
        &self,
        rx: usize,
        abs_y: i32,
        rz: usize,
        mut classify: impl FnMut(BlockStateId) -> Option<R>,
    ) -> Option<R> {
        let sections = self
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let section_count = sections.len();
        for dy in -1..=1i32 {
            let rel_y = (abs_y + dy - self.min_y) as usize;
            let sec_idx = rel_y / BlockPalette::SIZE;
            if sec_idx >= section_count {
                if let Some(hit) = classify(BlockStateId::AIR) {
                    return Some(hit);
                }
                continue;
            }
            let section = &sections[sec_idx];
            if let BlockPalette::Homogeneous(state_id) = section {
                if let Some(hit) = classify(*state_id) {
                    return Some(hit);
                }
                continue;
            }
            let in_sec_y = rel_y & (BlockPalette::SIZE - 1);
            for dx in -1..=1isize {
                let nx = (rx as isize + dx) as usize;
                for dz in -1..=1isize {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let nz = (rz as isize + dz) as usize;
                    if let Some(hit) = classify(section.get(nx, in_sec_y, nz)) {
                        return Some(hit);
                    }
                }
            }
        }
        None
    }

    /// Inspect a state while holding the section read lock. The closure must
    /// not perform world operations or acquire the section lock again.
    pub fn with_block_absolute_y<R>(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
        inspect: impl FnOnce(BlockStateId) -> R,
    ) -> Option<R> {
        let y = y.checked_sub(self.min_y)?;
        let relative_y = usize::try_from(y).ok()?;
        let sections = self
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let section = sections.get(relative_y / BlockPalette::SIZE)?;
        Some(inspect(section.get(
            relative_x,
            relative_y % BlockPalette::SIZE,
            relative_z,
        )))
    }

    pub fn set_block_absolute_y(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) -> BlockStateId {
        let y = y - self.min_y;
        if y < 0 {
            return Block::AIR.default_state.id;
        }
        let relative_y = y as usize;
        self.set_block_no_heightmap_update(relative_x, relative_y, relative_z, block_state_id)
    }

    #[must_use]
    pub fn get_rough_biome_absolute_y(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
    ) -> Option<u8> {
        let y = y - self.min_y;
        if y < 0 {
            None
        } else {
            let relative_y = y as usize;
            self.get_noise_biome(
                relative_y / BlockPalette::SIZE,
                relative_x >> 2 & 3,
                relative_y >> 2 & 3,
                relative_z >> 2 & 3,
            )
        }
    }

    /// Reads the biome at world quart coordinates, clamping `quart_y` to this chunk's height
    /// like vanilla `ChunkAccess.getNoiseBiome`.
    #[must_use]
    pub fn get_noise_biome_quart(&self, quart_x: i32, quart_y: i32, quart_z: i32) -> Option<u8> {
        if self.count == 0 {
            return None;
        }
        let min_quart = self.min_y >> 2;
        let max_quart = min_quart + (self.count as i32) * 4 - 1;
        let clamped_y = quart_y.clamp(min_quart, max_quart);
        let rel_quart_y = (clamped_y - min_quart) as usize;
        self.get_noise_biome(
            rel_quart_y / 4,
            (quart_x & 3) as usize,
            rel_quart_y & 3,
            (quart_z & 3) as usize,
        )
    }

    /// Runs `f` with the block sections read guard held once.
    ///
    /// `get_relative_block` takes and releases that guard per block. A caller walking a
    /// whole column pays it per step for one and the same chunk, which for a full-height
    /// scan is a few hundred lock round trips that all protect the same data. Taking the
    /// guard once and indexing inside is the same work minus the lock traffic.
    pub fn with_blocks<R>(&self, f: impl FnOnce(&[BlockPalette]) -> R) -> R {
        let sections = self
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&sections)
    }

    /// Gets the given block in the chunk
    fn get_relative_block(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
    ) -> Option<BlockStateId> {
        debug_assert!(relative_x < BlockPalette::SIZE);
        debug_assert!(relative_z < BlockPalette::SIZE);

        let section_index = relative_y / BlockPalette::SIZE;
        let relative_y = relative_y % BlockPalette::SIZE;
        self.block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(section_index)
            .map(|section| section.get(relative_x, relative_y, relative_z))
    }

    /// Sets the given block in the chunk, returning the old block state ID
    #[inline]
    pub fn set_relative_block(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) -> BlockStateId {
        self.set_block_no_heightmap_update(relative_x, relative_y, relative_z, block_state_id)
    }

    /// Sets the given block in the chunk, returning the old block
    /// Contrary to `set_block` this does not update the heightmap.
    ///
    /// Only use this if you know you don't need to update the heightmap
    /// or if you manually set the heightmap in `empty_with_heightmap`
    pub fn set_block_no_heightmap_update(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) -> BlockStateId {
        self.set_block_if_no_heightmap_update(
            relative_x,
            relative_y,
            relative_z,
            block_state_id,
            |_| true,
        )
        .unwrap_or(BlockStateId::AIR)
    }

    /// Like `set_block_no_heightmap_update`, but only sets the block when `condition` accepts
    /// the current state. The check and the write share one lock, so no other write can land
    /// in between. Returns the replaced state, or `None` when nothing was written.
    pub fn set_block_if_no_heightmap_update(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state_id: BlockStateId,
        condition: impl FnOnce(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        self.set_checked_with_save(
            [relative_x, relative_y, relative_z],
            block_state_id,
            BedWrite::Native,
            condition,
        )
        .map(|(old, _)| old)
    }

    fn set_checked_with_save(
        &self,
        [relative_x, y_in_chunk, relative_z]: [usize; 3],
        block_state_id: BlockStateId,
        mode: BedWrite,
        condition: impl FnOnce(BlockStateId) -> bool,
    ) -> Option<(BlockStateId, bool)> {
        let relative_y = y_in_chunk;
        debug_assert!(relative_x < BlockPalette::SIZE);
        debug_assert!(relative_z < BlockPalette::SIZE);

        let section_index = relative_y / BlockPalette::SIZE;
        let relative_y = relative_y % BlockPalette::SIZE;

        // Keep lock order consistent to avoid deadlocks: block sections first, then random-tick cache.
        let mut sections = self
            .block_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut random_tick_sections_guard = self
            .random_tick_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(section) = sections.get_mut(section_index) {
            let old = section.get(relative_x, relative_y, relative_z);
            if !mode.permits(old, block_state_id) || !condition(old) {
                return None;
            }
            let replaced_block_state_id =
                section.set(relative_x, relative_y, relative_z, block_state_id);
            let projection_changed = self.save_beds.write(
                SaveBeds::key(relative_x, y_in_chunk, relative_z),
                mode,
                replaced_block_state_id,
                block_state_id,
            );
            if replaced_block_state_id == block_state_id {
                return Some((replaced_block_state_id, projection_changed));
            }
            self.invalidate_contact_hazard_section(section_index);

            if (has_random_ticks(block_state_id) || has_random_ticking_fluid(block_state_id))
                && random_tick_sections_guard.is_none()
            {
                let new_cache =
                    vec![RandomTickSectionCache::default(); self.count].into_boxed_slice();
                *random_tick_sections_guard = Some(new_cache);
            }

            if let Some(random_tick_sections) = random_tick_sections_guard.as_mut() {
                let random_tick_cache = &mut random_tick_sections[section_index];
                if has_random_ticks(replaced_block_state_id) {
                    random_tick_cache.random_ticking_block_count = random_tick_cache
                        .random_ticking_block_count
                        .saturating_sub(1);
                }
                if has_random_ticking_fluid(replaced_block_state_id) {
                    random_tick_cache.random_ticking_fluid_count = random_tick_cache
                        .random_ticking_fluid_count
                        .saturating_sub(1);
                }

                if has_random_ticks(block_state_id) {
                    random_tick_cache.random_ticking_block_count = random_tick_cache
                        .random_ticking_block_count
                        .saturating_add(1);
                }
                if has_random_ticking_fluid(block_state_id) {
                    random_tick_cache.random_ticking_fluid_count = random_tick_cache
                        .random_ticking_fluid_count
                        .saturating_add(1);
                }

                self.update_random_tick_mask(
                    section_index,
                    random_tick_cache.is_randomly_ticking(),
                );
            }

            return Some((replaced_block_state_id, projection_changed));
        }
        None
    }

    pub fn set_relative_biome(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        biome_id: u8,
    ) {
        debug_assert!(relative_x < BiomePalette::SIZE);
        debug_assert!(relative_z < BiomePalette::SIZE);

        let section_index = relative_y / BiomePalette::SIZE;
        let relative_y = relative_y % BiomePalette::SIZE;
        if let Some(section) = self
            .biome_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(section_index)
        {
            section.set(relative_x, relative_y, relative_z, biome_id);
        }
    }

    #[must_use]
    pub fn get_noise_biome(
        &self,
        index: usize,
        scale_x: usize,
        scale_y: usize,
        scale_z: usize,
    ) -> Option<u8> {
        debug_assert!(scale_x < BiomePalette::SIZE);
        debug_assert!(scale_z < BiomePalette::SIZE);
        self.biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(index)
            .map(|section| section.get(scale_x, scale_y, scale_z))
    }

    #[must_use]
    pub fn get_top_y(&self, relative_x: usize, relative_z: usize, first_y: i32) -> Option<i32> {
        debug_assert!(relative_x < BlockPalette::SIZE);
        debug_assert!(relative_z < BlockPalette::SIZE);

        let mut y = first_y;
        while y >= self.min_y {
            if let Some(block_state_id) = self.get_block_absolute_y(relative_x, y, relative_z)
                && !is_air(block_state_id)
            {
                return Some(y);
            }
            y -= 1;
        }
        None
    }
}

impl ChunkData {
    pub(crate) fn init_cold(
        post_processing: post_processing::PostProcessing,
        custom_data: NbtCompound,
        structure_spawn_bounds: std::sync::OnceLock<Box<[ChunkStructureBounds]>>,
    ) -> std::sync::OnceLock<Box<ChunkCold>> {
        let lock = std::sync::OnceLock::new();
        if !post_processing.is_empty()
            || !custom_data.is_empty()
            || structure_spawn_bounds.get().is_some()
        {
            let _ = lock.set(Box::new(ChunkCold {
                post_processing: std::sync::Mutex::new(post_processing),
                custom_data: std::sync::Mutex::new(custom_data),
                structure_spawn_bounds,
            }));
        }
        lock
    }

    #[inline]
    pub(crate) fn cold(&self) -> &ChunkCold {
        self.cold.get_or_init(|| Box::new(ChunkCold::default()))
    }

    #[inline]
    pub(crate) fn cold_if_init(&self) -> Option<&ChunkCold> {
        self.cold.get().map(Box::as_ref)
    }

    #[inline]
    #[must_use]
    pub fn post_processing(&self) -> &std::sync::Mutex<post_processing::PostProcessing> {
        &self.cold().post_processing
    }

    #[inline]
    #[must_use]
    pub fn post_processing_if_init(
        &self,
    ) -> Option<&std::sync::Mutex<post_processing::PostProcessing>> {
        self.cold_if_init().map(|c| &c.post_processing)
    }

    #[inline]
    #[must_use]
    pub fn custom_data(&self) -> &std::sync::Mutex<NbtCompound> {
        &self.cold().custom_data
    }

    #[inline]
    #[must_use]
    pub fn custom_data_if_init(&self) -> Option<&std::sync::Mutex<NbtCompound>> {
        self.cold_if_init().map(|c| &c.custom_data)
    }

    #[inline]
    #[must_use]
    pub fn structure_spawn_bounds(&self) -> &std::sync::OnceLock<Box<[ChunkStructureBounds]>> {
        &self.cold().structure_spawn_bounds
    }

    /// Whether generation still needs to update blocks before the chunk is sent.
    #[must_use]
    pub fn has_pending_post_processing(&self) -> bool {
        self.post_processing_if_init().is_some_and(|pp| {
            !pp.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        })
    }

    /// Whether this chunk has been loaded from disk or modified since initial generation.
    #[inline]
    #[must_use]
    pub fn is_modified_since_gen(&self) -> bool {
        self.modified_since_gen.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn empty(x: i32, z: i32) -> Self {
        Self {
            section: ChunkSections::new(24, -64),
            heightmap: std::sync::Mutex::new(ChunkHeightmaps::default()),
            x,
            z,
            block_ticks: ChunkTickScheduler::default(),
            fluid_ticks: ChunkTickScheduler::default(),
            block_entity_snapshot_revision: AtomicU64::new(0),
            pending_block_entities: std::sync::Mutex::new(FxHashMap::default()),
            light_engine: std::sync::Mutex::new(ChunkLight::default()),
            light_populated: std::sync::atomic::AtomicBool::new(false),
            status: ChunkStatus::Full,
            blending_data: None,
            dirty: std::sync::atomic::AtomicBool::new(false),
            revision: std::sync::atomic::AtomicU64::new(0),
            modified_since_gen: std::sync::atomic::AtomicBool::new(false),
            inhabited_time: std::sync::atomic::AtomicU64::new(0),
            preserved_tags: std::sync::Mutex::new(NbtCompound::new()),
            cold: std::sync::OnceLock::new(),
        }
    }

    #[must_use]
    pub fn empty_sync(x: i32, z: i32) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self::empty(x, z))
    }

    /// Returns the replaced block state ID
    pub fn set_block_absolute_y(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) -> BlockStateId {
        self.set_block_absolute_y_if(relative_x, y, relative_z, block_state_id, |_| true)
            .unwrap_or(Block::AIR.default_state.id)
    }

    /// Sets the block only when `condition` accepts the current state, atomically.
    /// Returns the replaced block state ID, or `None` when nothing was written.
    pub fn set_block_absolute_y_if(
        &self,
        relative_x: usize,
        y: i32,
        relative_z: usize,
        block_state_id: BlockStateId,
        condition: impl FnOnce(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        self.set_checked_with_save(
            [relative_x, relative_z],
            y,
            block_state_id,
            BedWrite::Native,
            condition,
        )
    }

    /// Apply a verified bed object's occupied transition. Only a matching free-to-occupied
    /// transition can create a disk projection, never an ordinary terrain or NBT write.
    pub fn set_bed_half_state_if(
        &self,
        xz: [usize; 2],
        y: i32,
        new: BlockStateId,
        acquiring: bool,
        condition: impl FnOnce(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        self.set_checked_with_save(
            xz,
            y,
            new,
            if acquiring {
                BedWrite::Acquire
            } else {
                BedWrite::EndOrOrdinary
            },
            condition,
        )
    }

    fn set_checked_with_save(
        &self,
        [relative_x, relative_z]: [usize; 2],
        y: i32,
        block_state_id: BlockStateId,
        mode: BedWrite,
        condition: impl FnOnce(BlockStateId) -> bool,
    ) -> Option<BlockStateId> {
        let min_y = self.section.min_y;
        let y_rel = y - min_y;
        if y_rel < 0 {
            return None;
        }
        let relative_y = y_rel as usize;

        let (old, projection_changed) = self.section.set_checked_with_save(
            [relative_x, relative_y, relative_z],
            block_state_id,
            mode,
            condition,
        )?;
        if projection_changed {
            self.dirty.store(true, Ordering::Relaxed);
            if old == block_state_id {
                self.revision.fetch_add(1, Ordering::Release);
                self.modified_since_gen.store(true, Ordering::Relaxed);
            }
        }
        if old != block_state_id {
            self.revision
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            let state = BlockState::from_id(block_state_id);
            self.update_heightmap(relative_x, relative_y, relative_z, state);
            self.modified_since_gen.store(true, Ordering::Relaxed);
        }
        Some(old)
    }

    /// Sets multiple blocks in the chunk at absolute Y coordinates in a single batch.
    ///
    /// This acquires section write locks and heightmap locks once across all updates,
    /// significantly speeding up bulk block modifications.
    ///
    /// Returns a list of `(relative_x, y, relative_z, replaced_block_state_id)`.
    pub fn set_blocks_batch(
        &self,
        updates: impl IntoIterator<Item = (usize, i32, usize, BlockStateId)>,
    ) -> Vec<(usize, i32, usize, BlockStateId)> {
        let min_y = self.section.min_y;
        let mut results = Vec::new();

        let mut sections = self
            .section
            .block_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut random_tick_sections_guard = self
            .section
            .random_tick_sections
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut changed_columns = FxHashSet::default();
        let mut modified = false;

        for (rel_x, y, rel_z, new_state_id) in updates {
            let y_rel = y - min_y;
            if y_rel < 0 {
                continue;
            }
            let rel_y = y_rel as usize;
            let section_index = rel_y / BlockPalette::SIZE;
            let sub_y = rel_y % BlockPalette::SIZE;

            if let Some(section) = sections.get_mut(section_index) {
                let replaced_id = section.set(rel_x, sub_y, rel_z, new_state_id);
                if replaced_id != new_state_id {
                    self.section.save_beds.write(
                        SaveBeds::key(rel_x, rel_y, rel_z),
                        BedWrite::Native,
                        replaced_id,
                        new_state_id,
                    );
                    self.section
                        .invalidate_contact_hazard_section(section_index);
                    modified = true;
                    changed_columns.insert((rel_x, rel_z));
                    if (has_random_ticks(new_state_id) || has_random_ticking_fluid(new_state_id))
                        && random_tick_sections_guard.is_none()
                    {
                        let new_cache = vec![RandomTickSectionCache::default(); self.section.count]
                            .into_boxed_slice();
                        *random_tick_sections_guard = Some(new_cache);
                    }

                    if let Some(random_tick_sections) = random_tick_sections_guard.as_mut() {
                        let random_tick_cache = &mut random_tick_sections[section_index];
                        if has_random_ticks(replaced_id) {
                            random_tick_cache.random_ticking_block_count = random_tick_cache
                                .random_ticking_block_count
                                .saturating_sub(1);
                        }
                        if has_random_ticking_fluid(replaced_id) {
                            random_tick_cache.random_ticking_fluid_count = random_tick_cache
                                .random_ticking_fluid_count
                                .saturating_sub(1);
                        }
                        if has_random_ticks(new_state_id) {
                            random_tick_cache.random_ticking_block_count = random_tick_cache
                                .random_ticking_block_count
                                .saturating_add(1);
                        }
                        if has_random_ticking_fluid(new_state_id) {
                            random_tick_cache.random_ticking_fluid_count = random_tick_cache
                                .random_ticking_fluid_count
                                .saturating_add(1);
                        }

                        self.section.update_random_tick_mask(
                            section_index,
                            random_tick_cache.is_randomly_ticking(),
                        );
                    }
                }
                results.push((rel_x, y, rel_z, replaced_id));
            }
        }

        if modified {
            self.dirty.store(true, std::sync::atomic::Ordering::Relaxed);
            self.revision
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            self.modified_since_gen
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }

        drop(sections);
        drop(random_tick_sections_guard);

        if !changed_columns.is_empty() {
            let mut heightmap = self
                .heightmap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.scan_heightmap_columns(&mut heightmap, changed_columns);
        }

        results
    }

    fn update_heightmap(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state: &BlockState,
    ) {
        let mut heightmap = self
            .heightmap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let min_y = self.section.min_y;
        let x = relative_x as i32;
        let y = relative_y as i32 + min_y;
        let z = relative_z as i32;

        // One sections guard for the walk, instead of one per block read.
        self.section.with_blocks(|sections| {
            heightmap.update_all(x, y, z, block_state, min_y, |y_at| {
                let local_y = (y_at - min_y) as usize;
                let id = sections
                    .get(local_y / BlockPalette::SIZE)
                    .map_or(BlockStateId::AIR, |section| {
                        section.get(relative_x, local_y % BlockPalette::SIZE, relative_z)
                    });
                BlockState::from_id(id)
            });
        });
    }

    /// Gets the given block in the chunk
    #[inline]
    #[must_use]
    pub fn get_relative_block(
        &self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
    ) -> Option<BlockStateId> {
        self.section
            .get_relative_block(relative_x, relative_y, relative_z)
    }

    /// Sets the given block in the chunk
    #[inline]
    pub fn set_relative_block(
        &mut self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) {
        let state = BlockState::from_id(block_state_id);
        self.update_heightmap(relative_x, relative_y, relative_z, state);
        self.section
            .set_relative_block(relative_x, relative_y, relative_z, block_state_id);
    }

    /// Sets the given block in the chunk, returning the old block
    /// Contrary to `set_block` this does not update the heightmap.
    ///
    /// Only use this if you know you don't need to update the heightmap
    /// or if you manually set the heightmap in `empty_with_heightmap`
    #[inline]
    pub fn set_block_no_heightmap_update(
        &mut self,
        relative_x: usize,
        relative_y: usize,
        relative_z: usize,
        block_state_id: BlockStateId,
    ) {
        self.section
            .set_relative_block(relative_x, relative_y, relative_z, block_state_id);
    }

    /// Rebuilds every heightmap from the blocks.
    pub fn calculate_heightmap(&self) -> ChunkHeightmaps {
        let mut heightmaps = ChunkHeightmaps::default();
        self.scan_heightmap_columns(
            &mut heightmaps,
            (0..16).flat_map(|x| (0..16).map(move |z| (x, z))),
        );
        heightmaps
    }

    /// Sets every heightmap of the given columns from their highest matching block.
    fn scan_heightmap_columns(
        &self,
        heightmaps: &mut ChunkHeightmaps,
        columns: impl IntoIterator<Item = (usize, usize)>,
    ) {
        let min_y = self.section.min_y;
        self.section.with_blocks(|sections| {
            // Top down. An all-air section holds no column top, so it is never walked.
            let filled: Vec<(i32, &BlockPalette)> = sections
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, section)| !section.has_only_air())
                .map(|(index, section)| (min_y + (index * BlockPalette::SIZE) as i32, section))
                .collect();

            for (x, z) in columns {
                let mut found = [false; ChunkHeightmapType::ALL.len()];
                'column: for &(base_y, section) in &filled {
                    for y in (0..BlockPalette::SIZE).rev() {
                        let state_id = section.get(x, y, z);
                        if is_air(state_id) {
                            continue;
                        }
                        let state = BlockState::from_id(state_id);
                        for hm_type in ChunkHeightmapType::ALL {
                            let idx = hm_type as usize;
                            if !found[idx] && hm_type.is_opaque(state) {
                                heightmaps.set(
                                    hm_type,
                                    x as i32,
                                    z as i32,
                                    base_y + y as i32,
                                    min_y,
                                );
                                found[idx] = true;
                            }
                        }
                        if found.iter().all(|&f| f) {
                            break 'column;
                        }
                    }
                }
                for hm_type in ChunkHeightmapType::ALL {
                    if !found[hm_type as usize] {
                        heightmaps.set(hm_type, x as i32, z as i32, min_y - 1, min_y);
                    }
                }
            }
        });
    }
}

#[derive(Error, Debug)]
pub enum ChunkParsingError {
    #[error("Failed reading chunk status {0}")]
    FailedReadStatus(pumpkin_nbt::Error),
    #[error("The chunk isn't generated yet")]
    ChunkNotGenerated,
    #[error("Custom biome {0} is not registered")]
    MissingCustomBiome(Box<str>),
    #[error(
        "Unsupported chunk DataVersion {0} (expected {expected} for Minecraft {mc_version}); upgrade the world with Minecraft Optimize World or --forceUpgrade first",
        expected = crate::world_info::MAXIMUM_SUPPORTED_WORLD_DATA_VERSION,
        mc_version = crate::CURRENT_MC_VERSION
    )]
    UnsupportedDataVersion(i32),
    #[error("Error deserializing chunk: {0}")]
    ErrorDeserializingChunk(String),
}

#[derive(Error, Debug)]
pub enum ChunkSerializingError {
    #[error("Error serializing chunk: {0}")]
    ErrorSerializingChunk(pumpkin_nbt::Error),
    #[error("The name of biome raw ID {0} is too long for Pump")]
    BiomeNameTooLong(u8),
    #[error("Unrepresentable PCHK registry table or block state properties")]
    InvalidPumpTable,
}

#[cfg(test)]
mod light_update_sections_tests {
    use super::LightUpdateSections;

    #[test]
    fn tracks_border_faces_without_corrupting_sections() {
        let mut updates = LightUpdateSections::default();
        assert!(updates.is_empty());
        assert_eq!(updates.border_faces(), 0);

        updates.record_border_faces(LightUpdateSections::border_face_mask(8, 8));
        assert!(updates.is_empty());
        assert_eq!(updates.border_faces(), 0);

        updates.record_border_faces(LightUpdateSections::border_face_mask(0, 15));
        assert!(updates.is_empty());
        assert_eq!(
            updates.border_faces(),
            LightUpdateSections::BORDER_NEG_X | LightUpdateSections::BORDER_POS_Z
        );

        assert!(updates.record(5, true));
        assert!(!updates.record(59, true));
        assert!(!updates.record(60, true));
        assert!(!updates.record(125, false));
        assert!(!updates.is_empty());

        let mut sky = Vec::new();
        updates.for_each_sky(|s| sky.push(s));
        assert_eq!(sky, vec![5, 59, 60]);

        let mut block = Vec::new();
        updates.for_each_block(|s| block.push(s));
        assert_eq!(block, vec![125]);

        assert_eq!(
            updates.border_faces(),
            LightUpdateSections::BORDER_NEG_X | LightUpdateSections::BORDER_POS_Z
        );

        updates.clear();
        assert!(updates.is_empty());
        assert_eq!(updates.border_faces(), 0);
    }
}
