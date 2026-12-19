//! Hierarchical clipmap LOD terrain sampling, saved-chunk surface overlays, and wire encoding
//! for server-driven distant terrain rendering out to 2,048 chunks (32,768 blocks).

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};

use dashmap::DashMap;
use flate2::{Compression, read::DeflateDecoder, write::DeflateEncoder};
use pumpkin_data::{
    Block, BlockState, BlockStateId, biome::Biome, chunk::ChunkStatus, dimension::Dimension,
    map_color::MapColor,
};
use pumpkin_util::math::vector2::Vector2;
use rustc_hash::FxBuildHasher;

use crate::{
    biome::BiomeSupplier,
    chunk::ChunkData,
    generation::{
        biome_coords,
        generator::{VanillaGenerator, WorldGenerator},
        noise::router::{
            density_volume::DensityVolume,
            multi_noise_sampler::MultiNoiseSampler,
            surface_height_sampler::{
                SurfaceHeightEstimateSampler, SurfaceHeightSamplerBuilderOptions,
            },
        },
    },
};

/// Wire format version for `moddedmc:distant_lod_tile` payloads.
pub const LOD_WIRE_VERSION: u8 = 1;

/// Width and height of one clipmap LOD tile in columns (`32 x 32 = 1,024` columns).
pub const LOD_TILE_SIDE: usize = 32;

/// Number of columns in one LOD tile.
pub const LOD_TILE_CELLS: usize = LOD_TILE_SIDE * LOD_TILE_SIDE;

/// Finest supported cell width in blocks (`level 0`).
pub const LOD_MIN_STEP_BLOCKS: i32 = 4;

/// Maximum clipmap detail level (`level 7` -> `512`-block cells, `16,384`-block tiles).
pub const LOD_MAX_LEVEL: u8 = 7;

/// Maximum supported distant render radius in chunks (`32,768` blocks).
pub const LOD_MAX_DISTANCE_CHUNKS: u16 = 2048;

/// Column flag: top surface is water (renderer draws translucent/tinted water above ocean floor).
pub const LOD_FLAG_WATER: u8 = 1 << 0;
/// Column flag: emissive surface (lava, magma, glowstone).
pub const LOD_FLAG_EMISSIVE: u8 = 1 << 1;
/// Column flag: empty void column (skip mesh emission, e.g. End void).
pub const LOD_FLAG_VOID: u8 = 1 << 2;

/// Unpacked column sample inside an LOD tile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LodColumn {
    /// World Y of the visible surface (water surface if `LOD_FLAG_WATER` is set).
    pub surface_y: i16,
    /// Depth of water below `surface_y` (`0` for dry land, `1..=255` for oceans/rivers/lakes).
    pub water_depth: u8,
    /// Biome-tinted surface RGB color.
    pub color: [u8; 3],
    /// Lower 4 bits: `LOD_FLAG_*`; upper 4 bits: sky light `0..=15`.
    pub flags: u8,
}

/// Unique coordinate of a clipmap LOD tile.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct LodTileKey {
    pub level: u8,
    pub tile_x: i32,
    pub tile_z: i32,
}

impl LodTileKey {
    /// Width of a single cell in blocks at `level` (`4 << level`).
    #[inline]
    #[must_use]
    pub const fn step_blocks(level: u8) -> i32 {
        LOD_MIN_STEP_BLOCKS << (level as u32)
    }

    /// Width of one full `32 x 32` tile in blocks at `level`.
    #[inline]
    #[must_use]
    pub const fn tile_span_blocks(level: u8) -> i32 {
        Self::step_blocks(level) * (LOD_TILE_SIDE as i32)
    }

    /// World block origin `(min_x, min_z)` of this tile.
    #[inline]
    #[must_use]
    pub const fn origin_blocks(self) -> (i32, i32) {
        let span = Self::tile_span_blocks(self.level);
        (self.tile_x * span, self.tile_z * span)
    }
}

/// One `32 x 32` sampled distant-terrain tile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LodTile {
    pub key: LodTileKey,
    pub columns: Box<[LodColumn; LOD_TILE_CELLS]>,
}

