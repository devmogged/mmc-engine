use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    sync::{Arc, atomic::Ordering},
};

use pumpkin_util::math::{boundingbox::BoundingBox, vector2::Vector2, vector3::Vector3};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    entity::{EntityBase, player::Player},
    world::{
        World,
        entity_index::{AppliedSlotDelta, SchedulerSync},
    },
};

pub(super) type PreparedEntityTick = (Vec<Arc<dyn EntityBase>>, Vec<(i32, BoundingBox)>);

/// Describes when a sleeping entity must be woken to resume normal ticking.
#[derive(Debug, Clone, Copy)]
pub struct SleepSchedule {
    /// World sleep-tick index at which the entity must wake (`u64::MAX` = no timer).
    pub wake_tick: u64,
    /// Optional position that triggers a wake when any alive non-spectator player enters
    /// the 8.5-block proximity radius (used by resting `ExperienceOrbEntity`).
    pub player_proximity: Option<Vector3<f64>>,
}

/// O(1) scheduler for dormant/sleeping entities (resting `ItemEntity`, `ExperienceOrbEntity`, etc.).
///
/// Mirrors `World::entities` slots incrementally via `EntityStore::sync_scheduler_slots` so
/// spawns and despawns update only the changed slots in O(delta) without rebuilding the
/// sleeping index or cloning the full entity list.
pub struct SleepingEntityScheduler {
    slots: Vec<Option<Arc<dyn EntityBase>>>,
    delta_scratch: Vec<AppliedSlotDelta>,
    last_store_gen: u64,
    last_block_gen: u64,
    last_wake_gen: u64,
    last_active_chunks_gen: u64,
    last_active_loaded_len: usize,
    awake_indices: Vec<usize>,
    idle_indices: Vec<usize>,
    is_sleeping: Vec<bool>,
    sleeping_count: usize,
    stripe_buckets: FxHashMap<u16, (u64, Vec<usize>)>,
    woken_scratch: Vec<u32>,
    wake_heap: BinaryHeap<Reverse<(u64, usize)>>,
    proximity_entries: Vec<(usize, Vector3<f64>)>,
    proximity_bounds: Option<BoundingBox>,
}

