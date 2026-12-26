use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};

use crossbeam::queue::SegQueue;
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_data::{BlockDirection, BlockState, HorizontalFacingExt};
use pumpkin_util::math::{position::BlockPos, vector2::Vector2};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::chunk::LightUpdateSections;
use crate::chunk::io::Dirtiable;
use crate::chunk::palette::BlockPalette;
use crate::level::{Level, SyncChunk};

thread_local! {
    /// Address of the `DynamicLightEngine` whose `live_updates` write lock is
    /// currently held by this thread (or an enclosing Rayon parallel flush).
    /// Prevents self-deadlock if Rayon work-stealing invokes a nested light
    /// flush on the same engine.
    static LIVE_LIGHT_WRITE_ENGINE: Cell<usize> = const { Cell::new(0) };
}

struct LiveLightWriteScope {
    prev: usize,
}

impl LiveLightWriteScope {
    #[inline]
    fn enter(engine_addr: usize) -> Self {
        let prev = LIVE_LIGHT_WRITE_ENGINE.with(|cell| cell.replace(engine_addr));
        Self { prev }
    }
}

impl Drop for LiveLightWriteScope {
    #[inline]
    fn drop(&mut self) {
        LIVE_LIGHT_WRITE_ENGINE.with(|cell| cell.set(self.prev));
    }
}

#[derive(Default)]
struct PendingLights {
    block: FxHashSet<BlockPos>,
    sky: FxHashSet<BlockPos>,
}

/// Small direct-mapped chunk cache for a single lighting pass, eliminating
/// repeated `DashMap` lookups when BFS steps stay inside the same few chunks.
struct LightChunkCache<'a> {
    slots: [Option<(Vector2<i32>, SyncChunk)>; 8],
    changed_chunks: &'a SegQueue<Vector2<i32>>,
}

impl<'a> LightChunkCache<'a> {
    const fn new(changed_chunks: &'a SegQueue<Vector2<i32>>) -> Self {
        Self {
            slots: [const { None }; 8],
            changed_chunks,
        }
    }

    #[inline]
    const fn slot_index(pos: Vector2<i32>) -> usize {
        ((pos.x.wrapping_mul(73_856_093) ^ pos.y.wrapping_mul(19_349_663)) as usize) & 7
    }

    #[inline]
    fn get(&mut self, level: &Level, pos: Vector2<i32>) -> Option<&SyncChunk> {
        let idx = Self::slot_index(pos);
        let hit = self.slots[idx].as_ref().is_some_and(|(p, _)| *p == pos);
        if !hit {
            let chunk = level.read_chunk_sync(&pos, Arc::clone)?;
            self.slots[idx] = Some((pos, chunk));
        }
        self.slots[idx].as_ref().map(|(_, c)| c)
    }

    #[inline]
    fn get_block_state(&mut self, level: &Level, pos: &BlockPos) -> Option<&'static BlockState> {
        let (chunk_pos, rel) = pos.chunk_and_chunk_relative_position();
        let chunk = self.get(level, chunk_pos)?;
        let id = chunk
            .section
            .get_block_absolute_y(rel.x as usize, rel.y, rel.z as usize)?;
        Some(id.to_state())
    }

    /// Reads the block light at `pos` and all 6 cardinal neighbors (in `BlockDirection::all()` order).
    /// When `pos` is strictly inside a chunk (`1 <= lx <= 14 && 1 <= lz <= 14`), acquires
    /// `chunk.light_engine.lock()` once instead of 7 times.
    #[inline]
    fn get_block_light_and_neighbors(
        &mut self,
        level: &Level,
        pos: &BlockPos,
        min_y: i32,
        max_y: i32,
    ) -> (Option<u8>, [Option<u8>; 6]) {
        let (chunk_pos, rel) = pos.chunk_and_chunk_relative_position();
        let lx = rel.x as usize;
        let lz = rel.z as usize;
        if (1..=14).contains(&lx) && (1..=14).contains(&lz) {
            let Some(chunk) = self.get(level, chunk_pos) else {
                return (None, [None; 6]);
            };
            let chunk_min_y = chunk.section.min_y;
            let light = chunk
                .light_engine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let read_at = |x: usize, y: i32, z: usize| -> Option<u8> {
                if y < min_y || y >= max_y {
                    return None;
                }
                let y_off = y - chunk_min_y;
                if y_off < 0 {
                    return None;
                }
                let sec = (y_off as usize) >> 4;
                light
                    .block_light
                    .get(sec)
                    .map(|s| s.get(x, (y_off as usize) & 15, z))
            };
            let center = read_at(lx, rel.y, lz);
            let dirs = BlockDirection::all();
            let mut neighbors = [None; 6];
            for (i, dir) in dirs.iter().enumerate() {
                let off = dir.to_offset();
                neighbors[i] = read_at(
                    (lx as i32 + off.x) as usize,
                    rel.y + off.y,
                    (lz as i32 + off.z) as usize,
                );
            }
            return (center, neighbors);
        }
        let center = self.get_block_light(level, pos);
        let dirs = BlockDirection::all();
        let mut neighbors = [None; 6];
        for (i, dir) in dirs.iter().enumerate() {
            let npos = pos.offset(dir.to_offset());
            if npos.0.y >= min_y && npos.0.y < max_y {
                neighbors[i] = self.get_block_light(level, &npos);
            }
        }
        (center, neighbors)
    }

    #[inline]
    fn get_block_light(&mut self, level: &Level, pos: &BlockPos) -> Option<u8> {
        let (chunk_pos, rel) = pos.chunk_and_chunk_relative_position();
        let chunk = self.get(level, chunk_pos)?;
        let y_off = rel.y - chunk.section.min_y;
        if y_off < 0 {
            return None;
        }
        let section_idx = (y_off as usize) / BlockPalette::SIZE;
        let light = chunk
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        light.block_light.get(section_idx).map(|section| {
            section.get(
                rel.x as usize,
                (y_off as usize) % BlockPalette::SIZE,
                rel.z as usize,
            )
        })
    }

    #[inline]
    fn set_block_light(&mut self, level: &Level, pos: &BlockPos, value: u8) -> bool {
        let changed_chunks = self.changed_chunks;
        let (chunk_pos, rel) = pos.chunk_and_chunk_relative_position();
        let Some(chunk) = self.get(level, chunk_pos) else {
            return false;
        };
        let y_off = rel.y - chunk.section.min_y;
        if y_off < 0 {
            return false;
        }
        let section_idx = (y_off as usize) / BlockPalette::SIZE;
        let mut light = chunk
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(section) = light.block_light.get_mut(section_idx) else {
            return false;
        };
        let ly = (y_off as usize) % BlockPalette::SIZE;
        if section.get(rel.x as usize, ly, rel.z as usize) == value {
            return true;
        }
        section.set(rel.x as usize, ly, rel.z as usize, value);
        light
            .pending_updates
            .record_border_faces(LightUpdateSections::border_face_mask(
                rel.x as usize,
                rel.z as usize,
            ));
        if light.pending_updates.record(section_idx, false) {
            changed_chunks.push(chunk_pos);
        }
        drop(light);
        chunk
            .revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        if !chunk.is_dirty() {
            chunk.mark_dirty(true);
        }
        true
    }

    #[inline]
    fn get_sky_light(&mut self, level: &Level, pos: &BlockPos) -> Option<u8> {
        let (chunk_pos, rel) = pos.chunk_and_chunk_relative_position();
        let chunk = self.get(level, chunk_pos)?;
        let y_off = rel.y - chunk.section.min_y;
        if y_off < 0 {
            return Some(0);
        }
        let section_idx = (y_off as usize) / BlockPalette::SIZE;
        let light = chunk
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if section_idx >= light.sky_light.len() {
            return Some(15);
        }
        Some(light.sky_light[section_idx].get(
            rel.x as usize,
            (y_off as usize) % BlockPalette::SIZE,
            rel.z as usize,
        ))
    }

    #[inline]
    fn set_sky_light(&mut self, level: &Level, pos: &BlockPos, value: u8) -> bool {
        let changed_chunks = self.changed_chunks;
        let (chunk_pos, rel) = pos.chunk_and_chunk_relative_position();
        let Some(chunk) = self.get(level, chunk_pos) else {
            return false;
        };
        let y_off = rel.y - chunk.section.min_y;
        if y_off < 0 {
            return false;
        }
        let section_idx = (y_off as usize) / BlockPalette::SIZE;
        let mut light = chunk
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(section) = light.sky_light.get_mut(section_idx) else {
            return false;
        };
        let ly = (y_off as usize) % BlockPalette::SIZE;
        if section.get(rel.x as usize, ly, rel.z as usize) == value {
            return true;
        }
        section.set(rel.x as usize, ly, rel.z as usize, value);
        light
            .pending_updates
            .record_border_faces(LightUpdateSections::border_face_mask(
                rel.x as usize,
                rel.z as usize,
            ));
        if light.pending_updates.record(section_idx, true) {
            changed_chunks.push(chunk_pos);
        }
        drop(light);
        chunk
            .revision
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        if !chunk.is_dirty() {
            chunk.mark_dirty(true);
        }
        true
    }
}