impl LodTile {
    /// Encodes the tile columns into a compact raw-DEFLATE wire payload (readable by both Rust
    /// and Java's built-in `java.util.zip.Inflater(true)`).
    ///
    /// Layout before DEFLATE:
    /// - `surface_y`: 2D-predicted zigzag varint deltas (`1,024` values)
    /// - `water_depth`: `1,024` bytes
    /// - `color_r`, `color_g`, `color_b`: 3 planar streams of `1,024` bytes
    /// - `flags`: `1,024` bytes
    pub fn encode_wire(&self) -> io::Result<Vec<u8>> {
        let mut raw = Vec::with_capacity(LOD_TILE_CELLS * 7);
        for i in 0..LOD_TILE_CELLS {
            let x = i & (LOD_TILE_SIDE - 1);
            let z = i / LOD_TILE_SIDE;
            let pred = if x > 0 {
                i32::from(self.columns[i - 1].surface_y)
            } else if z > 0 {
                i32::from(self.columns[i - LOD_TILE_SIDE].surface_y)
            } else {
                64
            };
            let diff = i32::from(self.columns[i].surface_y) - pred;
            write_varint_zigzag(diff, &mut raw);
        }
        for col in self.columns.as_ref() {
            raw.push(col.water_depth);
        }
        for col in self.columns.as_ref() {
            raw.push(col.color[0]);
        }
        for col in self.columns.as_ref() {
            raw.push(col.color[1]);
        }
        for col in self.columns.as_ref() {
            raw.push(col.color[2]);
        }
        for col in self.columns.as_ref() {
            raw.push(col.flags);
        }

        let mut encoder =
            DeflateEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::fast());
        encoder.write_all(&raw)?;
        encoder.finish()
    }

    /// Decodes a raw-DEFLATE payload produced by [`Self::encode_wire`].
    pub fn decode_wire(key: LodTileKey, compressed: &[u8]) -> io::Result<Self> {
        let decoder = DeflateDecoder::new(compressed);
        let mut raw = Vec::with_capacity(LOD_TILE_CELLS * 7);
        decoder
            .take((LOD_TILE_CELLS * 12) as u64)
            .read_to_end(&mut raw)?;

        let mut columns = Box::new([LodColumn::default(); LOD_TILE_CELLS]);
        let mut pos = 0usize;
        for i in 0..LOD_TILE_CELLS {
            let x = i & (LOD_TILE_SIDE - 1);
            let z = i / LOD_TILE_SIDE;
            let pred = if x > 0 {
                i32::from(columns[i - 1].surface_y)
            } else if z > 0 {
                i32::from(columns[i - LOD_TILE_SIDE].surface_y)
            } else {
                64
            };
            let diff = read_varint_zigzag(&raw, &mut pos)?;
            let y = pred + diff;
            columns[i].surface_y =
                i16::try_from(y).unwrap_or(if y < 0 { i16::MIN } else { i16::MAX });
        }
        let needed = LOD_TILE_CELLS * 5;
        if raw.len().saturating_sub(pos) != needed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid LOD tile stream length",
            ));
        }
        let wd = &raw[pos..pos + LOD_TILE_CELLS];
        pos += LOD_TILE_CELLS;
        let cr = &raw[pos..pos + LOD_TILE_CELLS];
        pos += LOD_TILE_CELLS;
        let cg = &raw[pos..pos + LOD_TILE_CELLS];
        pos += LOD_TILE_CELLS;
        let cb = &raw[pos..pos + LOD_TILE_CELLS];
        pos += LOD_TILE_CELLS;
        let fl = &raw[pos..pos + LOD_TILE_CELLS];
        for i in 0..LOD_TILE_CELLS {
            columns[i].water_depth = wd[i];
            columns[i].color = [cr[i], cg[i], cb[i]];
            columns[i].flags = fl[i];
        }
        Ok(Self { key, columns })
    }
}

/// 4x4 subsampled surface summary for one saved/loaded chunk (4-block cells).
#[derive(Clone, Copy, Debug)]
pub struct ChunkLodSummary {
    pub cells: [LodColumn; 16],
}

impl ChunkLodSummary {
    /// Extracts a 4x4 surface summary directly from a loaded/saved [`ChunkData`].
    #[must_use]
    pub fn from_chunk(chunk: &ChunkData) -> Option<Self> {
        if !matches!(
            chunk.status,
            ChunkStatus::Features
                | ChunkStatus::InitializeLight
                | ChunkStatus::Light
                | ChunkStatus::Spawn
                | ChunkStatus::Full
        ) {
            return None;
        }
        let min_y = chunk.section.min_y;
        let max_y = min_y + (chunk.section.count as i32) * 16 - 1;
        let mut cells = [LodColumn::default(); 16];
        for cz in 0..4 {
            for cx in 0..4 {
                let lx = cx * 4 + 2;
                let lz = cz * 4 + 2;
                let col = sample_chunk_column(chunk, lx, lz, min_y, max_y);
                cells[cz * 4 + cx] = col;
            }
        }
        Some(Self { cells })
    }

