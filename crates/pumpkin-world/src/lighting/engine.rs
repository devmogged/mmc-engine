use crate::chunk::format::LightContainer;
use crate::chunk_system::Chunk;
use crate::chunk_system::generation_cache::Cache;
use crate::generation::height_limit::HeightLimitView;
use crate::generation::proto_chunk::GenerationCache;
use crate::lighting::storage::{get_block_light, get_sky_light, set_block_light, set_sky_light};
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_data::{BlockDirection, BlockState, BlockStateId};
use pumpkin_util::HeightMap;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use std::collections::VecDeque;
use std::sync::LazyLock;

use crate::chunk::ChunkLight;
use crate::generation::proto_chunk::GenerationSection;

static LIGHT_OPACITY_TABLE: LazyLock<Box<[u8]>> = LazyLock::new(|| {
    let mut table = Vec::with_capacity(40_000);
    let mut id = 0u32;
    while let Some(state_id) = BlockStateId::from_runtime_id(id) {
        let s = state_id.to_state();
        table.push(if s.can_occlude() {
            s.opacity.max(1)
        } else {
            s.opacity
        });
        id += 1;
    }
    table.into_boxed_slice()
});

#[inline]
fn light_opacity(table: &[u8], state_id: BlockStateId) -> u8 {
    if state_id == BlockStateId::AIR {
        return 0;
    }
    if let Some(&op) = table.get(state_id.as_u32() as usize) {
        return op;
    }
    let s = state_id.to_state();
    if s.can_occlude() {
        s.opacity.max(1)
    } else {
        s.opacity
    }
}

use crate::ProtoChunk;

pub trait LightProvider {
    const OUT_OF_BOUNDS_LIGHT: u8;
    fn get_light(cache: &Cache, pos: BlockPos) -> u8;
    fn set_light(cache: &mut Cache, pos: BlockPos, level: u8);
    fn get_light_proto(
        chunk: &ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
    ) -> u8;
    fn set_light_proto(
        chunk: &mut ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
        level: u8,
    );
    fn light_section_mut(chunk: &mut ProtoChunk, section_idx: usize)
    -> Option<&mut LightContainer>;
    fn light_section_from_light(
        light: &mut ChunkLight,
        section_idx: usize,
    ) -> Option<&mut LightContainer>;
    fn propagate_level(current_level: u8, opacity: u8, dir: BlockDirection) -> u8;
}

pub struct BlockLightProvider;
impl LightProvider for BlockLightProvider {
    const OUT_OF_BOUNDS_LIGHT: u8 = 0;
    #[inline]
    fn get_light(cache: &Cache, pos: BlockPos) -> u8 {
        get_block_light(cache, pos)
    }
    #[inline]
    fn set_light(cache: &mut Cache, pos: BlockPos, level: u8) {
        set_block_light(cache, pos, level);
    }
    #[inline]
    fn get_light_proto(
        chunk: &ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
    ) -> u8 {
        chunk
            .light
            .block_light
            .get(section_idx)
            .map_or(0, |c| c.get(lx, ly, lz))
    }
    #[inline]
    fn set_light_proto(
        chunk: &mut ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
        level: u8,
    ) {
        if let Some(c) = chunk.light.block_light.get_mut(section_idx) {
            c.set(lx, ly, lz, level);
        }
    }
    #[inline]
    fn light_section_mut(
        chunk: &mut ProtoChunk,
        section_idx: usize,
    ) -> Option<&mut LightContainer> {
        chunk.light.block_light.get_mut(section_idx)
    }
    #[inline]
    fn light_section_from_light(
        light: &mut ChunkLight,
        section_idx: usize,
    ) -> Option<&mut LightContainer> {
        light.block_light.get_mut(section_idx)
    }
    #[inline]
    fn propagate_level(current_level: u8, opacity: u8, _dir: BlockDirection) -> u8 {
        current_level.saturating_sub(opacity.max(1))
    }
}

pub struct SkyLightProvider;
impl LightProvider for SkyLightProvider {
    const OUT_OF_BOUNDS_LIGHT: u8 = 15;
    #[inline]
    fn get_light(cache: &Cache, pos: BlockPos) -> u8 {
        get_sky_light(cache, pos)
    }
    #[inline]
    fn set_light(cache: &mut Cache, pos: BlockPos, level: u8) {
        set_sky_light(cache, pos, level);
    }
    #[inline]
    fn get_light_proto(
        chunk: &ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
    ) -> u8 {
        chunk
            .light
            .sky_light
            .get(section_idx)
            .map_or(15, |c| c.get(lx, ly, lz))
    }
    #[inline]
    fn set_light_proto(
        chunk: &mut ProtoChunk,
        section_idx: usize,
        lx: usize,
        ly: usize,
        lz: usize,
        level: u8,
    ) {
        if let Some(c) = chunk.light.sky_light.get_mut(section_idx) {
            c.set(lx, ly, lz, level);
        }
    }
    #[inline]
    fn light_section_mut(
        chunk: &mut ProtoChunk,
        section_idx: usize,
    ) -> Option<&mut LightContainer> {
        chunk.light.sky_light.get_mut(section_idx)
    }
    #[inline]
    fn light_section_from_light(
        light: &mut ChunkLight,
        section_idx: usize,
    ) -> Option<&mut LightContainer> {
        light.sky_light.get_mut(section_idx)
    }
    #[inline]
    fn propagate_level(current_level: u8, opacity: u8, dir: BlockDirection) -> u8 {
        if current_level == 15 && dir == BlockDirection::Down && opacity == 0 {
            return 15;
        }

        current_level.saturating_sub(opacity.max(1))
    }
}

#[derive(Clone, Copy)]
pub struct PropagationEntry {
    pos: BlockPos,
    skip_direction: Option<BlockDirection>,
}

pub struct VisitedBitSet {
    bits: Vec<u64>,
    dirty_words: Vec<usize>,
    min_x: i32,
    min_y: i32,
    min_z: i32,
    size_x: usize,
    size_y: usize,
    size_z: usize,
}

impl Default for VisitedBitSet {
    fn default() -> Self {
        Self::new()
    }
}

