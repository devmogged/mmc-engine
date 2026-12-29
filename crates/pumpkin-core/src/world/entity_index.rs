use std::cell::RefCell;
use std::sync::{
    Arc, Mutex, PoisonError, RwLock, Weak,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

use arc_swap::ArcSwapOption;
use pumpkin_data::entity::EntityType;
use pumpkin_util::math::boundingbox::BoundingBox;
use rustc_hash::{FxHashMap, FxHashSet};
use uuid::Uuid;

use crate::entity::EntityBase;
use crate::entity::mob::has_game_event_listener;
use crate::entity::player::Player;
use crossbeam::atomic::AtomicCell;

type Registry = Vec<Arc<dyn EntityBase>>;
type PlayerRegistry = Vec<Arc<Player>>;
type Cell = [i32; 3];
type ChunkCol = [i32; 2];

type RemovedBatch = (u64, u64, Vec<(i32, Uuid)>);

const CELL_SIZE: f64 = 4.0;
const CHUNK_COL_SIZE: f64 = 16.0;
// This limits index allocation, not entity size or query coverage.
const MAX_ENTITY_CELLS: u64 = 64;
const MAX_ENTITY_CHUNK_COLS: u64 = 16;
const FINE_CELL_QUERY_LIMIT: u64 = 32;
const STORE_COMPACT_MIN_SLOTS: usize = 256;
const MULTI_BUCKET_POS: u32 = u32::MAX;
const MAX_RETAINED_CANDIDATE_SLOTS: usize = 1024;
const MAX_RETAINED_VISIT_ENTITIES: usize = 256;

thread_local! {
    static CANDIDATE_SLOTS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    static ENTITY_VISIT_BUF: RefCell<Vec<Arc<dyn EntityBase>>> = const { RefCell::new(Vec::new()) };
}

struct EntityVisitScratchGuard {
    buf: Vec<Arc<dyn EntityBase>>,
}

impl EntityVisitScratchGuard {
    fn acquire() -> Self {
        let mut buf = ENTITY_VISIT_BUF.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
        buf.clear();
        Self { buf }
    }
}

impl Drop for EntityVisitScratchGuard {
    fn drop(&mut self) {
        self.buf.clear();
        if self.buf.capacity() == 0 {
            return;
        }
        if self.buf.capacity() > MAX_RETAINED_VISIT_ENTITIES {
            self.buf.shrink_to(MAX_RETAINED_VISIT_ENTITIES);
        }
        let buf = std::mem::take(&mut self.buf);
        let _ = ENTITY_VISIT_BUF.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut()
                && slot.capacity() < buf.capacity()
            {
                *slot = buf;
            }
        });
    }
}

#[inline]
fn swap_remove_slot(members: &mut Vec<usize>, slot: usize) {
    if let Some(pos) = members.iter().position(|member| *member == slot) {
        members.swap_remove(pos);
    }
}

#[inline]
fn swap_remove_slot_tracked(members: &mut Vec<usize>, slot: usize, single_pos: &mut [u32]) {
    if let Some(pos) = members.iter().position(|member| *member == slot) {
        members.swap_remove(pos);
        if let Some(&moved) = members.get(pos)
            && single_pos[moved] != MULTI_BUCKET_POS
        {
            single_pos[moved] = u32::try_from(pos).unwrap_or(MULTI_BUCKET_POS);
        }
    }
}

pub enum SchedulerDelta {
    Added(usize, Arc<dyn EntityBase>),
    Removed(usize),
}

#[derive(Clone, Copy)]
pub enum AppliedSlotDelta {
    Added(usize),
    Removed(usize),
}

pub enum SchedulerSync {
    Unchanged,
    Delta,
    FullReset,
}

const MAX_SCHEDULER_DELTAS: usize = 4096;

#[derive(Default)]
struct EntityStoreInner {
    /// Live entities in exact insertion order; removed entries are tombstoned as `None`.
    entries: Vec<Option<Arc<dyn EntityBase>>>,
    live_count: usize,
    by_id: FxHashMap<i32, usize>,
    by_uuid: FxHashMap<Uuid, usize>,
    scheduler_synced: bool,
    scheduler_reset: bool,
    scheduler_deltas: Vec<SchedulerDelta>,
}

impl EntityStoreInner {
    #[inline]
    fn mark_scheduler_reset(&mut self) {
        if self.scheduler_synced {
            self.scheduler_reset = true;
            self.scheduler_deltas.clear();
        }
    }

    fn push(&mut self, entity: Arc<dyn EntityBase>) {
        let slot = self.entries.len();
        let base = entity.get_entity();
        self.by_id.insert(base.entity_id, slot);
        self.by_uuid.entry(base.entity_uuid).or_insert(slot);
        if self.scheduler_synced && !self.scheduler_reset {
            if self.scheduler_deltas.len() >= MAX_SCHEDULER_DELTAS {
                self.mark_scheduler_reset();
            } else {
                self.scheduler_deltas
                    .push(SchedulerDelta::Added(slot, Arc::clone(&entity)));
            }
        }
        self.entries.push(Some(entity));
        self.live_count += 1;
    }

    fn remove_slot(&mut self, slot: usize) -> Option<(i32, Uuid)> {
        let entity = self.entries[slot].take()?;
        let base = entity.get_entity();
        let id = base.entity_id;
        let uuid = base.entity_uuid;
        if self.by_id.get(&id) == Some(&slot) {
            self.by_id.remove(&id);
        }
        if self.by_uuid.get(&uuid) == Some(&slot) {
            self.by_uuid.remove(&uuid);
        }
        self.live_count = self.live_count.saturating_sub(1);
        if self.scheduler_synced && !self.scheduler_reset {
            if self.scheduler_deltas.len() >= MAX_SCHEDULER_DELTAS {
                self.mark_scheduler_reset();
            } else {
                self.scheduler_deltas.push(SchedulerDelta::Removed(slot));
            }
        }
        Some((id, uuid))
    }

    fn compact(&mut self) {
        self.entries.retain(Option::is_some);
        self.by_id.clear();
        self.by_uuid.clear();
        for (slot, entry) in self.entries.iter().enumerate() {
            if let Some(entity) = entry {
                let base = entity.get_entity();
                self.by_id.insert(base.entity_id, slot);
                self.by_uuid.entry(base.entity_uuid).or_insert(slot);
            }
        }
        self.live_count = self.entries.len();
        self.mark_scheduler_reset();
    }

    fn maybe_compact(&mut self) {
        if self.live_count == 0 {
            self.entries.clear();
            self.by_id.clear();
            self.by_uuid.clear();
            self.mark_scheduler_reset();
        } else if self.entries.len() >= STORE_COMPACT_MIN_SLOTS
            && self.live_count * 2 <= self.entries.len()
        {
            self.compact();
        }
    }
}

/// Ordered, O(1)-amortised live non-player entity store.
///
/// Spawns and removals mutate the slot-indexed backing list in O(1) amortised time
/// without copying the entity list or bumping other entities' `Arc` refcounts.
/// Full-list readers (`load` / `load_full`) get a lazily refreshed `Arc<Vec<_>>`
/// snapshot that is dropped immediately on the next mutation (so unloaded entities
/// are never pinned), while `EntityIndex` synchronises via `generation` without
/// materialising a snapshot.
pub struct EntityStore {
    inner: Mutex<EntityStoreInner>,
    generation: AtomicU64,
    live_count: AtomicUsize,
    snapshot: ArcSwapOption<Registry>,
}