    #[inline]
    #[must_use]
    pub const fn cell_at_local(&self, local_x: usize, local_z: usize) -> LodColumn {
        let cx = (local_x >> 2) & 3;
        let cz = (local_z >> 2) & 3;
        self.cells[cz * 4 + cx]
    }
}

fn sample_chunk_column(
    chunk: &ChunkData,
    lx: usize,
    lz: usize,
    min_y: i32,
    max_y: i32,
) -> LodColumn {
    let top_y = chunk.section.get_top_y(lx, lz, max_y);
    let Some(top_y) = top_y else {
        return LodColumn {
            surface_y: min_y as i16,
            water_depth: 0,
            color: [0, 0, 0],
            flags: LOD_FLAG_VOID,
        };
    };

    let state_id = chunk
        .section
        .get_block_absolute_y(lx, top_y, lz)
        .unwrap_or(Block::AIR.default_state.id);
    let block = Block::from_state_id(state_id);

    if block == &Block::WATER {
        let mut depth = 1u8;
        let mut y = top_y - 1;
        while y >= min_y && depth < 64 {
            if let Some(below) = chunk.section.get_block_absolute_y(lx, y, lz)
                && Block::from_state_id(below) == &Block::WATER
            {
                depth = depth.saturating_add(1);
                y -= 1;
            } else {
                break;
            }
        }
        let color = water_depth_color([46, 114, 206], depth);
        return LodColumn {
            surface_y: top_y as i16,
            water_depth: depth,
            color,
            flags: LOD_FLAG_WATER | (15 << 4),
        };
    }

    let is_lava = block == &Block::LAVA || block == &Block::MAGMA_BLOCK;
    let color = block_state_rgb(state_id, block);
    let flags = if is_lava {
        LOD_FLAG_EMISSIVE | (15 << 4)
    } else {
        15 << 4
    };
    LodColumn {
        surface_y: top_y as i16,
        water_depth: 0,
        color,
        flags,
    }
}

fn block_state_rgb(state_id: BlockStateId, block: &Block) -> [u8; 3] {
    let map_id = pumpkin_data::content::state_map_color(state_id).unwrap_or(block.map_color);
    if let Some(mc) = MapColor::ALL.get(usize::from(map_id))
        && mc.id != 0
    {
        return mc.rgb.into();
    }
    let state = BlockState::from_id(state_id);
    if state.is_air() {
        [120, 120, 120]
    } else {
        [112, 112, 112]
    }
}

/// Bounded in-memory cache of loaded/saved chunk surface summaries so player builds, cities,
/// and modded terrain override noise estimates in distant LOD tiles.
pub struct LodSurfaceCache {
    max_entries: usize,
    entries: DashMap<(i32, i32), ChunkLodSummary, FxBuildHasher>,
    approx_len: AtomicUsize,
}

impl LodSurfaceCache {
    #[must_use]
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            entries: DashMap::with_hasher(FxBuildHasher),
            approx_len: AtomicUsize::new(0),
        }
    }

    pub fn record_chunk(&self, chunk: &ChunkData) {
        if self.max_entries == 0 {
            return;
        }
        let Some(summary) = ChunkLodSummary::from_chunk(chunk) else {
            return;
        };
        let key = (chunk.x, chunk.z);
        if self.entries.insert(key, summary).is_none() {
            let len = self.approx_len.fetch_add(1, Ordering::Relaxed) + 1;
            if len > self.max_entries {
                self.evict_excess();
            }
        }
    }

    pub fn insert_summary(&self, chunk_pos: Vector2<i32>, summary: ChunkLodSummary) {
        if self.max_entries == 0 {
            return;
        }
        if self
            .entries
            .insert((chunk_pos.x, chunk_pos.y), summary)
            .is_none()
        {
            let len = self.approx_len.fetch_add(1, Ordering::Relaxed) + 1;
            if len > self.max_entries {
                self.evict_excess();
            }
        }
    }

    #[inline]
    #[must_use]
    pub fn get_column(&self, block_x: i32, block_z: i32) -> Option<LodColumn> {
        if self.max_entries == 0 || self.approx_len.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let cx = block_x >> 4;
        let cz = block_z >> 4;
        self.entries
            .get(&(cx, cz))
            .map(|entry| entry.cell_at_local((block_x & 15) as usize, (block_z & 15) as usize))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn evict_excess(&self) {
        let target = self.max_entries / 8;
        let mut removed = 0usize;
        let mut to_remove = Vec::with_capacity(target.min(4096));
        for entry in &self.entries {
            to_remove.push(*entry.key());
            if to_remove.len() >= target.min(4096) {
                break;
            }
        }
        for key in to_remove {
            if self.entries.remove(&key).is_some() {
                removed += 1;
            }
        }
        if removed > 0 {
            let _ = self
                .approx_len
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                    Some(cur.saturating_sub(removed))
                });
        }
    }
}

