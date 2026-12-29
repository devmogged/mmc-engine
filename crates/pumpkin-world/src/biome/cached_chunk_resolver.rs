use std::cell::RefCell;
use std::sync::{Arc, PoisonError};

use dashmap::DashMap;
use pumpkin_util::math::{square_f64, vector2::Vector2};
use rustc_hash::FxBuildHasher;

use crate::chunk::ChunkData;
use crate::chunk::palette::{BiomePalette, SectionBiomePalette};
use crate::generation::biome::corner_offset;
use crate::level::SyncChunk;

const QUART_PER_SECTION: usize = 4;
const MARGIN: i32 = 1;
const SIZE: usize = 6;
const CELLS: usize = 5;
const SECTION_CORNERS: usize = SIZE * SIZE * SIZE;
const LAYER_CORNERS: usize = SIZE * SIZE;

struct Band {
    chunk_delta: i32,
    start_col: usize,
    col_len: usize,
    neighbor_local: Option<usize>,
    own_fallback: Option<usize>,
}

const BANDS: [Band; 3] = [
    Band {
        chunk_delta: -1,
        start_col: 0,
        col_len: 1,
        neighbor_local: Some(3),
        own_fallback: Some(0),
    },
    Band {
        chunk_delta: 0,
        start_col: 1,
        col_len: 4,
        neighbor_local: None,
        own_fallback: None,
    },
    Band {
        chunk_delta: 1,
        start_col: 5,
        col_len: 1,
        neighbor_local: Some(0),
        own_fallback: Some(3),
    },
];