impl VisitedBitSet {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bits: Vec::new(),
            dirty_words: Vec::new(),
            min_x: 0,
            min_y: 0,
            min_z: 0,
            size_x: 0,
            size_y: 0,
            size_z: 0,
        }
    }

    pub fn ensure_capacity(
        &mut self,
        min_x: i32,
        min_y: i32,
        min_z: i32,
        size_x: usize,
        size_y: usize,
        size_z: usize,
    ) {
        self.min_x = min_x;
        self.min_y = min_y;
        self.min_z = min_z;
        self.size_x = size_x;
        self.size_y = size_y;
        self.size_z = size_z;
        let total = size_x * size_y * size_z;
        let words = total.div_ceil(64);
        if self.bits.len() == words {
            self.clear();
        } else {
            self.dirty_words.clear();
            self.bits.clear();
            self.bits.resize(words, 0);
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        for &word in &self.dirty_words {
            self.bits[word] = 0;
        }
        self.dirty_words.clear();
    }

    #[inline]
    pub fn test_and_set(&mut self, x: i32, y: i32, z: i32) -> bool {
        let lx = (x - self.min_x) as usize;
        let ly = (y - self.min_y) as usize;
        let lz = (z - self.min_z) as usize;
        if lx >= self.size_x || ly >= self.size_y || lz >= self.size_z {
            return false;
        }
        let idx = (ly * self.size_z + lz) * self.size_x + lx;
        let word = idx >> 6;
        let mask = 1u64 << (idx & 63);
        if let Some(w) = self.bits.get_mut(word) {
            let prev = *w;
            if prev & mask != 0 {
                return false;
            }
            if prev == 0 {
                self.dirty_words.push(word);
            }
            *w = prev | mask;
            true
        } else {
            false
        }
    }

    #[inline]
    #[must_use]
    pub const fn bit_index_in_bounds(&self, x: i32, y: i32, z: i32) -> usize {
        let lx = (x - self.min_x) as usize;
        let ly = (y - self.min_y) as usize;
        let lz = (z - self.min_z) as usize;
        (ly * self.size_z + lz) * self.size_x + lx
    }

    #[inline]
    #[must_use]
    pub fn is_visited_idx(&self, idx: usize) -> bool {
        let word = idx >> 6;
        let mask = 1u64 << (idx & 63);
        debug_assert!(word < self.bits.len());
        // SAFETY: `idx` comes from `bit_index_in_bounds` after bounds-checking against
        // `min..min+size`, and `ensure_capacity` allocates `total.div_ceil(64)` words.
        (unsafe { *self.bits.get_unchecked(word) } & mask) != 0
    }

    #[inline]
    pub fn set_idx(&mut self, idx: usize) -> bool {
        let word = idx >> 6;
        let mask = 1u64 << (idx & 63);
        debug_assert!(word < self.bits.len());
        // SAFETY: `word < self.bits.len()` by `bit_index_in_bounds` + `ensure_capacity`.
        let w = unsafe { self.bits.get_unchecked_mut(word) };
        let prev = *w;
        if prev & mask != 0 {
            return false;
        }
        if prev == 0 {
            self.dirty_words.push(word);
        }
        *w = prev | mask;
        true
    }

    #[inline]
    #[must_use]
    pub fn is_visited(&self, x: i32, y: i32, z: i32) -> bool {
        let lx = (x - self.min_x) as usize;
        let ly = (y - self.min_y) as usize;
        let lz = (z - self.min_z) as usize;
        if lx >= self.size_x || ly >= self.size_y || lz >= self.size_z {
            return true;
        }
        let idx = (ly * self.size_z + lz) * self.size_x + lx;
        let word = idx >> 6;
        let mask = 1u64 << (idx & 63);
        if let Some(&w) = self.bits.get(word) {
            (w & mask) != 0
        } else {
            true
        }
    }
}

pub struct LightPropagator<P: LightProvider> {
    pub(crate) queue: VecDeque<PropagationEntry>,
    pub(crate) visited: VisitedBitSet,
    pub(crate) decrease_queue: VecDeque<(BlockPos, u8)>,
    _marker: std::marker::PhantomData<P>,
}