/// Samples a `32 x 32` distant-terrain LOD tile at `(level, tile_x, tile_z)` using vectorized
/// SIMD surface estimation and multi-noise biome sampling, overlaid with any cached saved chunks.
#[must_use]
pub fn sample_lod_tile(
    world_gen: &WorldGenerator,
    surface_cache: &LodSurfaceCache,
    key: LodTileKey,
) -> LodTile {
    let level = key.level.min(LOD_MAX_LEVEL);
    let key = LodTileKey { level, ..key };
    match world_gen {
        WorldGenerator::Noise(vanilla) => sample_vanilla_tile(vanilla, surface_cache, key),
        WorldGenerator::Hybrid(hybrid) => match hybrid.vanilla.as_deref() {
            Some(vanilla) => sample_vanilla_tile(vanilla, surface_cache, key),
            None => sample_custom_tile(hybrid.dimension(), surface_cache, key),
        },
        WorldGenerator::Flat(flat) => sample_flat_tile(flat, surface_cache, key),
        WorldGenerator::Custom(custom) => {
            sample_custom_tile(custom.dimension(), surface_cache, key)
        }
    }
}

#[expect(clippy::too_many_lines)]
fn sample_vanilla_tile(
    generator: &VanillaGenerator,
    surface_cache: &LodSurfaceCache,
    key: LodTileKey,
) -> LodTile {
    let step = LodTileKey::step_blocks(key.level);
    let (origin_x, origin_z) = key.origin_blocks();
    let sea_level = generator.settings.sea_level;
    let min_y = i32::from(generator.settings.shape.min_y);
    let max_y = min_y + i32::from(generator.settings.shape.height);
    let is_nether = generator.dimension == Dimension::THE_NETHER;
    let is_end = generator.dimension == Dimension::THE_END;

    let mut heights = [sea_level; LOD_TILE_CELLS];
    let opts = SurfaceHeightSamplerBuilderOptions::new(
        min_y,
        max_y,
        usize::from(generator.settings.shape.height) / 8,
    );
    let mut height_sampler =
        SurfaceHeightEstimateSampler::generate(&generator.base_router.surface_estimator, &opts);
    height_sampler.estimate_grid_strided(
        origin_x,
        origin_z,
        LOD_TILE_SIDE,
        LOD_TILE_SIDE,
        step,
        &mut heights,
    );

    let biome_y_block = biome_coords::to_block(biome_coords::from_block(sea_level.max(min_y)));
    let biome_y = biome_coords::from_block(biome_y_block);
    let mut noise_sampler = MultiNoiseSampler::generate(&generator.base_router.multi_noise);
    let biome_vol = DensityVolume::new(
        LOD_TILE_SIDE,
        1,
        LOD_TILE_SIDE,
        origin_x,
        biome_y_block,
        origin_z,
        step,
        1,
        step,
    );
    noise_sampler.fill_volume(biome_vol);

    let mut columns = Box::new([LodColumn::default(); LOD_TILE_CELLS]);
    let has_cache = !surface_cache.is_empty();

    for z_idx in 0..LOD_TILE_SIDE {
        let bz = origin_z + (z_idx as i32) * step;
        let biome_z = biome_coords::from_block(bz);
        for x_idx in 0..LOD_TILE_SIDE {
            let bx = origin_x + (x_idx as i32) * step;
            let idx = z_idx * LOD_TILE_SIDE + x_idx;

            // Real saved/modified chunks take precedence so player builds show up at 2,048 RD.
            if has_cache && let Some(cached) = surface_cache.get_column(bx, bz) {
                columns[idx] = cached;
                continue;
            }

            let biome_x = biome_coords::from_block(bx);
            let biome =
                generator
                    .biome_supplier
                    .biome(biome_x, biome_y, biome_z, &mut noise_sampler);
            let h = heights[idx];

            if is_end {
                if h <= min_y + 2 {
                    columns[idx] = LodColumn {
                        surface_y: min_y as i16,
                        water_depth: 0,
                        color: [0, 0, 0],
                        flags: LOD_FLAG_VOID,
                    };
                } else {
                    columns[idx] = LodColumn {
                        surface_y: h as i16,
                        water_depth: 0,
                        color: [219, 222, 158], // end_stone
                        flags: 15 << 4,
                    };
                }
                continue;
            }

            if is_nether {
                if h < sea_level {
                    columns[idx] = LodColumn {
                        surface_y: sea_level as i16,
                        water_depth: (sea_level - h).clamp(1, 64) as u8,
                        color: [218, 92, 24], // lava ocean
                        flags: LOD_FLAG_EMISSIVE | (15 << 4),
                    };
                } else {
                    let color = nether_biome_color(biome);
                    columns[idx] = LodColumn {
                        surface_y: h.min(126) as i16,
                        water_depth: 0,
                        color,
                        flags: 12 << 4,
                    };
                }
                continue;
            }

            // Overworld / noise dimension: water vs land with biome & elevation coloring.
            if h < sea_level {
                let depth = (sea_level - h).clamp(1, 255) as u8;
                let base_water = biome_water_rgb(biome);
                let frozen = biome.weather.base_temperature() <= 0.05
                    || biome.registry_id.contains("frozen")
                    || biome.registry_id.contains("ice");
                let (color, flags) = if frozen {
                    ([165, 198, 232], 15 << 4)
                } else {
                    (
                        water_depth_color(base_water, depth),
                        LOD_FLAG_WATER | (15 << 4),
                    )
                };
                columns[idx] = LodColumn {
                    surface_y: sea_level as i16,
                    water_depth: depth,
                    color,
                    flags,
                };
            } else {
                let slope = local_slope(&heights, x_idx, z_idx);
                let color = overworld_surface_rgb(biome, h, sea_level, slope);
                columns[idx] = LodColumn {
                    surface_y: h as i16,
                    water_depth: 0,
                    color,
                    flags: 15 << 4,
                };
            }
        }
    }

    LodTile { key, columns }
}

