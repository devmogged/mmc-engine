use pumpkin_util::math::vector2::Vector2;
use pumpkin_world::{chunk_system::ChunkLoading, level::Level};
use rustc_hash::{FxHashMap, FxHashSet};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ActivePlayerArea {
    pub center: Vector2<i32>,
    pub simulation_distance: i32,
}

#[derive(Default)]
pub(super) struct ActiveChunkTracker {
    pub players: FxHashMap<Uuid, ActivePlayerArea>,
    pub loaded_active_chunks: FxHashSet<Vector2<i32>>,
    pub pending_post_processing: FxHashSet<Vector2<i32>>,
    pub deferred_block_entity_migrations: FxHashSet<Vector2<i32>>,
    post_processing_neighbors: FxHashSet<Vector2<i32>>,
    pub unloaded_forced_entity_chunks: FxHashSet<Vector2<i32>>,
    pub dragon_arena_center: Option<Vector2<i32>>,
    pub last_forced_len: usize,
    pub last_game_test_len: usize,
    watcher_counts: FxHashMap<Vector2<i32>, u32>,
    forced_chunks: FxHashSet<Vector2<i32>>,
}

impl ActiveChunkTracker {
    /// An outer watched chunk can need a full neighbor beyond the view ticket
    /// before its generation updates can run. Only watched chunks request help,
    /// so the temporary border cannot recursively expand.
    pub(super) fn prepare_post_processing(&mut self, level: &Level) {
        if self.pending_post_processing.is_empty() && self.post_processing_neighbors.is_empty() {
            return;
        }
        let mut needed = FxHashSet::default();
        for &center in &self.pending_post_processing {
            if !level.is_chunk_watched(&center) || !level.is_chunk_loaded(&center) {
                continue;
            }
            for &(dx, dz) in pumpkin_data::chunk_view_lut::get_chebyshev_ring(1) {
                let pos = center.add_raw(i32::from(dx), i32::from(dz));
                if self.post_processing_neighbors.contains(&pos) || !level.is_chunk_loaded(&pos) {
                    needed.insert(pos);
                }
            }
        }
        if needed.is_empty() && self.post_processing_neighbors.is_empty() {
            return;
        }
        let mut loading = level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Retain each ticket through the update, even if the neighbor has just loaded.
        self.post_processing_neighbors.retain(|pos| {
            if needed.remove(pos) {
                return true;
            }
            loading.remove_ticket(*pos, ChunkLoading::FULL_CHUNK_LEVEL);
            false
        });
        for pos in needed {
            if loading
                .pos_level
                .get(&pos)
                .is_none_or(|&n| n > ChunkLoading::FULL_CHUNK_LEVEL)
            {
                loading.add_ticket(pos, ChunkLoading::FULL_CHUNK_LEVEL);
                self.post_processing_neighbors.insert(pos);
            }
        }
        loading.send_change();
    }

    fn add_chunk(
        &mut self,
        pos: Vector2<i32>,
        active_chunks: &mut FxHashSet<Vector2<i32>>,
        newly_active: &mut Vec<Vector2<i32>>,
    ) {
        let count = self.watcher_counts.entry(pos).or_default();
        *count += 1;
        if *count == 1 {
            active_chunks.insert(pos);
            newly_active.push(pos);
        }
    }

