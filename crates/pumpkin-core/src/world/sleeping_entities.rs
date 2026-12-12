use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    sync::{Arc, atomic::Ordering},
};

use pumpkin_util::math::{boundingbox::BoundingBox, vector2::Vector2, vector3::Vector3};
use rustc_hash::FxHashSet;

use crate::{
    entity::{EntityBase, player::Player},
    world::World,
};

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
/// Sleeping entities stay registered in `World::entities` and the spatial index so lookups,
/// pickups, hopper pulls, merges, commands, and explosions still see them, while `World::tick`
/// skips them completely until their scheduled `wake_tick`, a block change, a player entering
/// proximity, a chunk deactivation, or an explicit `Entity::wake_from_sleep()` event.
pub struct SleepingEntityScheduler {
    last_entities_ptr: usize,
    last_entities_len: usize,
    last_block_gen: u64,
    last_wake_gen: u64,
    last_active_chunks_gen: u64,
    last_active_loaded_len: usize,
    awake_indices: Vec<usize>,
    idle_indices: Vec<usize>,
    sleeping_indices: Vec<usize>,
    is_sleeping: Vec<bool>,
    sleep_stripe: Vec<u16>,
    sleep_block_gen: Vec<u64>,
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
    pub const fn new() -> Self {
        Self {
            last_entities_ptr: 0,
            last_entities_len: 0,
            last_block_gen: u64::MAX,
            last_wake_gen: u64::MAX,
            last_active_chunks_gen: u64::MAX,
            last_active_loaded_len: usize::MAX,
            awake_indices: Vec::new(),
            idle_indices: Vec::new(),
            sleeping_indices: Vec::new(),
            is_sleeping: Vec::new(),
            sleep_stripe: Vec::new(),
            sleep_block_gen: Vec::new(),
            wake_heap: BinaryHeap::new(),
            proximity_entries: Vec::new(),
            proximity_bounds: None,
        }
    }

    fn clear_sleep_structures(&mut self) {
        self.sleeping_indices.clear();
        self.is_sleeping.clear();
        self.sleep_stripe.clear();
        self.sleep_block_gen.clear();
        self.wake_heap.clear();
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
        let chunk_pos = base.chunk_pos.load();
        let stripe = World::chunk_block_gen_stripe(chunk_pos.x, chunk_pos.y);
        base.sleep_wake_tick
            .store(sched.wake_tick, Ordering::Relaxed);
        base.sleep_has_proximity
            .store(sched.player_proximity.is_some(), Ordering::Relaxed);
        base.sleep_start_tick.store(current_tick, Ordering::Release);
        base.sleeping.store(true, Ordering::Release);
        self.is_sleeping[idx] = true;
        self.sleep_stripe[idx] = stripe as u16;
        self.sleep_block_gen[idx] = world.chunk_block_change_gen_by_stripe(stripe);
        self.sleeping_indices.push(idx);
        if sched.wake_tick != u64::MAX {
            self.wake_heap.push(Reverse((sched.wake_tick, idx)));
        }
        if let Some(pos) = sched.player_proximity {
            self.add_proximity(idx, pos);
        }
    }

    fn wake_index(&mut self, idx: usize, entities: &[Arc<dyn EntityBase>], current_tick: u64) {
        if idx < self.is_sleeping.len() && self.is_sleeping[idx] {
            self.is_sleeping[idx] = false;
            entities[idx].catch_up_sleep(current_tick);
            self.awake_indices.push(idx);
        }
    }