fn sample_flat_tile(
    generator: &crate::generation::generator::flat::FlatGenerator,
    surface_cache: &LodSurfaceCache,
    key: LodTileKey,
) -> LodTile {
    let step = LodTileKey::step_blocks(key.level);
    let (origin_x, origin_z) = key.origin_blocks();
    let top_y = (generator.dimension.min_y + 4) as i16;
    let default_col = LodColumn {
        surface_y: top_y,
        water_depth: 0,
        color: [125, 176, 56],
        flags: 15 << 4,
    };
    let mut columns = Box::new([default_col; LOD_TILE_CELLS]);
    if !surface_cache.is_empty() {
        for z_idx in 0..LOD_TILE_SIDE {
            let bz = origin_z + (z_idx as i32) * step;
            for x_idx in 0..LOD_TILE_SIDE {
                let bx = origin_x + (x_idx as i32) * step;
                if let Some(cached) = surface_cache.get_column(bx, bz) {
                    columns[z_idx * LOD_TILE_SIDE + x_idx] = cached;
                }
            }
        }
    }
    LodTile { key, columns }
}

fn sample_custom_tile(
    dimension: &Dimension,
    surface_cache: &LodSurfaceCache,
    key: LodTileKey,
) -> LodTile {
    let step = LodTileKey::step_blocks(key.level);
    let (origin_x, origin_z) = key.origin_blocks();
    let default_col = LodColumn {
        surface_y: dimension.min_y as i16,
        water_depth: 0,
        color: [0, 0, 0],
        flags: LOD_FLAG_VOID,
    };
    let mut columns = Box::new([default_col; LOD_TILE_CELLS]);
    if !surface_cache.is_empty() {
        for z_idx in 0..LOD_TILE_SIDE {
            let bz = origin_z + (z_idx as i32) * step;
            for x_idx in 0..LOD_TILE_SIDE {
                let bx = origin_x + (x_idx as i32) * step;
                if let Some(cached) = surface_cache.get_column(bx, bz) {
                    columns[z_idx * LOD_TILE_SIDE + x_idx] = cached;
                }
            }
        }
    }
    LodTile { key, columns }
}

#[inline]
fn local_slope(heights: &[i32; LOD_TILE_CELLS], x: usize, z: usize) -> i32 {
    let h = heights[z * LOD_TILE_SIDE + x];
    let mut max_diff = 0i32;
    if x > 0 {
        max_diff = max_diff.max((h - heights[z * LOD_TILE_SIDE + x - 1]).abs());
    }
    if x + 1 < LOD_TILE_SIDE {
        max_diff = max_diff.max((h - heights[z * LOD_TILE_SIDE + x + 1]).abs());
    }
    if z > 0 {
        max_diff = max_diff.max((h - heights[(z - 1) * LOD_TILE_SIDE + x]).abs());
    }
    if z + 1 < LOD_TILE_SIDE {
        max_diff = max_diff.max((h - heights[(z + 1) * LOD_TILE_SIDE + x]).abs());
    }
    max_diff
}