    fn remove_chunk(
        &mut self,
        pos: Vector2<i32>,
        active_chunks: &mut FxHashSet<Vector2<i32>>,
        newly_inactive: &mut Vec<Vector2<i32>>,
    ) {
        let Some(count) = self.watcher_counts.get_mut(&pos) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            self.watcher_counts.remove(&pos);
            self.loaded_active_chunks.remove(&pos);
            active_chunks.remove(&pos);
            newly_inactive.push(pos);
        }
    }

    fn add_area(
        &mut self,
        area: ActivePlayerArea,
        active_chunks: &mut FxHashSet<Vector2<i32>>,
        newly_active: &mut Vec<Vector2<i32>>,
    ) {
        let offsets = pumpkin_data::chunk_view_lut::get_chebyshev_square(
            area.simulation_distance.max(0) as u8,
        );
        for &(dx, dz) in offsets {
            self.add_chunk(
                area.center.add_raw(dx as i32, dz as i32),
                active_chunks,
                newly_active,
            );
        }
    }

    fn remove_area(
        &mut self,
        area: ActivePlayerArea,
        active_chunks: &mut FxHashSet<Vector2<i32>>,
        newly_inactive: &mut Vec<Vector2<i32>>,
    ) {
        let offsets = pumpkin_data::chunk_view_lut::get_chebyshev_square(
            area.simulation_distance.max(0) as u8,
        );
        for &(dx, dz) in offsets {
            self.remove_chunk(
                area.center.add_raw(dx as i32, dz as i32),
                active_chunks,
                newly_inactive,
            );
        }
    }

    pub fn update_player(
        &mut self,
        id: Uuid,
        area: ActivePlayerArea,
        active_chunks: &mut FxHashSet<Vector2<i32>>,
        newly_active: &mut Vec<Vector2<i32>>,
        newly_inactive: &mut Vec<Vector2<i32>>,
    ) {
        let previous = self.players.insert(id, area);
        match previous {
            None => self.add_area(area, active_chunks, newly_active),
            Some(previous) if previous != area => {
                let prev_offsets = pumpkin_data::chunk_view_lut::get_chebyshev_square(
                    previous.simulation_distance.max(0) as u8,
                );
                for &(dx, dz) in prev_offsets {
                    let pos = previous.center.add_raw(dx as i32, dz as i32);
                    if (pos.x - area.center.x).abs() > area.simulation_distance
                        || (pos.y - area.center.y).abs() > area.simulation_distance
                    {
                        self.remove_chunk(pos, active_chunks, newly_inactive);
                    }
                }
                let curr_offsets = pumpkin_data::chunk_view_lut::get_chebyshev_square(
                    area.simulation_distance.max(0) as u8,
                );
                for &(dx, dz) in curr_offsets {
                    let pos = area.center.add_raw(dx as i32, dz as i32);
                    if (pos.x - previous.center.x).abs() > previous.simulation_distance
                        || (pos.y - previous.center.y).abs() > previous.simulation_distance
                    {
                        self.add_chunk(pos, active_chunks, newly_active);
                    }
                }
            }
            Some(_) => {}
        }
    }

    pub fn remove_player(
        &mut self,
        id: Uuid,
        active_chunks: &mut FxHashSet<Vector2<i32>>,
        newly_inactive: &mut Vec<Vector2<i32>>,
    ) {
        if let Some(area) = self.players.remove(&id) {
            self.remove_area(area, active_chunks, newly_inactive);
        }
    }

    #[inline]
    pub fn is_forced(&self, pos: Vector2<i32>) -> bool {
        self.forced_chunks.contains(&pos)
    }

    pub fn sync_forced_chunks(
        &mut self,
        forced_chunks: &FxHashSet<Vector2<i32>>,
        active_chunks: &mut FxHashSet<Vector2<i32>>,
        newly_active: &mut Vec<Vector2<i32>>,
        newly_inactive: &mut Vec<Vector2<i32>>,
    ) {
        let removed: Vec<_> = self
            .forced_chunks
            .difference(forced_chunks)
            .copied()
            .collect();
        let added: Vec<_> = forced_chunks
            .difference(&self.forced_chunks)
            .copied()
            .collect();
        for pos in removed {
            self.forced_chunks.remove(&pos);
            self.unloaded_forced_entity_chunks.remove(&pos);
            self.remove_chunk(pos, active_chunks, newly_inactive);
        }
        for pos in added {
            self.forced_chunks.insert(pos);
            self.unloaded_forced_entity_chunks.insert(pos);
            self.add_chunk(pos, active_chunks, newly_active);
        }
    }
}