impl Default for SleepingEntityScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl SleepingEntityScheduler {
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            delta_scratch: Vec::new(),
            last_store_gen: u64::MAX,
            last_block_gen: u64::MAX,
            last_wake_gen: u64::MAX,
            last_active_chunks_gen: u64::MAX,
            last_active_loaded_len: usize::MAX,
            awake_indices: Vec::new(),
            idle_indices: Vec::new(),
            is_sleeping: Vec::new(),
            sleeping_count: 0,
            stripe_buckets: FxHashMap::default(),
            woken_scratch: Vec::new(),
            wake_heap: BinaryHeap::new(),
            proximity_entries: Vec::new(),
            proximity_bounds: None,
        }
    }

    #[inline]
    #[must_use]
    pub const fn has_sleeping(&self) -> bool {
        self.sleeping_count > 0
    }

    fn clear_sleep_structures(&mut self) {
        self.is_sleeping.clear();
        self.sleeping_count = 0;
        self.stripe_buckets.clear();
        self.wake_heap.clear();
        self.proximity_entries.clear();
        self.proximity_bounds = None;
    }

    fn reset_sleep_structures_preserving_capacity(&mut self) {
        self.is_sleeping.clear();
        self.sleeping_count = 0;
        for (_, indices) in self.stripe_buckets.values_mut() {
            indices.clear();
        }
        self.proximity_entries.clear();
        self.proximity_bounds = None;
    }

    fn add_proximity(&mut self, idx: usize, pos: Vector3<f64>) {
        self.proximity_entries.push((idx, pos));
        self.proximity_bounds = Some(self.proximity_bounds.map_or(
            BoundingBox { min: pos, max: pos },
            |bounds| BoundingBox {
                min: Vector3::new(
                    bounds.min.x.min(pos.x),
                    bounds.min.y.min(pos.y),
                    bounds.min.z.min(pos.z),
                ),
                max: Vector3::new(
                    bounds.max.x.max(pos.x),
                    bounds.max.y.max(pos.y),
                    bounds.max.z.max(pos.z),
                ),
            },
        ));
    }

    fn recompute_proximity_bounds(&mut self) {
        let mut bounds: Option<BoundingBox> = None;
        for &(_, pos) in &self.proximity_entries {
            bounds = Some(
                bounds.map_or(BoundingBox { min: pos, max: pos }, |b| BoundingBox {
                    min: Vector3::new(b.min.x.min(pos.x), b.min.y.min(pos.y), b.min.z.min(pos.z)),
                    max: Vector3::new(b.max.x.max(pos.x), b.max.y.max(pos.y), b.max.z.max(pos.z)),
                }),
            );
        }
        self.proximity_bounds = bounds;
    }

    fn put_to_sleep(
        &mut self,
        world: &World,
        idx: usize,
        entity: &Arc<dyn EntityBase>,
        current_tick: u64,
        sched: SleepSchedule,
    ) {
        let base = entity.get_entity();
        let packed_section = base.packed_section_pos.load(Ordering::Relaxed);
        let stripe = World::section_block_gen_stripe(packed_section);
        let current_gen = world.section_block_change_gen_by_stripe(stripe);
        base.sleep_wake_tick
            .store(sched.wake_tick, Ordering::Relaxed);
        base.sleep_block_gen.store(current_gen, Ordering::Relaxed);
        base.set_internal_flag(
            crate::entity::INTERNAL_FLAG_SLEEP_HAS_PROXIMITY,
            sched.player_proximity.is_some(),
            Ordering::Relaxed,
        );
        base.sleep_idx
            .store(u32::try_from(idx).unwrap_or(u32::MAX), Ordering::Relaxed);
        base.sleep_start_tick.store(current_tick, Ordering::Release);
        base.set_internal_flag(
            crate::entity::INTERNAL_FLAG_SLEEPING,
            true,
            Ordering::Release,
        );
        self.is_sleeping[idx] = true;
        self.sleeping_count += 1;
        let entry = self
            .stripe_buckets
            .entry(stripe as u16)
            .or_insert_with(|| (current_gen, Vec::new()));
        entry.0 = current_gen;
        entry.1.push(idx);
        if sched.wake_tick != u64::MAX {
            self.wake_heap.push(Reverse((sched.wake_tick, idx)));
        }
        if let Some(pos) = sched.player_proximity {
            self.add_proximity(idx, pos);
        }
    }

    fn wake_index(&mut self, idx: usize, current_tick: u64) -> bool {
        if idx < self.is_sleeping.len() && self.is_sleeping[idx] {
            self.is_sleeping[idx] = false;
            self.sleeping_count -= 1;
            if let Some(entity) = self.slots.get(idx).and_then(Option::as_ref) {
                entity
                    .get_entity()
                    .sleep_idx
                    .store(u32::MAX, Ordering::Relaxed);
                entity.catch_up_sleep(current_tick);
                self.awake_indices.push(idx);
                return true;
            }
        }
        false
    }

    fn collect_outputs(&self) -> PreparedEntityTick {
        let mut tickable = Vec::with_capacity(self.awake_indices.len());
        for &idx in &self.awake_indices {
            if let Some(entity) = self.slots.get(idx).and_then(Option::as_ref) {
                tickable.push(Arc::clone(entity));
            }
        }
        let idle_bodies = if tickable.is_empty() {
            Vec::new()
        } else {
            let mut idle = Vec::with_capacity(self.idle_indices.len());
            for &idx in &self.idle_indices {
                if let Some(entity) = self.slots.get(idx).and_then(Option::as_ref) {
                    let base = entity.get_entity();
                    idle.push((base.entity_id, base.bounding_box.load()));
                }
            }
            idle
        };
        (tickable, idle_bodies)
    }

    /// Prepares the `(tickable, idle_bodies)` lists for the current tick.
    ///
    /// When `allow_sleeping` is `false`, any currently sleeping entities are woken first
    /// and all active entities are returned in `tickable`.
    #[expect(clippy::too_many_lines)]
    pub fn prepare_tick(
        &mut self,
        world: &World,
        active_loaded_chunks: &FxHashSet<Vector2<i32>>,
        players: &[Arc<Player>],
        current_tick: u64,
        allow_sleeping: bool,
    ) -> PreparedEntityTick {
        let sync = world.entities.sync_scheduler_slots(
            &mut self.slots,
            &mut self.last_store_gen,
            &mut self.delta_scratch,
        );
        let block_gen = world.block_change_gen.load(Ordering::Relaxed);
        let wake_gen = world.entity_wake_gen.load(Ordering::Acquire);
        let active_chunks_gen = world.active_chunks_gen.load(Ordering::Relaxed);
        let active_loaded_len = active_loaded_chunks.len();

        if !allow_sleeping {
            if let Ok(mut woken) = world.woken_sleep_indices.lock() {
                woken.clear();
            }
            if self.sleeping_count > 0 {
                for entity in self.slots.iter().flatten() {
                    let base = entity.get_entity();
                    if base.has_pending_sleep() {
                        base.sleep_idx.store(u32::MAX, Ordering::Relaxed);
                        entity.catch_up_sleep(current_tick);
                    }
                }
                self.clear_sleep_structures();
            }
            self.rebuild_without_sleeping(active_loaded_chunks);
            self.last_block_gen = block_gen;
            self.last_wake_gen = wake_gen;
            self.last_active_chunks_gen = active_chunks_gen;
            self.last_active_loaded_len = active_loaded_len;
            return self.collect_outputs();
        }

        let chunks_same = active_chunks_gen == self.last_active_chunks_gen
            && active_loaded_len == self.last_active_loaded_len;

        if chunks_same && matches!(sync, SchedulerSync::Unchanged | SchedulerSync::Delta) {
            let block_changed = block_gen != self.last_block_gen;
            let mut woke_any = false;
            let mut awake_needs_sort = false;

            if matches!(sync, SchedulerSync::Delta) {
                if self.is_sleeping.len() < self.slots.len() {
                    self.is_sleeping.resize(self.slots.len(), false);
                }
                let mut removed_any = false;
                let mut removed_sleeping = false;
                for i in 0..self.delta_scratch.len() {
                    match self.delta_scratch[i] {
                        AppliedSlotDelta::Removed(slot) => {
                            removed_any = true;
                            if slot < self.is_sleeping.len() && self.is_sleeping[slot] {
                                self.is_sleeping[slot] = false;
                                self.sleeping_count -= 1;
                                removed_sleeping = true;
                            }
                        }
                        AppliedSlotDelta::Added(slot) => {
                            if slot < self.is_sleeping.len() {
                                self.is_sleeping[slot] = false;
                            }
                            if let Some(entity) = self.slots.get(slot).and_then(Option::as_ref) {
                                let chunk = entity.get_entity().chunk_pos.load();
                                if active_loaded_chunks.contains(&chunk) {
                                    self.awake_indices.push(slot);
                                    awake_needs_sort = true;
                                } else {
                                    self.idle_indices.push(slot);
                                }
                            }
                        }
                    }
                }
                if removed_any {
                    let slots = &self.slots;
                    self.awake_indices
                        .retain(|&idx| slots.get(idx).and_then(Option::as_ref).is_some());
                    self.idle_indices
                        .retain(|&idx| slots.get(idx).and_then(Option::as_ref).is_some());
                }
                if removed_sleeping {
                    if !self.proximity_entries.is_empty() {
                        let is_sleeping = &self.is_sleeping;
                        self.proximity_entries.retain(|&(idx, _)| is_sleeping[idx]);
                        self.recompute_proximity_bounds();
                    }
                    if self.wake_heap.len()
                        > self.sleeping_count.saturating_mul(2).saturating_add(2048)
                    {
                        let is_sleeping = &self.is_sleeping;
                        let mut vec = std::mem::take(&mut self.wake_heap).into_vec();
                        vec.retain(|&Reverse((_, idx))| {
                            idx < is_sleeping.len() && is_sleeping[idx]
                        });
                        self.wake_heap = BinaryHeap::from(vec);
                    }
                }
            }

            if wake_gen != self.last_wake_gen {
                self.woken_scratch.clear();
                if let Ok(mut woken) = world.woken_sleep_indices.lock()
                    && !woken.is_empty()
                {
                    std::mem::swap(&mut *woken, &mut self.woken_scratch);
                }
                if self.sleeping_count > 0 {
                    for i in 0..self.woken_scratch.len() {
                        let idx = self.woken_scratch[i] as usize;
                        if self.wake_index(idx, current_tick) {
                            woke_any = true;
                            awake_needs_sort = true;
                        }
                    }
                }
                self.woken_scratch.clear();
            }

            if block_changed && !self.stripe_buckets.is_empty() {
                let is_sleeping = &mut self.is_sleeping;
                let sleeping_count = &mut self.sleeping_count;
                let awake_indices = &mut self.awake_indices;
                let slots = &self.slots;
                self.stripe_buckets
                    .retain(|&stripe, (recorded_gen, indices)| {
                        if world.section_block_change_gen_by_stripe(usize::from(stripe))
                            == *recorded_gen
                        {
                            true
                        } else {
                            for &idx in indices.iter() {
                                if idx < is_sleeping.len() && is_sleeping[idx] {
                                    is_sleeping[idx] = false;
                                    *sleeping_count -= 1;
                                    if let Some(entity) = slots.get(idx).and_then(Option::as_ref) {
                                        entity
                                            .get_entity()
                                            .sleep_idx
                                            .store(u32::MAX, Ordering::Relaxed);
                                        entity.catch_up_sleep(current_tick);
                                        awake_indices.push(idx);
                                        woke_any = true;
                                        awake_needs_sort = true;
                                    }
                                }
                            }
                            false
                        }
                    });
            }

            if woke_any && !self.proximity_entries.is_empty() {
                let is_sleeping = &self.is_sleeping;
                self.proximity_entries.retain(|&(idx, _)| is_sleeping[idx]);
                self.recompute_proximity_bounds();
            }
            self.last_block_gen = block_gen;

            // Pop any scheduled timer wakes due at or before `current_tick`.
            while let Some(&Reverse((wake_tick, _))) = self.wake_heap.peek() {
                if wake_tick > current_tick {
                    break;
                }
                if let Some(Reverse((_, idx))) = self.wake_heap.pop()
                    && self.wake_index(idx, current_tick)
                {
                    awake_needs_sort = true;
                }
            }

            // Check player proximity against the single union AABB for sleeping XP orbs.
            if let Some(bounds) = self.proximity_bounds {
                let expanded = bounds.expand(8.5, 8.5, 8.5);
                let any_player_near_bounds = players.iter().any(|player| {
                    if player.is_spectator() || !player.get_entity().is_alive() {
                        return false;
                    }
                    let pos = player.get_entity().pos.load();
                    pos.x >= expanded.min.x
                        && pos.x <= expanded.max.x
                        && pos.y >= expanded.min.y
                        && pos.y <= expanded.max.y
                        && pos.z >= expanded.min.z
                        && pos.z <= expanded.max.z
                });
                if any_player_near_bounds {
                    let mut prox_woke = false;
                    let is_sleeping = &mut self.is_sleeping;
                    let sleeping_count = &mut self.sleeping_count;
                    let awake_indices = &mut self.awake_indices;
                    let slots = &self.slots;
                    self.proximity_entries.retain(|&(idx, pos)| {
                        if idx >= is_sleeping.len() || !is_sleeping[idx] {
                            prox_woke = true;
                            return false;
                        }
                        if world.has_nearby_alive_player(pos, 8.5) {
                            is_sleeping[idx] = false;
                            *sleeping_count -= 1;
                            if let Some(entity) = slots.get(idx).and_then(Option::as_ref) {
                                entity
                                    .get_entity()
                                    .sleep_idx
                                    .store(u32::MAX, Ordering::Relaxed);
                                entity.catch_up_sleep(current_tick);
                                awake_indices.push(idx);
                                awake_needs_sort = true;
                            }
                            prox_woke = true;
                            false
                        } else {
                            true
                        }
                    });
                    if prox_woke {
                        self.recompute_proximity_bounds();
                    }
                }
            }

            // Try to put newly settled awake entities to sleep.
            if !self.awake_indices.is_empty() {
                let mut write = 0usize;
                for read in 0..self.awake_indices.len() {
                    let idx = self.awake_indices[read];
                    let Some(entity) = self.slots.get(idx).and_then(Option::as_ref).cloned() else {
                        continue;
                    };
                    let base = entity.get_entity();
                    if base.is_removed() {
                        continue;
                    }
                    if !active_loaded_chunks.contains(&base.chunk_pos.load()) {
                        self.idle_indices.push(idx);
                        continue;
                    }
                    if let Some(sched) = entity.try_sleep_schedule(world, current_tick) {
                        self.put_to_sleep(world, idx, &entity, current_tick, sched);
                    } else {
                        self.awake_indices[write] = idx;
                        write += 1;
                    }
                }
                self.awake_indices.truncate(write);
            }

            if awake_needs_sort && self.awake_indices.len() > 1 {
                self.awake_indices.sort_unstable();
            }

            if self.sleeping_count == 0 && !self.stripe_buckets.is_empty() {
                self.stripe_buckets.clear();
            }
            self.last_wake_gen = wake_gen;
            return self.collect_outputs();
        }

        // Rebuild indices only on store compaction/reset or active chunk set changes.
        if let Ok(mut woken) = world.woken_sleep_indices.lock() {
            woken.clear();
        }
        self.awake_indices.clear();
        self.idle_indices.clear();
        self.reset_sleep_structures_preserving_capacity();
        self.is_sleeping.resize(self.slots.len(), false);
        let mut wake_vec = std::mem::take(&mut self.wake_heap).into_vec();
        wake_vec.clear();

        let mut last_chunk: Option<(Vector2<i32>, bool)> = None;
        let mut last_stripe: Option<(u16, u64)> = None;
        for idx in 0..self.slots.len() {
            let Some(entity) = self.slots[idx].as_ref() else {
                continue;
            };
            let base = entity.get_entity();
            if base.is_sleeping() && !base.is_removed() {
                let wake_tick = base.sleep_wake_tick.load(Ordering::Relaxed);
                let packed_section = base.packed_section_pos.load(Ordering::Relaxed);
                let stripe = World::section_block_gen_stripe(packed_section) as u16;
                let section_gen = match last_stripe {
                    Some((prev_stripe, prev_gen)) if prev_stripe == stripe => prev_gen,
                    _ => {
                        let g = world.section_block_change_gen_by_stripe(usize::from(stripe));
                        last_stripe = Some((stripe, g));
                        g
                    }
                };
                if wake_tick > current_tick
                    && section_gen == base.sleep_block_gen.load(Ordering::Relaxed)
                {
                    let chunk_ok = if chunks_same {
                        true
                    } else {
                        let entity_chunk = base.chunk_pos.load();
                        match last_chunk {
                            Some((prev, active)) if prev == entity_chunk => active,
                            _ => {
                                let active = active_loaded_chunks.contains(&entity_chunk);
                                last_chunk = Some((entity_chunk, active));
                                active
                            }
                        }
                    };
                    if chunk_ok {
                        base.sleep_idx
                            .store(u32::try_from(idx).unwrap_or(u32::MAX), Ordering::Relaxed);
                        self.is_sleeping[idx] = true;
                        self.sleeping_count += 1;
                        let entry = self
                            .stripe_buckets
                            .entry(stripe)
                            .or_insert_with(|| (section_gen, Vec::new()));
                        entry.0 = section_gen;
                        entry.1.push(idx);
                        if wake_tick != u64::MAX {
                            wake_vec.push(Reverse((wake_tick, idx)));
                        }
                        if base.internal_flag(
                            crate::entity::INTERNAL_FLAG_SLEEP_HAS_PROXIMITY,
                            Ordering::Relaxed,
                        ) {
                            let pos = base.pos.load();
                            self.add_proximity(idx, pos);
                        }
                        continue;
                    }
                }
            }
            if base.has_pending_sleep() {
                base.sleep_idx.store(u32::MAX, Ordering::Relaxed);
                entity.catch_up_sleep(current_tick);
            }
            let entity_chunk = base.chunk_pos.load();
            let is_active = match last_chunk {
                Some((prev, active)) if prev == entity_chunk => active,
                _ => {
                    let active = active_loaded_chunks.contains(&entity_chunk);
                    last_chunk = Some((entity_chunk, active));
                    active
                }
            };
            if !is_active {
                self.idle_indices.push(idx);
                continue;
            }
            if base.is_removed() {
                continue;
            }
            if let Some(sched) = entity.try_sleep_schedule(world, current_tick) {
                let packed_section = base.packed_section_pos.load(Ordering::Relaxed);
                let stripe = World::section_block_gen_stripe(packed_section) as u16;
                let current_gen = world.section_block_change_gen_by_stripe(usize::from(stripe));
                base.sleep_wake_tick
                    .store(sched.wake_tick, Ordering::Relaxed);
                base.sleep_block_gen.store(current_gen, Ordering::Relaxed);
                base.set_internal_flag(
                    crate::entity::INTERNAL_FLAG_SLEEP_HAS_PROXIMITY,
                    sched.player_proximity.is_some(),
                    Ordering::Relaxed,
                );
                base.sleep_idx
                    .store(u32::try_from(idx).unwrap_or(u32::MAX), Ordering::Relaxed);
                base.sleep_start_tick.store(current_tick, Ordering::Release);
                base.set_internal_flag(
                    crate::entity::INTERNAL_FLAG_SLEEPING,
                    true,
                    Ordering::Release,
                );
                self.is_sleeping[idx] = true;
                self.sleeping_count += 1;
                let entry = self
                    .stripe_buckets
                    .entry(stripe)
                    .or_insert_with(|| (current_gen, Vec::new()));
                entry.0 = current_gen;
                entry.1.push(idx);
                if sched.wake_tick != u64::MAX {
                    wake_vec.push(Reverse((sched.wake_tick, idx)));
                }
                if let Some(pos) = sched.player_proximity {
                    self.add_proximity(idx, pos);
                }
            } else {
                self.awake_indices.push(idx);
            }
        }
        self.stripe_buckets.retain(|_, (_, v)| !v.is_empty());
        self.wake_heap = BinaryHeap::from(wake_vec);

        self.last_block_gen = block_gen;
        self.last_wake_gen = world.entity_wake_gen.load(Ordering::Acquire);
        self.last_active_chunks_gen = active_chunks_gen;
        self.last_active_loaded_len = active_loaded_len;

        self.collect_outputs()
    }

    fn rebuild_without_sleeping(&mut self, active_loaded_chunks: &FxHashSet<Vector2<i32>>) {
        self.awake_indices.clear();
        self.idle_indices.clear();
        let mut last_chunk: Option<(Vector2<i32>, bool)> = None;
        for (idx, slot) in self.slots.iter().enumerate() {
            let Some(entity) = slot else {
                continue;
            };
            let entity_chunk = entity.get_entity().chunk_pos.load();
            let is_active = match last_chunk {
                Some((prev, active)) if prev == entity_chunk => active,
                _ => {
                    let active = active_loaded_chunks.contains(&entity_chunk);
                    last_chunk = Some((entity_chunk, active));
                    active
                }
            };
            if is_active {
                self.awake_indices.push(idx);
            } else {
                self.idle_indices.push(idx);
            }
        }
    }
}