#[inline]
const fn biome_water_rgb(biome: &Biome) -> [u8; 3] {
    match biome.water_color {
        Some(col) => [
            ((col >> 16) & 0xFF) as u8,
            ((col >> 8) & 0xFF) as u8,
            (col & 0xFF) as u8,
        ],
        None => [63, 118, 228],
    }
}

#[inline]
fn water_depth_color(base: [u8; 3], depth: u8) -> [u8; 3] {
    // Darken deeper water smoothly so shorelines look turquoise and deep oceans look rich navy.
    let factor = (255u32 - u32::from(depth.min(48)) * 3).max(96);
    [
        ((u32::from(base[0]) * factor) >> 8) as u8,
        ((u32::from(base[1]) * factor) >> 8) as u8,
        ((u32::from(base[2]) * (factor + 32).min(255)) >> 8) as u8,
    ]
}

fn nether_biome_color(biome: &Biome) -> [u8; 3] {
    let id = biome.registry_id;
    if id.contains("warped") {
        [36, 134, 126]
    } else if id.contains("crimson") {
        [152, 42, 42]
    } else if id.contains("soul_sand") {
        [84, 64, 52]
    } else if id.contains("basalt") {
        [72, 72, 80]
    } else {
        [114, 50, 48] // netherrack
    }
}

fn overworld_surface_rgb(biome: &Biome, y: i32, sea_level: i32, slope: i32) -> [u8; 3] {
    let id = biome.registry_id;
    // High alpine snow or exposed rocky cliffs.
    if y >= 152 || (y >= 118 && biome.weather.base_temperature() <= 0.25) {
        if slope >= 14 {
            return [124, 126, 130]; // exposed mountain stone
        }
        return [238, 244, 248]; // snow peaks
    }
    if slope >= 16 {
        return if id.contains("badlands") {
            [182, 102, 62]
        } else {
            [126, 126, 126]
        };
    }

    if id.contains("desert") {
        return [222, 206, 152];
    }
    if id.contains("badlands") {
        return if (y & 7) < 2 {
            [196, 118, 66]
        } else {
            [176, 92, 54]
        };
    }
    if id.contains("beach") {
        return if id.contains("snowy") {
            [232, 238, 242]
        } else if id.contains("stony") {
            [132, 132, 132]
        } else {
            [228, 214, 160]
        };
    }
    if id.contains("snowy") || id.contains("ice") || id.contains("frozen") || id.contains("grove") {
        return [234, 242, 246];
    }
    if id.contains("stony_peaks") || id.contains("windswept_gravelly") {
        return [136, 136, 136];
    }
    if id.contains("mushroom") {
        return [134, 120, 126];
    }
    if id.contains("cherry") {
        return [218, 156, 182];
    }
    if id.contains("pale_garden") {
        return [122, 128, 122];
    }
    if id.contains("swamp") || id.contains("mangrove") {
        return [94, 116, 68];
    }
    if id.contains("savanna") {
        return [168, 158, 88];
    }
    if id.contains("jungle") {
        return [78, 158, 48];
    }
    if id.contains("dark_forest") {
        return [68, 112, 52];
    }
    if id.contains("taiga") {
        return [92, 132, 86];
    }
    if id.contains("birch") {
        return [122, 168, 82];
    }
    if id.contains("forest") {
        return [94, 148, 68];
    }
    if y <= sea_level + 1 && id.contains("river") {
        return [194, 186, 144];
    }

    // Generic temperature/precipitation tint for plains and custom modded biomes.
    let temp = biome.weather.base_temperature().clamp(0.0, 1.0);
    let humid: f32 = if biome.weather.has_precipitation() {
        0.65
    } else {
        0.15
    };
    let r = (104.0f32 + temp * 46.0 - humid * 28.0).clamp(48.0, 210.0) as u8;
    let g = (146.0f32 + humid * 32.0 - (1.0 - temp) * 18.0).clamp(64.0, 200.0) as u8;
    let b = (76.0f32 - temp * 26.0 + (1.0 - humid) * 18.0).clamp(36.0, 140.0) as u8;
    [r, g, b]
}