/// Partitions dirty light positions into chunk islands separated by at least
/// 3 chunks (> 48 blocks > 15-block light radius) so independent regions run
/// their light BFS in parallel with zero chunk-lock overlap.
fn partition_light_islands(positions: &FxHashSet<BlockPos>) -> Option<Vec<Vec<BlockPos>>> {
    if positions.len() <= 32 {
        return None;
    }
    let mut chunk_ids: FxHashMap<(i32, i32), usize> = FxHashMap::default();
    let mut chunk_coords: Vec<(i32, i32)> = Vec::new();
    let mut pos_list: Vec<(BlockPos, usize)> = Vec::with_capacity(positions.len());

    for &pos in positions {
        let key = (pos.0.x >> 4, pos.0.z >> 4);
        let id = *chunk_ids.entry(key).or_insert_with(|| {
            let next = chunk_coords.len();
            chunk_coords.push(key);
            next
        });
        pos_list.push((pos, id));
    }

    let n_chunks = chunk_coords.len();
    if n_chunks <= 1 {
        return None;
    }

    let mut parent: Vec<usize> = (0..n_chunks).collect();
    let find = |parent: &mut [usize], mut x: usize| {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    };

    for (id, &(cx, cz)) in chunk_coords.iter().enumerate() {
        for dx in -2..=2 {
            for dz in -2..=2 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                if let Some(&other) = chunk_ids.get(&(cx + dx, cz + dz)) {
                    let ra = find(&mut parent, id);
                    let rb = find(&mut parent, other);
                    if ra != rb {
                        parent[rb] = ra;
                    }
                }
            }
        }
    }

    let mut root_to_island: FxHashMap<usize, usize> = FxHashMap::default();
    let mut chunk_island = vec![0usize; n_chunks];
    for (id, slot) in chunk_island.iter_mut().enumerate() {
        let root = find(&mut parent, id);
        let next_island = root_to_island.len();
        *slot = *root_to_island.entry(root).or_insert(next_island);
    }

    let n_islands = root_to_island.len();
    if n_islands <= 1 {
        return None;
    }

    let mut islands: Vec<Vec<BlockPos>> = (0..n_islands).map(|_| Vec::new()).collect();
    for (pos, chunk_id) in pos_list {
        islands[chunk_island[chunk_id]].push(pos);
    }
    islands.sort_by_key(|island| std::cmp::Reverse(island.len()));
    Some(islands)
}

const PENDING_LIGHT_SHARDS: usize = 32;

pub struct DynamicLightEngine {
    min_y: i32,
    max_y: i32,
    pending: [Mutex<Option<PendingLights>>; PENDING_LIGHT_SHARDS],
    has_pending_block: AtomicBool,
    has_pending_sky: AtomicBool,
    block_decrease: SegQueue<(BlockPos, u8)>,
    block_increase: SegQueue<(BlockPos, u8)>,
    sky_decrease: SegQueue<(BlockPos, u8)>,
    sky_increase: SegQueue<(BlockPos, u8)>,
    // Generation jobs may light disjoint neighborhoods concurrently, but must
    // not read or write live light while a runtime decrease/increase is running.
    live_updates: RwLock<()>,
    /// Non-zero while this world has parallel Rayon tasks running that may query
    /// light levels; forces light flushes to run serially so `live_updates` is
    /// never held across a nested Rayon `par_iter` while Rayon workers wait on it.
    parallel_flush_suppressed: AtomicUsize,
    changed_chunks: SegQueue<Vector2<i32>>,
}

/// RAII guard suppressing parallel Rayon fan-out inside [`DynamicLightEngine::flush_updates`]
/// while parallel world work (such as entity islands) is active on the global Rayon pool.
pub struct ParallelLightFlushSuppressGuard<'a> {
    engine: &'a DynamicLightEngine,
}

impl Drop for ParallelLightFlushSuppressGuard<'_> {
    fn drop(&mut self) {
        self.engine
            .parallel_flush_suppressed
            .fetch_sub(1, Ordering::AcqRel);
    }
}

impl DynamicLightEngine {
    #[must_use]
    pub const fn new(min_y: i32, max_y: i32) -> Self {
        Self {
            min_y,
            max_y,
            pending: [const { Mutex::new(None) }; PENDING_LIGHT_SHARDS],
            has_pending_block: AtomicBool::new(false),
            has_pending_sky: AtomicBool::new(false),
            block_decrease: SegQueue::new(),
            block_increase: SegQueue::new(),
            sky_decrease: SegQueue::new(),
            sky_increase: SegQueue::new(),
            live_updates: RwLock::new(()),
            parallel_flush_suppressed: AtomicUsize::new(0),
            changed_chunks: SegQueue::new(),
        }
    }