impl Default for EntityStore {
    fn default() -> Self {
        Self::new()
    }
}

impl EntityStore {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(EntityStoreInner::default()),
            generation: AtomicU64::new(0),
            live_count: AtomicUsize::new(0),
            snapshot: ArcSwapOption::new(Some(Arc::new(Vec::new()))),
        }
    }

    #[inline]
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.live_count.load(Ordering::Relaxed)
    }

    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns a contiguous snapshot of live entities in exact insertion order.
    #[must_use]
    pub fn load_full(&self) -> Arc<Registry> {
        if let Some(cached) = self.snapshot.load_full() {
            return cached;
        }
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = self.snapshot.load_full() {
            return cached;
        }
        let mut live = Vec::with_capacity(inner.live_count);
        for entity in inner.entries.iter().flatten() {
            live.push(Arc::clone(entity));
        }
        let arc = Arc::new(live);
        self.snapshot.store(Some(Arc::clone(&arc)));
        arc
    }

    /// Alias of [`Self::load_full`] matching the `ArcSwap` reader API.
    #[inline]
    #[must_use]
    pub fn load(&self) -> Arc<Registry> {
        self.load_full()
    }

    /// Synchronises a scheduler's slot mirror against this store in O(delta) time,
    /// avoiding a full `Arc<Vec<_>>` snapshot clone on every spawn or despawn.
    pub(crate) fn sync_scheduler_slots(
        &self,
        slots: &mut Vec<Option<Arc<dyn EntityBase>>>,
        last_gen: &mut u64,
        out_deltas: &mut Vec<AppliedSlotDelta>,
    ) -> SchedulerSync {
        out_deltas.clear();
        let current_gen = self.generation();
        if current_gen == *last_gen {
            return SchedulerSync::Unchanged;
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let gen_locked = self.generation();
        *last_gen = gen_locked;
        if !inner.scheduler_synced || inner.scheduler_reset {
            slots.clear();
            slots.extend(inner.entries.iter().cloned());
            inner.scheduler_deltas.clear();
            inner.scheduler_reset = false;
            inner.scheduler_synced = true;
            return SchedulerSync::FullReset;
        }
        let raw_deltas = std::mem::take(&mut inner.scheduler_deltas);
        drop(inner);
        out_deltas.reserve(raw_deltas.len());
        let mut displaced: Vec<Arc<dyn EntityBase>> = Vec::new();
        for delta in raw_deltas {
            match delta {
                SchedulerDelta::Added(slot, entity) => {
                    if slot >= slots.len() {
                        slots.resize(slot + 1, None);
                    }
                    if let Some(prev) = slots[slot].replace(entity) {
                        displaced.push(prev);
                    }
                    out_deltas.push(AppliedSlotDelta::Added(slot));
                }
                SchedulerDelta::Removed(slot) => {
                    if slot < slots.len()
                        && let Some(prev) = slots[slot].take()
                    {
                        displaced.push(prev);
                    }
                    out_deltas.push(AppliedSlotDelta::Removed(slot));
                }
            }
        }
        if displaced.len() >= 16
            && let Some(server) = displaced[0].get_entity().world.load().server.upgrade()
        {
            server.compute_pool.spawn(move || {
                drop(displaced);
                pumpkin_world::reclaim_os_heap_throttled();
            });
        }
        SchedulerSync::Delta
    }

    /// Replaces the entire entity list (primarily used by unit tests).
    pub fn store(&self, entities: Arc<Registry>) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.entries.clear();
        inner.by_id.clear();
        inner.by_uuid.clear();
        inner.live_count = 0;
        inner.mark_scheduler_reset();
        inner.entries.reserve(entities.len());
        for entity in entities.iter() {
            inner.push(Arc::clone(entity));
        }
        self.live_count.store(inner.live_count, Ordering::Relaxed);
        self.snapshot.store(Some(entities));
        let next = self.generation.load(Ordering::Relaxed).wrapping_add(1);
        self.generation.store(next, Ordering::Release);
    }

    #[inline]
    fn finish_mutation(&self, inner: &EntityStoreInner) -> (u64, u64) {
        self.live_count.store(inner.live_count, Ordering::Relaxed);
        // Drop any cached snapshot immediately so removed or unloaded entities are
        // never kept alive past their removal. Subsequent mutations before the next
        // `load()` see `None` and skip the swap.
        if self.snapshot.load().is_some() {
            self.snapshot.store(None);
        }
        let prev = self.generation.load(Ordering::Relaxed);
        let next = prev.wrapping_add(1);
        self.generation.store(next, Ordering::Release);
        (prev, next)
    }

    pub(crate) fn push(&self, entity: Arc<dyn EntityBase>) -> (u64, u64) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.push(entity);
        self.finish_mutation(&inner)
    }

    fn push_if_uuid_absent(
        &self,
        entity: Arc<dyn EntityBase>,
        commit: impl FnOnce() -> bool,
    ) -> Option<(u64, u64)> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let uuid = entity.get_entity().entity_uuid;
        let previous = inner.by_uuid.get(&uuid).copied();
        if previous.is_some_and(|slot| {
            inner.entries[slot]
                .as_ref()
                .is_some_and(|existing| !existing.get_entity().is_removed())
        }) || !commit()
        {
            return None;
        }
        if previous.is_some() {
            // An earlier entry may already be marked removed.
            inner.by_uuid.remove(&uuid);
        }
        inner.push(entity);
        Some(self.finish_mutation(&inner))
    }

    pub(crate) fn remove(&self, entity_id: i32, entity_uuid: Uuid) -> Option<(u64, u64)> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = inner
            .by_id
            .get(&entity_id)
            .copied()
            .or_else(|| inner.by_uuid.get(&entity_uuid).copied())?;
        inner.remove_slot(slot)?;
        inner.maybe_compact();
        Some(self.finish_mutation(&inner))
    }

    pub(crate) fn remove_many_by_id(&self, ids: &FxHashSet<i32>) -> Option<RemovedBatch> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut removed = Vec::with_capacity(ids.len());
        for &id in ids {
            if let Some(&slot) = inner.by_id.get(&id)
                && let Some(pair) = inner.remove_slot(slot)
            {
                removed.push(pair);
            }
        }
        if removed.is_empty() {
            return None;
        }
        inner.maybe_compact();
        let (prev, next) = self.finish_mutation(&inner);
        Some((prev, next, removed))
    }

    pub(crate) fn extend(
        &self,
        entities: impl IntoIterator<Item = Arc<dyn EntityBase>>,
    ) -> Option<(u64, u64)> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let before = inner.live_count;
        for entity in entities {
            inner.push(entity);
        }
        if inner.live_count == before {
            return None;
        }
        Some(self.finish_mutation(&inner))
    }

    pub(crate) fn retain_and_collect(
        &self,
        mut keep: impl FnMut(&Arc<dyn EntityBase>) -> bool,
    ) -> Vec<Arc<dyn EntityBase>> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut removed = Vec::new();
        for slot in 0..inner.entries.len() {
            let should_remove = inner.entries[slot]
                .as_ref()
                .is_some_and(|entity| !keep(entity));
            if should_remove && let Some(entity) = inner.entries[slot].take() {
                let base = entity.get_entity();
                if inner.by_id.get(&base.entity_id) == Some(&slot) {
                    inner.by_id.remove(&base.entity_id);
                }
                if inner.by_uuid.get(&base.entity_uuid) == Some(&slot) {
                    inner.by_uuid.remove(&base.entity_uuid);
                }
                inner.live_count = inner.live_count.saturating_sub(1);
                removed.push(entity);
            }
        }
        if !removed.is_empty() {
            inner.mark_scheduler_reset();
            inner.maybe_compact();
            self.finish_mutation(&inner);
        }
        removed
    }

    /// Moves entities in `rank` to the tail in ascending rank order, preserving the
    /// relative order of all other entities. Skips work if already ordered.
    pub(crate) fn order_spawns(&self, rank: &FxHashMap<i32, usize>) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut last_rank: Option<usize> = None;
        let mut already_ordered = true;
        for entity in inner.entries.iter().flatten() {
            let id = entity.get_entity().entity_id;
            match (last_rank, rank.get(&id).copied()) {
                (None, None) => {}
                (None, Some(r)) => last_rank = Some(r),
                (Some(_), None) => {
                    already_ordered = false;
                    break;
                }
                (Some(prev), Some(r)) => {
                    if r < prev {
                        already_ordered = false;
                        break;
                    }
                    last_rank = Some(r);
                }
            }
        }
        if already_ordered {
            return;
        }
        let mut kept = Vec::with_capacity(inner.live_count);
        let mut spawned = Vec::with_capacity(rank.len());
        for entity in inner.entries.drain(..).flatten() {
            if rank.contains_key(&entity.get_entity().entity_id) {
                spawned.push(entity);
            } else {
                kept.push(entity);
            }
        }
        spawned.sort_by_key(|entity| rank[&entity.get_entity().entity_id]);
        kept.append(&mut spawned);
        inner.by_id.clear();
        inner.by_uuid.clear();
        inner.live_count = 0;
        inner.mark_scheduler_reset();
        for entity in kept {
            inner.push(entity);
        }
        self.finish_mutation(&inner);
    }

    #[must_use]
    pub(crate) fn contains_live_uuid(&self, uuid: Uuid) -> bool {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.by_uuid.get(&uuid).is_some_and(|&slot| {
            inner.entries[slot]
                .as_ref()
                .is_some_and(|entity| !entity.get_entity().is_removed())
        })
    }

    pub(crate) fn for_each_live_with_generation(
        &self,
        mut f: impl FnMut(&Arc<dyn EntityBase>),
    ) -> u64 {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let generation = self.generation.load(Ordering::Relaxed);
        for entity in inner.entries.iter().flatten() {
            if !entity.get_entity().is_removed() {
                f(entity);
            }
        }
        generation
    }

    /// Visits every live entity in exact insertion order without materializing a snapshot `Vec`.
    ///
    /// Uses the cached snapshot lock-free when warm; otherwise iterates the store directly so
    /// full-world scans after spawns or despawns do not clone every live entity `Arc`.
    /// Callbacks must not mutate this `EntityStore`.
    pub fn for_each_live(&self, mut f: impl FnMut(&Arc<dyn EntityBase>)) {
        if let Some(cached) = self.snapshot.load_full() {
            for entity in cached.iter() {
                if !entity.get_entity().is_removed() {
                    f(entity);
                }
            }
            return;
        }
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        for entity in inner.entries.iter().flatten() {
            if !entity.get_entity().is_removed() {
                f(entity);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CellRange {
    min: Cell,
    max: Cell,
}

impl CellRange {
    fn of(area: &BoundingBox) -> Option<Self> {
        let min = [area.min.x, area.min.y, area.min.z];
        let max = [area.max.x, area.max.y, area.max.z];
        if min
            .iter()
            .zip(max)
            .any(|(min, max)| !min.is_finite() || !max.is_finite() || *min > max)
        {
            return None;
        }
        Some(Self {
            min: min.map(|n| (n / CELL_SIZE).floor() as i32),
            max: max.map(|n| (n / CELL_SIZE).floor() as i32),
        })
    }

    fn count(self) -> u64 {
        self.min
            .into_iter()
            .zip(self.max)
            .fold(1u64, |count, (min, max)| {
                count.saturating_mul((i64::from(max) - i64::from(min) + 1) as u64)
            })
    }

    fn cells(self) -> impl Iterator<Item = Cell> {
        (self.min[0]..=self.max[0]).flat_map(move |x| {
            (self.min[1]..=self.max[1])
                .flat_map(move |y| (self.min[2]..=self.max[2]).map(move |z| [x, y, z]))
        })
    }

    fn contains(self, cell: Cell) -> bool {
        (0..3).all(|axis| self.min[axis] <= cell[axis] && cell[axis] <= self.max[axis])
    }

    const fn single_cell(self) -> Option<Cell> {
        if self.min[0] == self.max[0] && self.min[1] == self.max[1] && self.min[2] == self.max[2] {
            Some(self.min)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ChunkColRange {
    min: ChunkCol,
    max: ChunkCol,
}

impl ChunkColRange {
    fn of(area: &BoundingBox) -> Option<Self> {
        if !area.min.x.is_finite()
            || !area.max.x.is_finite()
            || !area.min.z.is_finite()
            || !area.max.z.is_finite()
            || area.min.x > area.max.x
            || area.min.z > area.max.z
        {
            return None;
        }
        Some(Self {
            min: [
                (area.min.x / CHUNK_COL_SIZE).floor() as i32,
                (area.min.z / CHUNK_COL_SIZE).floor() as i32,
            ],
            max: [
                (area.max.x / CHUNK_COL_SIZE).floor() as i32,
                (area.max.z / CHUNK_COL_SIZE).floor() as i32,
            ],
        })
    }

    fn count(self) -> u64 {
        let dx = (i64::from(self.max[0]) - i64::from(self.min[0]) + 1) as u64;
        let dz = (i64::from(self.max[1]) - i64::from(self.min[1]) + 1) as u64;
        dx.saturating_mul(dz)
    }

    fn cols(self) -> impl Iterator<Item = ChunkCol> {
        (self.min[0]..=self.max[0])
            .flat_map(move |x| (self.min[1]..=self.max[1]).map(move |z| [x, z]))
    }

    const fn contains(self, col: ChunkCol) -> bool {
        self.min[0] <= col[0]
            && col[0] <= self.max[0]
            && self.min[1] <= col[1]
            && col[1] <= self.max[1]
    }

    const fn single_col(self) -> Option<ChunkCol> {
        if self.min[0] == self.max[0] && self.min[1] == self.max[1] {
            Some(self.min)
        } else {
            None
        }
    }
}

#[derive(Default)]
struct Index {
    generation: u64,
    entries: Vec<Option<Weak<dyn EntityBase>>>,
    live_count: usize,
    slots: FxHashMap<i32, usize>,
    uuids: FxHashMap<Uuid, usize>,
    ranges: Vec<Option<CellRange>>,
    chunk_ranges: Vec<Option<ChunkColRange>>,
    /// Position of `slot` within its `cells` bucket when it spans exactly one cell, else `MULTI_BUCKET_POS`.
    single_cell_pos: Vec<u32>,
    /// Position of `slot` within its `chunk_cols` bucket when it spans exactly one chunk column, else `MULTI_BUCKET_POS`.
    single_chunk_pos: Vec<u32>,
    /// Copy of each entity's bounds, so exact tests skip the entity itself.
    bounds: Vec<AtomicCell<BoundingBox>>,
    types: Vec<&'static EntityType>,
    /// Mobs with game event listeners, in slot order.
    listeners: Vec<usize>,
    /// Entities that may return `is_collidable(..) == true`, in slot order.
    collidables: Vec<usize>,
    // Parts can extend beyond the parent box. Keep them out of ticking and saving.
    parts: Vec<Weak<dyn EntityBase>>,
    cells: FxHashMap<Cell, Vec<usize>>,
    oversized: Vec<usize>,
    chunk_cols: FxHashMap<ChunkCol, Vec<usize>>,
    chunk_oversized: Vec<usize>,
}

impl Index {
    fn get(&self, slot: usize) -> Option<Arc<dyn EntityBase>> {
        self.entries[slot].as_ref().and_then(Weak::upgrade)
    }

    fn is_live(&self, slot: usize) -> bool {
        self.entries[slot]
            .as_ref()
            .is_some_and(|weak| weak.strong_count() > 0)
    }

    fn rebuild_from(&mut self, store: &EntityStore) {
        self.clear_all();
        self.parts.clear();
        self.generation = store.for_each_live_with_generation(|registered| {
            self.push_entity(registered);
        });
    }

    fn push_entity(&mut self, registered: &Arc<dyn EntityBase>) {
        let slot = self.entries.len();
        let entity = registered.get_entity();
        self.slots.insert(entity.entity_id, slot);
        // The first in list order wins, like a linear search.
        self.uuids.entry(entity.entity_uuid).or_insert(slot);
        self.types.push(entity.entity_type);
        if let Some(mob) = registered.get_mob() {
            if has_game_event_listener(mob) {
                self.listeners.push(slot);
            }
            mob.collect_sub_entities(&mut self.parts);
        }
        if super::World::entity_may_be_collidable(registered.as_ref()) {
            self.collidables.push(slot);
        }
        let bounds = entity.bounding_box.load();
        self.bounds.push(AtomicCell::new(bounds));
        let range = Self::entity_range(&bounds);
        self.ranges.push(range);
        let chunk_range = Self::entity_chunk_range(&bounds);
        self.chunk_ranges.push(chunk_range);
        self.single_cell_pos.push(MULTI_BUCKET_POS);
        self.single_chunk_pos.push(MULTI_BUCKET_POS);
        self.entries.push(Some(Arc::downgrade(registered)));
        self.live_count += 1;
        self.insert(slot, range);
        self.insert_chunk(slot, chunk_range);
    }

    fn remove_from_cells(&mut self, slot: usize, range: Option<CellRange>) {
        let tracked = std::mem::replace(&mut self.single_cell_pos[slot], MULTI_BUCKET_POS);
        let Some(range) = range else {
            swap_remove_slot(&mut self.oversized, slot);
            return;
        };
        if tracked != MULTI_BUCKET_POS
            && let Some(cell) = range.single_cell()
        {
            if let std::collections::hash_map::Entry::Occupied(mut entry) = self.cells.entry(cell) {
                let members = entry.get_mut();
                let pos = tracked as usize;
                debug_assert_eq!(members.get(pos).copied(), Some(slot));
                if members.get(pos).copied() == Some(slot) {
                    members.swap_remove(pos);
                    if let Some(&moved) = members.get(pos)
                        && self.single_cell_pos[moved] != MULTI_BUCKET_POS
                    {
                        self.single_cell_pos[moved] = tracked;
                    }
                } else {
                    swap_remove_slot_tracked(members, slot, &mut self.single_cell_pos);
                }
                if members.is_empty() {
                    entry.remove();
                }
            }
            return;
        }
        for cell in range.cells() {
            if let std::collections::hash_map::Entry::Occupied(mut entry) = self.cells.entry(cell) {
                swap_remove_slot_tracked(entry.get_mut(), slot, &mut self.single_cell_pos);
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }
    }

    fn remove_from_chunks(&mut self, slot: usize, chunk_range: Option<ChunkColRange>) {
        let tracked = std::mem::replace(&mut self.single_chunk_pos[slot], MULTI_BUCKET_POS);
        let Some(chunk_range) = chunk_range else {
            swap_remove_slot(&mut self.chunk_oversized, slot);
            return;
        };
        if tracked != MULTI_BUCKET_POS
            && let Some(col) = chunk_range.single_col()
        {
            if let std::collections::hash_map::Entry::Occupied(mut entry) =
                self.chunk_cols.entry(col)
            {
                let members = entry.get_mut();
                let pos = tracked as usize;
                debug_assert_eq!(members.get(pos).copied(), Some(slot));
                if members.get(pos).copied() == Some(slot) {
                    members.swap_remove(pos);
                    if let Some(&moved) = members.get(pos)
                        && self.single_chunk_pos[moved] != MULTI_BUCKET_POS
                    {
                        self.single_chunk_pos[moved] = tracked;
                    }
                } else {
                    swap_remove_slot_tracked(members, slot, &mut self.single_chunk_pos);
                }
                if members.is_empty() {
                    entry.remove();
                }
            }
            return;
        }
        for col in chunk_range.cols() {
            if let std::collections::hash_map::Entry::Occupied(mut entry) =
                self.chunk_cols.entry(col)
            {
                swap_remove_slot_tracked(entry.get_mut(), slot, &mut self.single_chunk_pos);
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }
    }

    fn remove_entity(&mut self, entity_id: i32, entity_uuid: Uuid) {
        // The parent can still have strong references after it leaves this world.
        if !self.parts.is_empty() {
            self.parts.retain(|part| {
                part.upgrade()
                    .is_some_and(|part| part.get_entity().part_of != Some(entity_id))
            });
        }
        let Some(slot) = self.slots.remove(&entity_id) else {
            return;
        };
        if self.uuids.get(&entity_uuid) == Some(&slot) {
            self.uuids.remove(&entity_uuid);
        }
        let range = self.ranges[slot].take();
        self.remove_from_cells(slot, range);
        let chunk_range = self.chunk_ranges[slot].take();
        self.remove_from_chunks(slot, chunk_range);
        if let Ok(pos) = self.listeners.binary_search(&slot) {
            self.listeners.remove(pos);
        }
        if let Ok(pos) = self.collidables.binary_search(&slot) {
            self.collidables.remove(pos);
        }
        if self.entries[slot].take().is_some() {
            self.live_count = self.live_count.saturating_sub(1);
        }
        if self.live_count == 0 {
            self.clear_all();
        } else if self.entries.len() >= 256 && self.live_count * 2 <= self.entries.len() {
            self.compact();
        }
    }

    fn clear_all(&mut self) {
        self.entries.clear();
        self.live_count = 0;
        self.slots.clear();
        self.uuids.clear();
        self.ranges.clear();
        self.chunk_ranges.clear();
        self.single_cell_pos.clear();
        self.single_chunk_pos.clear();
        self.cells.clear();
        self.oversized.clear();
        self.chunk_cols.clear();
        self.chunk_oversized.clear();
        self.types.clear();
        self.bounds.clear();
        self.listeners.clear();
        self.collidables.clear();
    }

    fn compact(&mut self) {
        let old_entries = std::mem::take(&mut self.entries);
        self.clear_all();
        for weak in old_entries.into_iter().flatten() {
            if let Some(entity) = weak.upgrade() {
                self.push_entity(&entity);
            }
        }
    }

    fn entity_range(area: &BoundingBox) -> Option<CellRange> {
        CellRange::of(area).filter(|range| range.count() <= MAX_ENTITY_CELLS)
    }

    fn entity_chunk_range(area: &BoundingBox) -> Option<ChunkColRange> {
        ChunkColRange::of(area).filter(|range| range.count() <= MAX_ENTITY_CHUNK_COLS)
    }

    fn insert(&mut self, slot: usize, range: Option<CellRange>) {
        if let Some(range) = range {
            if let Some(cell) = range.single_cell() {
                let members = self.cells.entry(cell).or_default();
                let pos = members.len();
                members.push(slot);
                self.single_cell_pos[slot] = u32::try_from(pos).unwrap_or(MULTI_BUCKET_POS);
            } else {
                self.single_cell_pos[slot] = MULTI_BUCKET_POS;
                for cell in range.cells() {
                    self.cells.entry(cell).or_default().push(slot);
                }
            }
        } else {
            self.single_cell_pos[slot] = MULTI_BUCKET_POS;
            self.oversized.push(slot);
        }
    }

    fn insert_chunk(&mut self, slot: usize, range: Option<ChunkColRange>) {
        if let Some(range) = range {
            if let Some(col) = range.single_col() {
                let members = self.chunk_cols.entry(col).or_default();
                let pos = members.len();
                members.push(slot);
                self.single_chunk_pos[slot] = u32::try_from(pos).unwrap_or(MULTI_BUCKET_POS);
            } else {
                self.single_chunk_pos[slot] = MULTI_BUCKET_POS;
                for col in range.cols() {
                    self.chunk_cols.entry(col).or_default().push(slot);
                }
            }
        } else {
            self.single_chunk_pos[slot] = MULTI_BUCKET_POS;
            self.chunk_oversized.push(slot);
        }
    }

    fn update(&mut self, entity_id: i32, area: &BoundingBox) {
        let Some(&slot) = self.slots.get(&entity_id) else {
            return;
        };
        self.bounds[slot].store(*area);
        let next = Self::entity_range(area);
        let previous = self.ranges[slot];
        if previous != next {
            self.remove_from_cells(slot, previous);
            self.ranges[slot] = next;
            self.insert(slot, next);
        }
        let next_chunk = Self::entity_chunk_range(area);
        let prev_chunk = self.chunk_ranges[slot];
        if prev_chunk != next_chunk {
            self.remove_from_chunks(slot, prev_chunk);
            self.chunk_ranges[slot] = next_chunk;
            self.insert_chunk(slot, next_chunk);
        }
    }

    fn intersects(&self, slot: usize, area: &BoundingBox) -> bool {
        area.intersects(&self.bounds[slot].load())
    }

    fn any_slot_in_box(&self, area: &BoundingBox, matches: impl Fn(usize) -> bool) -> bool {
        let Some(range) = CellRange::of(area) else {
            return (0..self.entries.len()).any(matches);
        };
        let cell_count = range.count();
        if cell_count <= FINE_CELL_QUERY_LIMIT {
            if self.oversized.iter().any(|&slot| matches(slot)) {
                return true;
            }
            if cell_count <= self.cells.len() as u64 {
                for cell in range.cells() {
                    if let Some(members) = self.cells.get(&cell)
                        && members.iter().any(|&slot| matches(slot))
                    {
                        return true;
                    }
                }
            } else {
                for (&cell, members) in &self.cells {
                    if range.contains(cell) && members.iter().any(|&slot| matches(slot)) {
                        return true;
                    }
                }
            }
            return false;
        }
        let Some(col_range) = ChunkColRange::of(area) else {
            return (0..self.entries.len()).any(matches);
        };
        if self.chunk_oversized.iter().any(|&slot| matches(slot)) {
            return true;
        }
        if col_range.count() <= self.chunk_cols.len() as u64 {
            for col in col_range.cols() {
                if let Some(members) = self.chunk_cols.get(&col)
                    && members.iter().any(|&slot| matches(slot))
                {
                    return true;
                }
            }
        } else {
            for (&col, members) in &self.chunk_cols {
                if col_range.contains(col) && members.iter().any(|&slot| matches(slot)) {
                    return true;
                }
            }
        }
        false
    }

    fn has_other_in_box(&self, area: &BoundingBox, exclude_entity_id: i32) -> bool {
        let exclude_slot = self.slots.get(&exclude_entity_id).copied();
        self.any_slot_in_box(area, |slot| {
            Some(slot) != exclude_slot && self.is_live(slot) && self.intersects(slot, area)
        })
    }

    fn has_any(&self, area: &BoundingBox) -> bool {
        self.any_slot_in_box(area, |slot| {
            self.is_live(slot) && self.intersects(slot, area)
        })
    }

    fn has_collidable_in_box(&self, area: &BoundingBox) -> bool {
        if self.collidables.is_empty() {
            return false;
        }
        if self.collidables.len() <= 64 {
            return self
                .collidables
                .iter()
                .any(|&slot| self.is_live(slot) && self.intersects(slot, area));
        }
        let Some(range) = CellRange::of(area) else {
            return self
                .collidables
                .iter()
                .any(|&slot| self.is_live(slot) && self.intersects(slot, area));
        };
        if range.count() > self.collidables.len() as u64 {
            return self
                .collidables
                .iter()
                .any(|&slot| self.is_live(slot) && self.intersects(slot, area));
        }
        if self.oversized.iter().any(|&slot| {
            self.collidables.binary_search(&slot).is_ok()
                && self.is_live(slot)
                && self.intersects(slot, area)
        }) {
            return true;
        }
        for cell in range.cells() {
            if let Some(members) = self.cells.get(&cell)
                && members.iter().any(|&slot| {
                    self.collidables.binary_search(&slot).is_ok()
                        && self.is_live(slot)
                        && self.intersects(slot, area)
                })
            {
                return true;
            }
        }
        false
    }

    fn collidable_slots(&self, area: &BoundingBox) -> Vec<usize> {
        if self.collidables.is_empty() {
            return Vec::new();
        }
        let mut slots = Vec::new();
        if self.collidables.len() <= 64 {
            for &slot in &self.collidables {
                if self.intersects(slot, area) {
                    slots.push(slot);
                }
            }
            return slots;
        }
        let Some(range) = CellRange::of(area) else {
            for &slot in &self.collidables {
                if self.intersects(slot, area) {
                    slots.push(slot);
                }
            }
            return slots;
        };
        if range.count() > self.collidables.len() as u64 {
            for &slot in &self.collidables {
                if self.intersects(slot, area) {
                    slots.push(slot);
                }
            }
            return slots;
        }
        for &slot in &self.oversized {
            if self.collidables.binary_search(&slot).is_ok() && self.intersects(slot, area) {
                slots.push(slot);
            }
        }
        for cell in range.cells() {
            if let Some(members) = self.cells.get(&cell) {
                for &slot in members {
                    if self.collidables.binary_search(&slot).is_ok() && self.intersects(slot, area)
                    {
                        slots.push(slot);
                    }
                }
            }
        }
        if slots.len() > 1 {
            slots.sort_unstable();
            slots.dedup();
        }
        slots
    }

    /// Slots in registry order whose type passes `matches` and whose bounds intersect `area`.
    fn candidates_into(
        &self,
        area: &BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
        slots: &mut Vec<usize>,
    ) {
        slots.clear();
        let matches = |slot: &usize| matches(self.types[*slot]) && self.intersects(*slot, area);
        let Some(range) = CellRange::of(area) else {
            for (slot, entry) in self.entries.iter().enumerate() {
                if entry.is_some() && matches(&slot) {
                    slots.push(slot);
                }
            }
            return;
        };
        let cell_count = range.count();
        if cell_count <= FINE_CELL_QUERY_LIMIT {
            if !self.oversized.is_empty() {
                for &slot in &self.oversized {
                    if matches(&slot) {
                        slots.push(slot);
                    }
                }
            }
            if cell_count <= self.cells.len() as u64 {
                for cell in range.cells() {
                    if let Some(members) = self.cells.get(&cell) {
                        for &slot in members {
                            if matches(&slot) {
                                slots.push(slot);
                            }
                        }
                    }
                }
            } else {
                for (&cell, members) in &self.cells {
                    if range.contains(cell) {
                        for &slot in members {
                            if matches(&slot) {
                                slots.push(slot);
                            }
                        }
                    }
                }
            }
        } else if let Some(col_range) = ChunkColRange::of(area) {
            if !self.chunk_oversized.is_empty() {
                for &slot in &self.chunk_oversized {
                    if matches(&slot) {
                        slots.push(slot);
                    }
                }
            }
            if col_range.count() <= self.chunk_cols.len() as u64 {
                for col in col_range.cols() {
                    if let Some(members) = self.chunk_cols.get(&col) {
                        for &slot in members {
                            if matches(&slot) {
                                slots.push(slot);
                            }
                        }
                    }
                }
            } else {
                for (&col, members) in &self.chunk_cols {
                    if col_range.contains(col) {
                        for &slot in members {
                            if matches(&slot) {
                                slots.push(slot);
                            }
                        }
                    }
                }
            }
        } else {
            for (slot, entry) in self.entries.iter().enumerate() {
                if entry.is_some() && matches(&slot) {
                    slots.push(slot);
                }
            }
            return;
        }
        if slots.len() > 1 {
            // Keep the registry order, including entities spanning several cells.
            slots.sort_unstable();
            slots.dedup();
        }
    }
}

#[derive(Default)]
struct PlayerIndex {
    registry: Weak<PlayerRegistry>,
    slots: FxHashMap<i32, usize>,
    uuids: FxHashMap<Uuid, usize>,
    ranges: Vec<Option<CellRange>>,
    bounds: Vec<AtomicCell<BoundingBox>>,
    cells: FxHashMap<Cell, Vec<usize>>,
    oversized: Vec<usize>,
}

impl PlayerIndex {
    fn matches(&self, registry: &Arc<PlayerRegistry>) -> bool {
        self.registry.as_ptr() == Arc::as_ptr(registry)
    }

    fn rebuild(&mut self, registry: &Arc<PlayerRegistry>) {
        self.slots.clear();
        self.uuids.clear();
        self.ranges.clear();
        self.cells.clear();
        self.oversized.clear();
        self.bounds.clear();
        for (slot, player) in registry.iter().enumerate() {
            let entity = player.get_entity();
            self.slots.insert(entity.entity_id, slot);
            self.uuids.entry(player.gameprofile.id).or_insert(slot);
            let bounds = entity.bounding_box.load();
            self.bounds.push(AtomicCell::new(bounds));
            let range = Index::entity_range(&bounds);
            self.ranges.push(range);
            self.insert(slot, range);
        }
        self.registry = Arc::downgrade(registry);
    }

    fn insert(&mut self, slot: usize, range: Option<CellRange>) {
        if let Some(range) = range {
            for cell in range.cells() {
                self.cells.entry(cell).or_default().push(slot);
            }
        } else {
            self.oversized.push(slot);
        }
    }

    fn update(&mut self, entity_id: i32, area: &BoundingBox) {
        let Some(&slot) = self.slots.get(&entity_id) else {
            return;
        };
        self.bounds[slot].store(*area);
        let next = Index::entity_range(area);
        let previous = self.ranges[slot];
        if previous == next {
            return;
        }
        if let Some(previous) = previous {
            for cell in previous.cells() {
                if let std::collections::hash_map::Entry::Occupied(mut entry) =
                    self.cells.entry(cell)
                {
                    entry.get_mut().retain(|member| *member != slot);
                    if entry.get().is_empty() {
                        entry.remove();
                    }
                }
            }
        } else {
            self.oversized.retain(|member| *member != slot);
        }
        self.ranges[slot] = next;
        self.insert(slot, next);
    }

    fn intersects(&self, slot: usize, area: &BoundingBox) -> bool {
        area.intersects(&self.bounds[slot].load())
    }

    fn candidates(&self, area: &BoundingBox) -> Vec<usize> {
        let Some(range) = CellRange::of(area) else {
            return (0..self.bounds.len()).collect();
        };
        let mut slots: Vec<usize> = self.oversized.clone();
        if range.count() <= self.cells.len() as u64 {
            for cell in range.cells() {
                if let Some(members) = self.cells.get(&cell) {
                    slots.extend(members.iter().copied());
                }
            }
        } else {
            for (&cell, members) in &self.cells {
                if range.contains(cell) {
                    slots.extend(members.iter().copied());
                }
            }
        }
        slots.sort_unstable();
        slots.dedup();
        slots
    }
}

/// Live broad phase for the world's non-player entity queries.
#[derive(Default)]
pub struct EntityIndex {
    inner: RwLock<Index>,
    players: RwLock<PlayerIndex>,
}

impl EntityIndex {
    fn with_index<T>(&self, store: &EntityStore, query: impl FnOnce(&Index) -> T) -> T {
        let generation = store.generation();
        let index = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if index.generation == generation {
            return query(&index);
        }
        drop(index);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if index.generation != store.generation() {
            index.rebuild_from(store);
        }
        query(&index)
    }

    fn with_players<T>(
        &self,
        registry: &Arc<PlayerRegistry>,
        query: impl FnOnce(&PlayerIndex) -> T,
    ) -> T {
        let index = self
            .players
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if index.matches(registry) {
            return query(&index);
        }
        drop(index);
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !index.matches(registry) {
            index.rebuild(registry);
        }
        query(&index)
    }

    /// Appends `entity` to `store` and updates the index atomically in O(1) amortised time.
    ///
    /// Lock order is strictly `entity_index.inner` -> `entities.inner`, matching `rebuild_from`.
    pub fn add_entity(&self, store: &EntityStore, entity: &Arc<dyn EntityBase>) {
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (prev_gen, next_gen) = store.push(Arc::clone(entity));
        if index.generation == prev_gen {
            index.push_entity(entity);
            index.generation = next_gen;
        }
    }

    // Commit after UUID admission and before insertion. It must not call back into the world.
    pub(super) fn add_entity_when(
        &self,
        store: &EntityStore,
        entity: &Arc<dyn EntityBase>,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((prev_gen, next_gen)) = store.push_if_uuid_absent(Arc::clone(entity), commit)
        else {
            return false;
        };
        if index.generation == prev_gen {
            index.push_entity(entity);
            index.generation = next_gen;
        }
        true
    }

    /// Removes the entity from `store` and updates the index atomically in O(1) amortised time.
    pub fn remove_entity(&self, store: &EntityStore, entity_id: i32, entity_uuid: Uuid) {
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((prev_gen, next_gen)) = store.remove(entity_id, entity_uuid) else {
            return;
        };
        if index.generation == prev_gen {
            index.remove_entity(entity_id, entity_uuid);
            index.generation = next_gen;
        }
    }

    /// Removes a batch of entities by ID from `store` and updates the index atomically.
    pub fn remove_entities_by_id(&self, store: &EntityStore, ids: &FxHashSet<i32>) {
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((prev_gen, next_gen, removed)) = store.remove_many_by_id(ids) else {
            return;
        };
        if index.generation == prev_gen {
            for (entity_id, entity_uuid) in removed {
                index.remove_entity(entity_id, entity_uuid);
            }
            index.generation = next_gen;
        }
    }

    /// Appends a batch of entities to `store` and updates the index atomically.
    pub fn extend_entities(&self, store: &EntityStore, entities: &[Arc<dyn EntityBase>]) {
        if entities.is_empty() {
            return;
        }
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((prev_gen, next_gen)) = store.extend(entities.iter().cloned()) else {
            return;
        };
        if index.generation == prev_gen {
            for entity in entities {
                index.push_entity(entity);
            }
            index.generation = next_gen;
        }
    }

    pub fn has_any(&self, store: &EntityStore, area: &BoundingBox) -> bool {
        if store.is_empty() {
            return false;
        }
        self.with_index(store, |index| index.has_any(area))
    }

    pub fn has_other_in_box(
        &self,
        store: &EntityStore,
        area: &BoundingBox,
        exclude_entity_id: i32,
    ) -> bool {
        if store.is_empty() {
            return false;
        }
        self.with_index(store, |index| {
            index.has_other_in_box(area, exclude_entity_id)
        })
    }

    pub fn has_collidable_in_box(&self, store: &EntityStore, area: &BoundingBox) -> bool {
        if store.is_empty() {
            return false;
        }
        self.with_index(store, |index| index.has_collidable_in_box(area))
    }

    pub fn collidables_in_box(
        &self,
        store: &EntityStore,
        area: BoundingBox,
    ) -> Vec<Arc<dyn EntityBase>> {
        let mut out = Vec::new();
        self.collidables_in_box_into(store, area, &mut out);
        out
    }

    fn collidables_in_box_into(
        &self,
        store: &EntityStore,
        area: BoundingBox,
        out: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        if store.is_empty() {
            return;
        }
        self.with_index(store, |index| {
            let slots = index.collidable_slots(&area);
            if slots.is_empty() {
                return;
            }
            out.reserve(slots.len());
            for slot in slots {
                if let Some(entity) = index.get(slot) {
                    out.push(entity);
                }
            }
        });
    }

    /// Visits collidable entities intersecting `area` in slot order using a TLS-pooled scratch
    /// buffer so callers avoid heap allocations while releasing the index lock before `visit`.
    pub(super) fn visit_collidables_in_box(
        &self,
        store: &EntityStore,
        area: BoundingBox,
        mut visit: impl FnMut(Arc<dyn EntityBase>) -> std::ops::ControlFlow<()>,
    ) {
        if store.is_empty() {
            return;
        }
        let mut scratch = EntityVisitScratchGuard::acquire();
        self.collidables_in_box_into(store, area, &mut scratch.buf);
        for entity in scratch.buf.drain(..) {
            if visit(entity).is_break() {
                break;
            }
        }
    }

    pub fn collidable_boxes(&self, store: &EntityStore) -> Vec<BoundingBox> {
        if store.is_empty() {
            return Vec::new();
        }
        self.with_index(store, |index| {
            if index.collidables.is_empty() {
                return Vec::new();
            }
            let mut out = Vec::with_capacity(index.collidables.len());
            for &slot in &index.collidables {
                if index.is_live(slot) {
                    out.push(index.bounds[slot].load());
                }
            }
            out
        })
    }

    pub fn query(
        &self,
        store: &EntityStore,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        self.query_with_parts(store, area).into_iter()
    }

    pub(super) fn part_by_id(&self, store: &EntityStore, id: i32) -> Option<Arc<dyn EntityBase>> {
        if store.is_empty() {
            return None;
        }
        self.with_index(store, |index| {
            index
                .parts
                .iter()
                .filter_map(Weak::upgrade)
                .find(|part| part.get_entity().entity_id == id)
        })
    }

    /// Like [`Self::query`], limited to entity types that pass `matches`.
    pub fn query_types_vec<F: Fn(&'static EntityType) -> bool>(
        &self,
        store: &EntityStore,
        area: BoundingBox,
        matches: F,
    ) -> Vec<Arc<dyn EntityBase>> {
        self.query_boxes(store, area, matches, false)
    }

    /// Body queries use the spatial index. Dragon parts can extend outside the
    /// parent box, so test just those few live boxes alongside the indexed hits.
    pub(super) fn query_with_parts(
        &self,
        store: &EntityStore,
        area: BoundingBox,
    ) -> Vec<Arc<dyn EntityBase>> {
        self.query_boxes(store, area, |_| true, true)
    }

    /// Appends entities intersecting `area` that pass `type_matches` and `entity_filter` into
    /// `out`, checking reach and filtering before cloning `Arc` handles.
    pub(super) fn collect_filtered_with_parts_into(
        &self,
        store: &EntityStore,
        area: BoundingBox,
        type_matches: impl Fn(&'static EntityType) -> bool,
        mut on_entity: impl FnMut(&dyn EntityBase) -> bool,
        out: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        if store.is_empty() {
            return;
        }
        self.with_index(store, |index| {
            let mut slots = CANDIDATE_SLOTS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
            index.candidates_into(&area, type_matches, &mut slots);
            for &slot in &slots {
                if let Some(entity) = index.get(slot)
                    && on_entity(entity.as_ref())
                {
                    out.push(entity);
                }
            }
            slots.clear();
            if slots.capacity() > MAX_RETAINED_CANDIDATE_SLOTS {
                slots.shrink_to(MAX_RETAINED_CANDIDATE_SLOTS);
            }
            CANDIDATE_SLOTS.with(|cell| {
                let mut slot_buf = cell.borrow_mut();
                if slot_buf.capacity() < slots.capacity() {
                    *slot_buf = slots;
                }
            });
            if !index.parts.is_empty() {
                for part in index.parts.iter().filter_map(Weak::upgrade) {
                    if part.get_entity().bounding_box.load().intersects(&area)
                        && on_entity(part.as_ref())
                    {
                        out.push(part);
                    }
                }
            }
        });
    }

    /// Visits entities intersecting `area` whose type passes `matches` using a TLS-pooled scratch
    /// buffer so callers avoid per-query `Vec` allocations while releasing the index lock before
    /// invoking `visit`.
    pub(super) fn visit_boxes(
        &self,
        store: &EntityStore,
        area: BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
        include_parts: bool,
        mut visit: impl FnMut(Arc<dyn EntityBase>) -> std::ops::ControlFlow<()>,
    ) {
        if store.is_empty() {
            return;
        }
        let mut scratch = EntityVisitScratchGuard::acquire();
        self.query_boxes_into(store, area, matches, include_parts, &mut scratch.buf);
        for entity in scratch.buf.drain(..) {
            if visit(entity).is_break() {
                break;
            }
        }
    }

    fn query_boxes(
        &self,
        store: &EntityStore,
        area: BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
        include_parts: bool,
    ) -> Vec<Arc<dyn EntityBase>> {
        let mut out = Vec::new();
        self.query_boxes_into(store, area, matches, include_parts, &mut out);
        out
    }

    fn query_boxes_into(
        &self,
        store: &EntityStore,
        area: BoundingBox,
        matches: impl Fn(&'static EntityType) -> bool,
        include_parts: bool,
        out: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        if store.is_empty() {
            return;
        }
        self.with_index(store, |index| {
            let mut slots = CANDIDATE_SLOTS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
            index.candidates_into(&area, &matches, &mut slots);
            out.reserve(slots.len());
            for &slot in &slots {
                if let Some(entity) = index.get(slot) {
                    out.push(entity);
                }
            }
            slots.clear();
            if slots.capacity() > MAX_RETAINED_CANDIDATE_SLOTS {
                slots.shrink_to(MAX_RETAINED_CANDIDATE_SLOTS);
            }
            CANDIDATE_SLOTS.with(|cell| {
                let mut slot_buf = cell.borrow_mut();
                if slot_buf.capacity() < slots.capacity() {
                    *slot_buf = slots;
                }
            });
            if include_parts && !index.parts.is_empty() {
                out.extend(index.parts.iter().filter_map(Weak::upgrade).filter(|part| {
                    let entity = part.get_entity();
                    matches(entity.entity_type) && entity.bounding_box.load().intersects(&area)
                }));
            }
        });
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "public signature takes Arc<PlayerRegistry> for caller compatibility"
    )]
    pub fn query_players(
        &self,
        registry: Arc<PlayerRegistry>,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<Player>> + use<> {
        let mut out = Vec::new();
        if registry.len() <= 64 {
            for player in registry.iter() {
                if player.get_entity().bounding_box.load().intersects(&area) {
                    out.push(Arc::clone(player));
                }
            }
        } else {
            let slots = self.with_players(&registry, |index| {
                let mut slots = index.candidates(&area);
                slots.retain(|&slot| index.intersects(slot, &area));
                slots
            });
            out.reserve(slots.len());
            for slot in slots {
                out.push(registry[slot].clone());
            }
        }
        out.into_iter()
    }

    /// Mobs with game event listeners whose body overlaps `area`, in list order.
    pub fn listeners(
        &self,
        store: &EntityStore,
        area: BoundingBox,
    ) -> impl Iterator<Item = Arc<dyn EntityBase>> + use<> {
        let entities = self.with_index(store, |index| {
            index
                .listeners
                .iter()
                .copied()
                .filter(|&slot| index.intersects(slot, &area))
                .filter_map(|slot| index.get(slot))
                .collect::<Vec<_>>()
        });
        entities.into_iter()
    }

    pub fn by_id(&self, store: &EntityStore, id: i32) -> Option<Arc<dyn EntityBase>> {
        self.with_index(store, |index| {
            let slot = *index.slots.get(&id)?;
            index.get(slot)
        })
    }

    /// The first entity with `uuid` in registry order, without a scan.
    pub fn by_uuid(&self, store: &EntityStore, uuid: Uuid) -> Option<Arc<dyn EntityBase>> {
        self.with_index(store, |index| {
            let slot = *index.uuids.get(&uuid)?;
            index.get(slot)
        })
    }

    pub fn player_by_id(&self, registry: &Arc<PlayerRegistry>, id: i32) -> Option<Arc<Player>> {
        let slot = self.with_players(registry, |index| index.slots.get(&id).copied())?;
        Some(registry[slot].clone())
    }

    pub fn player_by_uuid(
        &self,
        registry: &Arc<PlayerRegistry>,
        uuid: Uuid,
    ) -> Option<Arc<Player>> {
        let slot = self.with_players(registry, |index| index.uuids.get(&uuid).copied())?;
        Some(registry[slot].clone())
    }

    pub fn set_bounds(&self, entity_id: i32, bounds: &AtomicCell<BoundingBox>, area: BoundingBox) {
        let index = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = Index::entity_range(&area);
        match index.slots.get(&entity_id) {
            None => {
                bounds.store(area);
                return;
            }
            Some(&slot) if index.ranges[slot] == next => {
                index.bounds[slot].store(area);
                bounds.store(area);
                return;
            }
            Some(_) => {}
        }
        drop(index);
        let mut index = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index.update(entity_id, &area);
        bounds.store(area);
    }

    pub fn set_player_bounds(
        &self,
        entity_id: i32,
        bounds: &AtomicCell<BoundingBox>,
        area: BoundingBox,
    ) {
        let index = self
            .players
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = Index::entity_range(&area);
        match index.slots.get(&entity_id) {
            None => {
                bounds.store(area);
                return;
            }
            Some(&slot) if index.ranges[slot] == next => {
                index.bounds[slot].store(area);
                bounds.store(area);
                return;
            }
            Some(_) => {}
        }
        drop(index);
        let mut index = self
            .players
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index.update(entity_id, &area);
        bounds.store(area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn tracked_swap_remove_preserves_single_bucket_positions() {
        let mut single_pos = vec![0u32, 1, MULTI_BUCKET_POS, 3, 4];
        let mut members = vec![0usize, 1, 2, 3, 4];

        // Remove slot 1 (single-bucket) -> slot 4 moves into index 1.
        swap_remove_slot_tracked(&mut members, 1, &mut single_pos);
        single_pos[1] = MULTI_BUCKET_POS;
        assert_eq!(members, vec![0, 4, 2, 3]);
        assert_eq!(single_pos[4], 1);

        // Remove slot 0 -> slot 3 moves into index 0.
        swap_remove_slot_tracked(&mut members, 0, &mut single_pos);
        single_pos[0] = MULTI_BUCKET_POS;
        assert_eq!(members, vec![3, 4, 2]);
        assert_eq!(single_pos[3], 0);

        // Remove slot 4 -> multi-bucket slot 2 moves into index 1; its marker stays MULTI_BUCKET_POS.
        swap_remove_slot_tracked(&mut members, 4, &mut single_pos);
        single_pos[4] = MULTI_BUCKET_POS;
        assert_eq!(members, vec![3, 2]);
        assert_eq!(single_pos[2], MULTI_BUCKET_POS);

        // Remove multi-bucket slot 2 -> leaves only slot 3 at index 0.
        swap_remove_slot_tracked(&mut members, 2, &mut single_pos);
        assert_eq!(members, vec![3]);
        assert_eq!(single_pos[3], 0);
    }

    #[test]
    fn single_cell_and_single_col_detect_boundaries() {
        let inside = BoundingBox::new(
            Vector3::new(1.0, 64.0, 1.0),
            Vector3::new(1.25, 64.25, 1.25),
        );
        assert_eq!(
            CellRange::of(&inside).and_then(CellRange::single_cell),
            Some([0, 16, 0])
        );
        assert_eq!(
            ChunkColRange::of(&inside).and_then(ChunkColRange::single_col),
            Some([0, 0])
        );

        let crosses_cell =
            BoundingBox::new(Vector3::new(3.9, 64.0, 1.0), Vector3::new(4.1, 64.25, 1.25));
        assert_eq!(
            CellRange::of(&crosses_cell).and_then(CellRange::single_cell),
            None
        );
        assert_eq!(
            ChunkColRange::of(&crosses_cell).and_then(ChunkColRange::single_col),
            Some([0, 0])
        );

        let crosses_chunk = BoundingBox::new(
            Vector3::new(15.9, 64.0, 1.0),
            Vector3::new(16.1, 64.25, 1.25),
        );
        assert_eq!(
            ChunkColRange::of(&crosses_chunk).and_then(ChunkColRange::single_col),
            None
        );
    }
}