/// Plans the ordered set of clipmap LOD tiles covering `[near_view_distance .. max_distance_chunks]`
/// around `(center_cx, center_cz)`, ordered nearest-ring-first so the horizon fills smoothly outward.
///
/// Covers a full 2,048-chunk radius (`32,768` blocks) in ~150-220 tiles.
#[must_use]
pub fn plan_clipmap_tiles(
    center_cx: i32,
    center_cz: i32,
    near_view_distance: u16,
    max_distance_chunks: u16,
    min_cell_blocks: u8,
) -> Vec<LodTileKey> {
    let max_dist = max_distance_chunks.min(LOD_MAX_DISTANCE_CHUNKS);
    if max_dist <= near_view_distance {
        return Vec::new();
    }

    let min_level: u8 = if min_cell_blocks <= 4 {
        0
    } else if min_cell_blocks <= 8 {
        1
    } else {
        2
    };

    let center_bx = center_cx * 16 + 8;
    let center_bz = center_cz * 16 + 8;
    let max_radius_blocks = i64::from(max_dist) * 16;
    let near_blocks = i64::from(near_view_distance) * 16;

    let mut tiles = Vec::with_capacity(256);
    let mut prev_outer_blocks = near_blocks;

    for level in min_level..=LOD_MAX_LEVEL {
        let span = i64::from(LodTileKey::tile_span_blocks(level));
        // Each ring extends roughly 2.5 tiles outward from the player; the last needed ring
        // caps cleanly at `max_radius_blocks`.
        let ring_outer = if level == LOD_MAX_LEVEL {
            max_radius_blocks
        } else {
            (span * 2).min(max_radius_blocks)
        };
        if ring_outer <= prev_outer_blocks {
            continue;
        }

        let min_tx = (i64::from(center_bx) - ring_outer).div_euclid(span) as i32;
        let max_tx = (i64::from(center_bx) + ring_outer).div_euclid(span) as i32;
        let min_tz = (i64::from(center_bz) - ring_outer).div_euclid(span) as i32;
        let max_tz = (i64::from(center_bz) + ring_outer).div_euclid(span) as i32;

        let mut ring = Vec::new();
        for tz in min_tz..=max_tz {
            for tx in min_tx..=max_tx {
                let tile_min_x = i64::from(tx) * span;
                let tile_max_x = tile_min_x + span;
                let tile_min_z = i64::from(tz) * span;
                let tile_max_z = tile_min_z + span;

                // Skip tiles completely inside the finer ring (minus a 1-cell overlap margin).
                let inner_cut = (prev_outer_blocks - span / 8).max(0);
                let cx = i64::from(center_bx);
                let cz = i64::from(center_bz);
                let max_dx = (tile_min_x - cx).abs().max((tile_max_x - cx).abs());
                let max_dz = (tile_min_z - cz).abs().max((tile_max_z - cz).abs());
                if inner_cut > 0 && max_dx < inner_cut && max_dz < inner_cut {
                    continue;
                }

                // Skip tiles completely outside the circular `max_radius_blocks` horizon.
                let near_dx = if cx < tile_min_x {
                    tile_min_x - cx
                } else if cx > tile_max_x {
                    cx - tile_max_x
                } else {
                    0
                };
                let near_dz = if cz < tile_min_z {
                    tile_min_z - cz
                } else if cz > tile_max_z {
                    cz - tile_max_z
                } else {
                    0
                };
                if near_dx * near_dx + near_dz * near_dz > max_radius_blocks * max_radius_blocks {
                    continue;
                }

                let mid_dx = (tile_min_x + span / 2) - cx;
                let mid_dz = (tile_min_z + span / 2) - cz;
                let dist_sq = mid_dx * mid_dx + mid_dz * mid_dz;
                ring.push((
                    dist_sq,
                    LodTileKey {
                        level,
                        tile_x: tx,
                        tile_z: tz,
                    },
                ));
            }
        }
        ring.sort_unstable_by_key(|&(d, k)| (d, k.tile_z, k.tile_x));
        tiles.extend(ring.into_iter().map(|(_, k)| k));
        prev_outer_blocks = ring_outer;
        if ring_outer >= max_radius_blocks {
            break;
        }
    }

    tiles
}

fn write_varint_zigzag(val: i32, out: &mut Vec<u8>) {
    let mut n = ((val << 1) ^ (val >> 31)) as u32;
    loop {
        if n < 0x80 {
            out.push(n as u8);
            return;
        }
        out.push((n as u8 & 0x7F) | 0x80);
        n >>= 7;
    }
}