thread_local! {
    static NOISE_BIOMES_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// What a chunk's per-block biomes depend on besides the chunk itself. The client has no zoom seed
/// since Java 26.4, so the server resolves them when it sends a chunk.
#[derive(Clone, Default)]
pub struct BiomeZoom {
    pub(crate) loaded_chunks: Arc<DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>>,
    pub(crate) seed: i64,
}

impl BiomeZoom {
    #[must_use]
    pub fn sections(&self, chunk: &ChunkData) -> Box<[SectionBiomePalette]> {
        NOISE_BIOMES_SCRATCH.with(|scratch| {
            let mut noise_biomes = scratch.borrow_mut();
            let layout = fill_noise_biomes(chunk, &self.loaded_chunks, &mut noise_biomes);
            let result = fill_all_sections(&noise_biomes, layout, self.seed);
            if noise_biomes.capacity() > 16 * 1024 {
                noise_biomes.shrink_to(8 * 1024);
            }
            result
        })
    }
}

#[derive(Clone, Copy)]
struct ResolverLayout {
    y_size: usize,
    min_quart_x: i32,
    min_quart_y: i32,
    min_quart_z: i32,
    all_uniform: bool,
}

struct SectionFiddleCache {
    values: [[f64; 3]; SECTION_CORNERS],
    ready: [u64; 4],
    base_quart_y: Option<usize>,
}

impl SectionFiddleCache {
    const fn new() -> Self {
        Self {
            values: [[0.0; 3]; SECTION_CORNERS],
            ready: [0; 4],
            base_quart_y: None,
        }
    }

    #[inline]
    const fn local_index(x: usize, ly: usize, z: usize) -> usize {
        (ly * SIZE + x) * SIZE + z
    }

    #[inline]
    const fn is_ready(&self, idx: usize) -> bool {
        (self.ready[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    #[inline]
    const fn set_ready(&mut self, idx: usize) {
        self.ready[idx >> 6] |= 1u64 << (idx & 63);
    }

    fn prepare_for_section(&mut self, base_quart_y: usize) {
        if self.base_quart_y == Some(base_quart_y) {
            return;
        }
        // Consecutive sections overlap on 2 Y-layers (layers 4..6 become layers 0..2).
        if self.base_quart_y == Some(base_quart_y.wrapping_sub(QUART_PER_SECTION)) {
            const SHIFT_START: usize = QUART_PER_SECTION * LAYER_CORNERS;
            const OVERLAP: usize = 2 * LAYER_CORNERS;
            self.values.copy_within(SHIFT_START..SECTION_CORNERS, 0);
            let mut next_ready = [0u64; 4];
            for dst in 0..OVERLAP {
                if self.is_ready(SHIFT_START + dst) {
                    next_ready[dst >> 6] |= 1u64 << (dst & 63);
                }
            }
            self.ready = next_ready;
        } else {
            self.ready = [0; 4];
        }
        self.base_quart_y = Some(base_quart_y);
    }

    fn ensure_cell_corners(
        &mut self,
        cell_x: usize,
        cell_y: usize,
        cell_z: usize,
        base_quart_y: usize,
        layout: ResolverLayout,
        biome_zoom_seed: i64,
    ) {
        for dx in 0..2 {
            let x = cell_x + dx;
            for dy in 0..2 {
                let ly = cell_y + dy;
                for dz in 0..2 {
                    let z = cell_z + dz;
                    let idx = Self::local_index(x, ly, z);
                    if !self.is_ready(idx) {
                        self.values[idx] = corner_offset(
                            biome_zoom_seed,
                            layout.min_quart_x + x as i32,
                            layout.min_quart_y + (base_quart_y + ly) as i32,
                            layout.min_quart_z + z as i32,
                        );
                        self.set_ready(idx);
                    }
                }
            }
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn fill_band(
    noise_biomes: &mut [u8],
    y_size: usize,
    chunk_min_quart_y: i32,
    chunk_section_count: usize,
    min_quart_y: i32,
    sections: &[BiomePalette],
    source_min_quart_y: i32,
    x_start: usize,
    x_len: usize,
    z_start: usize,
    z_len: usize,
    fixed_sx: Option<usize>,
    fixed_sz: Option<usize>,
) {
    if sections.len() == chunk_section_count
        && !sections.is_empty()
        && source_min_quart_y == chunk_min_quart_y
    {
        for (sec_idx, section) in sections.iter().enumerate() {
            let y_base = sec_idx * QUART_PER_SECTION + MARGIN as usize;
            match section {
                BiomePalette::Homogeneous(biome) => {
                    for x in x_start..x_start + x_len {
                        for z in z_start..z_start + z_len {
                            let col_base = (x * SIZE + z) * y_size + y_base;
                            noise_biomes[col_base..col_base + QUART_PER_SECTION].fill(*biome);
                        }
                    }
                }
                BiomePalette::Heterogeneous(_) => {
                    for x in x_start..x_start + x_len {
                        let sx = fixed_sx.unwrap_or_else(|| x - 1);
                        for z in z_start..z_start + z_len {
                            let sz = fixed_sz.unwrap_or_else(|| z - 1);
                            let col_base = (x * SIZE + z) * y_size + y_base;
                            for ly in 0..QUART_PER_SECTION {
                                noise_biomes[col_base + ly] = section.get(sx, ly, sz);
                            }
                        }
                    }
                }
            }
        }
        for x in x_start..x_start + x_len {
            for z in z_start..z_start + z_len {
                let col_base = (x * SIZE + z) * y_size;
                noise_biomes[col_base] = noise_biomes[col_base + 1];
                noise_biomes[col_base + y_size - 1] = noise_biomes[col_base + y_size - 2];
            }
        }
        return;
    }

    let source_max_rel_y = (sections.len() * QUART_PER_SECTION).max(1) as i32 - 1;
    for x in x_start..x_start + x_len {
        let sx = fixed_sx.unwrap_or_else(|| x - 1);
        for z in z_start..z_start + z_len {
            let sz = fixed_sz.unwrap_or_else(|| z - 1);
            let col_base = (x * SIZE + z) * y_size;
            for y in 0..y_size {
                let quart_y = min_quart_y + y as i32;
                let rel_y = (quart_y - source_min_quart_y).clamp(0, source_max_rel_y);
                noise_biomes[col_base + y] = sections
                    .get((rel_y >> 2) as usize)
                    .map_or(0, |section| section.get(sx, (rel_y & 3) as usize, sz));
            }
        }
    }
}

fn fill_noise_biomes(
    chunk: &ChunkData,
    loaded_chunks: &DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>,
    noise_biomes: &mut Vec<u8>,
) -> ResolverLayout {
    let chunk_min_quart_x = chunk.x << 2;
    let chunk_min_quart_z = chunk.z << 2;
    let chunk_min_quart_y = chunk.section.min_y >> 2;
    let min_quart_x = chunk_min_quart_x - MARGIN;
    let min_quart_y = chunk_min_quart_y - MARGIN;
    let min_quart_z = chunk_min_quart_z - MARGIN;
    let chunk_section_count = chunk.section.count;
    let y_size = chunk_section_count * QUART_PER_SECTION + 2 * MARGIN as usize;
    let len = SIZE * y_size * SIZE;
    noise_biomes.clear();
    noise_biomes.resize(len, 0);

    // Look up each of the 8 surrounding chunks once before locking any biome_sections.
    let mut neighbours: [Option<SyncChunk>; 9] = std::array::from_fn(|_| None);
    for (bx, band_x) in BANDS.iter().enumerate() {
        for (bz, band_z) in BANDS.iter().enumerate() {
            if band_x.chunk_delta == 0 && band_z.chunk_delta == 0 {
                continue;
            }
            let pos = Vector2::new(chunk.x + band_x.chunk_delta, chunk.z + band_z.chunk_delta);
            neighbours[bx * 3 + bz] = loaded_chunks.get(&pos).map(|entry| entry.value().clone());
        }
    }

    // Lock the center chunk once to fill both its interior and any unloaded neighbor edges.
    {
        let own_sections = chunk
            .section
            .biome_sections
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        for (bx, band_x) in BANDS.iter().enumerate() {
            for (bz, band_z) in BANDS.iter().enumerate() {
                if neighbours[bx * 3 + bz].is_some() {
                    continue;
                }
                fill_band(
                    noise_biomes,
                    y_size,
                    chunk_min_quart_y,
                    chunk_section_count,
                    min_quart_y,
                    &own_sections,
                    chunk_min_quart_y,
                    band_x.start_col,
                    band_x.col_len,
                    band_z.start_col,
                    band_z.col_len,
                    band_x.own_fallback,
                    band_z.own_fallback,
                );
            }
        }
    }

    // Lock each loaded neighbor chunk once (never holding two chunk locks simultaneously).
    for (bx, band_x) in BANDS.iter().enumerate() {
        for (bz, band_z) in BANDS.iter().enumerate() {
            let Some(neighbour) = neighbours[bx * 3 + bz].as_deref() else {
                continue;
            };
            let sections = neighbour
                .section
                .biome_sections
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            fill_band(
                noise_biomes,
                y_size,
                chunk_min_quart_y,
                chunk_section_count,
                min_quart_y,
                &sections,
                neighbour.section.min_y >> 2,
                band_x.start_col,
                band_x.col_len,
                band_z.start_col,
                band_z.col_len,
                band_x.neighbor_local,
                band_z.neighbor_local,
            );
        }
    }

    let first = noise_biomes.first().copied().unwrap_or(0);
    let all_uniform = noise_biomes.iter().all(|&biome| biome == first);

    ResolverLayout {
        y_size,
        min_quart_x,
        min_quart_y,
        min_quart_z,
        all_uniform,
    }
}

#[inline]
const fn biome_index(quart_x: usize, quart_y: usize, quart_z: usize, y_size: usize) -> usize {
    (quart_x * SIZE + quart_z) * y_size + quart_y
}

fn has_several_possible_biomes(
    noise_biomes: &[u8],
    y_size: usize,
    base_quart_y: usize,
    first: u8,
) -> bool {
    for col in 0..(SIZE * SIZE) {
        let start = col * y_size + base_quart_y;
        if noise_biomes[start..start + SIZE]
            .iter()
            .any(|&biome| biome != first)
        {
            return true;
        }
    }
    false
}

fn uniform_cell(
    noise_biomes: &[u8],
    y_size: usize,
    quart_x: usize,
    quart_y: usize,
    quart_z: usize,
) -> Option<u8> {
    let first = noise_biomes[biome_index(quart_x, quart_y, quart_z, y_size)];
    let uniform = (0..8).all(|corner| {
        noise_biomes[biome_index(
            quart_x + ((corner >> 2) & 1),
            quart_y + ((corner >> 1) & 1),
            quart_z + (corner & 1),
            y_size,
        )] == first
    });
    uniform.then_some(first)
}

fn fill_all_sections(
    noise_biomes: &[u8],
    layout: ResolverLayout,
    biome_zoom_seed: i64,
) -> Box<[SectionBiomePalette]> {
    let sections = (layout.y_size - 2 * MARGIN as usize) / QUART_PER_SECTION;
    if layout.all_uniform {
        let first = noise_biomes.first().copied().unwrap_or(0);
        return vec![SectionBiomePalette::Homogeneous(first); sections].into_boxed_slice();
    }
    let mut fiddle_cache = SectionFiddleCache::new();
    (0..sections)
        .map(|index| {
            fill_section_with_cache(
                noise_biomes,
                layout,
                biome_zoom_seed,
                index,
                &mut fiddle_cache,
            )
        })
        .collect()
}

fn fill_section_with_cache(
    noise_biomes: &[u8],
    layout: ResolverLayout,
    biome_zoom_seed: i64,
    section_index: usize,
    fiddle_cache: &mut SectionFiddleCache,
) -> SectionBiomePalette {
    let min_quart_y_in_section = section_index * QUART_PER_SECTION + MARGIN as usize;
    let base_quart_y = min_quart_y_in_section - 1;
    let noise_biome = noise_biomes[biome_index(1, min_quart_y_in_section, 1, layout.y_size)];
    if layout.all_uniform
        || !has_several_possible_biomes(noise_biomes, layout.y_size, base_quart_y, noise_biome)
    {
        return SectionBiomePalette::Homogeneous(noise_biome);
    }

    fiddle_cache.prepare_for_section(base_quart_y);
    let mut uniform_cells = [None; CELLS * CELLS * CELLS];
    for quart_x in 0..CELLS {
        for quart_y in 0..CELLS {
            for quart_z in 0..CELLS {
                let cell = uniform_cell(
                    noise_biomes,
                    layout.y_size,
                    quart_x,
                    base_quart_y + quart_y,
                    quart_z,
                );
                uniform_cells[(quart_x * CELLS + quart_y) * CELLS + quart_z] = cell;
                if cell.is_none() {
                    fiddle_cache.ensure_cell_corners(
                        quart_x,
                        quart_y,
                        quart_z,
                        base_quart_y,
                        layout,
                        biome_zoom_seed,
                    );
                }
            }
        }
    }

    // Block b of an axis lies in interpolation cell (b + 2) / 4, see
    // getInterpolationCellStart/End.
    SectionBiomePalette::from_fn(|x, y, z| {
        let cell_x = (x + 2) >> 2;
        let cell_y = (y + 2) >> 2;
        let cell_z = (z + 2) >> 2;
        let cell = (cell_x * CELLS + cell_y) * CELLS + cell_z;
        uniform_cells[cell].unwrap_or_else(|| {
            let fract_x = f64::from(((x + 2) & 3) as u8) / 4.0;
            let fract_y = f64::from(((y + 2) & 3) as u8) / 4.0;
            let fract_z = f64::from(((z + 2) & 3) as u8) / 4.0;

            let mut min_i = 0;
            let mut min_fiddled_distance = f64::INFINITY;
            for i in 0..8 {
                let x_even = (i & 4) == 0;
                let y_even = (i & 2) == 0;
                let z_even = (i & 1) == 0;
                let corner = SectionFiddleCache::local_index(
                    if x_even { cell_x } else { cell_x + 1 },
                    if y_even { cell_y } else { cell_y + 1 },
                    if z_even { cell_z } else { cell_z + 1 },
                );
                let fiddle = fiddle_cache.values[corner];
                // Summed x, y, z here, unlike BiomeManager's z, y, x.
                let next = square_f64(if x_even { fract_x } else { fract_x - 1.0 } + fiddle[0])
                    + square_f64(if y_even { fract_y } else { fract_y - 1.0 } + fiddle[1])
                    + square_f64(if z_even { fract_z } else { fract_z - 1.0 } + fiddle[2]);
                if min_fiddled_distance > next {
                    min_i = i;
                    min_fiddled_distance = next;
                }
            }

            noise_biomes[biome_index(
                if (min_i & 4) == 0 { cell_x } else { cell_x + 1 },
                base_quart_y + if (min_i & 2) == 0 { cell_y } else { cell_y + 1 },
                if (min_i & 1) == 0 { cell_z } else { cell_z + 1 },
                layout.y_size,
            )]
        })
    })
}

pub struct CachedChunkBiomeResolver {
    noise_biomes: Box<[u8]>,
    biome_zoom_seed: i64,
    layout: ResolverLayout,
}

impl CachedChunkBiomeResolver {
    // Vanilla reads the margin from neighbours that are at least at the noise biome status. A
    // neighbour that isn't loaded here is replaced by the chunk's own edge.
    #[must_use]
    pub fn new(
        chunk: &ChunkData,
        loaded_chunks: &DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>,
        biome_zoom_seed: i64,
    ) -> Self {
        let mut noise_biomes = Vec::new();
        let layout = fill_noise_biomes(chunk, loaded_chunks, &mut noise_biomes);
        Self {
            noise_biomes: noise_biomes.into_boxed_slice(),
            biome_zoom_seed,
            layout,
        }
    }

    #[must_use]
    pub fn fill_sections(&self) -> Box<[SectionBiomePalette]> {
        fill_all_sections(&self.noise_biomes, self.layout, self.biome_zoom_seed)
    }

    #[must_use]
    pub fn fill_section(&self, section_index: usize) -> SectionBiomePalette {
        let mut fiddle_cache = SectionFiddleCache::new();
        fill_section_with_cache(
            &self.noise_biomes,
            self.layout,
            self.biome_zoom_seed,
            section_index,
            &mut fiddle_cache,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{ChunkData, ChunkSections};

    fn make_chunk(
        cx: i32,
        cz: i32,
        min_y: i32,
        sections: usize,
        biome_fn: impl Fn(usize, usize, usize, usize) -> u8,
    ) -> ChunkData {
        let mut chunk = ChunkData::empty(cx, cz);
        chunk.section = ChunkSections::new(sections, min_y);
        {
            let mut biomes = chunk
                .section
                .biome_sections
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            for (s, section) in biomes.iter_mut().enumerate() {
                *section = BiomePalette::from_fn(|x, y, z| biome_fn(s, x, y, z));
            }
        }
        chunk
    }

    fn reference_biome(
        chunk: &ChunkData,
        loaded_chunks: &DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>,
        seed: i64,
        x: i32,
        y: i32,
        z: i32,
    ) -> u8 {
        let own_pos = Vector2::new(chunk.x, chunk.z);
        let chunk_min_qx = chunk.x << 2;
        let chunk_min_qz = chunk.z << 2;
        let sample = |qx: i32, qy: i32, qz: i32| -> u8 {
            let pos = Vector2::new(qx >> 2, qz >> 2);
            let neighbour = if pos == own_pos {
                None
            } else {
                loaded_chunks.get(&pos).map(|e| e.value().clone())
            };
            let (source, sx, sz) = neighbour.as_deref().map_or_else(
                || {
                    (
                        chunk,
                        qx.clamp(chunk_min_qx, chunk_min_qx + 3),
                        qz.clamp(chunk_min_qz, chunk_min_qz + 3),
                    )
                },
                |n| (n, qx, qz),
            );
            let sections = source
                .section
                .biome_sections
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            let min_qy = source.section.min_y >> 2;
            let max_rel = (sections.len() * QUART_PER_SECTION).max(1) as i32 - 1;
            let rel_y = (qy - min_qy).clamp(0, max_rel);
            sections.get((rel_y >> 2) as usize).map_or(0, |sec| {
                sec.get((sx & 3) as usize, (rel_y & 3) as usize, (sz & 3) as usize)
            })
        };

        let abs_x = x - 2;
        let abs_y = y - 2;
        let abs_z = z - 2;
        let px = abs_x >> 2;
        let py = abs_y >> 2;
        let pz = abs_z >> 2;
        let fx = f64::from(abs_x & 3) / 4.0;
        let fy = f64::from(abs_y & 3) / 4.0;
        let fz = f64::from(abs_z & 3) / 4.0;
        let mut best_i = 0;
        let mut best_dist = f64::INFINITY;
        for i in 0..8 {
            let xe = (i & 4) == 0;
            let ye = (i & 2) == 0;
            let ze = (i & 1) == 0;
            let qx = if xe { px } else { px + 1 };
            let qy = if ye { py } else { py + 1 };
            let qz = if ze { pz } else { pz + 1 };
            let fiddle = corner_offset(seed, qx, qy, qz);
            let dist = square_f64(if xe { fx } else { fx - 1.0 } + fiddle[0])
                + square_f64(if ye { fy } else { fy - 1.0 } + fiddle[1])
                + square_f64(if ze { fz } else { fz - 1.0 } + fiddle[2]);
            if best_dist > dist {
                best_i = i;
                best_dist = dist;
            }
        }
        sample(
            if (best_i & 4) == 0 { px } else { px + 1 },
            if (best_i & 2) == 0 { py } else { py + 1 },
            if (best_i & 1) == 0 { pz } else { pz + 1 },
        )
    }

    #[test]
    fn resolved_biomes_match_reference_with_mixed_and_missing_neighbors() {
        let loaded: Arc<DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>> = Arc::default();
        let center = make_chunk(-3, 5, -64, 6, |s, x, y, z| match s {
            0 => 1,
            1 | 2 => ((s + x + y * 2 + z) % 5) as u8,
            3 => 7,
            _ => {
                if x < 2 {
                    7
                } else {
                    12
                }
            }
        });
        // Populate some neighbors (including heterogeneous and homogeneous) and leave others unloaded.
        let west = make_chunk(-4, 5, -64, 6, |s, x, _y, z| ((s * 3 + x + z) % 4) as u8);
        let north = make_chunk(-3, 4, -64, 6, |s, _x, _y, _z| if s == 0 { 1 } else { 9 });
        let ne = make_chunk(-2, 4, -64, 6, |_s, x, y, z| ((x ^ y ^ z) % 3) as u8);
        loaded.insert(Vector2::new(-4, 5), Arc::new(west));
        loaded.insert(Vector2::new(-3, 4), Arc::new(north));
        loaded.insert(Vector2::new(-2, 4), Arc::new(ne));

        let seed = -0x517C_C1B7_2722_0A95i64;
        let zoom = BiomeZoom {
            loaded_chunks: loaded.clone(),
            seed,
        };
        let resolved = zoom.sections(&center);
        let resolver = CachedChunkBiomeResolver::new(&center, &loaded, seed);
        let from_resolver = resolver.fill_sections();

        assert_eq!(resolved.len(), 6);
        assert_eq!(from_resolver.len(), 6);
        for s in 0..6 {
            let single = resolver.fill_section(s);
            let base_x = center.x * 16;
            let base_y = center.section.min_y + (s as i32) * 16;
            let base_z = center.z * 16;
            for y in 0..16 {
                for z in 0..16 {
                    for x in 0..16 {
                        let expected = reference_biome(
                            &center,
                            &loaded,
                            seed,
                            base_x + x as i32,
                            base_y + y as i32,
                            base_z + z as i32,
                        );
                        assert_eq!(resolved[s].get(x, y, z), expected);
                        assert_eq!(from_resolver[s].get(x, y, z), expected);
                        assert_eq!(single.get(x, y, z), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn uniform_chunk_returns_homogeneous_sections() {
        let loaded: Arc<DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>> = Arc::default();
        let center = make_chunk(0, 0, -64, 4, |_, _, _, _| 14);
        let zoom = BiomeZoom {
            loaded_chunks: loaded,
            seed: 42,
        };
        let resolved = zoom.sections(&center);
        assert_eq!(resolved.len(), 4);
        for sec in &resolved {
            assert!(matches!(sec, SectionBiomePalette::Homogeneous(14)));
        }
    }
}