    /// Suppresses nested Rayon fan-out during `flush_updates` for the guard's lifetime.
    #[must_use]
    pub fn suppress_parallel_flush(&self) -> ParallelLightFlushSuppressGuard<'_> {
        self.parallel_flush_suppressed
            .fetch_add(1, Ordering::AcqRel);
        ParallelLightFlushSuppressGuard { engine: self }
    }

    pub(crate) fn lock_generation(&self) -> RwLockReadGuard<'_, ()> {
        self.live_updates
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Each loaded chunk is queued once until its pending section masks are consumed.
    pub fn pop_changed_chunk(&self) -> Option<Vector2<i32>> {
        self.changed_chunks.pop()
    }

    #[inline]
    fn acquire_live_write(
        &self,
    ) -> (
        Option<std::sync::RwLockWriteGuard<'_, ()>>,
        LiveLightWriteScope,
    ) {
        let engine_addr = std::ptr::from_ref(self) as usize;
        let already_held = LIVE_LIGHT_WRITE_ENGINE.with(|cell| cell.get() == engine_addr);
        let guard = (!already_held).then(|| {
            self.live_updates
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        (guard, LiveLightWriteScope::enter(engine_addr))
    }

    #[inline]
    const fn shard_index(pos: BlockPos) -> usize {
        (((pos.0.x >> 4).wrapping_mul(31) ^ (pos.0.z >> 4)) as usize) & (PENDING_LIGHT_SHARDS - 1)
    }

    /// Queues a position for batched dynamic lighting. Flushed automatically
    /// at tick boundaries and before any light query.
    #[inline]
    pub fn queue_lighting_at(&self, pos: BlockPos, block_changed: bool, sky_changed: bool) {
        if !block_changed && !sky_changed {
            return;
        }
        {
            let mut guard = self.pending[Self::shard_index(pos)]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pending = guard.get_or_insert_with(PendingLights::default);
            if block_changed {
                pending.block.insert(pos);
            }
            if sky_changed {
                pending.sky.insert(pos);
            }
        }
        if block_changed && !self.has_pending_block.load(Ordering::Relaxed) {
            self.has_pending_block.store(true, Ordering::Release);
        }
        if sky_changed && !self.has_pending_sky.load(Ordering::Relaxed) {
            self.has_pending_sky.store(true, Ordering::Release);
        }
    }

    /// Processes all queued block and sky light updates in a single chunk-cached pass.
    pub fn flush_updates(&self, level: &Arc<Level>) {
        self.flush_updates_inner(level, true, true, true);
    }

    fn flush_updates_inner(
        &self,
        level: &Arc<Level>,
        allow_parallel: bool,
        flush_block: bool,
        flush_sky: bool,
    ) {
        let do_block = flush_block && self.has_pending_block.swap(false, Ordering::AcqRel);
        let do_sky = flush_sky && self.has_pending_sky.swap(false, Ordering::AcqRel);
        if !do_block && !do_sky {
            return;
        }

        // Drain sharded pending sets without holding any mutex across Rayon `par_iter`
        // (Rayon work-stealing can run entity ticks that query light levels on
        // the same thread, which would self-deadlock a held flush mutex).
        let mut dirty_block: FxHashSet<BlockPos> = FxHashSet::default();
        let mut dirty_sky: FxHashSet<BlockPos> = FxHashSet::default();
        for shard in &self.pending {
            let mut guard = shard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(pending) = guard.as_mut() else {
                continue;
            };
            if do_block {
                if dirty_block.is_empty() {
                    dirty_block = std::mem::take(&mut pending.block);
                } else if !pending.block.is_empty() {
                    dirty_block.extend(pending.block.drain());
                }
            }
            if do_sky {
                if dirty_sky.is_empty() {
                    dirty_sky = std::mem::take(&mut pending.sky);
                } else if !pending.sky.is_empty() {
                    dirty_sky.extend(pending.sky.drain());
                }
            }
        }

        if dirty_block.is_empty() && dirty_sky.is_empty() {
            return;
        }

        let engine_addr = std::ptr::from_ref(self) as usize;
        let (_live_guard, _live_scope) = self.acquire_live_write();
        let use_parallel =
            allow_parallel && self.parallel_flush_suppressed.load(Ordering::Acquire) == 0;

        if !dirty_block.is_empty() {
            if use_parallel && let Some(islands) = partition_light_islands(&dirty_block) {
                islands.into_par_iter().for_each(|island| {
                    let _worker_scope = LiveLightWriteScope::enter(engine_addr);
                    let mut cache = LightChunkCache::new(&self.changed_chunks);
                    let mut dec = VecDeque::new();
                    let mut inc = VecDeque::new();
                    for pos in island {
                        self.check_block_light_cached(&mut cache, level, pos, &mut dec, &mut inc);
                    }
                    self.run_block_light_bfs(&mut cache, level, &mut dec, &mut inc);
                });
            } else {
                let mut cache = LightChunkCache::new(&self.changed_chunks);
                let mut dec = VecDeque::new();
                let mut inc = VecDeque::new();
                for pos in dirty_block {
                    self.check_block_light_cached(&mut cache, level, pos, &mut dec, &mut inc);
                }
                self.run_block_light_bfs(&mut cache, level, &mut dec, &mut inc);
            }
        }

        if !dirty_sky.is_empty() {
            if use_parallel && let Some(islands) = partition_light_islands(&dirty_sky) {
                islands.into_par_iter().for_each(|island| {
                    let _worker_scope = LiveLightWriteScope::enter(engine_addr);
                    let mut cache = LightChunkCache::new(&self.changed_chunks);
                    let mut dec = VecDeque::new();
                    let mut inc = VecDeque::new();
                    for pos in island {
                        self.check_sky_light_cached(&mut cache, level, pos, &mut dec, &mut inc);
                    }
                    self.run_sky_light_bfs(&mut cache, level, &mut dec, &mut inc);
                });
            } else {
                let mut cache = LightChunkCache::new(&self.changed_chunks);
                let mut dec = VecDeque::new();
                let mut inc = VecDeque::new();
                for pos in dirty_sky {
                    self.check_sky_light_cached(&mut cache, level, pos, &mut dec, &mut inc);
                }
                self.run_sky_light_bfs(&mut cache, level, &mut dec, &mut inc);
            }
        }
    }

    /// Checks if there is an open sky above `pos` under a single chunk section read lock,
    /// skipping homogeneous transparent sections in O(1).
    fn has_open_sky_above_cached(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        pos: &BlockPos,
    ) -> bool {
        let max_y = self.max_y - 1;
        let start_y = pos.0.y + 1;
        if start_y > max_y {
            return true;
        }
        let (chunk_pos, rel) = pos.chunk_and_chunk_relative_position();
        let Some(chunk) = cache.get(level, chunk_pos) else {
            return true;
        };
        let min_y = chunk.section.min_y;
        let rx = rel.x as usize;
        let rz = rel.z as usize;
        let sections = chunk
            .section
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut y = start_y.max(min_y);
        while y <= max_y {
            let y_off = (y - min_y) as usize;
            let sec_idx = y_off / BlockPalette::SIZE;
            let Some(section) = sections.get(sec_idx) else {
                break;
            };
            match section {
                BlockPalette::Homogeneous(state_id) => {
                    let state = state_id.to_state();
                    if state.can_occlude() || state.opacity > 0 {
                        return false;
                    }
                    y = min_y + ((sec_idx + 1) * BlockPalette::SIZE) as i32;
                }
                BlockPalette::Heterogeneous(_) => {
                    let start_ly = y_off % BlockPalette::SIZE;
                    let end_ly = ((max_y - min_y) as usize + 1)
                        .min((sec_idx + 1) * BlockPalette::SIZE)
                        - sec_idx * BlockPalette::SIZE;
                    for ly in start_ly..end_ly {
                        let state = section.get(rx, ly, rz).to_state();
                        if state.can_occlude() || state.opacity > 0 {
                            return false;
                        }
                    }
                    y = min_y + ((sec_idx + 1) * BlockPalette::SIZE) as i32;
                }
            }
        }
        true
    }

    /// Handles all lighting updates triggered by a block change (placement/break).
    /// This updates Block Light, Sky Light, and ensures the source block is valid.
    pub fn update_lighting_at(&self, level: &Arc<Level>, pos: BlockPos) {
        self.queue_lighting_at(pos, true, true);
        self.flush_updates_inner(level, false, true, true);
    }

    pub fn queue_block_light_decrease(&self, pos: BlockPos, level: u8) {
        self.block_decrease.push((pos, level));
    }

    pub fn queue_block_light_increase(&self, pos: BlockPos, level: u8) {
        self.block_increase.push((pos, level));
    }

    pub fn queue_sky_light_decrease(&self, pos: BlockPos, level: u8) {
        self.sky_decrease.push((pos, level));
    }

    pub fn queue_sky_light_increase(&self, pos: BlockPos, level: u8) {
        self.sky_increase.push((pos, level));
    }

    #[inline]
    const fn is_chunk_interior(pos: BlockPos) -> bool {
        let lx = pos.0.x & 15;
        let lz = pos.0.z & 15;
        lx >= 1 && lx <= 14 && lz >= 1 && lz <= 14
    }

    fn run_block_light_bfs(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        dec: &mut VecDeque<(BlockPos, u8)>,
        inc: &mut VecDeque<(BlockPos, u8)>,
    ) -> i32 {
        let mut updates = 0;
        loop {
            let mut round = 0;
            while let Some((pos, removed_light)) = dec.pop_front() {
                if removed_light == 0 {
                    round += 1;
                    continue;
                }
                if Self::is_chunk_interior(pos) {
                    let chunk_pos = Vector2::new(pos.0.x >> 4, pos.0.z >> 4);
                    if let Some(chunk) = cache.get(level, chunk_pos).cloned() {
                        round += self.drain_interior_block_decrease_run(
                            &chunk,
                            chunk_pos,
                            pos,
                            removed_light,
                            dec,
                            inc,
                        );
                        continue;
                    }
                }
                self.propagate_block_light_decrease_cached(
                    cache,
                    level,
                    &pos,
                    removed_light,
                    dec,
                    inc,
                );
                round += 1;
            }
            while let Some((pos, light_level)) = inc.pop_front() {
                if light_level <= 1 {
                    continue;
                }
                if Self::is_chunk_interior(pos) {
                    let chunk_pos = Vector2::new(pos.0.x >> 4, pos.0.z >> 4);
                    if let Some(chunk) = cache.get(level, chunk_pos).cloned() {
                        round += self.drain_interior_block_increase_run(
                            &chunk,
                            chunk_pos,
                            pos,
                            light_level,
                            inc,
                        );
                        continue;
                    }
                }
                if self.propagate_block_light_increase_cached(cache, level, &pos, light_level, inc)
                {
                    round += 1;
                }
            }
            updates += round;
            if round == 0 {
                break;
            }
        }
        updates
    }

    /// Processes consecutive interior block-light decrease nodes in `chunk` under a
    /// single `light_engine` lock and a lazily-acquired `block_sections` read lock
    /// (preserving the canonical `light_engine` -> `block_sections` lock order).
    #[expect(clippy::too_many_lines)]
    fn drain_interior_block_decrease_run(
        &self,
        chunk: &SyncChunk,
        chunk_pos: Vector2<i32>,
        first_pos: BlockPos,
        first_removed: u8,
        dec: &mut VecDeque<(BlockPos, u8)>,
        inc: &mut VecDeque<(BlockPos, u8)>,
    ) -> i32 {
        let chunk_min_y = chunk.section.min_y;
        let mut light = chunk
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut sections = None;
        let mut dirty = false;
        let mut last_recorded_sec = usize::MAX;
        let mut count = 0;

        let mut cur_pos = first_pos;
        let mut cur_removed = first_removed;
        loop {
            count += 1;
            if cur_removed != 0 {
                let lx = (cur_pos.0.x & 15) as usize;
                let lz = (cur_pos.0.z & 15) as usize;
                let y_off = cur_pos.0.y - chunk_min_y;
                let center_zero = if y_off >= 0 {
                    let sec = (y_off as usize) >> 4;
                    light
                        .block_light
                        .get(sec)
                        .is_none_or(|s| s.get(lx, (y_off as usize) & 15, lz) == 0)
                } else {
                    true
                };
                if center_zero {
                    for dir in BlockDirection::all() {
                        let off = dir.to_offset();
                        let ny = cur_pos.0.y + off.y;
                        if ny < self.min_y || ny >= self.max_y {
                            continue;
                        }
                        let ny_off = ny - chunk_min_y;
                        if ny_off < 0 {
                            continue;
                        }
                        let nsec = (ny_off as usize) >> 4;
                        let neighbor_ly = (ny_off as usize) & 15;
                        let nx = (lx as i32 + off.x) as usize;
                        let nz = (lz as i32 + off.z) as usize;
                        let Some(neighbor_light) = light
                            .block_light
                            .get(nsec)
                            .map(|s| s.get(nx, neighbor_ly, nz))
                        else {
                            continue;
                        };
                        if neighbor_light == 0 {
                            continue;
                        }
                        let secs = sections.get_or_insert_with(|| {
                            chunk
                                .section
                                .block_sections
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                        });
                        let Some(block_sec) = secs.get(nsec) else {
                            continue;
                        };
                        let neighbor_state = block_sec.get(nx, neighbor_ly, nz).to_state();
                        let opacity = neighbor_state.opacity.max(1);
                        let expected = cur_removed.saturating_sub(opacity);
                        let neighbor_pos = cur_pos.offset(off);
                        if neighbor_light <= expected {
                            let target = neighbor_state.luminance;
                            if neighbor_light != target
                                && let Some(lsec) = light.block_light.get_mut(nsec)
                            {
                                lsec.set(nx, neighbor_ly, nz, target);
                                dirty = true;
                                light.pending_updates.record_border_faces(
                                    LightUpdateSections::border_face_mask(nx, nz),
                                );
                                if nsec != last_recorded_sec {
                                    last_recorded_sec = nsec;
                                    if light.pending_updates.record(nsec, false) {
                                        self.changed_chunks.push(chunk_pos);
                                    }
                                }
                            }
                            if target == 0 {
                                dec.push_back((neighbor_pos, neighbor_light));
                            } else {
                                inc.push_back((neighbor_pos, target));
                            }
                        } else {
                            inc.push_back((neighbor_pos, neighbor_light));
                        }
                    }
                }
            }

            if let Some(&(next_pos, _)) = dec.front()
                && Self::is_chunk_interior(next_pos)
                && (next_pos.0.x >> 4) == chunk_pos.x
                && (next_pos.0.z >> 4) == chunk_pos.y
                && let Some((np, nr)) = dec.pop_front()
            {
                cur_pos = np;
                cur_removed = nr;
                continue;
            }
            break;
        }

        drop(sections);
        drop(light);
        if dirty && !chunk.is_dirty() {
            chunk.mark_dirty(true);
        }
        count
    }

    /// Processes consecutive interior block-light increase nodes in `chunk` under a
    /// single `light_engine` lock and a lazily-acquired `block_sections` read lock.
    fn drain_interior_block_increase_run(
        &self,
        chunk: &SyncChunk,
        chunk_pos: Vector2<i32>,
        first_pos: BlockPos,
        first_level: u8,
        inc: &mut VecDeque<(BlockPos, u8)>,
    ) -> i32 {
        let chunk_min_y = chunk.section.min_y;
        let mut light = chunk
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut sections = None;
        let mut dirty = false;
        let mut last_recorded_sec = usize::MAX;
        let mut count = 0;

        let mut cur_pos = first_pos;
        let mut cur_level = first_level;
        loop {
            if cur_level > 1 {
                let lx = (cur_pos.0.x & 15) as usize;
                let lz = (cur_pos.0.z & 15) as usize;
                let y_off = cur_pos.0.y - chunk_min_y;
                let matches = if y_off >= 0 {
                    let sec = (y_off as usize) >> 4;
                    light
                        .block_light
                        .get(sec)
                        .is_some_and(|s| s.get(lx, (y_off as usize) & 15, lz) == cur_level)
                } else {
                    false
                };
                if matches {
                    count += 1;
                    for dir in BlockDirection::all() {
                        let off = dir.to_offset();
                        let ny = cur_pos.0.y + off.y;
                        if ny < self.min_y || ny >= self.max_y {
                            continue;
                        }
                        let ny_off = ny - chunk_min_y;
                        if ny_off < 0 {
                            continue;
                        }
                        let nsec = (ny_off as usize) >> 4;
                        let neighbor_ly = (ny_off as usize) & 15;
                        let nx = (lx as i32 + off.x) as usize;
                        let nz = (lz as i32 + off.z) as usize;
                        let Some(neighbor_light) = light
                            .block_light
                            .get(nsec)
                            .map(|s| s.get(nx, neighbor_ly, nz))
                        else {
                            continue;
                        };
                        if neighbor_light + 1 >= cur_level {
                            continue;
                        }
                        let secs = sections.get_or_insert_with(|| {
                            chunk
                                .section
                                .block_sections
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                        });
                        let Some(block_sec) = secs.get(nsec) else {
                            continue;
                        };
                        let neighbor_state = block_sec.get(nx, neighbor_ly, nz).to_state();
                        let opacity = neighbor_state.opacity.max(1);
                        let new_light = cur_level.saturating_sub(opacity);
                        if new_light > neighbor_light
                            && let Some(lsec) = light.block_light.get_mut(nsec)
                        {
                            lsec.set(nx, neighbor_ly, nz, new_light);
                            dirty = true;
                            light.pending_updates.record_border_cell(nx, nz);
                            if std::mem::replace(&mut last_recorded_sec, nsec) != nsec
                                && light.pending_updates.record(nsec, false)
                            {
                                self.changed_chunks.push(chunk_pos);
                            }
                            if new_light > 1 {
                                inc.push_back((cur_pos.offset(off), new_light));
                            }
                        }
                    }
                }
            }

            if let Some(&(next_pos, _)) = inc.front()
                && Self::is_chunk_interior(next_pos)
                && (next_pos.0.x >> 4) == chunk_pos.x
                && (next_pos.0.z >> 4) == chunk_pos.y
                && let Some((np, nl)) = inc.pop_front()
            {
                cur_pos = np;
                cur_level = nl;
                continue;
            }
            break;
        }

        drop(sections);
        drop(light);
        if dirty && !chunk.is_dirty() {
            chunk.mark_dirty(true);
        }
        count
    }

    fn propagate_block_light_increase_cached(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        pos: &BlockPos,
        light_level: u8,
        inc: &mut VecDeque<(BlockPos, u8)>,
    ) -> bool {
        if light_level <= 1 {
            return false;
        }
        let (center_light, neighbor_lights) =
            cache.get_block_light_and_neighbors(level, pos, self.min_y, self.max_y);
        if center_light != Some(light_level) {
            return false;
        }
        for (i, dir) in BlockDirection::all().iter().enumerate() {
            let Some(neighbor_light) = neighbor_lights[i] else {
                continue;
            };
            if neighbor_light + 1 >= light_level {
                continue;
            }
            let neighbor_pos = pos.offset(dir.to_offset());
            let Some(neighbor_state) = cache.get_block_state(level, &neighbor_pos) else {
                continue;
            };
            let opacity = neighbor_state.opacity.max(1);
            let new_light = light_level.saturating_sub(opacity);
            if new_light > neighbor_light
                && cache.set_block_light(level, &neighbor_pos, new_light)
                && new_light > 1
            {
                inc.push_back((neighbor_pos, new_light));
            }
        }
        true
    }

    fn propagate_block_light_decrease_cached(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        pos: &BlockPos,
        removed_light_level: u8,
        dec: &mut VecDeque<(BlockPos, u8)>,
        inc: &mut VecDeque<(BlockPos, u8)>,
    ) {
        if removed_light_level == 0 {
            return;
        }
        let (center_light, neighbor_lights) =
            cache.get_block_light_and_neighbors(level, pos, self.min_y, self.max_y);
        if center_light.unwrap_or(0) != 0 {
            return;
        }
        for (i, dir) in BlockDirection::all().iter().enumerate() {
            let Some(neighbor_light) = neighbor_lights[i] else {
                continue;
            };
            if neighbor_light == 0 {
                continue;
            }
            let neighbor_pos = pos.offset(dir.to_offset());
            let Some(neighbor_state) = cache.get_block_state(level, &neighbor_pos) else {
                continue;
            };
            let opacity = neighbor_state.opacity.max(1);
            let expected = removed_light_level.saturating_sub(opacity);
            if neighbor_light <= expected {
                let neighbor_luminance = neighbor_state.luminance;
                if neighbor_luminance == 0 {
                    cache.set_block_light(level, &neighbor_pos, 0);
                    dec.push_back((neighbor_pos, neighbor_light));
                } else {
                    cache.set_block_light(level, &neighbor_pos, neighbor_luminance);
                    inc.push_back((neighbor_pos, neighbor_luminance));
                }
            } else {
                inc.push_back((neighbor_pos, neighbor_light));
            }
        }
    }

    fn check_block_light_cached(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        pos: BlockPos,
        dec: &mut VecDeque<(BlockPos, u8)>,
        inc: &mut VecDeque<(BlockPos, u8)>,
    ) {
        match level.lighting_config {
            LightingEngineConfig::Full => {
                cache.set_block_light(level, &pos, 15);
                return;
            }
            LightingEngineConfig::Dark => {
                cache.set_block_light(level, &pos, 0);
                return;
            }
            LightingEngineConfig::Default => {}
        }

        let (Some(current_light), neighbor_lights) =
            cache.get_block_light_and_neighbors(level, &pos, self.min_y, self.max_y)
        else {
            return;
        };
        let Some(block_state) = cache.get_block_state(level, &pos) else {
            return;
        };
        let expected_light = block_state.luminance;

        if expected_light < current_light {
            cache.set_block_light(level, &pos, expected_light);
            dec.push_back((pos, current_light));
        } else if expected_light > current_light {
            cache.set_block_light(level, &pos, expected_light);
            inc.push_back((pos, expected_light));
        }

        if expected_light >= current_light {
            for (i, dir) in BlockDirection::all().iter().enumerate() {
                if let Some(neighbor_light) = neighbor_lights[i]
                    && neighbor_light > expected_light + 1
                {
                    inc.push_back((pos.offset(dir.to_offset()), neighbor_light));
                }
            }
        }
    }

    fn run_sky_light_bfs(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        dec: &mut VecDeque<(BlockPos, u8)>,
        inc: &mut VecDeque<(BlockPos, u8)>,
    ) -> i32 {
        let mut updates = 0;
        let mut inc_seen: FxHashSet<BlockPos> = FxHashSet::default();
        loop {
            let mut round = 0;
            inc_seen.clear();
            while let Some((pos, removed_light)) = dec.pop_front() {
                self.propagate_sky_light_decrease_cached(
                    cache,
                    level,
                    &pos,
                    removed_light,
                    dec,
                    inc,
                    &mut inc_seen,
                );
                round += 1;
            }
            while let Some((pos, light_level)) = inc.pop_front() {
                if cache.get_sky_light(level, &pos) != Some(light_level) {
                    continue;
                }
                self.propagate_sky_light_increase_cached(cache, level, &pos, light_level, inc);
                round += 1;
            }
            updates += round;
            if round == 0 {
                break;
            }
        }
        updates
    }

    /// Fast vertical column descent for direct sunlight (`light == 15`), touching
    /// `block_sections` and `light_engine` once per column instead of once per Y level.
    /// Returns the lowest `y` darkened (strictly below `pos.0.y`), if any.
    #[expect(clippy::too_many_lines)]
    fn descend_sky_decrease_column(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        pos: &BlockPos,
    ) -> Option<i32> {
        let start_y = pos.0.y - 1;
        if start_y < self.min_y {
            return None;
        }
        let (chunk_pos, rel) = pos.chunk_and_chunk_relative_position();
        let chunk = cache.get(level, chunk_pos)?;
        let min_y = chunk.section.min_y.max(self.min_y);
        let rx = rel.x as usize;
        let rz = rel.z as usize;

        // Fast exit before scanning block sections: if the cell directly below
        // is not direct sunlight (15), the column cannot descend.
        if start_y >= chunk.section.min_y {
            let y_off = (start_y - chunk.section.min_y) as usize;
            let sec_idx = y_off / BlockPalette::SIZE;
            let ly = y_off % BlockPalette::SIZE;
            let light = chunk
                .light_engine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if light
                .sky_light
                .get(sec_idx)
                .is_none_or(|sec| sec.get(rx, ly, rz) != 15)
            {
                return None;
            }
        } else {
            return None;
        }

        // Pass 1: find transparent non-occluding vertical run under ONE block_sections read lock.
        let mut transparent_bottom = start_y + 1;
        {
            let sections = chunk
                .section
                .block_sections
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut y = start_y;
            while y >= min_y {
                let y_off = (y - chunk.section.min_y) as usize;
                let sec_idx = y_off / BlockPalette::SIZE;
                let Some(section) = sections.get(sec_idx) else {
                    break;
                };
                match section {
                    BlockPalette::Homogeneous(state_id) => {
                        let s = state_id.to_state();
                        if s.opacity != 0 || s.can_occlude() {
                            break;
                        }
                        let sec_bottom = (chunk.section.min_y
                            + (sec_idx * BlockPalette::SIZE) as i32)
                            .max(min_y);
                        transparent_bottom = sec_bottom;
                        y = sec_bottom - 1;
                    }
                    BlockPalette::Heterogeneous(_) => {
                        let start_ly = y_off % BlockPalette::SIZE;
                        let mut hit_opaque = false;
                        for ly in (0..=start_ly).rev() {
                            let cur_y =
                                chunk.section.min_y + (sec_idx * BlockPalette::SIZE + ly) as i32;
                            if cur_y < min_y {
                                break;
                            }
                            let s = section.get(rx, ly, rz).to_state();
                            if s.opacity != 0 || s.can_occlude() {
                                hit_opaque = true;
                                break;
                            }
                            transparent_bottom = cur_y;
                        }
                        if hit_opaque {
                            break;
                        }
                        y = chunk.section.min_y + (sec_idx * BlockPalette::SIZE) as i32 - 1;
                    }
                }
            }
        }

        if transparent_bottom > start_y {
            return None;
        }

        // Pass 2: darken contiguous sky_light == 15 cells under ONE light_engine lock.
        let mut darkened_bottom = start_y + 1;
        {
            let mut light = chunk
                .light_engine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut last_recorded_sec = usize::MAX;
            for y in (transparent_bottom..=start_y).rev() {
                let y_off = (y - chunk.section.min_y) as usize;
                let sec_idx = y_off / BlockPalette::SIZE;
                let ly = y_off % BlockPalette::SIZE;
                let Some(sec) = light.sky_light.get_mut(sec_idx) else {
                    break;
                };
                let cur = sec.get(rx, ly, rz);
                if cur != 15 {
                    break;
                }
                sec.set(rx, ly, rz, 0);
                light
                    .pending_updates
                    .record_border_faces(LightUpdateSections::border_face_mask(rx, rz));
                if sec_idx != last_recorded_sec {
                    last_recorded_sec = sec_idx;
                    if light.pending_updates.record(sec_idx, true) {
                        self.changed_chunks.push(chunk_pos);
                    }
                }
                darkened_bottom = y;
            }
        }

        (darkened_bottom <= start_y).then(|| {
            chunk
                .revision
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            if !chunk.is_dirty() {
                chunk.mark_dirty(true);
            }
            darkened_bottom
        })
    }

    /// Fast vertical column descent for direct sunlight increase (`light == 15`).
    #[expect(clippy::too_many_lines)]
    fn descend_sky_increase_column(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        pos: &BlockPos,
    ) -> Option<i32> {
        let start_y = pos.0.y - 1;
        if start_y < self.min_y {
            return None;
        }
        let (chunk_pos, rel) = pos.chunk_and_chunk_relative_position();
        let chunk = cache.get(level, chunk_pos)?;
        let min_y = chunk.section.min_y.max(self.min_y);
        let rx = rel.x as usize;
        let rz = rel.z as usize;

        // Fast exit before scanning block sections: horizontal sunlight neighbors
        // pushed to `inc` already have sky_light == 15 directly beneath them.
        if start_y >= chunk.section.min_y {
            let y_off = (start_y - chunk.section.min_y) as usize;
            let sec_idx = y_off / BlockPalette::SIZE;
            let ly = y_off % BlockPalette::SIZE;
            let light = chunk
                .light_engine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if light
                .sky_light
                .get(sec_idx)
                .is_none_or(|sec| sec.get(rx, ly, rz) >= 15)
            {
                return None;
            }
        } else {
            return None;
        }

        let mut transparent_bottom = start_y + 1;
        {
            let sections = chunk
                .section
                .block_sections
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut y = start_y;
            while y >= min_y {
                let y_off = (y - chunk.section.min_y) as usize;
                let sec_idx = y_off / BlockPalette::SIZE;
                let Some(section) = sections.get(sec_idx) else {
                    break;
                };
                match section {
                    BlockPalette::Homogeneous(state_id) => {
                        let s = state_id.to_state();
                        if s.opacity != 0 || s.can_occlude() {
                            break;
                        }
                        let sec_bottom = (chunk.section.min_y
                            + (sec_idx * BlockPalette::SIZE) as i32)
                            .max(min_y);
                        transparent_bottom = sec_bottom;
                        y = sec_bottom - 1;
                    }
                    BlockPalette::Heterogeneous(_) => {
                        let start_ly = y_off % BlockPalette::SIZE;
                        let mut hit_opaque = false;
                        for ly in (0..=start_ly).rev() {
                            let cur_y =
                                chunk.section.min_y + (sec_idx * BlockPalette::SIZE + ly) as i32;
                            if cur_y < min_y {
                                break;
                            }
                            let s = section.get(rx, ly, rz).to_state();
                            if s.opacity != 0 || s.can_occlude() {
                                hit_opaque = true;
                                break;
                            }
                            transparent_bottom = cur_y;
                        }
                        if hit_opaque {
                            break;
                        }
                        y = chunk.section.min_y + (sec_idx * BlockPalette::SIZE) as i32 - 1;
                    }
                }
            }
        }

        if transparent_bottom > start_y {
            return None;
        }

        let mut lit_bottom = start_y + 1;
        {
            let mut light = chunk
                .light_engine
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut last_recorded_sec = usize::MAX;
            for y in (transparent_bottom..=start_y).rev() {
                let y_off = (y - chunk.section.min_y) as usize;
                let sec_idx = y_off / BlockPalette::SIZE;
                let ly = y_off % BlockPalette::SIZE;
                let Some(sec) = light.sky_light.get_mut(sec_idx) else {
                    break;
                };
                if sec.get(rx, ly, rz) >= 15 {
                    break;
                }
                sec.set(rx, ly, rz, 15);
                light
                    .pending_updates
                    .record_border_faces(LightUpdateSections::border_face_mask(rx, rz));
                if sec_idx != last_recorded_sec {
                    last_recorded_sec = sec_idx;
                    if light.pending_updates.record(sec_idx, true) {
                        self.changed_chunks.push(chunk_pos);
                    }
                }
                lit_bottom = y;
            }
        }

        (lit_bottom <= start_y).then(|| {
            chunk
                .revision
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            if !chunk.is_dirty() {
                chunk.mark_dirty(true);
            }
            lit_bottom
        })
    }

    #[expect(clippy::too_many_arguments, clippy::too_many_lines)]
    fn propagate_sky_light_increase_horizontal_column(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        nx: i32,
        nz: i32,
        y_low: i32,
        y_high_excl: i32,
        inc: &mut VecDeque<(BlockPos, u8)>,
    ) {
        let nchunk_pos = Vector2::new(nx >> 4, nz >> 4);
        let Some(chunk) = cache.get(level, nchunk_pos) else {
            return;
        };
        let chunk_min_y = chunk.section.min_y;
        let mut cur_high = y_high_excl.min(self.max_y);
        let clamped_low = y_low.max(self.min_y).max(chunk_min_y);
        if cur_high <= clamped_low {
            return;
        }
        let rx = (nx & 15) as usize;
        let rz = (nz & 15) as usize;
        let mut lights = [0u8; 512];
        let mut to_set = [(0u16, 0u8); 512];

        while cur_high > clamped_low {
            let strip_low = (cur_high - 512).max(clamped_low);
            let len = (cur_high - strip_low) as usize;

            let mut any_below_14 = false;
            {
                let light = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for (i, slot) in lights[..len].iter_mut().enumerate() {
                    let y = cur_high - 1 - i as i32;
                    let y_off = (y - chunk_min_y) as usize;
                    let sec_idx = y_off / BlockPalette::SIZE;
                    let ly = y_off % BlockPalette::SIZE;
                    let v = light
                        .sky_light
                        .get(sec_idx)
                        .map_or(15, |sec| sec.get(rx, ly, rz));
                    *slot = v;
                    if v < 14 {
                        any_below_14 = true;
                    }
                }
            }

            if any_below_14 {
                let mut to_set_len = 0usize;
                {
                    let sections = chunk
                        .section
                        .block_sections
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for (i, &cur_light) in lights[..len].iter().enumerate() {
                        if cur_light >= 14 {
                            continue;
                        }
                        let y = cur_high - 1 - i as i32;
                        let y_off = (y - chunk_min_y) as usize;
                        let sec_idx = y_off / BlockPalette::SIZE;
                        let ly = y_off % BlockPalette::SIZE;
                        let Some(section) = sections.get(sec_idx) else {
                            continue;
                        };
                        let state = section.get(rx, ly, rz).to_state();
                        let opacity = if state.can_occlude() {
                            state.opacity.max(1)
                        } else {
                            state.opacity
                        };
                        let new_light = 14u8.saturating_sub(opacity);
                        if new_light > cur_light {
                            to_set[to_set_len] = (i as u16, new_light);
                            to_set_len += 1;
                        }
                    }
                }

                if to_set_len > 0 {
                    {
                        let mut light = chunk
                            .light_engine
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let mut last_recorded_sec = usize::MAX;
                        for &(idx, new_light) in &to_set[..to_set_len] {
                            let y = cur_high - 1 - i32::from(idx);
                            let y_off = (y - chunk_min_y) as usize;
                            let sec_idx = y_off / BlockPalette::SIZE;
                            let ly = y_off % BlockPalette::SIZE;
                            if let Some(sec) = light.sky_light.get_mut(sec_idx) {
                                sec.set(rx, ly, rz, new_light);
                                light.pending_updates.record_border_faces(
                                    LightUpdateSections::border_face_mask(rx, rz),
                                );
                                if sec_idx != last_recorded_sec {
                                    last_recorded_sec = sec_idx;
                                    if light.pending_updates.record(sec_idx, true) {
                                        self.changed_chunks.push(nchunk_pos);
                                    }
                                }
                            }
                            if new_light > 0 {
                                inc.push_back((BlockPos::new(nx, y, nz), new_light));
                            }
                        }
                    }
                    chunk
                        .revision
                        .fetch_add(1, std::sync::atomic::Ordering::Release);
                    if !chunk.is_dirty() {
                        chunk.mark_dirty(true);
                    }
                }
            }

            cur_high = strip_low;
        }
    }

    #[expect(clippy::too_many_arguments, clippy::too_many_lines)]
    fn propagate_sky_light_decrease_horizontal_column(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        nx: i32,
        nz: i32,
        y_low: i32,
        y_high_excl: i32,
        dec: &mut VecDeque<(BlockPos, u8)>,
        inc: &mut VecDeque<(BlockPos, u8)>,
        inc_seen: &mut FxHashSet<BlockPos>,
    ) {
        let nchunk_pos = Vector2::new(nx >> 4, nz >> 4);
        let Some(chunk) = cache.get(level, nchunk_pos) else {
            return;
        };
        let chunk_min_y = chunk.section.min_y;
        let mut cur_high = y_high_excl.min(self.max_y);
        let clamped_low = y_low.max(self.min_y).max(chunk_min_y);
        if cur_high <= clamped_low {
            return;
        }
        let rx = (nx & 15) as usize;
        let rz = (nz & 15) as usize;
        let mut lights = [0u8; 512];
        let mut to_zero = [(0u16, 0u8); 512];

        while cur_high > clamped_low {
            let strip_low = (cur_high - 512).max(clamped_low);
            let len = (cur_high - strip_low) as usize;

            let mut any_nonzero = false;
            {
                let light = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for (i, slot) in lights[..len].iter_mut().enumerate() {
                    let y = cur_high - 1 - i as i32;
                    let y_off = (y - chunk_min_y) as usize;
                    let sec_idx = y_off / BlockPalette::SIZE;
                    let ly = y_off % BlockPalette::SIZE;
                    let v = light
                        .sky_light
                        .get(sec_idx)
                        .map_or(0, |sec| sec.get(rx, ly, rz));
                    *slot = v;
                    if v > 0 {
                        any_nonzero = true;
                    }
                }
            }

            if any_nonzero {
                let mut to_zero_len = 0usize;
                {
                    let sections = chunk
                        .section
                        .block_sections
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for (i, &neighbor_light) in lights[..len].iter().enumerate() {
                        if neighbor_light == 0 {
                            continue;
                        }
                        let y = cur_high - 1 - i as i32;
                        let y_off = (y - chunk_min_y) as usize;
                        let sec_idx = y_off / BlockPalette::SIZE;
                        let ly = y_off % BlockPalette::SIZE;
                        let Some(section) = sections.get(sec_idx) else {
                            continue;
                        };
                        let state = section.get(rx, ly, rz).to_state();
                        let opacity = if state.can_occlude() {
                            state.opacity.max(1)
                        } else {
                            state.opacity
                        };
                        let expected = 14u8.saturating_sub(opacity);
                        if neighbor_light <= expected {
                            to_zero[to_zero_len] = (i as u16, neighbor_light);
                            to_zero_len += 1;
                        } else {
                            let npos = BlockPos::new(nx, y, nz);
                            if inc_seen.insert(npos) {
                                inc.push_back((npos, neighbor_light));
                            }
                        }
                    }
                }

                if to_zero_len > 0 {
                    {
                        let mut light = chunk
                            .light_engine
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let mut last_recorded_sec = usize::MAX;
                        for &(idx, old_light) in &to_zero[..to_zero_len] {
                            let y = cur_high - 1 - i32::from(idx);
                            let y_off = (y - chunk_min_y) as usize;
                            let sec_idx = y_off / BlockPalette::SIZE;
                            let ly = y_off % BlockPalette::SIZE;
                            if let Some(sec) = light.sky_light.get_mut(sec_idx) {
                                sec.set(rx, ly, rz, 0);
                                light.pending_updates.record_border_faces(
                                    LightUpdateSections::border_face_mask(rx, rz),
                                );
                                if sec_idx != last_recorded_sec {
                                    last_recorded_sec = sec_idx;
                                    if light.pending_updates.record(sec_idx, true) {
                                        self.changed_chunks.push(nchunk_pos);
                                    }
                                }
                            }
                            dec.push_back((BlockPos::new(nx, y, nz), old_light));
                        }
                    }
                    chunk
                        .revision
                        .fetch_add(1, std::sync::atomic::Ordering::Release);
                    if !chunk.is_dirty() {
                        chunk.mark_dirty(true);
                    }
                }
            }

            cur_high = strip_low;
        }
    }

    fn propagate_sky_light_increase_cached(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        pos: &BlockPos,
        light_level: u8,
        inc: &mut VecDeque<(BlockPos, u8)>,
    ) {
        let mut skip_down = false;
        if light_level == 15
            && let Some(lit_bottom) = self.descend_sky_increase_column(cache, level, pos)
        {
            skip_down = true;
            if pos.0.y - lit_bottom >= 8 {
                for dir in BlockDirection::horizontal() {
                    let off = dir.to_block_direction().to_offset();
                    self.propagate_sky_light_increase_horizontal_column(
                        cache,
                        level,
                        pos.0.x + off.x,
                        pos.0.z + off.z,
                        lit_bottom,
                        pos.0.y,
                        inc,
                    );
                }
            } else {
                for y in (lit_bottom..pos.0.y).rev() {
                    let col_pos = BlockPos::new(pos.0.x, y, pos.0.z);
                    for dir in BlockDirection::horizontal() {
                        self.propagate_sky_light_increase_dir(
                            cache,
                            level,
                            &col_pos,
                            15,
                            dir.to_block_direction(),
                            inc,
                        );
                    }
                }
            }
            let bottom_pos = BlockPos::new(pos.0.x, lit_bottom, pos.0.z);
            self.propagate_sky_light_increase_dir(
                cache,
                level,
                &bottom_pos,
                15,
                BlockDirection::Down,
                inc,
            );
        }

        for dir in BlockDirection::all() {
            if skip_down && dir == BlockDirection::Down {
                continue;
            }
            self.propagate_sky_light_increase_dir(cache, level, pos, light_level, dir, inc);
        }
    }

    #[inline]
    fn propagate_sky_light_increase_dir(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        pos: &BlockPos,
        light_level: u8,
        dir: BlockDirection,
        inc: &mut VecDeque<(BlockPos, u8)>,
    ) {
        let neighbor_pos = pos.offset(dir.to_offset());
        if neighbor_pos.0.y < self.min_y || neighbor_pos.0.y >= self.max_y {
            return;
        }
        // Skip unloaded chunks (also populated into cache if loaded).
        let Some(neighbor_light) = cache.get_sky_light(level, &neighbor_pos) else {
            return;
        };
        let Some(neighbor_state) = cache.get_block_state(level, &neighbor_pos) else {
            return;
        };
        let opacity = if neighbor_state.can_occlude() {
            neighbor_state.opacity.max(1)
        } else {
            neighbor_state.opacity
        };
        let new_light = if light_level == 15
            && dir == BlockDirection::Down
            && opacity == 0
            && !neighbor_state.can_occlude()
        {
            15
        } else {
            light_level.saturating_sub(1).saturating_sub(opacity)
        };
        if new_light > neighbor_light {
            cache.set_sky_light(level, &neighbor_pos, new_light);
            if new_light > 0 {
                inc.push_back((neighbor_pos, new_light));
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn propagate_sky_light_decrease_cached(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        pos: &BlockPos,
        removed_light: u8,
        dec: &mut VecDeque<(BlockPos, u8)>,
        inc: &mut VecDeque<(BlockPos, u8)>,
        inc_seen: &mut FxHashSet<BlockPos>,
    ) {
        let mut skip_down = false;
        if removed_light == 15
            && let Some(dark_bottom) = self.descend_sky_decrease_column(cache, level, pos)
        {
            skip_down = true;
            if pos.0.y - dark_bottom >= 8 {
                for dir in BlockDirection::horizontal() {
                    let off = dir.to_block_direction().to_offset();
                    self.propagate_sky_light_decrease_horizontal_column(
                        cache,
                        level,
                        pos.0.x + off.x,
                        pos.0.z + off.z,
                        dark_bottom,
                        pos.0.y,
                        dec,
                        inc,
                        inc_seen,
                    );
                }
            } else {
                for y in (dark_bottom..pos.0.y).rev() {
                    let col_pos = BlockPos::new(pos.0.x, y, pos.0.z);
                    for dir in BlockDirection::horizontal() {
                        self.propagate_sky_light_decrease_dir(
                            cache,
                            level,
                            &col_pos,
                            15,
                            dir.to_block_direction(),
                            dec,
                            inc,
                            inc_seen,
                        );
                    }
                }
            }
            let bottom_pos = BlockPos::new(pos.0.x, dark_bottom, pos.0.z);
            self.propagate_sky_light_decrease_dir(
                cache,
                level,
                &bottom_pos,
                15,
                BlockDirection::Down,
                dec,
                inc,
                inc_seen,
            );
        }

        for dir in BlockDirection::all() {
            if skip_down && dir == BlockDirection::Down {
                continue;
            }
            self.propagate_sky_light_decrease_dir(
                cache,
                level,
                pos,
                removed_light,
                dir,
                dec,
                inc,
                inc_seen,
            );
        }
    }

    #[inline]
    #[expect(clippy::too_many_arguments)]
    fn propagate_sky_light_decrease_dir(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        pos: &BlockPos,
        removed_light: u8,
        dir: BlockDirection,
        dec: &mut VecDeque<(BlockPos, u8)>,
        inc: &mut VecDeque<(BlockPos, u8)>,
        inc_seen: &mut FxHashSet<BlockPos>,
    ) {
        let neighbor_pos = pos.offset(dir.to_offset());
        if neighbor_pos.0.y < self.min_y || neighbor_pos.0.y >= self.max_y {
            return;
        }
        let Some(neighbor_light) = cache.get_sky_light(level, &neighbor_pos) else {
            return;
        };
        if neighbor_light == 0 {
            return;
        }
        let Some(neighbor_state) = cache.get_block_state(level, &neighbor_pos) else {
            return;
        };
        let opacity = if neighbor_state.can_occlude() {
            neighbor_state.opacity.max(1)
        } else {
            neighbor_state.opacity
        };
        let expected = if removed_light == 15
            && dir == BlockDirection::Down
            && opacity == 0
            && !neighbor_state.can_occlude()
        {
            15
        } else {
            removed_light.saturating_sub(1).saturating_sub(opacity)
        };
        if neighbor_light <= expected {
            cache.set_sky_light(level, &neighbor_pos, 0);
            dec.push_back((neighbor_pos, neighbor_light));
        } else if inc_seen.insert(neighbor_pos) {
            inc.push_back((neighbor_pos, neighbor_light));
        }
    }

    fn check_sky_light_cached(
        &self,
        cache: &mut LightChunkCache<'_>,
        level: &Level,
        pos: BlockPos,
        dec: &mut VecDeque<(BlockPos, u8)>,
        inc: &mut VecDeque<(BlockPos, u8)>,
    ) {
        match level.lighting_config {
            LightingEngineConfig::Full => {
                cache.set_sky_light(level, &pos, 15);
                return;
            }
            LightingEngineConfig::Dark => {
                cache.set_sky_light(level, &pos, 0);
                return;
            }
            LightingEngineConfig::Default => {}
        }

        if !level.dimension.has_skylight {
            return;
        }

        let Some(current_light) = cache.get_sky_light(level, &pos) else {
            return;
        };
        let Some(block_state) = cache.get_block_state(level, &pos) else {
            return;
        };
        let opacity = if block_state.can_occlude() {
            block_state.opacity.max(1)
        } else {
            block_state.opacity
        };

        let expected_light = if opacity == 15 || block_state.is_solid_render() {
            0
        } else if self.has_open_sky_above_cached(cache, level, &pos) {
            15u8.saturating_sub(opacity)
        } else {
            let mut best_light = 0;
            for dir in BlockDirection::all() {
                let neighbor_pos = pos.offset(dir.to_offset());
                if neighbor_pos.0.y < self.min_y || neighbor_pos.0.y >= self.max_y {
                    continue;
                }
                let neighbor_light = cache.get_sky_light(level, &neighbor_pos).unwrap_or(0);
                let potential = if neighbor_light == 15
                    && dir == BlockDirection::Up
                    && opacity == 0
                    && !block_state.can_occlude()
                {
                    15
                } else {
                    neighbor_light.saturating_sub(1)
                };
                best_light = best_light.max(potential);
            }
            best_light.saturating_sub(opacity)
        };

        if expected_light < current_light {
            cache.set_sky_light(level, &pos, expected_light);
            dec.push_back((pos, current_light));
        } else if expected_light > current_light {
            cache.set_sky_light(level, &pos, expected_light);
            inc.push_back((pos, expected_light));
        }

        if expected_light >= current_light && expected_light > 0 {
            inc.push_back((pos, expected_light));
        }
    }

    pub fn perform_block_light_updates(&self, level: &Arc<Level>) -> i32 {
        let (_live_guard, _live_scope) = self.acquire_live_write();
        let mut dec = VecDeque::new();
        let mut inc = VecDeque::new();
        while let Some(item) = self.block_decrease.pop() {
            dec.push_back(item);
        }
        while let Some(item) = self.block_increase.pop() {
            inc.push_back(item);
        }
        let mut cache = LightChunkCache::new(&self.changed_chunks);
        self.run_block_light_bfs(&mut cache, level, &mut dec, &mut inc)
    }

    pub fn check_block_light_updates(&self, level: &Arc<Level>, pos: BlockPos) {
        let mut dec = VecDeque::new();
        let mut inc = VecDeque::new();
        let mut cache = LightChunkCache::new(&self.changed_chunks);
        self.check_block_light_cached(&mut cache, level, pos, &mut dec, &mut inc);
        for item in dec {
            self.block_decrease.push(item);
        }
        for item in inc {
            self.block_increase.push(item);
        }
    }

    pub fn check_neighbors_light_updates(
        &self,
        level: &Arc<Level>,
        pos: BlockPos,
        current_light: u8,
    ) {
        for dir in BlockDirection::all() {
            let neighbor_pos = pos.offset(dir.to_offset());
            if neighbor_pos.0.y < self.min_y || neighbor_pos.0.y >= self.max_y {
                continue;
            }
            if let Some(neighbor_light) = self.get_block_light_level(level, &neighbor_pos)
                && neighbor_light > current_light + 1
            {
                self.queue_block_light_increase(neighbor_pos, neighbor_light);
            }
        }
    }

    pub fn perform_sky_light_updates(&self, level: &Arc<Level>) -> i32 {
        let (_live_guard, _live_scope) = self.acquire_live_write();
        let mut dec = VecDeque::new();
        let mut inc = VecDeque::new();
        while let Some(item) = self.sky_decrease.pop() {
            dec.push_back(item);
        }
        while let Some(item) = self.sky_increase.pop() {
            inc.push_back(item);
        }
        let mut cache = LightChunkCache::new(&self.changed_chunks);
        self.run_sky_light_bfs(&mut cache, level, &mut dec, &mut inc)
    }

    pub fn check_sky_light_updates(&self, level: &Arc<Level>, pos: BlockPos) {
        let mut dec = VecDeque::new();
        let mut inc = VecDeque::new();
        let mut cache = LightChunkCache::new(&self.changed_chunks);
        self.check_sky_light_cached(&mut cache, level, pos, &mut dec, &mut inc);
        for item in dec {
            self.sky_decrease.push(item);
        }
        for item in inc {
            self.sky_increase.push(item);
        }
    }

    pub fn check_neighbors_sky_light_updates(&self, pos: BlockPos, current_light: u8) {
        if current_light > 0 {
            self.queue_sky_light_increase(pos, current_light);
        }
    }

    pub fn get_block_light_level_sync(&self, level: &Level, position: &BlockPos) -> Option<u8> {
        let (chunk_pos, relative) = position.chunk_and_chunk_relative_position();

        level.read_chunk_sync(&chunk_pos, |chunk| {
            let section_idx = (relative.y - chunk.section.min_y) as usize / 16;
            let light_engine = chunk.light_engine.lock().ok()?;

            light_engine
                .block_light
                .get(section_idx)?
                .get(
                    relative.x as usize,
                    (relative.y - chunk.section.min_y) as usize % 16,
                    relative.z as usize,
                )
                .into()
        })?
    }

    pub fn get_sky_light_level_sync(&self, level: &Level, position: &BlockPos) -> u8 {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        level
            .read_chunk_sync(&chunk_coordinate, |chunk| {
                let section_index =
                    (relative.y - chunk.section.min_y) as usize / BlockPalette::SIZE;

                let light_engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if section_index >= light_engine.sky_light.len() {
                    return 15;
                }

                light_engine.sky_light[section_index].get(
                    relative.x as usize,
                    (relative.y - chunk.section.min_y) as usize % BlockPalette::SIZE,
                    relative.z as usize,
                )
            })
            .unwrap_or(0)
    }

    pub fn get_sky_and_block_light_level_sync(
        &self,
        level: &Level,
        position: &BlockPos,
    ) -> (u8, Option<u8>) {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        level
            .read_chunk_sync(&chunk_coordinate, |chunk| {
                let section_index =
                    (relative.y - chunk.section.min_y) as usize / BlockPalette::SIZE;
                let rel_y = (relative.y - chunk.section.min_y) as usize % BlockPalette::SIZE;
                let rx = relative.x as usize;
                let rz = relative.z as usize;

                let light_engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let sky = if section_index >= light_engine.sky_light.len() {
                    15
                } else {
                    light_engine.sky_light[section_index].get(rx, rel_y, rz)
                };
                let block = light_engine
                    .block_light
                    .get(section_index)
                    .map(|section| section.get(rx, rel_y, rz));
                (sky, block)
            })
            .unwrap_or((0, None))
    }

    pub fn flush_block_if_pending(&self, level: &Arc<Level>) {
        if self.has_pending_block.load(Ordering::Acquire) {
            self.flush_updates_inner(level, false, true, false);
        }
    }

    pub fn flush_sky_if_pending(&self, level: &Arc<Level>) {
        if self.has_pending_sky.load(Ordering::Acquire) {
            self.flush_updates_inner(level, false, false, true);
        }
    }

    pub fn flush_all_light_if_pending(&self, level: &Arc<Level>) {
        let block = self.has_pending_block.load(Ordering::Acquire);
        let sky = self.has_pending_sky.load(Ordering::Acquire);
        if block || sky {
            self.flush_updates_inner(level, false, block, sky);
        }
    }

    pub fn get_sky_and_block_light_level(
        &self,
        level: &Arc<Level>,
        position: &BlockPos,
    ) -> (u8, Option<u8>) {
        self.flush_all_light_if_pending(level);
        self.get_sky_and_block_light_level_sync(level, position)
    }

    pub fn get_block_light_level(&self, level: &Arc<Level>, position: &BlockPos) -> Option<u8> {
        self.flush_block_if_pending(level);
        self.get_block_light_level_sync(level, position)
    }

    pub fn set_block_light_level(
        &self,
        level: &Arc<Level>,
        position: &BlockPos,
        light_level: u8,
    ) -> Result<(), String> {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        level.read_chunk_sync(&chunk_coordinate, |chunk| {
            let section_index = (relative.y - chunk.section.min_y) as usize / BlockPalette::SIZE;
            {
                let mut light_engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if section_index >= light_engine.block_light.len() {
                    return Err("Invalid section index".to_string());
                }
                let relative_y = (relative.y - chunk.section.min_y) as usize % BlockPalette::SIZE;
                if light_engine.block_light[section_index].get(
                    relative.x as usize,
                    relative_y,
                    relative.z as usize,
                ) == light_level
                {
                    return Ok(());
                }
                light_engine.block_light[section_index].set(
                    relative.x as usize,
                    relative_y,
                    relative.z as usize,
                    light_level,
                );
                light_engine
                    .pending_updates
                    .record_border_faces(LightUpdateSections::BORDER_ALL);
                if light_engine.pending_updates.record(section_index, false) {
                    self.changed_chunks.push(chunk_coordinate);
                }
            };
            chunk
                .revision
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            if !chunk.is_dirty() {
                chunk.mark_dirty(true);
            }
            Ok(())
        });
        Ok(())
    }

    pub fn get_sky_light_level(&self, level: &Arc<Level>, position: &BlockPos) -> u8 {
        if self.has_pending_sky.load(Ordering::Acquire) {
            self.flush_updates_inner(level, false, false, true);
        }
        self.get_sky_light_level_sync(level, position)
    }

    pub fn set_sky_light_level(
        &self,
        level: &Arc<Level>,
        position: &BlockPos,
        light_level: u8,
    ) -> Result<(), String> {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        level.read_chunk_sync(&chunk_coordinate, |chunk| {
            let section_index = (relative.y - chunk.section.min_y) as usize / BlockPalette::SIZE;
            {
                let mut light_engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if section_index >= light_engine.sky_light.len() {
                    return Err("Invalid section index".to_string());
                }
                let relative_y = (relative.y - chunk.section.min_y) as usize % BlockPalette::SIZE;
                if light_engine.sky_light[section_index].get(
                    relative.x as usize,
                    relative_y,
                    relative.z as usize,
                ) == light_level
                {
                    return Ok(());
                }
                light_engine.sky_light[section_index].set(
                    relative.x as usize,
                    relative_y,
                    relative.z as usize,
                    light_level,
                );
                light_engine
                    .pending_updates
                    .record_border_faces(LightUpdateSections::BORDER_ALL);
                if light_engine.pending_updates.record(section_index, true) {
                    self.changed_chunks.push(chunk_coordinate);
                }
            };
            chunk
                .revision
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            if !chunk.is_dirty() {
                chunk.mark_dirty(true);
            }
            Ok(())
        });
        Ok(())
    }
}