fn read_varint_zigzag(data: &[u8], pos: &mut usize) -> io::Result<i32> {
    let mut res = 0u32;
    let mut shift = 0u32;
    loop {
        let &byte = data
            .get(*pos)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated LOD varint"))?;
        *pos += 1;
        res |= u32::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Ok(((res >> 1) as i32) ^ -((res & 1) as i32));
        }
        shift += 7;
        if shift >= 35 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "overflow in LOD varint",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::generator::{GeneratorInit, VanillaGenerator};
    use pumpkin_config::world::{DistantLodConfig, DistantLodPreset};
    use pumpkin_util::world_seed::Seed;

    #[test]
    fn lod_tile_wire_roundtrip_and_compactness() {
        let key = LodTileKey {
            level: 2,
            tile_x: -3,
            tile_z: 5,
        };
        let mut columns = Box::new([LodColumn::default(); LOD_TILE_CELLS]);
        for z in 0..LOD_TILE_SIDE {
            for x in 0..LOD_TILE_SIDE {
                let idx = z * LOD_TILE_SIDE + x;
                let y = 64 + ((x as i16 + z as i16) / 3);
                columns[idx] = LodColumn {
                    surface_y: y,
                    water_depth: if y <= 66 { 12 } else { 0 },
                    color: [94, 148, 68],
                    flags: if y <= 66 {
                        LOD_FLAG_WATER | (15 << 4)
                    } else {
                        15 << 4
                    },
                };
            }
        }
        let tile = LodTile { key, columns };
        let wire = tile.encode_wire().unwrap();
        assert!(
            wire.len() < 1024,
            "smooth LOD tile should compress under 1 KiB, got {} B",
            wire.len()
        );
        let decoded = LodTile::decode_wire(key, &wire).unwrap();
        assert_eq!(decoded, tile);
    }

    #[test]
    fn clipmap_plan_covers_2048_chunks_within_compact_tile_budget() {
        let ultra_tiles = plan_clipmap_tiles(0, 0, 10, 2048, 4);
        assert!(
            (100..=320).contains(&ultra_tiles.len()),
            "expected compact tile count for 2048 RD ultra, got {}",
            ultra_tiles.len()
        );
        let max_level = ultra_tiles.iter().map(|t| t.level).max().unwrap_or(0);
        assert!(max_level >= 6, "2048 RD should reach coarse clipmap rings");

        let eco_tiles = plan_clipmap_tiles(0, 0, 10, 1024, 16);
        assert!(eco_tiles.len() < ultra_tiles.len());
    }

    #[test]
    fn presets_clamp_pi_to_ultra_bounds() {
        let off = DistantLodConfig {
            preset: DistantLodPreset::Off,
            ..Default::default()
        };
        assert!(!off.is_enabled());
        assert_eq!(off.effective_max_distance(), 0);

        let eco = DistantLodConfig {
            preset: DistantLodPreset::Eco,
            ..Default::default()
        };
        assert!(eco.is_enabled());
        assert_eq!(eco.effective_max_distance(), 1024);
        assert_eq!(eco.effective_min_cell_blocks(), 16);
        assert_eq!(eco.effective_worker_threads(), 1);

        let ultra = DistantLodConfig {
            preset: DistantLodPreset::Ultra,
            ..Default::default()
        };
        assert!(ultra.is_enabled());
        assert_eq!(ultra.effective_max_distance(), 2048);
        assert_eq!(ultra.effective_min_cell_blocks(), 4);
        assert_eq!(ultra.effective_worker_threads(), 4);
    }

    #[test]
    fn vanilla_simd_lod_sampler_and_saved_chunk_overlay() {
        let world_gen = WorldGenerator::Noise(std::sync::Arc::new(VanillaGenerator::new(
            Seed(20261126),
            Dimension::OVERWORLD,
        )));
        let cache = LodSurfaceCache::new(1024);
        let custom_col = LodColumn {
            surface_y: 210,
            water_depth: 0,
            color: [220, 40, 40],
            flags: 15 << 4,
        };
        cache.insert_summary(
            Vector2::new(0, 0),
            ChunkLodSummary {
                cells: [custom_col; 16],
            },
        );

        let key = LodTileKey {
            level: 4, // 64-block cells -> 2048x2048 blocks (128x128 chunks) in one tile!
            tile_x: 0,
            tile_z: 0,
        };
        let tile = sample_lod_tile(&world_gen, &cache, key);
        // Column (0, 0) overlaps chunk (0, 0) so it must reflect the saved-chunk overlay.
        assert_eq!(tile.columns[0], custom_col);
        // Other columns must be valid overworld heights.
        let any_terrain = tile
            .columns
            .iter()
            .skip(1)
            .any(|c| c.surface_y >= 40 && c.surface_y <= 320 && (c.flags & LOD_FLAG_VOID) == 0);
        assert!(any_terrain);
        let wire = tile.encode_wire().unwrap();
        assert!(wire.len() < 4096);
        let decoded = LodTile::decode_wire(key, &wire).unwrap();
        assert_eq!(decoded, tile);
    }
}