    /// Prepares the `(awake_indices, idle_indices)` slices for the current tick.
    ///
    /// Returns `(&[usize], &[usize])` referencing indices into `entities`.
    /// When `allow_sleeping` is `false`, any currently sleeping entities are woken first
    /// and all active entities are returned in `awake_indices`.
    #[expect(clippy::too_many_lines)]
    pub fn prepare_tick(
        &mut self,
        world: &World,
        entities: &[Arc<dyn EntityBase>],
        active_loaded_chunks: &FxHashSet<Vector2<i32>>,
        players: &[Arc<Player>],
        current_tick: u64,
        allow_sleeping: bool,
    ) -> (&[usize], &[usize]) {
        let entities_ptr = entities.as_ptr().addr();
        let entities_len = entities.len();
        let block_gen = world.block_change_gen.load(Ordering::Relaxed);
        let wake_gen = world.entity_wake_gen.load(Ordering::Acquire);
        let active_chunks_gen = world.active_chunks_gen.load(Ordering::Relaxed);
        let active_loaded_len = active_loaded_chunks.len();

        if !allow_sleeping {
            if !self.sleeping_indices.is_empty() {
                for entity in entities {
                    if entity.get_entity().has_pending_sleep() {
                        entity.catch_up_sleep(current_tick);
                    }
                }
                self.clear_sleep_structures();
            }
            self.rebuild_without_sleeping(entities, active_loaded_chunks);
            self.last_entities_ptr = entities_ptr;
            self.last_entities_len = entities_len;
            self.last_block_gen = block_gen;
            self.last_wake_gen = world.entity_wake_gen.load(Ordering::Acquire);
            self.last_active_chunks_gen = active_chunks_gen;
            self.last_active_loaded_len = active_loaded_len;
            return (&self.awake_indices, &self.idle_indices);
        }

        let topology_same = entities_ptr == self.last_entities_ptr
            && entities_len == self.last_entities_len
            && active_chunks_gen == self.last_active_chunks_gen
            && active_loaded_len == self.last_active_loaded_len;

        if topology_same {
            let block_changed = block_gen != self.last_block_gen;
            // If an external event or a block change occurred, sweep `sleeping_indices` and wake
            // only entities whose chunk stripe's block_change_gen changed or that were explicitly woken.
            if (wake_gen != self.last_wake_gen || block_changed)
                && !self.sleeping_indices.is_empty()
            {
                let mut woke_any = false;
                let is_sleeping = &mut self.is_sleeping;
                let sleep_stripe = &self.sleep_stripe;
                let sleep_block_gen = &self.sleep_block_gen;
                let awake_indices = &mut self.awake_indices;
                self.sleeping_indices.retain(|&idx| {
                    if !is_sleeping[idx] {
                        return false;
                    }
                    let base = entities[idx].get_entity();
                    let stripe_changed = block_changed
                        && world.chunk_block_change_gen_by_stripe(usize::from(sleep_stripe[idx]))
                            != sleep_block_gen[idx];
                    if stripe_changed || !base.is_sleeping() || base.is_removed() {
                        is_sleeping[idx] = false;
                        entities[idx].catch_up_sleep(current_tick);
                        awake_indices.push(idx);
                        woke_any = true;
                        false
                    } else {
                        true
                    }
                });
                if woke_any && !self.proximity_entries.is_empty() {
                    let is_sleeping = &self.is_sleeping;
                    self.proximity_entries.retain(|&(idx, _)| is_sleeping[idx]);
                    self.recompute_proximity_bounds();
                }
            }
            self.last_block_gen = block_gen;

            // Pop any scheduled timer wakes due at or before `current_tick`.
            while let Some(&Reverse((wake_tick, _))) = self.wake_heap.peek() {
                if wake_tick > current_tick {
                    break;
                }
                if let Some(Reverse((_, idx))) = self.wake_heap.pop() {
                    self.wake_index(idx, entities, current_tick);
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
                    let mut woke_any = false;
                    let is_sleeping = &mut self.is_sleeping;
                    let awake_indices = &mut self.awake_indices;
                    self.proximity_entries.retain(|&(idx, pos)| {
                        if !is_sleeping[idx] {
                            woke_any = true;
                            return false;
                        }
                        if world.has_nearby_alive_player(pos, 8.5) {
                            is_sleeping[idx] = false;
                            entities[idx].catch_up_sleep(current_tick);
                            awake_indices.push(idx);
                            woke_any = true;
                            false
                        } else {
                            true
                        }
                    });
                    if woke_any {
                        self.recompute_proximity_bounds();
                    }
                }
            }

            // Try to put newly settled awake entities to sleep.
            // In steady state `awake_indices` is empty, so this does zero work.
            if !self.awake_indices.is_empty() {
                let mut write = 0usize;
                for read in 0..self.awake_indices.len() {
                    let idx = self.awake_indices[read];
                    let entity = &entities[idx];
                    let base = entity.get_entity();
                    if base.is_removed() {
                        continue;
                    }
                    if !active_loaded_chunks.contains(&base.chunk_pos.load()) {
                        self.idle_indices.push(idx);
                        continue;
                    }
                    if let Some(sched) = entity.try_sleep_schedule(world, current_tick) {
                        self.put_to_sleep(world, idx, entity, current_tick, sched);
                    } else {
                        self.awake_indices[write] = idx;
                        write += 1;
                    }
                }
                self.awake_indices.truncate(write);
            }

            self.last_wake_gen = world.entity_wake_gen.load(Ordering::Acquire);
            return (&self.awake_indices, &self.idle_indices);
        }

        // Rebuild indices when entity list, blocks, or active chunk set changed.
        // When only the entity list changed (e.g. despawns/merges), preserve already-sleeping
        // entities in place without waking or re-running `try_sleep_schedule`, avoiding p99
        // spikes and preserving `EntityTracker` sleep state.
        let preserve_sleep = block_gen == self.last_block_gen
            && active_chunks_gen == self.last_active_chunks_gen
            && active_loaded_len == self.last_active_loaded_len;
        self.awake_indices.clear();
        self.idle_indices.clear();
        self.clear_sleep_structures();
        self.is_sleeping.resize(entities_len, false);
        self.sleep_stripe.resize(entities_len, 0);
        self.sleep_block_gen.resize(entities_len, 0);

        let mut last_chunk: Option<(Vector2<i32>, bool)> = None;
        for (idx, entity) in entities.iter().enumerate() {
            let base = entity.get_entity();
            if preserve_sleep && base.is_sleeping() && !base.is_removed() {
                let wake_tick = base.sleep_wake_tick.load(Ordering::Relaxed);
                if wake_tick > current_tick {
                    let chunk_pos = base.chunk_pos.load();
                    let stripe = World::chunk_block_gen_stripe(chunk_pos.x, chunk_pos.y);
                    self.is_sleeping[idx] = true;
                    self.sleep_stripe[idx] = stripe as u16;
                    self.sleep_block_gen[idx] = world.chunk_block_change_gen_by_stripe(stripe);
                    self.sleeping_indices.push(idx);
                    if wake_tick != u64::MAX {
                        self.wake_heap.push(Reverse((wake_tick, idx)));
                    }
                    if base.sleep_has_proximity.load(Ordering::Relaxed) {
                        self.add_proximity(idx, base.pos.load());
                    }
                    continue;
                }
            }
            if base.has_pending_sleep() {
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
                self.put_to_sleep(world, idx, entity, current_tick, sched);
            } else {
                self.awake_indices.push(idx);
            }
        }

        self.last_entities_ptr = entities_ptr;
        self.last_entities_len = entities_len;
        self.last_block_gen = block_gen;
        self.last_wake_gen = world.entity_wake_gen.load(Ordering::Acquire);
        self.last_active_chunks_gen = active_chunks_gen;
        self.last_active_loaded_len = active_loaded_len;

        (&self.awake_indices, &self.idle_indices)
    }

    fn rebuild_without_sleeping(
        &mut self,
        entities: &[Arc<dyn EntityBase>],
        active_loaded_chunks: &FxHashSet<Vector2<i32>>,
    ) {
        self.awake_indices.clear();
        self.idle_indices.clear();
        let mut last_chunk: Option<(Vector2<i32>, bool)> = None;
        for (idx, entity) in entities.iter().enumerate() {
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