impl<P: LightProvider> LightPropagator<P> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            queue: VecDeque::with_capacity(8192),
            visited: VisitedBitSet::new(),
            decrease_queue: VecDeque::new(),
            _marker: std::marker::PhantomData,
        }
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.visited.clear();
        self.decrease_queue.clear();
    }

    pub fn propagate(&mut self, cache: &mut Cache) {
        let min_x = cache.x * 16;
        let min_z = cache.z * 16;
        let max_x = min_x + cache.size * 16;
        let max_z = min_z + cache.size * 16;
        self.propagate_with_bounds(cache, min_x, max_x, min_z, max_z);
    }

    pub fn propagate_with_bounds(
        &mut self,
        cache: &mut Cache,
        min_x: i32,
        max_x: i32,
        min_z: i32,
        max_z: i32,
    ) {
        let min_y = cache.bottom_y() as i32;
        let max_y = min_y + cache.height() as i32;
        self.propagate_with_box(cache, min_x, max_x, min_y, max_y, min_z, max_z);
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn propagate_neighbor_level(
        &mut self,
        cache: &mut Cache,
        chunk_idx: usize,
        neighbor_pos: BlockPos,
        local_x: usize,
        ny: i32,
        local_z: usize,
        current_light: u8,
        max_possible: u8,
        dir: BlockDirection,
        bit_idx: usize,
        last_id: &mut BlockStateId,
        last_op: &mut u8,
    ) {
        let neighbor_light = P::get_light(cache, neighbor_pos);
        if neighbor_light >= max_possible {
            return;
        }
        let state_id = match &cache.chunks[chunk_idx] {
            Chunk::Level(lvl) => lvl
                .section
                .get_block_absolute_y(local_x, ny, local_z)
                .unwrap_or(BlockStateId::AIR),
            Chunk::Proto(_) => unreachable!(),
        };
        let opacity = if state_id == *last_id {
            *last_op
        } else if state_id == BlockStateId::AIR {
            0
        } else {
            *last_id = state_id;
            let s = state_id.to_state();
            *last_op = if s.can_occlude() {
                s.opacity.max(1)
            } else {
                s.opacity
            };
            *last_op
        };
        if opacity >= 15 {
            self.visited.set_idx(bit_idx);
            return;
        }
        let new_level = P::propagate_level(current_light, opacity, dir);
        if new_level > neighbor_light {
            P::set_light(cache, neighbor_pos, new_level);
            if new_level > 1 && self.visited.set_idx(bit_idx) {
                self.queue.push_back(PropagationEntry {
                    pos: neighbor_pos,
                    skip_direction: Some(dir.opposite()),
                });
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    #[expect(clippy::too_many_lines)]
    fn propagate_with_box(
        &mut self,
        cache: &mut Cache,
        min_x: i32,
        max_x: i32,
        min_y: i32,
        max_y: i32,
        min_z: i32,
        max_z: i32,
    ) {
        if self.queue.is_empty() {
            return;
        }
        let cache_x = cache.x;
        let cache_z = cache.z;
        let cache_size = cache.size;
        let world_min_y = cache.bottom_y() as i32;
        let world_max_y = world_min_y + cache.height() as i32;
        let min_y = min_y.max(world_min_y);
        let max_y = max_y.min(world_max_y);
        if min_y >= max_y || min_x >= max_x || min_z >= max_z {
            return;
        }

        let size_x = (max_x - min_x).max(0) as usize;
        let size_z = (max_z - min_z).max(0) as usize;
        let size_y = (max_y - min_y) as usize;
        self.visited
            .ensure_capacity(min_x, min_y, min_z, size_x, size_y, size_z);

        let opacity_table: &[u8] = &LIGHT_OPACITY_TABLE;
        let stride_z = size_x;
        let stride_y = size_x * size_z;
        let mut last_id = BlockStateId::AIR;
        let mut last_op = 0u8;

        while let Some(entry) = self.queue.pop_front() {
            let pos = entry.pos;
            let px = pos.0.x;
            let py = pos.0.y;
            let pz = pos.0.z;

            if py > min_y
                && py + 1 < max_y
                && px > min_x
                && px + 1 < max_x
                && pz > min_z
                && pz + 1 < max_z
            {
                let p_lx = (px & 15) as usize;
                let p_ly = (py & 15) as usize;
                let p_lz = (pz & 15) as usize;
                if (1..=14).contains(&p_lx) && (1..=14).contains(&p_ly) && (1..=14).contains(&p_lz)
                {
                    let p_rel_x = (px >> 4) - cache_x;
                    let p_rel_z = (pz >> 4) - cache_z;
                    if p_rel_x >= 0 && p_rel_x < cache_size && p_rel_z >= 0 && p_rel_z < cache_size
                    {
                        let p_chunk_idx = (p_rel_x * cache_size + p_rel_z) as usize;
                        if let Chunk::Proto(c) = &mut cache.chunks[p_chunk_idx] {
                            let section_idx = ((py - world_min_y) >> 4) as usize;
                            let Some(light_sec) =
                                P::light_section_from_light(&mut c.light, section_idx)
                            else {
                                continue;
                            };
                            let p_idx = (p_ly << 8) | (p_lz << 4) | p_lx;
                            let current_light = match light_sec {
                                LightContainer::Empty(v) | LightContainer::Uniform(v) => *v,
                                LightContainer::Full(data) => {
                                    LightContainer::get_nibble_raw(data, p_idx)
                                }
                            };
                            if current_light <= 1 {
                                continue;
                            }
                            if let Some(u) = light_sec.uniform_value()
                                && u >= current_light
                            {
                                continue;
                            }
                            let data = light_sec.as_full_mut();
                            let block_sec = c.flat_block_map.section_ref(section_idx);
                            let is_air_sec =
                                matches!(block_sec, None | Some(GenerationSection::Air));
                            let p_bit = self.visited.bit_index_in_bounds(px, py, pz);
                            let skip = entry.skip_direction;
                            let neighbors = [
                                (
                                    BlockDirection::Down,
                                    px,
                                    py - 1,
                                    pz,
                                    p_lx,
                                    p_ly - 1,
                                    p_lz,
                                    p_idx - 256,
                                    p_bit - stride_y,
                                ),
                                (
                                    BlockDirection::Up,
                                    px,
                                    py + 1,
                                    pz,
                                    p_lx,
                                    p_ly + 1,
                                    p_lz,
                                    p_idx + 256,
                                    p_bit + stride_y,
                                ),
                                (
                                    BlockDirection::North,
                                    px,
                                    py,
                                    pz - 1,
                                    p_lx,
                                    p_ly,
                                    p_lz - 1,
                                    p_idx - 16,
                                    p_bit - stride_z,
                                ),
                                (
                                    BlockDirection::South,
                                    px,
                                    py,
                                    pz + 1,
                                    p_lx,
                                    p_ly,
                                    p_lz + 1,
                                    p_idx + 16,
                                    p_bit + stride_z,
                                ),
                                (
                                    BlockDirection::West,
                                    px - 1,
                                    py,
                                    pz,
                                    p_lx - 1,
                                    p_ly,
                                    p_lz,
                                    p_idx - 1,
                                    p_bit - 1,
                                ),
                                (
                                    BlockDirection::East,
                                    px + 1,
                                    py,
                                    pz,
                                    p_lx + 1,
                                    p_ly,
                                    p_lz,
                                    p_idx + 1,
                                    p_bit + 1,
                                ),
                            ];
                            if is_air_sec {
                                for (dir, nx, ny, nz, _, _, _, n_idx, bit_idx) in neighbors {
                                    if skip == Some(dir) {
                                        continue;
                                    }
                                    let new_level = P::propagate_level(current_light, 0, dir);
                                    if LightContainer::get_nibble_raw(data, n_idx) >= new_level {
                                        continue;
                                    }
                                    if self.visited.is_visited_idx(bit_idx) {
                                        continue;
                                    }
                                    LightContainer::set_nibble_raw(data, n_idx, new_level);
                                    if new_level > 1 && self.visited.set_idx(bit_idx) {
                                        self.queue.push_back(PropagationEntry {
                                            pos: BlockPos(Vector3::new(nx, ny, nz)),
                                            skip_direction: Some(dir.opposite()),
                                        });
                                    }
                                }
                            } else {
                                let Some(sec) = block_sec else {
                                    unreachable!();
                                };
                                for (dir, nx, ny, nz, n_lx, n_ly, n_lz, n_idx, bit_idx) in neighbors
                                {
                                    if skip == Some(dir) {
                                        continue;
                                    }
                                    let max_possible =
                                        if current_light == 15 && dir == BlockDirection::Down {
                                            15
                                        } else {
                                            current_light - 1
                                        };
                                    let neighbor_light =
                                        LightContainer::get_nibble_raw(data, n_idx);
                                    if neighbor_light >= max_possible {
                                        continue;
                                    }
                                    if self.visited.is_visited_idx(bit_idx) {
                                        continue;
                                    }
                                    let opacity =
                                        light_opacity(opacity_table, sec.get(n_lx, n_ly, n_lz));
                                    if opacity >= 15 {
                                        self.visited.set_idx(bit_idx);
                                        continue;
                                    }
                                    let new_level = P::propagate_level(current_light, opacity, dir);
                                    if new_level > neighbor_light {
                                        LightContainer::set_nibble_raw(data, n_idx, new_level);
                                        if new_level > 1 && self.visited.set_idx(bit_idx) {
                                            self.queue.push_back(PropagationEntry {
                                                pos: BlockPos(Vector3::new(nx, ny, nz)),
                                                skip_direction: Some(dir.opposite()),
                                            });
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                    }
                }
            }
            let current_light = if py < world_min_y || py >= world_max_y {
                P::get_light(cache, pos)
            } else {
                let p_rel_x = (px >> 4) - cache_x;
                let p_rel_z = (pz >> 4) - cache_z;
                if p_rel_x >= 0 && p_rel_x < cache_size && p_rel_z >= 0 && p_rel_z < cache_size {
                    let p_chunk_idx = (p_rel_x * cache_size + p_rel_z) as usize;
                    match &cache.chunks[p_chunk_idx] {
                        Chunk::Proto(c) => P::get_light_proto(
                            c,
                            ((py - world_min_y) >> 4) as usize,
                            (px & 15) as usize,
                            (py & 15) as usize,
                            (pz & 15) as usize,
                        ),
                        Chunk::Level(_) => P::get_light(cache, pos),
                    }
                } else {
                    P::get_light(cache, pos)
                }
            };
            if current_light <= 1 {
                continue;
            }

            for dir in BlockDirection::all() {
                if let Some(skip_dir) = entry.skip_direction
                    && dir == skip_dir
                {
                    continue;
                }

                let neighbor_pos = pos.offset(dir.to_offset());
                let nx = neighbor_pos.0.x;
                let ny = neighbor_pos.0.y;
                let nz = neighbor_pos.0.z;

                if nx < min_x
                    || nx >= max_x
                    || nz < min_z
                    || nz >= max_z
                    || ny < min_y
                    || ny >= max_y
                {
                    continue;
                }
                let bit_idx = self.visited.bit_index_in_bounds(nx, ny, nz);
                if self.visited.is_visited_idx(bit_idx) {
                    continue;
                }
                let rel_x = (nx >> 4) - cache_x;
                let rel_z = (nz >> 4) - cache_z;
                if rel_x < 0 || rel_x >= cache_size || rel_z < 0 || rel_z >= cache_size {
                    continue;
                }
                let chunk_idx = (rel_x * cache_size + rel_z) as usize;
                let local_x = (nx & 15) as usize;
                let local_z = (nz & 15) as usize;
                let section_idx = ((ny - world_min_y) >> 4) as usize;
                let local_y = (ny & 15) as usize;
                let max_possible = if current_light == 15 && dir == BlockDirection::Down {
                    15
                } else {
                    current_light - 1
                };

                match &mut cache.chunks[chunk_idx] {
                    Chunk::Proto(c) => {
                        let light_sec = P::light_section_from_light(&mut c.light, section_idx);
                        let neighbor_light = light_sec
                            .as_deref()
                            .map_or(P::OUT_OF_BOUNDS_LIGHT, |s| s.get(local_x, local_y, local_z));
                        if neighbor_light >= max_possible {
                            continue;
                        }
                        let state_id =
                            c.flat_block_map
                                .get_in_section(section_idx, local_x, local_y, local_z);
                        let opacity = light_opacity(opacity_table, state_id);
                        if opacity >= 15 {
                            self.visited.set_idx(bit_idx);
                            continue;
                        }
                        let new_level = P::propagate_level(current_light, opacity, dir);
                        if new_level > neighbor_light {
                            if let Some(sec) = light_sec {
                                sec.set(local_x, local_y, local_z, new_level);
                            }
                            if new_level > 1 && self.visited.set_idx(bit_idx) {
                                self.queue.push_back(PropagationEntry {
                                    pos: neighbor_pos,
                                    skip_direction: Some(dir.opposite()),
                                });
                            }
                        }
                    }
                    Chunk::Level(_) => {
                        self.propagate_neighbor_level(
                            cache,
                            chunk_idx,
                            neighbor_pos,
                            local_x,
                            ny,
                            local_z,
                            current_light,
                            max_possible,
                            dir,
                            bit_idx,
                            &mut last_id,
                            &mut last_op,
                        );
                    }
                }
            }
        }
    }

    pub fn process_decrease_queue(&mut self, cache: &mut Cache) {
        let cache_x = cache.x;
        let cache_z = cache.z;
        let cache_size = cache.size;

        while let Some((pos, old_val)) = self.decrease_queue.pop_front() {
            for dir in BlockDirection::all() {
                let neighbor_pos = pos.offset(dir.to_offset());

                let (cx, _rel) = neighbor_pos.chunk_and_chunk_relative_position();
                let rel_x = cx.x - cache_x;
                let rel_z = cx.y - cache_z;

                if rel_x < 0 || rel_x >= cache_size || rel_z < 0 || rel_z >= cache_size {
                    continue;
                }

                let neighbor_light = P::get_light(cache, neighbor_pos);
                if neighbor_light == 0 {
                    continue;
                }

                let state = cache.get_block_state(&neighbor_pos.0).to_state();
                let opacity = if state.can_occlude() {
                    state.opacity.max(1)
                } else {
                    state.opacity
                };

                let predicted = P::propagate_level(old_val, opacity, dir);

                if neighbor_light == predicted || neighbor_light < old_val {
                    P::set_light(cache, neighbor_pos, 0);
                    self.decrease_queue
                        .push_back((neighbor_pos, neighbor_light));
                } else if neighbor_light >= old_val {
                    let nx = neighbor_pos.0.x;
                    let ny = neighbor_pos.0.y;
                    let nz = neighbor_pos.0.z;
                    self.queue.push_back(PropagationEntry {
                        pos: neighbor_pos,
                        skip_direction: None,
                    });
                    self.visited.test_and_set(nx, ny, nz);
                }
            }
        }

        self.propagate(cache);
    }
}

pub type BlockLightPropagator = LightPropagator<BlockLightProvider>;
pub type SkyLightPropagator = LightPropagator<SkyLightProvider>;

impl<P: LightProvider> Default for LightPropagator<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockLightPropagator {
    #[expect(clippy::too_many_lines)]
    pub fn propagate_light(&mut self, cache: &mut Cache) {
        self.clear();

        let min_y = cache.bottom_y() as i32;
        let max_y = min_y + cache.height() as i32;
        let center_x = cache.x + (cache.size / 2);
        let center_z = cache.z + (cache.size / 2);

        let start_x = center_x * 16 - 1;
        let start_z = center_z * 16 - 1;
        let end_x = start_x + 18;
        let end_z = start_z + 18;

        let mut last_zero_id = BlockStateId::AIR;
        let mut min_lum_y = max_y;
        let mut max_lum_y = min_y;
        let min_cx = start_x >> 4;
        let max_cx = (end_x - 1) >> 4;
        let min_cz = start_z >> 4;
        let max_cz = (end_z - 1) >> 4;

        for cz in min_cz..=max_cz {
            let rel_z = cz - cache.z;
            if rel_z < 0 || rel_z >= cache.size {
                continue;
            }
            let z_lo = start_z.max(cz * 16);
            let z_hi = end_z.min((cz + 1) * 16);

            for cx in min_cx..=max_cx {
                let rel_x = cx - cache.x;
                if rel_x < 0 || rel_x >= cache.size {
                    continue;
                }
                let x_lo = start_x.max(cx * 16);
                let x_hi = end_x.min((cx + 1) * 16);
                let chunk_idx = (rel_x * cache.size + rel_z) as usize;

                match &mut cache.chunks[chunk_idx] {
                    Chunk::Proto(c) => {
                        let num_sections = c.num_sections().min(c.light.block_light.len());
                        for section_idx in 0..num_sections {
                            if !c.section_has_luminance(section_idx) {
                                continue;
                            }
                            let sec_y0 = min_y + (section_idx as i32) * 16;
                            let sec_y1 = (sec_y0 + 16).min(max_y);
                            let mut col_tops = [0i32; 256];
                            for z in z_lo..z_hi {
                                let lz = (z & 15) as usize;
                                for x in x_lo..x_hi {
                                    let lx = (x & 15) as usize;
                                    col_tops[(lz << 4) | lx] =
                                        c.top_block_height_exclusive(lx as i32, lz as i32);
                                }
                            }
                            let block_light = &mut c.light.block_light[section_idx];
                            c.flat_block_map.for_each_luminous_in_section(
                                section_idx,
                                x_lo,
                                x_hi,
                                z_lo,
                                z_hi,
                                sec_y0,
                                sec_y1,
                                |lx, lz| col_tops[(lz << 4) | lx],
                                |x, y, z, emission| {
                                    block_light.set(
                                        (x & 15) as usize,
                                        (y & 15) as usize,
                                        (z & 15) as usize,
                                        emission,
                                    );
                                    min_lum_y = min_lum_y.min(y);
                                    max_lum_y = max_lum_y.max(y);
                                    self.queue.push_back(PropagationEntry {
                                        pos: BlockPos(Vector3::new(x, y, z)),
                                        skip_direction: None,
                                    });
                                },
                            );
                        }
                    }
                    Chunk::Level(lvl) => {
                        let mut light_engine = lvl
                            .light_engine
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let block_sections = lvl
                            .section
                            .block_sections
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let num_sections = block_sections.len().min(light_engine.block_light.len());
                        for section_idx in 0..num_sections {
                            let palette = &block_sections[section_idx];
                            if !palette.any_palette_entry(|id| id.to_state().luminance > 0) {
                                continue;
                            }
                            let sec_y0 = lvl.section.min_y + (section_idx as i32) * 16;
                            let sec_y1 = (sec_y0 + 16).min(max_y);
                            let y_start = sec_y0.max(min_y);
                            if y_start >= sec_y1 {
                                continue;
                            }
                            for z in z_lo..z_hi {
                                let local_z = (z & 15) as usize;
                                for x in x_lo..x_hi {
                                    let local_x = (x & 15) as usize;
                                    for y in y_start..sec_y1 {
                                        let local_y = (y - sec_y0) as usize;
                                        let state_id = palette.get(local_x, local_y, local_z);
                                        if state_id == BlockStateId::AIR || state_id == last_zero_id
                                        {
                                            continue;
                                        }
                                        let emission = state_id.to_state().luminance;
                                        if emission == 0 {
                                            last_zero_id = state_id;
                                            continue;
                                        }
                                        light_engine.block_light[section_idx]
                                            .set(local_x, local_y, local_z, emission);
                                        min_lum_y = min_lum_y.min(y);
                                        max_lum_y = max_lum_y.max(y);
                                        let pos = BlockPos(Vector3::new(x, y, z));
                                        self.queue.push_back(PropagationEntry {
                                            pos,
                                            skip_direction: None,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if !self.queue.is_empty() {
            let cache_min_x = cache.x * 16;
            let cache_min_z = cache.z * 16;
            let cache_max_x = cache_min_x + cache.size * 16;
            let cache_max_z = cache_min_z + cache.size * 16;
            self.propagate_with_box(
                cache,
                (start_x - 14).max(cache_min_x),
                (end_x + 14).min(cache_max_x),
                (min_lum_y - 14).max(min_y),
                (max_lum_y + 15).min(max_y),
                (start_z - 14).max(cache_min_z),
                (end_z + 14).min(cache_max_z),
            );
        }
    }
}

impl SkyLightPropagator {
    #[expect(clippy::too_many_lines)]
    pub fn convert_light(&mut self, cache: &mut Cache) {
        self.clear();

        let center_x = cache.x + (cache.size / 2);
        let center_z = cache.z + (cache.size / 2);
        let start_x = center_x * 16 - 1;
        let start_z = center_z * 16 - 1;
        let end_x = start_x + 18;
        let end_z = start_z + 18;

        let bottom_y = cache.bottom_y() as i32;

        let mut surface_heights = [0i32; 18 * 18];
        let mut max_top_y = bottom_y;
        let mut max_center_top_y = bottom_y;

        for z in start_z..end_z {
            let chunk_z = z >> 4;
            let lz = (z - start_z) as usize;
            for x in start_x..end_x {
                let chunk_x = x >> 4;
                let lx = (x - start_x) as usize;
                let top_y = cache.get_top_y(&HeightMap::WorldSurface, x, z);
                surface_heights[lx * 18 + lz] = top_y;
                if top_y > max_top_y {
                    max_top_y = top_y;
                }
                if chunk_x == center_x && chunk_z == center_z && top_y > max_center_top_y {
                    max_center_top_y = top_y;
                }
            }
        }

        let max_active_sec = ((max_top_y + 1 - bottom_y).max(0) as usize) >> 4;
        let max_center_top_sec = ((max_center_top_y + 1 - bottom_y).max(0) as usize) >> 4;

        let center_rel_x = center_x - cache.x;
        let center_rel_z = center_z - cache.z;
        if center_rel_x >= 0
            && center_rel_x < cache.size
            && center_rel_z >= 0
            && center_rel_z < cache.size
        {
            let center_idx = (center_rel_x * cache.size + center_rel_z) as usize;
            if let Chunk::Proto(c) = &mut cache.chunks[center_idx] {
                let sky_len = c.light.sky_light.len();
                for sec in (max_center_top_sec + 1)..sky_len {
                    c.light.sky_light[sec].fill(15);
                }
            }
        }

        let opacity_table: &[u8] = &LIGHT_OPACITY_TABLE;

        for z in start_z..end_z {
            let chunk_z = z >> 4;
            let local_z = (z & 15) as usize;
            let lz = (z - start_z) as usize;

            for x in start_x..end_x {
                let chunk_x = x >> 4;
                let local_x = (x & 15) as usize;
                let lx = (x - start_x) as usize;

                let top_y = surface_heights[lx * 18 + lz];

                let rel_x = chunk_x - cache.x;
                let rel_z = chunk_z - cache.z;

                if rel_x < 0 || rel_x >= cache.size || rel_z < 0 || rel_z >= cache.size {
                    continue;
                }

                let chunk_idx = (rel_x * cache.size + rel_z) as usize;
                let is_center = chunk_x == center_x && chunk_z == center_z;

                match &mut cache.chunks[chunk_idx] {
                    Chunk::Proto(c) => {
                        let sky_len = c.light.sky_light.len();
                        let top_local_y = (top_y + 1 - bottom_y).max(0) as usize;
                        let top_sec = top_local_y >> 4;
                        let top_rem = top_local_y & 15;
                        let upper_sec_limit = if is_center {
                            max_center_top_sec
                        } else {
                            max_active_sec
                        }
                        .min(sky_len.saturating_sub(1));

                        if top_sec < sky_len {
                            c.light.sky_light[top_sec]
                                .set_column_y_range(local_x, local_z, top_rem, 16, 15);
                            for sec in (top_sec + 1)..=upper_sec_limit {
                                c.light.sky_light[sec]
                                    .set_column_y_range(local_x, local_z, 0, 16, 15);
                            }
                        }

                        let mut light: i32 = 15;
                        if top_y >= bottom_y {
                            let start_sec = ((top_y - bottom_y) >> 4) as usize;
                            'col_sections: for section_idx in (0..=start_sec).rev() {
                                let ly_hi = if section_idx == start_sec {
                                    ((top_y - bottom_y) & 15) as usize
                                } else {
                                    15
                                };
                                if c.is_section_air(section_idx) {
                                    if section_idx < sky_len {
                                        c.light.sky_light[section_idx].set_column_y_range(
                                            local_x,
                                            local_z,
                                            0,
                                            ly_hi + 1,
                                            light as u8,
                                        );
                                    }
                                    continue;
                                }
                                for ly in (0..=ly_hi).rev() {
                                    let state_id = c.get_block_state_in_section(
                                        section_idx,
                                        local_x,
                                        ly,
                                        local_z,
                                    );
                                    let opacity = i32::from(light_opacity(opacity_table, state_id));
                                    light = light.saturating_sub(opacity);
                                    let light_val = if light <= 0 { 0 } else { light as u8 };
                                    if section_idx < sky_len {
                                        c.light.sky_light[section_idx]
                                            .set(local_x, ly, local_z, light_val);
                                    }
                                    if light <= 0 {
                                        break 'col_sections;
                                    }
                                }
                            }
                        }
                    }
                    // Existing chunks already have propagated light, including
                    // lateral light below roofs. Read those values as boundary
                    // sources below instead of resetting their columns.
                    Chunk::Level(_) => {}
                }
            }
        }

        for z in start_z..end_z {
            let rel_z = (z >> 4) - cache.z;
            let local_z = (z & 15) as usize;
            let lz = (z - start_z) as usize;
            for x in start_x..end_x {
                let rel_x = (x >> 4) - cache.x;
                if rel_x < 0 || rel_x >= cache.size || rel_z < 0 || rel_z >= cache.size {
                    continue;
                }
                let chunk_idx = (rel_x * cache.size + rel_z) as usize;
                let local_x = (x & 15) as usize;
                let lx = (x - start_x) as usize;
                let top_y = surface_heights[lx * 18 + lz];

                let north_top = if lz > 0 {
                    surface_heights[lx * 18 + (lz - 1)]
                } else {
                    top_y
                };
                let south_top = if lz + 1 < 18 {
                    surface_heights[lx * 18 + (lz + 1)]
                } else {
                    top_y
                };
                let west_top = if lx > 0 {
                    surface_heights[(lx - 1) * 18 + lz]
                } else {
                    top_y
                };
                let east_top = if lx + 1 < 18 {
                    surface_heights[(lx + 1) * 18 + lz]
                } else {
                    top_y
                };

                let max_neighbor_top = north_top.max(south_top).max(west_top).max(east_top);
                let is_proto = matches!(&cache.chunks[chunk_idx], Chunk::Proto(_));
                let max_check_y = if is_proto {
                    max_neighbor_top - 1
                } else {
                    top_y.max(max_neighbor_top)
                };

                if max_check_y < bottom_y {
                    continue;
                }

                if is_proto {
                    let resolve_neighbor =
                        |active: bool,
                         nx: i32,
                         nz: i32|
                         -> Option<(Option<&ProtoChunk>, usize, usize)> {
                            if !active {
                                return None;
                            }
                            let rx = (nx >> 4) - cache.x;
                            let rz = (nz >> 4) - cache.z;
                            if rx < 0 || rx >= cache.size || rz < 0 || rz >= cache.size {
                                return None;
                            }
                            let cidx = (rx * cache.size + rz) as usize;
                            match &cache.chunks[cidx] {
                                Chunk::Proto(nc) => {
                                    Some((Some(nc), (nx & 15) as usize, (nz & 15) as usize))
                                }
                                Chunk::Level(_) => {
                                    Some((None, (nx & 15) as usize, (nz & 15) as usize))
                                }
                            }
                        };
                    let nw = resolve_neighbor(lx > 0, x - 1, z);
                    let ne = resolve_neighbor(lx + 1 < 18, x + 1, z);
                    let nn = resolve_neighbor(lz > 0, x, z - 1);
                    let ns = resolve_neighbor(lz + 1 < 18, x, z + 1);
                    let all_proto = nw.is_none_or(|(p, _, _)| p.is_some())
                        && ne.is_none_or(|(p, _, _)| p.is_some())
                        && nn.is_none_or(|(p, _, _)| p.is_some())
                        && ns.is_none_or(|(p, _, _)| p.is_some());

                    if all_proto && let Chunk::Proto(center_c) = &cache.chunks[chunk_idx] {
                        let start_sec = ((max_check_y - bottom_y) >> 4) as usize;
                        'sec_scan: for section_idx in (0..=start_sec).rev() {
                            let ly_hi = if section_idx == start_sec {
                                ((max_check_y - bottom_y) & 15) as usize
                            } else {
                                15
                            };
                            let sec_y0 = bottom_y + (section_idx as i32) * 16;
                            let Some(center_sec) = center_c.light.sky_light.get(section_idx) else {
                                if sec_y0 <= top_y {
                                    break 'sec_scan;
                                }
                                continue;
                            };
                            let w_sec = nw.and_then(|(nc, nlx, nlz)| {
                                let nc = nc?;
                                nc.light.sky_light.get(section_idx).map(|s| {
                                    (s, nc.flat_block_map.section_ref(section_idx), nlx, nlz)
                                })
                            });
                            let e_sec = ne.and_then(|(nc, nlx, nlz)| {
                                let nc = nc?;
                                nc.light.sky_light.get(section_idx).map(|s| {
                                    (s, nc.flat_block_map.section_ref(section_idx), nlx, nlz)
                                })
                            });
                            let n_sec = nn.and_then(|(nc, nlx, nlz)| {
                                let nc = nc?;
                                nc.light.sky_light.get(section_idx).map(|s| {
                                    (s, nc.flat_block_map.section_ref(section_idx), nlx, nlz)
                                })
                            });
                            let s_sec = ns.and_then(|(nc, nlx, nlz)| {
                                let nc = nc?;
                                nc.light.sky_light.get(section_idx).map(|s| {
                                    (s, nc.flat_block_map.section_ref(section_idx), nlx, nlz)
                                })
                            });

                            if let Some(cv) = center_sec.uniform_value() {
                                if cv == 0 {
                                    if sec_y0 <= top_y {
                                        break 'sec_scan;
                                    }
                                    continue;
                                }
                                if cv <= 1 {
                                    continue;
                                }
                                let target = cv - 1;
                                let sec_blocked = |opt: Option<(
                                    &LightContainer,
                                    Option<&GenerationSection>,
                                    usize,
                                    usize,
                                )>| {
                                    opt.is_none_or(|(s, bsec, _, _)| {
                                        s.uniform_value().is_some_and(|v| v >= target)
                                            || (cv == 15
                                                && matches!(
                                                    bsec,
                                                    Some(GenerationSection::Uniform(id))
                                                        if light_opacity(opacity_table, *id) >= 15
                                                ))
                                    })
                                };
                                if sec_blocked(w_sec)
                                    && sec_blocked(e_sec)
                                    && sec_blocked(n_sec)
                                    && sec_blocked(s_sec)
                                {
                                    continue;
                                }
                            }
                            for ly in (0..=ly_hi).rev() {
                                let y = sec_y0 + ly as i32;
                                let light = center_sec.get(local_x, ly, local_z);
                                if light <= 1 {
                                    if light == 0 && y <= top_y {
                                        break 'sec_scan;
                                    }
                                    continue;
                                }
                                let target = light - 1;
                                // A cell at max sky light (15) can never be raised further during
                                // BFS and already propagated downward in Pass 2, so if all of its
                                // dark horizontal neighbors are fully opaque (opacity >= 15), it
                                // cannot propagate light anywhere.
                                let can_spread = |opt: Option<(
                                    &LightContainer,
                                    Option<&GenerationSection>,
                                    usize,
                                    usize,
                                )>| {
                                    opt.is_some_and(|(s, bsec, nlx, nlz)| {
                                        if s.get(nlx, ly, nlz) >= target {
                                            return false;
                                        }
                                        if light < 15 {
                                            return true;
                                        }
                                        match bsec {
                                            None | Some(GenerationSection::Air) => true,
                                            Some(GenerationSection::Uniform(id)) => {
                                                light_opacity(opacity_table, *id) < 15
                                            }
                                            Some(bs) => {
                                                light_opacity(opacity_table, bs.get(nlx, ly, nlz))
                                                    < 15
                                            }
                                        }
                                    })
                                };
                                if !(can_spread(w_sec)
                                    || can_spread(e_sec)
                                    || can_spread(n_sec)
                                    || can_spread(s_sec))
                                {
                                    continue;
                                }
                                self.queue.push_back(PropagationEntry {
                                    pos: BlockPos(Vector3::new(x, y, z)),
                                    skip_direction: (y >= top_y).then_some(BlockDirection::Up),
                                });
                            }
                        }
                        continue;
                    }
                }

                let get_col_light = |nx: i32, ny: i32, nz: i32, sec_idx: usize, ly: usize| -> u8 {
                    let rx = (nx >> 4) - cache.x;
                    let rz = (nz >> 4) - cache.z;
                    if rx < 0 || rx >= cache.size || rz < 0 || rz >= cache.size {
                        return 15;
                    }
                    let cidx = (rx * cache.size + rz) as usize;
                    match &cache.chunks[cidx] {
                        Chunk::Proto(c) => c
                            .light
                            .sky_light
                            .get(sec_idx)
                            .map_or(15, |s| s.get((nx & 15) as usize, ly, (nz & 15) as usize)),
                        Chunk::Level(_) => get_sky_light(cache, BlockPos(Vector3::new(nx, ny, nz))),
                    }
                };
                for y in (bottom_y..=max_check_y).rev() {
                    let pos = BlockPos(Vector3::new(x, y, z));
                    let section_idx = ((y - bottom_y) >> 4) as usize;
                    let local_y = (y & 15) as usize;
                    let light = match &cache.chunks[chunk_idx] {
                        Chunk::Proto(c) => c
                            .light
                            .sky_light
                            .get(section_idx)
                            .map_or(0, |s| s.get(local_x, local_y, local_z)),
                        Chunk::Level(_) => get_sky_light(cache, pos),
                    };
                    if light <= 1 {
                        if light == 0 && y <= top_y {
                            break;
                        }
                        continue;
                    }
                    if is_proto {
                        let target = light - 1;
                        let needs_prop = (lx > 0
                            && get_col_light(x - 1, y, z, section_idx, local_y) < target)
                            || (lx + 1 < 18
                                && get_col_light(x + 1, y, z, section_idx, local_y) < target)
                            || (lz > 0
                                && get_col_light(x, y, z - 1, section_idx, local_y) < target)
                            || (lz + 1 < 18
                                && get_col_light(x, y, z + 1, section_idx, local_y) < target);
                        if !needs_prop {
                            continue;
                        }
                        self.queue.push_back(PropagationEntry {
                            pos,
                            skip_direction: (y >= top_y).then_some(BlockDirection::Up),
                        });
                    } else if y == top_y || y < max_neighbor_top {
                        self.queue.push_back(PropagationEntry {
                            pos,
                            skip_direction: (y >= top_y).then_some(BlockDirection::Up),
                        });
                    }
                }
            }
        }

        self.propagate_with_box(
            cache,
            start_x,
            end_x,
            bottom_y,
            max_top_y + 1,
            start_z,
            end_z,
        );
    }
}

pub struct LightEngine {
    block_light: BlockLightPropagator,
    sky_light: SkyLightPropagator,
}

impl LightEngine {
    #[must_use]
    pub fn new() -> Self {
        Self {
            block_light: BlockLightPropagator::new(),
            sky_light: SkyLightPropagator::new(),
        }
    }

    pub fn initialize_light(
        &mut self,
        cache: &mut Cache,
        config: &LightingEngineConfig,
        has_skylight: bool,
    ) {
        if *config != LightingEngineConfig::Default {
            return;
        }

        let should_skip = {
            let center_chunk = cache.get_center_chunk();
            center_chunk.stage >= crate::chunk_system::chunk_state::StagedChunkEnum::Lighting
        };
        if should_skip {
            return;
        }

        if has_skylight {
            self.sky_light.convert_light(cache);
        } else {
            for section in &mut cache.get_center_chunk_mut().light.sky_light {
                *section = LightContainer::new_empty(0);
            }
        }
        self.block_light.propagate_light(cache);

        self.block_light.clear();
        self.sky_light.clear();
    }

    pub fn update_block_light(
        &mut self,
        cache: &mut Cache,
        pos: BlockPos,
        old_luminance: u8,
        new_luminance: u8,
    ) {
        if old_luminance > new_luminance {
            let current_light = get_block_light(cache, pos);
            if current_light > 0 {
                self.block_light
                    .decrease_queue
                    .push_back((pos, current_light));
                set_block_light(cache, pos, 0);
            }
        }

        if new_luminance > 0 {
            set_block_light(cache, pos, new_luminance);
            if self
                .block_light
                .visited
                .test_and_set(pos.0.x, pos.0.y, pos.0.z)
            {
                self.block_light.queue.push_back(PropagationEntry {
                    pos,
                    skip_direction: None,
                });
            }
        }
    }

    pub fn run_light_updates(&mut self, cache: &mut Cache) {
        if !self.block_light.decrease_queue.is_empty() {
            self.block_light.process_decrease_queue(cache);
        }
        if !self.block_light.queue.is_empty() {
            self.block_light.propagate(cache);
            self.block_light.visited.clear();
        }
        if !self.sky_light.decrease_queue.is_empty() {
            self.sky_light.process_decrease_queue(cache);
        }
        if !self.sky_light.queue.is_empty() {
            self.sky_light.propagate(cache);
            self.sky_light.visited.clear();
        }
    }

    /// Checks if a block state has an empty shape for light occlusion, matching vanilla `LightEngine.isEmptyShape`.
    #[inline]
    #[must_use]
    pub const fn is_empty_shape(state: &BlockState) -> bool {
        !state.can_occlude()
    }

    /// Checks if two block states have different light properties, matching vanilla `LightEngine.hasDifferentLightProperties`.
    #[inline]
    #[must_use]
    pub fn has_different_light_properties(old_state: &BlockState, new_state: &BlockState) -> bool {
        if std::ptr::eq(old_state, new_state) || old_state.id == new_state.id {
            return false;
        }

        old_state.opacity != new_state.opacity
            || old_state.luminance != new_state.luminance
            || old_state.can_occlude() != new_state.can_occlude()
    }

    /// Returns the minimum light dampening for this block state, matching vanilla `LightEngine.getOpacity`.
    #[inline]
    #[must_use]
    pub const fn get_opacity(state: &BlockState) -> u8 {
        if state.opacity > 1 { state.opacity } else { 1 }
    }

    /// Calculates the light dampening between two blocks, matching vanilla `LightEngine.getLightDampeningInto`.
    #[inline]
    #[must_use]
    pub const fn get_light_dampening_into(
        from_state: &BlockState,
        to_state: &BlockState,
        _direction: BlockDirection,
        simple_opacity: u8,
    ) -> u8 {
        let from_empty = Self::is_empty_shape(from_state);
        let to_empty = Self::is_empty_shape(to_state);
        if from_empty && to_empty {
            return simple_opacity;
        }
        if to_state.can_occlude() && to_state.is_solid_render() {
            return 16;
        }
        simple_opacity
    }
}

impl Default for LightEngine {
    fn default() -> Self {
        Self::new()
    }
}
