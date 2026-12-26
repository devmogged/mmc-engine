use super::channel::LevelChange;
use super::chunk_holder::ChunkHolder;
use super::chunk_state::{Chunk, StagedChunkEnum};
use super::dag::{DAG, EdgeKey, Node, NodeKey};
use super::generation_cache::{Cache, SurfaceBiomeNeighborhood};
use super::worker_logic::{RecvChunk, WriteRequest, io_read_work, io_write_work};
use super::{
    ChunkLevel, ChunkListener, ChunkLoading, ChunkPos, HashMapType, HashSetType, IOLock,
    LevelChannel,
};
use crate::chunk::io::Dirtiable;
use crate::generation::structure::native::{
    prepared::{Footprint, PreparedInput, read_decisions},
    prepared_floors_enabled,
};
use crate::level::{Level, LoadedChunkChange, SnapshotEpochs, SyncChunk};
use dashmap::DashMap;
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_util::math::vector2::Vector2;
use rustc_hash::FxBuildHasher;
use slotmap::Key;
use std::cmp::{Ordering, max};
use std::collections::{BinaryHeap, HashMap};
use std::mem::swap;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, trace, warn};

/// Minimum time between the dependency garbage collections that level changes cause. Level
/// changes arrive per ticket change, so this batches them to one tick.
const DEPENDENCY_GC_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TaskPriority {
    eff_level: i8,
    rev_stage: u8,
    x: i32,
    z: i32,
}

pub(crate) struct TaskHeapNode(TaskPriority, NodeKey);
impl PartialEq for TaskHeapNode {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl TaskHeapNode {
    #[cfg(test)]
    pub(crate) const fn node_key(&self) -> NodeKey {
        self.1
    }
}
impl Eq for TaskHeapNode {}
impl PartialOrd for TaskHeapNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TaskHeapNode {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0).reverse()
    }
}

enum BlockedStage {
    MissingBiome(Box<str>),
    FailedNoise(std::sync::Weak<crate::generation::generator::WorldGenerator>),
}

/// Watched-blocker index for generation tasks parked waiting on neighbor chunk data.
///
/// Each waiting task is indexed under a single missing neighbor chunk (`by_blocker`).
/// When that chunk arrives, only tasks watching it are woken; each woken task either
/// becomes ready or re-parks on its next missing neighbor, giving amortized O(1) wakeup
/// per chunk delivery instead of scanning all waiting tasks.
#[derive(Default)]
pub(crate) struct WaitingTaskIndex {
    blocker_of: HashMapType<NodeKey, ChunkPos>,
    by_blocker: HashMapType<ChunkPos, Vec<NodeKey>>,
}

impl WaitingTaskIndex {
    #[inline]
    fn contains(&self, task: NodeKey) -> bool {
        self.blocker_of.contains_key(&task)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.blocker_of.is_empty()
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.blocker_of
            .capacity()
            .saturating_add(self.by_blocker.capacity())
    }

    fn park(&mut self, task: NodeKey, missing_chunk: ChunkPos) {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.blocker_of.entry(task) {
            entry.insert(missing_chunk);
            self.by_blocker.entry(missing_chunk).or_default().push(task);
        }
    }

    fn repark(&mut self, task: NodeKey, missing_chunk: ChunkPos) {
        let prev = self.blocker_of.insert(task, missing_chunk);
        debug_assert!(prev.is_some());
        self.by_blocker.entry(missing_chunk).or_default().push(task);
    }

    fn remove(&mut self, task: NodeKey) -> bool {
        let Some(blocker) = self.blocker_of.remove(&task) else {
            return false;
        };
        if let std::collections::hash_map::Entry::Occupied(mut entry) =
            self.by_blocker.entry(blocker)
        {
            let waiters = entry.get_mut();
            if let Some(idx) = waiters.iter().position(|&k| k == task) {
                waiters.swap_remove(idx);
            }
            if waiters.is_empty() {
                entry.remove();
            }
        }
        true
    }

    fn take_blocked_on(&mut self, pos: ChunkPos) -> Option<Vec<NodeKey>> {
        self.by_blocker.remove(&pos)
    }

    fn shrink_to_fit(&mut self) {
        if self.blocker_of.is_empty() {
            self.by_blocker.clear();
        }
        self.blocker_of.shrink_to_fit();
        self.by_blocker.shrink_to_fit();
    }
}

pub struct GenerationSchedule {
    queue: BinaryHeap<TaskHeapNode>,
    graph: DAG,

    last_level: ChunkLevel,
    last_high_priority: Vec<ChunkPos>,
    send_level: Arc<LevelChannel>,

    public_chunk_map: Arc<DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>>,
    loaded_chunk_changes: Arc<crossbeam::queue::SegQueue<LoadedChunkChange>>,
    loaded_chunk_deltas: Arc<crossbeam::queue::SegQueue<LoadedChunkChange>>,
    loaded_chunks_gen: Arc<std::sync::atomic::AtomicU64>,
    snapshot_epochs: Arc<SnapshotEpochs>,
    before_chunk_unload: Arc<std::sync::OnceLock<Box<crate::level::BeforeChunkUnload>>>,
    chunks_with_scheduled_ticks: Arc<dashmap::DashSet<Vector2<i32>, FxBuildHasher>>,
    chunk_map: HashMap<ChunkPos, ChunkHolder>,
    unload_chunks: HashSetType<ChunkPos>,

    /// Tasks that are graph-ready (`in_degree` == 0) but cannot yet run because
    /// one or more of their required neighbor chunks haven't been delivered yet.
    /// Parked under their first missing neighbor and woken by `wake_waiting_for_chunk()`.
    waiting_for_chunks: WaitingTaskIndex,
    // Retain the last valid stage until the missing biome or failed generator changes.
    blocked_stages: HashMapType<NodeKey, BlockedStage>,

    io_lock: IOLock,
    running_task_count: u16,
    running_gen_count: u16,
    max_in_flight: u16,
    queue_dirty: bool,
    /// A level change lowered a target stage, so some dependencies may no longer be needed.
    dependency_gc_pending: bool,
    last_dependency_gc: Instant,
    recv_chunk: crossbeam::channel::Receiver<(ChunkPos, RecvChunk)>,
    io_read: tokio::sync::mpsc::Sender<Vec<ChunkPos>>,
    io_write: tokio::sync::mpsc::Sender<WriteRequest>,
    send_chunk: crossbeam::channel::Sender<(ChunkPos, RecvChunk)>,
    listener: Arc<ChunkListener>,
    lighting_config: LightingEngineConfig,
    elide_untouched_chunks: bool,
    last_unload: std::time::Instant,
    heap_trim_pending: bool,
    last_heap_trim: std::time::Instant,
    generation_pool: Arc<rayon::ThreadPool>,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn reclaim_os_heap() {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }
    // SAFETY: `malloc_trim(0)` is a thread-safe glibc extension that releases
    // unused heap pages across arenas back to the OS via `madvise(MADV_DONTNEED)`.
    unsafe {
        let _ = malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub const fn reclaim_os_heap() {}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn reclaim_os_heap_throttled() {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    static START: OnceLock<Instant> = OnceLock::new();
    static LAST_TRIM_MS: AtomicU64 = AtomicU64::new(0);

    let now_ms = START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1;
    let prev = LAST_TRIM_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(prev) >= 500
        && LAST_TRIM_MS
            .compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        reclaim_os_heap();
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub const fn reclaim_os_heap_throttled() {}

static SHARED_GENERATION_POOL: std::sync::OnceLock<Arc<rayon::ThreadPool>> =
    std::sync::OnceLock::new();

impl GenerationSchedule {
    fn publish_chunk(&self, pos: ChunkPos, chunk: SyncChunk) -> Option<SyncChunk> {
        let has_ticks = chunk.block_ticks.has_ticks() || chunk.fluid_ticks.has_ticks();
        let previous = self
            .snapshot_epochs
            .transition(pos, || self.public_chunk_map.insert(pos, chunk));
        if has_ticks {
            self.chunks_with_scheduled_ticks.insert(pos);
        }
        if previous.is_none() {
            self.loaded_chunk_changes
                .push(LoadedChunkChange::Loaded(pos));
            self.loaded_chunk_deltas
                .push(LoadedChunkChange::Loaded(pos));
            self.loaded_chunks_gen
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        previous
    }

    fn downgrade_chunk(&self, pos: ChunkPos, holder: &mut ChunkHolder) {
        let _admission = self.snapshot_epochs.begin_eviction(pos);
        // A downgraded holder can be saved without becoming public again. World saves
        // can no longer reach its live inventories once it leaves the public map.
        if let Some(snapshot) = self.before_chunk_unload.get() {
            let chunk = self.public_chunk_map.get(&pos).map(|entry| entry.clone());
            // Snapshot outside both the map guard and the snapshot epoch lock.
            if let Some(chunk) = chunk {
                snapshot(&chunk);
            }
        }
        self.snapshot_epochs
            .transition(pos, || self.unpublish_chunk(pos));
        holder.public = false;
    }

    fn unpublish_chunk(&self, pos: ChunkPos) -> Option<SyncChunk> {
        let removed = self.public_chunk_map.remove(&pos).map(|(_, chunk)| chunk);
        if removed.is_some() {
            self.loaded_chunk_changes
                .push(LoadedChunkChange::Unloaded(pos));
            self.loaded_chunk_deltas
                .push(LoadedChunkChange::Unloaded(pos));
            self.loaded_chunks_gen
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        removed
    }

    pub fn create(
        io_read_thread_count: usize,
        level: Arc<Level>,
        level_channel: Arc<LevelChannel>,
        listener: Arc<ChunkListener>,
        thread_tracker: &mut Vec<thread::JoinHandle<()>>,
    ) {
        let (send_chunk, recv_chunk) = crossbeam::channel::unbounded();

        let (send_read_io, recv_read_io) = tokio::sync::mpsc::channel(io_read_thread_count + 5);
        let recv_read_io = Arc::new(tokio::sync::Mutex::new(recv_read_io));

        let (send_write_io, recv_write_io) = tokio::sync::mpsc::channel(500);

        let io_lock = level.block_io_lock.clone();

        for _ in 0..io_read_thread_count {
            let fut = io_read_work(
                recv_read_io.clone(),
                send_chunk.clone(),
                level.clone(),
                io_lock.clone(),
            );
            if let Some(handle) = level.rt_handle.get() {
                level.chunk_system_tasks.spawn_on(fut, handle);
            } else {
                level.chunk_system_tasks.spawn(fut);
            }
        }

        let write_fut = io_write_work(recv_write_io, level.clone(), io_lock.clone());
        if let Some(handle) = level.rt_handle.get() {
            level.chunk_system_tasks.spawn_on(write_fut, handle);
        } else {
            level.chunk_system_tasks.spawn(write_fut);
        }

        let cpus = thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let gen_threads = (cpus / 2).clamp(2, 16);
        let generation_pool = SHARED_GENERATION_POOL
            .get_or_init(|| {
                Arc::new(
                    rayon::ThreadPoolBuilder::new()
                        .num_threads(gen_threads)
                        .thread_name(|i| format!("ChunkGen-{i}"))
                        .start_handler(|_| {
                            #[cfg(target_os = "linux")]
                            {
                                unsafe extern "C" {
                                    fn setpriority(which: i32, who: u32, prio: i32) -> i32;
                                }
                                // SAFETY: `setpriority(PRIO_PROCESS=0, who=0, prio=10)` lowers only the current worker thread niceness.
                                unsafe {
                                    let _ = setpriority(0, 0, 10);
                                }
                            }
                        })
                        .build()
                        .expect("Failed to build Chunk Generation ThreadPool"),
                )
            })
            .clone();
        let max_in_flight = (gen_threads * 2) as u16;

        let level_sched = level;
        let lighting_config = level_sched.lighting_config;
        let handle = thread::Builder::new()
            .name("Schedule".to_string())
            .spawn(move || {
                let scheduler = Self {
                    queue: BinaryHeap::new(),
                    graph: DAG::default(),
                    last_level: ChunkLevel::default(),
                    last_high_priority: Vec::new(),
                    send_level: level_channel,
                    public_chunk_map: level_sched.loaded_chunks.clone(),
                    loaded_chunk_changes: level_sched.loaded_chunk_changes.clone(),
                    loaded_chunk_deltas: level_sched.loaded_chunk_deltas.clone(),
                    loaded_chunks_gen: level_sched.loaded_chunks_gen.clone(),
                    snapshot_epochs: level_sched.snapshot_epochs.clone(),
                    before_chunk_unload: level_sched.before_chunk_unload.clone(),
                    chunks_with_scheduled_ticks: level_sched.chunks_with_scheduled_ticks.clone(),
                    unload_chunks: HashSetType::default(),
                    waiting_for_chunks: WaitingTaskIndex::default(),
                    blocked_stages: HashMapType::default(),
                    io_lock,
                    running_task_count: 0,
                    running_gen_count: 0,
                    max_in_flight,
                    queue_dirty: false,
                    dependency_gc_pending: false,
                    last_dependency_gc: Instant::now(),
                    recv_chunk,
                    io_read: send_read_io,
                    io_write: send_write_io,
                    send_chunk,
                    listener,
                    chunk_map: HashMap::default(),
                    lighting_config,
                    elide_untouched_chunks: level_sched.elide_untouched_chunks,
                    last_unload: std::time::Instant::now(),
                    heap_trim_pending: false,
                    last_heap_trim: std::time::Instant::now()
                        .checked_sub(std::time::Duration::from_secs(5))
                        .unwrap_or_else(std::time::Instant::now),
                    generation_pool,
                };
                scheduler.work(&level_sched);
            })
            .expect("Failed to spawn Scheduler Thread");

        thread_tracker.push(handle);
    }

    fn apply_lighting_override(&self, chunk: &SyncChunk) {
        match self.lighting_config {
            LightingEngineConfig::Full => {
                let mut engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for section in &mut engine.block_light {
                    section.fill(15);
                }
                for section in &mut engine.sky_light {
                    section.fill(15);
                }
                chunk.dirty.store(true, Relaxed);
            }
            LightingEngineConfig::Dark => {
                let mut engine = chunk
                    .light_engine
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for section in &mut engine.block_light {
                    section.fill(0);
                }
                for section in &mut engine.sky_light {
                    section.fill(0);
                }
                chunk.dirty.store(true, Relaxed);
            }
            LightingEngineConfig::Default => {}
        }
    }

    pub(crate) fn calc_priority(
        last_level: &ChunkLevel,
        last_high_priority: &[ChunkPos],
        pos: ChunkPos,
        stage: StagedChunkEnum,
    ) -> TaskPriority {
        let stage_radius = match stage {
            StagedChunkEnum::Full => 0,
            StagedChunkEnum::Spawn => 1,
            StagedChunkEnum::Lighting => 2,
            StagedChunkEnum::Features => 3,
            StagedChunkEnum::Carvers
            | StagedChunkEnum::Surface
            | StagedChunkEnum::Noise
            | StagedChunkEnum::StructureReferences
            | StagedChunkEnum::StructureStart => 4,
            StagedChunkEnum::Biomes | StagedChunkEnum::Empty | StagedChunkEnum::None => 5,
        };
        let rev_stage = u8::MAX - (stage as u8);
        let base_level = *last_level.get(&pos).unwrap_or(&ChunkLoading::MAX_LEVEL);
        if base_level == ChunkLoading::MAX_LEVEL {
            let is_outer_dep = matches!(stage, StagedChunkEnum::Empty | StagedChunkEnum::Biomes)
                && (-1..=1)
                    .any(|dx| (-1..=1).any(|dz| last_level.contains_key(&pos.add_raw(dx, dz))));
            let eff_level = if is_outer_dep {
                ChunkLoading::MAX_LEVEL - stage_radius
            } else {
                127
            };
            return TaskPriority {
                eff_level,
                rev_stage,
                x: pos.x,
                z: pos.y,
            };
        }
        let eff_level = base_level.saturating_sub(stage_radius);
        if !last_high_priority.is_empty() {
            for i in last_high_priority {
                let dst = max((i.x - pos.x).abs(), (i.y - pos.y).abs());
                if dst <= StagedChunkEnum::FULL_RADIUS
                    && stage <= StagedChunkEnum::FULL_DEPENDENCIES[dst as usize]
                {
                    return TaskPriority {
                        eff_level: eff_level
                            .saturating_sub(100)
                            .saturating_add((dst as i8).saturating_sub(stage_radius).max(0)),
                        rev_stage,
                        x: pos.x,
                        z: pos.y,
                    };
                }
            }
        }
        TaskPriority {
            eff_level,
            rev_stage,
            x: pos.x,
            z: pos.y,
        }
    }

    fn sort_queue(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        let graph = &self.graph;
        let last_level = &self.last_level;
        let last_high_priority = &self.last_high_priority;
        let tasks: Vec<_> = self
            .queue
            .drain()
            .filter_map(|mut i| {
                let node = graph.nodes.get(i.1)?;
                i.0 = Self::calc_priority(last_level, last_high_priority, node.pos, node.stage);
                Some(i)
            })
            .collect();
        self.queue = BinaryHeap::from(tasks);
    }

    /// TODO: will remove at some point
    fn restore_ready_tasks(
        graph: &mut DAG,
        queue: &mut BinaryHeap<TaskHeapNode>,
        chunk_map: &HashMap<ChunkPos, ChunkHolder>,
        last_level: &ChunkLevel,
        last_high_priority: &[ChunkPos],
        waiting_for_chunks: &WaitingTaskIndex,
        blocked_stages: &HashMapType<NodeKey, BlockedStage>,
    ) -> usize {
        debug_assert!(queue.is_empty());

        let mut to_drop = Vec::new();
        let mut ready = Vec::new();

        for (key, node) in &graph.nodes {
            if node.stage == StagedChunkEnum::None
                || node.in_flight
                || waiting_for_chunks.contains(key)
                || blocked_stages.contains_key(&key)
            {
                continue;
            }

            let Some(holder) = chunk_map.get(&node.pos) else {
                to_drop.push(key);
                continue;
            };

            let effective_target = holder.target_stage.max(holder.dependency_stage);
            if holder.current_stage >= node.stage
                || holder.tasks[node.stage as usize] != key
                || node.stage > effective_target
            {
                to_drop.push(key);
                continue;
            }

            if node.in_degree == 0 && !node.in_queue {
                ready.push((key, node.pos, node.stage));
            }
        }

        for key in to_drop {
            let Some(old) = graph.nodes.remove(key) else {
                continue;
            };
            let mut edge = old.edge;
            while !edge.is_null() {
                let Some(cur) = graph.edges.remove(edge) else {
                    break;
                };
                if let Some(target_node) = graph.nodes.get_mut(cur.to)
                    && target_node.in_degree > 0
                {
                    target_node.in_degree -= 1;
                    if target_node.in_degree == 0 && !target_node.in_queue && !target_node.in_flight
                    {
                        target_node.in_queue = true;
                        queue.push(TaskHeapNode(
                            Self::calc_priority(
                                last_level,
                                last_high_priority,
                                target_node.pos,
                                target_node.stage,
                            ),
                            cur.to,
                        ));
                    }
                }
                edge = cur.next;
            }
        }

        for (key, pos, stage) in ready {
            if let Some(node) = graph.nodes.get_mut(key)
                && node.in_degree == 0
                && !node.in_queue
            {
                node.in_queue = true;
                queue.push(TaskHeapNode(
                    Self::calc_priority(last_level, last_high_priority, pos, stage),
                    key,
                ));
            }
        }

        queue.len()
    }

    /// Ensure that the dependency chain for `req_stage` exists on `holder` (for chunk at
    /// `chunk_pos`) and wire it to depend on `dependency_task`.
    ///
    /// Bumps `holder.dependency_stage` (NOT `target_stage`) to at least `req_stage` so
    /// that neighbor chunks pulled in as generation dependencies are not discarded before
    /// their dependency is satisfied. `target_stage` is left alone so the level-change
    /// bookkeeping invariant (`old_stage == holder.target_stage`) is never violated.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ensure_dependency_chain(
        graph: &mut DAG,
        queue: &mut BinaryHeap<TaskHeapNode>,
        last_level: &ChunkLevel,
        last_high_priority: &[ChunkPos],
        dependency_task: NodeKey,
        chunk_pos: ChunkPos,
        holder: &mut ChunkHolder,
        req_stage: StagedChunkEnum,
    ) -> [bool; StagedChunkEnum::COUNT] {
        while !holder.occupied_by.is_null() {
            let Some(edge) = graph.edges.get(holder.occupied_by) else {
                holder.occupied_by = EdgeKey::null();
                break;
            };
            if graph.nodes.contains_key(edge.to) {
                break;
            }
            let next = edge.next;
            graph.edges.remove(holder.occupied_by);
            holder.occupied_by = next;
        }
        let already_head = !holder.occupied_by.is_null()
            && graph
                .edges
                .get(holder.occupied_by)
                .is_some_and(|e| e.to == dependency_task);
        if !already_head {
            // Insert occupied_by edge head
            holder.occupied_by = graph.edges.insert(crate::chunk_system::dag::Edge::new(
                dependency_task,
                holder.occupied_by,
            ));
        }

        if !holder.occupied.is_null() {
            graph.add_edge(holder.occupied, dependency_task);
        }

        // Bump dependency_stage so this chunk's IO/generation tasks are scheduled and
        // kept alive even if target_stage is None (outside player view radius).
        // We deliberately do NOT touch target_stage — that field is owned by resort_work
        // and must match the level-change bookkeeping or the debug_assert will fire.
        if holder.dependency_stage < req_stage {
            holder.dependency_stage = req_stage;
        }

        // Effective target is the max of what the player wants and what dependencies need.
        let effective_target = holder.target_stage.max(holder.dependency_stage);
        let mut newly_created = [false; StagedChunkEnum::COUNT];

        // Create any missing tasks from current_stage+1 up to effective_target.
        // We do this even when current_stage >= req_stage, because dependency_stage may
        // require tasks beyond req_stage that haven't been created yet.
        if holder.current_stage < effective_target {
            let empty = StagedChunkEnum::Empty as usize;
            let start = (holder.current_stage as usize + 1).max(empty);
            let end = effective_target as u8 as usize;

            for (i, flag) in newly_created[start..=end].iter_mut().enumerate() {
                let stage_i = start + i;
                if holder.tasks[stage_i].is_null() {
                    let new_node = graph
                        .nodes
                        .insert(Node::new(chunk_pos, StagedChunkEnum::from(stage_i as u8)));
                    holder.tasks[stage_i] = new_node;
                    *flag = true;
                    if !holder.occupied.is_null() {
                        graph.add_edge(holder.occupied, new_node);
                    }
                }
            }

            for stage_i in start..=end {
                if !newly_created[stage_i] {
                    continue;
                }
                let cur = holder.tasks[stage_i];

                if stage_i > empty {
                    let prev = holder.tasks[stage_i - 1];
                    if !prev.is_null() {
                        graph.add_edge(prev, cur);
                    }
                }
                if stage_i < end {
                    let next = holder.tasks[stage_i + 1];
                    if !next.is_null() && !newly_created[stage_i + 1] {
                        graph.add_edge(cur, next);
                    }
                }
            }

            // Queue the entry task (lowest unblocked stage)
            let entry_task = holder.tasks[start];
            if !entry_task.is_null()
                && let Some(n) = graph.nodes.get_mut(entry_task)
                && n.in_degree == 0
                && !n.in_queue
            {
                n.in_queue = true;
                queue.push(TaskHeapNode(
                    Self::calc_priority(
                        last_level,
                        last_high_priority,
                        chunk_pos,
                        StagedChunkEnum::from(start as u8),
                    ),
                    entry_task,
                ));
            }
        }

        // If req_stage is already satisfied, dependency_task doesn't need to wait —
        // it was only blocked on `occupied` (handled above) and the stage itself is done.
        // Do NOT add an edge here: tasks[req_stage] is null (completed and dropped).
        if holder.current_stage >= req_stage {
            return newly_created;
        }

        // Wire req_stage task → dependency_task so dependency_task can't run until
        // this chunk reaches req_stage. tasks[req_stage] is guaranteed non-null here:
        // effective_target >= req_stage (we just set dependency_stage = req_stage) and
        // current_stage < req_stage, so the task was created in the loop above (or
        // already existed).
        let req_end = req_stage as u8 as usize;
        let ano_task = holder.tasks[req_end];
        debug_assert!(
            !ano_task.is_null(),
            "holder.tasks[req_stage] must not be null before adding edge"
        );
        graph.add_edge(ano_task, dependency_task);

        newly_created
    }

    fn first_missing_chunk(&self, pos: ChunkPos, stage: StagedChunkEnum) -> Option<ChunkPos> {
        let read_radius = stage.get_read_radius();
        for dx in -read_radius..=read_radius {
            for dy in -read_radius..=read_radius {
                let neighbor = pos.add_raw(dx, dy);
                if self
                    .chunk_map
                    .get(&neighbor)
                    .is_none_or(|h| h.chunk.is_none())
                {
                    return Some(neighbor);
                }
            }
        }
        None
    }

    fn wake_waiting_for_chunk(&mut self, arrived_pos: ChunkPos) {
        let Some(candidates) = self.waiting_for_chunks.take_blocked_on(arrived_pos) else {
            return;
        };
        let mut stale = Vec::new();
        let mut now_ready = Vec::new();

        for node_key in candidates {
            if !self.waiting_for_chunks.contains(node_key) {
                continue;
            }
            let Some(node) = self.graph.nodes.get(node_key) else {
                self.waiting_for_chunks.remove(node_key);
                continue;
            };
            let Some(holder) = self.chunk_map.get(&node.pos) else {
                self.waiting_for_chunks.remove(node_key);
                stale.push(node_key);
                continue;
            };
            let effective_target = holder.target_stage.max(holder.dependency_stage);
            if holder.current_stage >= node.stage
                || holder.tasks[node.stage as usize] != node_key
                || node.stage > effective_target
            {
                self.waiting_for_chunks.remove(node_key);
                stale.push(node_key);
                continue;
            }

            if let Some(next_missing) = self.first_missing_chunk(node.pos, node.stage) {
                self.waiting_for_chunks.repark(node_key, next_missing);
            } else {
                self.waiting_for_chunks.remove(node_key);
                if node.in_degree == 0 {
                    now_ready.push(node_key);
                }
            }
        }

        for node_key in stale {
            self.drop_node(node_key);
        }

        for node_key in now_ready {
            if let Some(n) = self.graph.nodes.get_mut(node_key)
                && n.in_degree == 0
                && !n.in_queue
            {
                n.in_queue = true;
                let priority =
                    Self::calc_priority(&self.last_level, &self.last_high_priority, n.pos, n.stage);
                self.queue.push(TaskHeapNode(priority, node_key));
            }
        }
    }

    /// Idle safety sweep for any tasks parked in `waiting_for_chunks` when no tasks are in flight.
    fn check_waiting_tasks(&mut self) {
        if self.waiting_for_chunks.is_empty() {
            return;
        }

        let mut now_ready: Vec<NodeKey> = Vec::new();
        let mut stale: Vec<NodeKey> = Vec::new();

        let waiting_keys: Vec<NodeKey> =
            self.waiting_for_chunks.blocker_of.keys().copied().collect();
        for node_key in waiting_keys {
            let Some(node) = self.graph.nodes.get(node_key) else {
                self.waiting_for_chunks.remove(node_key);
                continue;
            };

            let Some(holder) = self.chunk_map.get(&node.pos) else {
                self.waiting_for_chunks.remove(node_key);
                stale.push(node_key);
                continue;
            };

            let effective_target = holder.target_stage.max(holder.dependency_stage);
            if holder.current_stage >= node.stage
                || holder.tasks[node.stage as usize] != node_key
                || node.stage > effective_target
            {
                self.waiting_for_chunks.remove(node_key);
                stale.push(node_key);
                continue;
            }

            if self.first_missing_chunk(node.pos, node.stage).is_none() && node.in_degree == 0 {
                self.waiting_for_chunks.remove(node_key);
                now_ready.push(node_key);
            }
        }

        for node_key in stale {
            self.drop_node(node_key);
        }

        for node_key in now_ready {
            if let Some(n) = self.graph.nodes.get_mut(node_key)
                && n.in_degree == 0
                && !n.in_queue
            {
                n.in_queue = true;
                let priority =
                    Self::calc_priority(&self.last_level, &self.last_high_priority, n.pos, n.stage);
                self.queue.push(TaskHeapNode(priority, node_key));
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    fn resort_work(&mut self, new_data: (Option<LevelChange>, Option<Vec<ChunkPos>>)) -> bool {
        if new_data.0.is_none() && new_data.1.is_none() {
            return false;
        }
        if let Some(high_priority) = new_data.1 {
            self.last_high_priority = high_priority;
            self.queue_dirty = true;
        }
        let Some(new_level) = new_data.0 else {
            return false;
        };
        for (pos, level) in new_level.1 {
            if level >= ChunkLoading::MAX_LEVEL {
                self.last_level.remove(&pos);
            } else {
                self.last_level.insert(pos, level);
            }
        }
        let mut worklist: std::collections::VecDeque<(ChunkPos, StagedChunkEnum, NodeKey)> =
            std::collections::VecDeque::new();

        for (pos, (old_stage, new_stage)) in new_level.0 {
            debug_assert_ne!(old_stage, new_stage);
            debug_assert_eq!(
                new_stage,
                StagedChunkEnum::level_to_stage(
                    *self
                        .last_level
                        .get(&pos)
                        .unwrap_or(&ChunkLoading::MAX_LEVEL)
                )
            );
            let mut holder = self.chunk_map.remove(&pos).unwrap_or_default();
            debug_assert_eq!(holder.target_stage, old_stage);
            if new_stage < old_stage {
                self.dependency_gc_pending = true;
            }
            holder.target_stage = new_stage;
            if holder.refused {
                if new_stage == StagedChunkEnum::None {
                    if holder.dependency_stage != StagedChunkEnum::None {
                        let has_valid_task = self.graph.prune_edge_chain(&mut holder.occupied_by);
                        if !has_valid_task {
                            holder.dependency_stage = StagedChunkEnum::None;
                        }
                    }
                    if holder.dependency_stage != StagedChunkEnum::None {
                        self.chunk_map.insert(pos, holder);
                    }
                } else {
                    self.listener
                        .fail_single_chunk_listeners(pos, "Chunk has an unsupported DataVersion");
                    self.chunk_map.insert(pos, holder);
                }
                continue;
            }

            // Effective target is what we actually need to schedule tasks up to.
            let effective_old = old_stage.max(holder.dependency_stage);
            let effective_new = new_stage.max(holder.dependency_stage);

            if effective_old > effective_new {
                for i in (effective_new.max(holder.current_stage) as usize + 1)
                    ..=(effective_old as usize)
                {
                    let task = &mut holder.tasks[i];
                    if !task.is_null() {
                        let is_in_flight = self.graph.nodes.get(*task).is_some_and(|n| n.in_flight);
                        if !is_in_flight {
                            self.drop_node(*task);
                            *task = NodeKey::null();
                        }
                    }
                }
                if holder.public && new_stage < StagedChunkEnum::Full {
                    self.downgrade_chunk(pos, &mut holder);
                }
                if new_stage == StagedChunkEnum::None {
                    if holder.dependency_stage != StagedChunkEnum::None {
                        let has_valid_task = self.graph.prune_edge_chain(&mut holder.occupied_by);
                        if !has_valid_task {
                            holder.dependency_stage = StagedChunkEnum::None;
                        }
                    }
                    if holder.dependency_stage == StagedChunkEnum::None {
                        self.unload_chunks.insert(pos);
                    }
                }
            } else {
                if old_stage == StagedChunkEnum::None {
                    self.unload_chunks.remove(&pos);
                }
                if new_stage == StagedChunkEnum::Full
                    && holder.current_stage == StagedChunkEnum::Full
                    && !holder.public
                {
                    holder.public = true;
                    match holder.chunk.as_ref().expect("chunk exists") {
                        Chunk::Level(chunk) => {
                            self.apply_lighting_override(chunk);
                            self.publish_chunk(pos, chunk.clone());
                            self.listener.process_new_chunk(pos, chunk);
                        }
                        Chunk::Proto(_) => panic!(),
                    }
                }
                for i in (effective_old.max(holder.current_stage) as u8 + 1)..=(effective_new as u8)
                {
                    let task = &mut holder.tasks[i as usize];
                    if task.is_null() {
                        *task = self.graph.nodes.insert(Node::new(pos, i.into()));
                        if !holder.occupied.is_null() {
                            self.graph.add_edge(holder.occupied, *task);
                        }
                    }
                    let task = *task;
                    if i > 1 {
                        let stage = StagedChunkEnum::from(i);
                        let dependency = stage.get_direct_dependencies();
                        let radius = stage.get_direct_radius();
                        self.unload_chunks.remove(&pos);
                        let req_stage = dependency[0];
                        let newly_created = Self::ensure_dependency_chain(
                            &mut self.graph,
                            &mut self.queue,
                            &self.last_level,
                            &self.last_high_priority,
                            task,
                            pos,
                            &mut holder,
                            req_stage,
                        );
                        for (stage_i, &created) in newly_created.iter().enumerate() {
                            if created && stage_i > 1 {
                                let stage = StagedChunkEnum::from(stage_i as u8);
                                let dependency = stage.get_direct_dependencies();
                                let radius = stage.get_direct_radius();
                                let cur_task = holder.tasks[stage_i];
                                for r in 1..=(radius as u8) {
                                    let neighbor_req = dependency[r as usize];
                                    for &(ndx, ndz) in
                                        pumpkin_data::chunk_view_lut::get_chebyshev_ring(r)
                                    {
                                        let neighbor_pos = pos.add_raw(ndx as i32, ndz as i32);
                                        worklist.push_back((neighbor_pos, neighbor_req, cur_task));
                                    }
                                }
                            }
                        }

                        for r in 1..=(radius as u8) {
                            let req_stage = dependency[r as usize];
                            for &(dx, dz) in pumpkin_data::chunk_view_lut::get_chebyshev_ring(r) {
                                let new_pos = pos.add_raw(dx as i32, dz as i32);
                                self.unload_chunks.remove(&new_pos);
                                worklist.push_back((new_pos, req_stage, task));
                            }
                        }
                    }
                    let node = self.graph.nodes.get_mut(task).expect("node exists");
                    if node.in_degree == 0 && !node.in_queue {
                        node.in_queue = true;
                        self.queue.push(TaskHeapNode(
                            Self::calc_priority(
                                &self.last_level,
                                &self.last_high_priority,
                                pos,
                                node.stage,
                            ),
                            task,
                        ));
                    }
                }
            }
            self.chunk_map.insert(pos, holder);
        }

        self.extend_generation_dependencies(worklist);
        self.queue_dirty = true;
        true
    }

    fn extend_generation_dependencies(
        &mut self,
        mut worklist: std::collections::VecDeque<(ChunkPos, StagedChunkEnum, NodeKey)>,
    ) {
        while let Some((pos, req_stage, dep_task)) = worklist.pop_front() {
            self.unload_chunks.remove(&pos);
            let mut holder = self.chunk_map.remove(&pos).unwrap_or_default();
            let newly_created = Self::ensure_dependency_chain(
                &mut self.graph,
                &mut self.queue,
                &self.last_level,
                &self.last_high_priority,
                dep_task,
                pos,
                &mut holder,
                req_stage,
            );
            for (stage_i, &created) in newly_created.iter().enumerate() {
                if created && stage_i > 1 {
                    let stage = StagedChunkEnum::from(stage_i as u8);
                    let dependency = stage.get_direct_dependencies();
                    let radius = stage.get_direct_radius();
                    let cur_task = holder.tasks[stage_i];
                    for r in 1..=(radius as u8) {
                        let neighbor_req = dependency[r as usize];
                        for &(dx, dz) in pumpkin_data::chunk_view_lut::get_chebyshev_ring(r) {
                            let neighbor_pos = pos.add_raw(dx as i32, dz as i32);
                            worklist.push_back((neighbor_pos, neighbor_req, cur_task));
                        }
                    }
                }
            }
            self.chunk_map.insert(pos, holder);
        }
    }

    fn prepared_reads(&self, pos: ChunkPos) -> impl Iterator<Item = &Arc<Footprint>> {
        self.chunk_map
            .get(&pos)
            .and_then(|holder| holder.chunk.as_ref())
            .and_then(|chunk| match chunk {
                Chunk::Proto(chunk) if chunk.stage == StagedChunkEnum::Carvers => {
                    chunk.prepared_terrain.as_deref()
                }
                _ => None,
            })
            .into_iter()
            .flat_map(|terrain| terrain.entries.values().map(|(footprint, _)| footprint))
    }

    fn wait_for_prepared_reads(&mut self, pos: ChunkPos, task: NodeKey) -> bool {
        let mut missing: HashSetType<ChunkPos> = self
            .prepared_reads(pos)
            .flat_map(|f| f.chunks())
            .filter(|p| {
                self.chunk_map
                    .get(p)
                    .is_none_or(|h| h.current_stage < StagedChunkEnum::Carvers || h.chunk.is_none())
            })
            .collect();
        if missing.is_empty() {
            return false;
        }
        if let Some(node) = self.graph.nodes.get_mut(task) {
            node.in_flight = false;
        }
        self.extend_generation_dependencies(
            missing
                .drain()
                .map(|position| (position, StagedChunkEnum::Carvers, task))
                .collect(),
        );
        true
    }

    fn fill_prepared_reads(&self, pos: ChunkPos, cache: &mut Cache) {
        for footprint in self.prepared_reads(pos) {
            let input = PreparedInput::gather(footprint, |source| {
                match self.chunk_map.get(&source).and_then(|h| h.chunk.as_ref()) {
                    Some(Chunk::Proto(chunk)) => (
                        chunk
                            .prepared_decisions
                            .iter()
                            .find_map(|d| d.matching(footprint)),
                        chunk
                            .prepared_terrain
                            .as_ref()
                            .and_then(|map| map.fragment(footprint)),
                    ),
                    Some(Chunk::Level(chunk)) => (
                        read_decisions(
                            &chunk
                                .preserved_tags
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner),
                        )
                        .iter()
                        .find_map(|d| d.matching(footprint)),
                        None,
                    ),
                    None => (None, None),
                }
            });
            if let Some(input) = input {
                cache
                    .prepared_floors
                    .get_or_insert_with(Default::default)
                    .insert(footprint.id, input);
            }
        }
    }

    fn recompute_dependency_stages(&mut self) {
        let mut required: HashMapType<ChunkPos, StagedChunkEnum> = HashMapType::default();
        let mut worklist: Vec<(ChunkPos, StagedChunkEnum)> = self
            .chunk_map
            .iter()
            .filter(|(_, holder)| holder.target_stage != StagedChunkEnum::None)
            .map(|(pos, holder)| (*pos, holder.target_stage))
            .collect();

        while let Some((pos, req)) = worklist.pop() {
            let entry = required.entry(pos).or_insert(StagedChunkEnum::None);
            if *entry >= req {
                continue;
            }
            let start = *entry as u8 + 1;
            *entry = req;
            if prepared_floors_enabled()
                && start <= StagedChunkEnum::Features as u8
                && req >= StagedChunkEnum::Features
            {
                worklist.extend(
                    self.prepared_reads(pos)
                        .flat_map(|f| f.chunks())
                        .filter(|&read| read != pos)
                        .map(|read| (read, StagedChunkEnum::Carvers)),
                );
            }

            // Only expand the stages that were not already accounted for.
            for i in start..=(req as u8) {
                let stage = StagedChunkEnum::from(i);
                let radius = stage.get_direct_radius();
                if radius == 0 {
                    continue;
                }
                let dependencies = stage.get_direct_dependencies();
                for r in 1..=(radius as u8) {
                    let req = dependencies[r as usize];
                    for &(dx, dz) in pumpkin_data::chunk_view_lut::get_chebyshev_ring(r) {
                        let neighbor = pos.add_raw(dx as i32, dz as i32);
                        worklist.push((neighbor, req));
                    }
                }
            }
        }

        let mut nodes_to_drop = Vec::new();
        let mut newly_unused = Vec::new();
        for (pos, holder) in &mut self.chunk_map {
            let new_dependency = required.get(pos).copied().unwrap_or(StagedChunkEnum::None);
            if new_dependency >= holder.dependency_stage {
                continue;
            }
            holder.dependency_stage = new_dependency;

            let effective_target = holder.target_stage.max(new_dependency);
            for (i, &task) in holder
                .tasks
                .iter()
                .enumerate()
                .skip(effective_target as usize + 1)
            {
                if !task.is_null() {
                    nodes_to_drop.push((*pos, i, task));
                }
            }
            if effective_target == StagedChunkEnum::None {
                newly_unused.push(*pos);
            }
        }
        self.unload_chunks.extend(newly_unused);

        for (pos, index, task) in nodes_to_drop {
            if self
                .graph
                .nodes
                .get(task)
                .is_some_and(|node| node.in_flight)
            {
                continue;
            }
            self.drop_node(task);
            if let Some(holder) = self.chunk_map.get_mut(&pos) {
                holder.tasks[index] = NodeKey::null();
            }
        }

        if !self.queue_dirty {
            self.purge_dropped_queue_entries();
        }
    }

    /// Drop heap entries whose node has been cancelled. They are skipped when popped,
    /// but a saturated queue is never drained, so without this the heap keeps every
    /// cancelled task of every chunk the player has flown past and `sort_queue` gets
    /// slower on each level change.
    fn purge_dropped_queue_entries(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        let graph = &self.graph;
        let tasks: Vec<_> = self
            .queue
            .drain()
            .filter(|task| graph.nodes.contains_key(task.1))
            .collect();
        self.queue = BinaryHeap::from(tasks);
    }

    fn garbage_collect_dependencies(&mut self) {
        self.dependency_gc_pending = false;
        self.last_dependency_gc = Instant::now();
        self.recompute_dependency_stages();

        // Garbage collect stranded dependencies and empty holders
        let mut stranded = Vec::new();
        let mut empty_holders = Vec::new();

        for (pos, holder) in &self.chunk_map {
            if holder.target_stage == StagedChunkEnum::None {
                if holder.dependency_stage != StagedChunkEnum::None {
                    stranded.push(*pos);
                } else if holder.current_stage == StagedChunkEnum::None
                    && holder.chunk.is_none()
                    && holder.occupied.is_null()
                    && holder.tasks.iter().all(Key::is_null)
                    && !holder.public
                {
                    empty_holders.push(*pos);
                }
            }
        }

        for pos in stranded {
            let holder = self.chunk_map.get_mut(&pos).expect("holder exists");
            if !holder.occupied.is_null() && self.graph.nodes.contains_key(holder.occupied) {
                continue;
            }

            let has_valid_task = self.graph.prune_edge_chain(&mut holder.occupied_by);
            if !has_valid_task {
                holder.dependency_stage = StagedChunkEnum::None;
                self.unload_chunks.insert(pos);
            }
        }

        for pos in empty_holders {
            if let Some(mut holder) = self.chunk_map.remove(&pos) {
                self.graph.drop_edge_chain(holder.occupied_by);
                holder.occupied_by = EdgeKey::null();
            }
        }
        for holder in self.chunk_map.values_mut() {
            if !holder.occupied_by.is_null() {
                self.graph.prune_edge_chain(&mut holder.occupied_by);
            }
        }
        if self.chunk_map.capacity() > self.chunk_map.len().saturating_mul(2).max(2048) {
            self.chunk_map.shrink_to_fit();
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one pass over the stage; splitting it would scatter shared state"
    )]
    fn process_unload_queue(&mut self, level: &Level) {
        if self.unload_chunks.is_empty() {
            return;
        }
        self.heap_trim_pending = true;

        let hook = level.chunk_save_hook();

        let mut unload_chunks = HashSetType::default();
        swap(&mut unload_chunks, &mut self.unload_chunks);
        let mut chunks = Vec::with_capacity(unload_chunks.len());
        for pos in unload_chunks {
            let Some(mut holder) = self.chunk_map.remove(&pos) else {
                continue;
            };
            if holder.target_stage != StagedChunkEnum::None
                || holder.dependency_stage != StagedChunkEnum::None
            {
                self.chunk_map.insert(pos, holder);
                continue;
            }
            if !holder.occupied.is_null() {
                self.chunk_map.insert(pos, holder);
                self.unload_chunks.insert(pos);
                continue;
            }

            // Keep the reservation check and unpublication atomic without
            // changing the order of task cleanup and the unload notification.
            let finishing = holder.public.then(|| {
                level
                    .finishing_veins
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
            if finishing
                .as_ref()
                .is_some_and(|reserved| reserved.contains(&pos))
            {
                self.chunk_map.insert(pos, holder);
                self.unload_chunks.insert(pos);
                continue;
            }

            for task in holder.tasks {
                if !task.is_null() {
                    let is_in_flight = self.graph.nodes.get(task).is_some_and(|n| n.in_flight);
                    if !is_in_flight {
                        self.drop_node(task);
                    }
                }
            }

            self.graph.drop_edge_chain(holder.occupied_by);
            holder.occupied_by = EdgeKey::null();

            let _admission = holder
                .public
                .then(|| self.snapshot_epochs.begin_eviction(pos));
            if holder.public
                && let Some(Chunk::Level(chunk)) = &holder.chunk
                && let Some(snapshot) = self.before_chunk_unload.get()
            {
                snapshot(chunk);
            }
            drop(finishing);

            // Publish queue admission before a snapshot reader can observe the
            // chunk as dormant. The reader waits for this write, not generation.
            self.snapshot_epochs.transition(pos, || {
                if holder.public {
                    self.unpublish_chunk(pos);
                }
                let Some(chunk) = holder.chunk else {
                    return;
                };
                let dirty = match &chunk {
                    Chunk::Level(chunk) => {
                        if let Some(hook) = hook.as_ref() {
                            hook.before_chunk_save(chunk, true);
                        }
                        chunk.is_dirty()
                            && (!self.elide_untouched_chunks || chunk.is_modified_since_gen())
                    }
                    Chunk::Proto(proto) => {
                        !self.elide_untouched_chunks
                            && !matches!(
                                proto.stage,
                                StagedChunkEnum::Empty | StagedChunkEnum::None
                            )
                    }
                };
                if dirty {
                    let mut data = self
                        .io_lock
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *data.entry(pos).or_insert(0) += 1;
                    chunks.push((pos, chunk));
                }
            });
        }
        if chunks.is_empty() {
            return;
        }
        if let Err(e) = self.io_write.blocking_send(WriteRequest::Chunks(chunks)) {
            if let WriteRequest::Chunks(chunks) = &e.0 {
                super::worker_logic::release_chunk_writes(
                    &self.io_lock,
                    chunks.iter().map(|(pos, _)| *pos),
                );
            }
            error!(
                "Failed to send chunks to io write thread during save (may have shut down): {:?}",
                e
            );
        }
    }

    fn save_all_chunk(&mut self, save_proto_chunk: bool, level: &Level) {
        let mut chunks = Vec::with_capacity(self.chunk_map.len());
        let hook = level.chunk_save_hook();

        for (pos, holder) in &mut self.chunk_map {
            if let Some(chunk) = &holder.chunk {
                if let Chunk::Level(sync_chunk) = chunk
                    && let Some(hook) = hook.as_ref()
                {
                    hook.before_chunk_save(sync_chunk, false);
                }
                let should_save = match chunk {
                    Chunk::Level(sync_chunk) => {
                        sync_chunk.is_dirty()
                            && (!self.elide_untouched_chunks || sync_chunk.is_modified_since_gen())
                    }
                    Chunk::Proto(proto) => {
                        !self.elide_untouched_chunks
                            && save_proto_chunk
                            && !matches!(
                                proto.stage,
                                crate::chunk_system::chunk_state::StagedChunkEnum::Empty
                                    | crate::chunk_system::chunk_state::StagedChunkEnum::None
                            )
                    }
                };

                if should_save {
                    let chunk_to_save = match chunk {
                        Chunk::Level(sync_chunk) => Chunk::Level(sync_chunk.clone()),
                        Chunk::Proto(_) => holder.chunk.take().expect("proto chunk exists"),
                    };
                    self.snapshot_epochs.transition(*pos, || {
                        let mut data = self
                            .io_lock
                            .0
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *data.entry(*pos).or_insert(0) += 1;
                    });
                    chunks.push((*pos, chunk_to_save));
                }
            }
        }

        if chunks.is_empty() {
            return;
        }

        info!(
            "Saving {} chunks (collected from {} holders)...",
            chunks.len(),
            self.chunk_map.len()
        );

        if let Err(e) = self.io_write.blocking_send(WriteRequest::Chunks(chunks)) {
            if let WriteRequest::Chunks(chunks) = &e.0 {
                super::worker_logic::release_chunk_writes(
                    &self.io_lock,
                    chunks.iter().map(|(pos, _)| *pos),
                );
            }
            error!("Failed to send chunks to io write thread: {:?}", e);
        }
    }

    fn park_stage(
        &mut self,
        pos: ChunkPos,
        stage: StagedChunkEnum,
        reason: BlockedStage,
        chunk: Option<Chunk>,
    ) {
        if let Some(holder) = self.chunk_map.get_mut(&pos) {
            holder.chunk = chunk;
            let task = holder.tasks[stage as usize];
            if let Some(node) = self.graph.nodes.get_mut(task) {
                node.in_flight = false;
                self.blocked_stages.insert(task, reason);
            }
            let occupied = std::mem::replace(&mut holder.occupied, NodeKey::null());
            self.drop_node(occupied);
        }
    }

    fn retry_blocked_stages(&mut self, level: &Level) {
        self.blocked_stages.retain(|&task, reason| {
            let Some(node) = self.graph.nodes.get_mut(task) else {
                return false;
            };
            let blocked = match reason {
                BlockedStage::MissingBiome(name) => crate::biome::custom::id(name).is_none(),
                BlockedStage::FailedNoise(generator) => level
                    .world_gen_if_initialized()
                    .is_some_and(|current| std::ptr::eq(generator.as_ptr(), Arc::as_ptr(&current))),
            };
            if blocked {
                return true;
            }
            if node.in_degree == 0 && !node.in_queue {
                node.in_queue = true;
                self.queue.push(TaskHeapNode(
                    Self::calc_priority(
                        &self.last_level,
                        &self.last_high_priority,
                        node.pos,
                        node.stage,
                    ),
                    task,
                ));
            }
            false
        });

        if self.blocked_stages.is_empty() || !self.listener.has_pending_requests() {
            return;
        }
        // Release requests for blocked chunks and their dependants without generating replacements.
        let mut pending: Vec<_> = self.blocked_stages.keys().copied().collect();
        let mut seen = HashSetType::default();
        let mut blocked = HashSetType::default();
        while let Some(task) = pending.pop() {
            let Some(node) = self.graph.nodes.get(task) else {
                continue;
            };
            if !seen.insert(task) {
                continue;
            }
            blocked.insert(node.pos);
            let mut edge = node.edge;
            while let Some(next) = self.graph.edges.get(edge) {
                pending.push(next.to);
                edge = next.next;
            }
        }
        self.listener.cancel_blocked(&blocked);
    }

    fn drop_node(&mut self, node: NodeKey) {
        self.blocked_stages.remove(&node);
        self.waiting_for_chunks.remove(node);
        let Some(old) = self.graph.nodes.remove(node) else {
            return;
        };
        let mut edge = old.edge;
        while !edge.is_null() {
            let cur = self.graph.edges.remove(edge).expect("edge exists");
            if let Some(node) = self.graph.nodes.get_mut(cur.to) {
                debug_assert!(node.in_degree >= 1);
                node.in_degree -= 1;
                if node.in_degree == 0
                    && !node.in_queue
                    && !self.blocked_stages.contains_key(&cur.to)
                    && !self.waiting_for_chunks.contains(cur.to)
                {
                    self.queue.push(TaskHeapNode(
                        Self::calc_priority(
                            &self.last_level,
                            &self.last_high_priority,
                            node.pos,
                            node.stage,
                        ),
                        cur.to,
                    ));
                    node.in_queue = true;
                }
            }
            edge = cur.next;
        }
    }

    fn drop_satisfied_tasks(&mut self, holder: &mut ChunkHolder, stage: StagedChunkEnum) {
        // A neighboring generation cache may already have advanced this holder past the
        // returning task's stage. Drop every scheduled task satisfied by the returned data,
        // including that task's stale in-flight node.
        for task in &mut holder.tasks[(StagedChunkEnum::None as usize + 1)..=(stage as usize)] {
            if !task.is_null() {
                self.drop_node(*task);
                *task = NodeKey::null();
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    fn receive_chunk(&mut self, pos: ChunkPos, data: RecvChunk) {
        match data {
            RecvChunk::IO(chunk) => {
                let mut holder = self.chunk_map.remove(&pos).expect("holder exists");
                if holder.chunk.is_some() {
                    warn!(
                        "receive_chunk(IO): holder already has chunk at {:?}; replacing",
                        pos
                    );
                }
                debug_assert_eq!(holder.current_stage, StagedChunkEnum::None);

                let stage = StagedChunkEnum::from(chunk.get_stage_id());
                self.drop_satisfied_tasks(&mut holder, stage);
                holder.current_stage = stage;
                debug_assert!(self.graph.nodes.contains_key(holder.occupied));
                self.drop_node(holder.occupied);
                holder.occupied = NodeKey::null();

                match &chunk {
                    Chunk::Level(data) => {
                        self.apply_lighting_override(data);
                        if holder.target_stage == StagedChunkEnum::Full {
                            let result = self.publish_chunk(pos, data.clone());
                            if result.is_some() {
                                warn!(
                                    "receive_chunk(IO): replacing existing public chunk at {:?}",
                                    pos
                                );
                            }
                            holder.public = true;
                            trace!(
                                "Notifying players: chunk {:?} loaded from disk (Full status)",
                                pos
                            );
                            self.listener.process_new_chunk(pos, data);
                        } else if holder.public {
                            self.downgrade_chunk(pos, &mut holder);
                        }
                    }
                    Chunk::Proto(_) => {
                        if holder.public {
                            debug!(
                                "Chunk {:?} downgraded to Proto for relighting, marking as non-public",
                                pos
                            );
                            self.downgrade_chunk(pos, &mut holder);
                        }
                    }
                }
                holder.chunk = Some(chunk);
                self.chunk_map.insert(pos, holder);

                // A new chunk arrived — unblock only tasks waiting on this chunk
                self.wake_waiting_for_chunk(pos);
            }
            RecvChunk::MissingCustomBiome(name) => {
                warn!("Chunk {pos:?} is waiting for custom biome {name}");
                self.park_stage(
                    pos,
                    StagedChunkEnum::Empty,
                    BlockedStage::MissingBiome(name),
                    None,
                );
            }
            RecvChunk::NoiseFailed(mut cache, generator) => {
                // Noise owns only the center. Retrying a fuel-exhausted worker immediately
                // would keep the scheduler busy and never release dependent requests.
                self.running_gen_count -= 1;
                warn!("Custom noise failed without a fallback at {pos:?}");
                self.park_stage(
                    pos,
                    StagedChunkEnum::Noise,
                    BlockedStage::FailedNoise(generator),
                    cache.chunks.pop(),
                );
            }
            RecvChunk::Generation(data) => {
                let returned_chunks = data.chunks.len();
                let mut dx = 0;
                let mut dy = 0;
                for chunk in data.chunks {
                    let new_pos = ChunkPos::new(data.x + dx, data.z + dy);
                    match chunk {
                        Chunk::Level(chunk) => {
                            let mut holder =
                                self.chunk_map.remove(&new_pos).expect("holder exists");
                            let stage = StagedChunkEnum::Full;
                            if new_pos == pos {
                                if holder.current_stage != StagedChunkEnum::Spawn {
                                    warn!(
                                        "receive_chunk(Level): holder at {:?} for pos {:?} expected {:?}; aligning",
                                        holder.current_stage,
                                        new_pos,
                                        StagedChunkEnum::Spawn
                                    );
                                    holder.current_stage = StagedChunkEnum::Spawn;
                                }
                                self.drop_satisfied_tasks(&mut holder, stage);
                                if self.graph.nodes.contains_key(holder.occupied) {
                                    self.drop_node(holder.occupied);
                                }
                                holder.current_stage = stage;

                                let was_public = holder.public;
                                self.apply_lighting_override(&chunk);
                                if holder.target_stage < StagedChunkEnum::Full {
                                    if was_public {
                                        self.downgrade_chunk(new_pos, &mut holder);
                                    }
                                    holder.chunk = Some(Chunk::Level(chunk));
                                } else {
                                    let public_chunk = chunk.clone();
                                    if was_public {
                                        self.publish_chunk(new_pos, public_chunk);
                                        info!(
                                            "Notifying players: regenerated chunk at {:?} (was already public)",
                                            new_pos
                                        );
                                        self.listener.process_new_chunk(new_pos, &chunk);
                                        holder.chunk = Some(Chunk::Level(chunk));
                                    } else {
                                        holder.chunk = Some(Chunk::Level(chunk));
                                        let result = self.publish_chunk(new_pos, public_chunk);
                                        holder.public = true;
                                        if result.is_some() {
                                            warn!(
                                                "public_chunk_map.insert returned existing chunk for {new_pos:?}"
                                            );
                                        }
                                        if let Some(pc) = self.public_chunk_map.get(&new_pos) {
                                            trace!(
                                                "Notifying players: new chunk at {:?} (generation complete)",
                                                new_pos
                                            );
                                            self.listener.process_new_chunk(new_pos, &pc);
                                        } else {
                                            error!(
                                                "CRITICAL: Failed to retrieve chunk {:?} from public_chunk_map immediately after insert!",
                                                new_pos
                                            );
                                        }
                                    }
                                }
                            } else {
                                self.drop_satisfied_tasks(&mut holder, stage);
                                holder.current_stage = stage;
                                holder.chunk = Some(Chunk::Level(chunk));
                            }

                            if !holder.occupied.is_null()
                                && self.graph.nodes.contains_key(holder.occupied)
                            {
                                self.drop_node(holder.occupied);
                            }
                            holder.occupied = NodeKey::null();

                            self.chunk_map.insert(new_pos, holder);
                        }
                        Chunk::Proto(chunk) => {
                            let mut holder =
                                self.chunk_map.remove(&new_pos).expect("holder exists");

                            let stage = StagedChunkEnum::from(chunk.stage_id());
                            self.drop_satisfied_tasks(&mut holder, stage);

                            if new_pos == pos {
                                debug_assert_ne!(holder.current_stage, StagedChunkEnum::None);
                                if self.graph.nodes.contains_key(holder.occupied) {
                                    self.drop_node(holder.occupied);
                                }
                                holder.current_stage = stage;
                            } else {
                                if holder.current_stage < stage {
                                    holder.current_stage = stage;
                                }
                                if !holder.occupied.is_null()
                                    && self.graph.nodes.contains_key(holder.occupied)
                                {
                                    self.drop_node(holder.occupied);
                                }
                            }

                            holder.occupied = NodeKey::null();
                            holder.chunk = Some(Chunk::Proto(chunk));
                            self.chunk_map.insert(new_pos, holder);
                        }
                    }
                    dy += 1;
                    if dy == data.size {
                        dy = 0;
                        dx += 1;
                    }
                }

                // Neighbor chunks returned to holders — unblock only tasks waiting on them
                let mut rx = 0;
                let mut ry = 0;
                for _ in 0..returned_chunks {
                    self.wake_waiting_for_chunk(ChunkPos::new(data.x + rx, data.z + ry));
                    ry += 1;
                    if ry == data.size {
                        ry = 0;
                        rx += 1;
                    }
                }
                self.running_gen_count -= 1;
            }
            RecvChunk::GenerationFailure {
                pos: fail_pos,
                stage,
                error,
            } => {
                if stage != StagedChunkEnum::Empty {
                    self.running_gen_count -= 1;
                }
                error!(
                    "Received generation failure notification for chunk {:?} at stage {:?}: {}",
                    fail_pos, stage, error
                );

                if let Some(mut holder) = self.chunk_map.remove(&pos) {
                    let target_stage = holder.target_stage;

                    if !holder.occupied.is_null() {
                        if self.graph.nodes.contains_key(holder.occupied) {
                            self.drop_node(holder.occupied);
                        }
                        holder.occupied = NodeKey::null();
                    }

                    for i in 0..holder.tasks.len() {
                        if !holder.tasks[i].is_null() {
                            self.drop_node(holder.tasks[i]);
                            holder.tasks[i] = NodeKey::null();
                        }
                    }

                    holder.current_stage = StagedChunkEnum::None;
                    holder.dependency_stage = StagedChunkEnum::None;
                    holder.chunk = None;

                    for i in (StagedChunkEnum::None as usize + 1)..=(target_stage as usize) {
                        let stage_enum = StagedChunkEnum::from(i as u8);
                        let task_node = Node::new(pos, stage_enum);
                        holder.tasks[i] = self.graph.nodes.insert(task_node);

                        if i > (StagedChunkEnum::None as usize + 1) {
                            self.graph.add_edge(holder.tasks[i - 1], holder.tasks[i]);
                        }
                    }

                    if target_stage > StagedChunkEnum::None {
                        let first_task = holder.tasks[StagedChunkEnum::None as usize + 1];
                        if let Some(node) = self.graph.nodes.get_mut(first_task) {
                            node.in_queue = true;
                        }
                        let mut priority = Self::calc_priority(
                            &self.last_level,
                            &self.last_high_priority,
                            pos,
                            StagedChunkEnum::from(1),
                        );
                        priority.eff_level = priority.eff_level.saturating_sub(50);
                        self.queue.push(TaskHeapNode(priority, first_task));
                    }

                    self.chunk_map.insert(pos, holder);

                    warn!(
                        "Chunk {:?} reset to None and re-queued for regeneration (target: {:?})",
                        pos, target_stage
                    );
                } else {
                    error!("Failed to find holder for failed chunk {:?}", pos);
                }
            }
            RecvChunk::UnsupportedVersion {
                pos: fail_pos,
                error,
            } => {
                error!(
                    "Refusing to load chunk {:?} (leaving stored chunk untouched): {}",
                    fail_pos, error
                );
                self.listener.fail_single_chunk_listeners(fail_pos, &error);
                if let Some(mut holder) = self.chunk_map.remove(&pos) {
                    if !holder.occupied.is_null() {
                        if self.graph.nodes.contains_key(holder.occupied) {
                            self.drop_node(holder.occupied);
                        }
                        holder.occupied = NodeKey::null();
                    }
                    for i in 0..holder.tasks.len() {
                        if !holder.tasks[i].is_null() {
                            self.waiting_for_chunks.remove(holder.tasks[i]);
                            self.drop_node(holder.tasks[i]);
                            holder.tasks[i] = NodeKey::null();
                        }
                    }
                    holder.current_stage = StagedChunkEnum::None;
                    holder.chunk = None;
                    holder.refused = true;
                    // Keep the holder while ticket bookkeeping still tracks a non-None stage.
                    if holder.target_stage != StagedChunkEnum::None
                        || holder.dependency_stage != StagedChunkEnum::None
                    {
                        self.chunk_map.insert(pos, holder);
                    }
                }
            }
        }
        self.running_task_count -= 1;
    }

    #[expect(clippy::too_many_lines)]
    fn work(mut self, level: &Arc<Level>) {
        debug!(
            "schedule thread start id: {:?} name: {}",
            thread::current().id(),
            thread::current().name().unwrap_or("unknown")
        );
        loop {
            if level.should_unload.swap(false, Relaxed) {
                self.garbage_collect_dependencies();
                self.process_unload_queue(level);
                // SlotMap retains its high-water capacity and dead `occupied_by` edges until
                // reset. Once no nodes or queued/in-flight tasks remain, clear stale holder keys
                // and drop the DAG even while chunks stay loaded.
                if self.queue.is_empty()
                    && self.waiting_for_chunks.is_empty()
                    && self.running_task_count == 0
                    && self.graph.nodes.is_empty()
                    && (self.graph.edges.capacity() > 0 || self.graph.nodes.capacity() > 0)
                {
                    for holder in self.chunk_map.values_mut() {
                        holder.occupied = NodeKey::null();
                        holder.occupied_by = EdgeKey::null();
                        holder.tasks = [NodeKey::null(); StagedChunkEnum::COUNT];
                    }
                    self.graph = DAG::default();
                }
                if self.chunk_map.is_empty()
                    && self.queue.is_empty()
                    && self.waiting_for_chunks.is_empty()
                    && self.unload_chunks.is_empty()
                    && self.running_task_count == 0
                    && (self.chunk_map.capacity() > 0
                        || self.queue.capacity() > 0
                        || self.waiting_for_chunks.capacity() > 0
                        || self.unload_chunks.capacity() > 0)
                {
                    self.chunk_map.shrink_to_fit();
                    self.queue.shrink_to_fit();
                    self.waiting_for_chunks.shrink_to_fit();
                    self.unload_chunks.shrink_to_fit();
                    self.generation_pool.spawn_broadcast(|_| {
                        crate::generation::noise::router::density_volume::clear_thread_local_density_pool();
                    });
                }
            }
            if level.should_save.swap(false, Relaxed) {
                self.save_all_chunk(false, level);
            }
            while let Some(reply) = level.flush_requests.pop() {
                self.save_all_chunk(false, level);
                if self
                    .io_write
                    .blocking_send(WriteRequest::Flush(reply))
                    .is_err()
                {
                    error!("Region writer stopped during manual save");
                }
            }
            if level.shut_down_chunk_system.load(Relaxed) {
                info!("Saving chunks before shutdown...");
                self.garbage_collect_dependencies();
                self.process_unload_queue(level);
                self.save_all_chunk(true, level);
                break;
            }

            // 1. Get latest world state (player moves, etc)
            let _ = self.resort_work(self.send_level.get());
            if self.dependency_gc_pending
                && self.last_dependency_gc.elapsed() >= DEPENDENCY_GC_INTERVAL
            {
                self.garbage_collect_dependencies();
            }

            // Process unload queue periodically (every 1 second) to batch writes together
            // and act as a brief memory cache if a player walks back into the chunk.
            // This must run even when the queue is empty: `garbage_collect_dependencies`
            // is what puts stale dependency holders into the queue in the first place.
            if self.last_unload.elapsed() >= std::time::Duration::from_secs(1) {
                self.garbage_collect_dependencies();
                self.process_unload_queue(level);
                if self.heap_trim_pending
                    && self.running_gen_count == 0
                    && self.last_heap_trim.elapsed() >= std::time::Duration::from_secs(2)
                {
                    if self.running_task_count == 0 {
                        if self.graph.nodes.is_empty() {
                            if !self.graph.edges.is_empty() {
                                for holder in self.chunk_map.values_mut() {
                                    holder.occupied_by = EdgeKey::null();
                                }
                            }
                            self.graph = DAG::default();
                        }
                        if self.queue.is_empty() && self.queue.capacity() > 64 {
                            self.queue.shrink_to_fit();
                        }
                        if self.waiting_for_chunks.is_empty()
                            && self.waiting_for_chunks.capacity() > 64
                        {
                            self.waiting_for_chunks.shrink_to_fit();
                        }
                        if self.unload_chunks.is_empty() && self.unload_chunks.capacity() > 64 {
                            self.unload_chunks.shrink_to_fit();
                        }
                        if self.chunk_map.capacity()
                            > self.chunk_map.len().saturating_mul(2).max(256)
                        {
                            self.chunk_map.shrink_to_fit();
                        }
                        level.evict_idle_io_caches();
                        if let Some(world_gen) = level.world_gen_if_initialized() {
                            world_gen.clear_transient_caches();
                        }
                        crate::generation::structure::template::global_cache().clear();
                        crate::generation::structure::structures::jigsaw::clear_template_pool_cache(
                        );
                        crate::generation::structure::template::processor::clear_processor_list_cache();
                        let clear_gen_tls = || {
                            crate::generation::noise::router::density_volume::clear_thread_local_density_pool();
                            crate::generation::noise::aquifer_sampler::clear_thread_local_aquifer_scratch();
                            crate::generation::carver::clear_thread_local_carving_mask();
                            crate::biome::clear_thread_local_biome_cache();
                        };
                        if let Some(pool) = SHARED_GENERATION_POOL.get() {
                            pool.broadcast(|_| clear_gen_tls());
                        }
                        clear_gen_tls();
                        super::generation_cache::clear_light_engine_pool();
                        crate::chunk::format::zstd::clear_compressor_pool();
                    }
                    reclaim_os_heap();
                    self.heap_trim_pending = false;
                    self.last_heap_trim = std::time::Instant::now();
                } else if self.heap_trim_pending
                    && self.last_heap_trim.elapsed() >= std::time::Duration::from_secs(5)
                {
                    level.evict_idle_io_caches();
                    reclaim_os_heap();
                    self.heap_trim_pending = false;
                    self.last_heap_trim = std::time::Instant::now();
                }
                self.retry_blocked_stages(level);
                self.last_unload = std::time::Instant::now();
            }

            // 2. Process all pending chunk results from workers
            while let Ok((pos, data)) = self.recv_chunk.try_recv() {
                self.receive_chunk(pos, data);
            }

            // 3. Re-sort if world state changed or new tasks added
            if self.queue_dirty {
                self.sort_queue();
                self.queue_dirty = false;
            }

            // 4. Process ready tasks in the queue (up to max_in_flight)
            let mut io_batch = Vec::with_capacity(16);
            'out2: loop {
                // Drain completed tasks before popping so newly unlocked higher-stage tasks
                // for closer chunks enter the priority queue immediately.
                while let Ok((pos, data)) = self.recv_chunk.try_recv() {
                    self.receive_chunk(pos, data);
                    if self.resort_work(self.send_level.get()) {
                        self.queue_dirty = true;
                        break 'out2;
                    }
                }

                let Some(task) = self.queue.pop() else {
                    break 'out2;
                };

                if level.shut_down_chunk_system.load(Relaxed) {
                    self.queue.push(task);
                    info!("Shutdown detected during task processing, saving chunks...");
                    self.save_all_chunk(true, level);
                    break 'out2;
                }

                // Cap total in-flight (CPU + IO) tasks so IO reads remain bounded while not
                // starving the CPU generation pool.
                if self.running_task_count >= self.max_in_flight + 64 {
                    self.queue.push(task);
                    break 'out2;
                }

                if let Some(node) = self.graph.nodes.get_mut(task.1) {
                    node.in_queue = false;
                    if node.in_degree != 0 || self.blocked_stages.contains_key(&task.1) {
                        continue;
                    }
                    if node.stage != StagedChunkEnum::Empty
                        && self.running_gen_count >= self.max_in_flight
                    {
                        node.in_queue = true;
                        self.queue.push(task);
                        break 'out2;
                    }
                    node.in_flight = true;
                    let node = node.clone();

                    // A chunk can be advanced as part of a neighboring task's write cache.
                    // In that case its queued node may survive even though the returned
                    // ProtoChunk has already reached this stage. Dispatching the stale node
                    // would run the same stage twice and trip ProtoChunk's stage invariant.
                    let actual_stage = self
                        .chunk_map
                        .get(&node.pos)
                        .and_then(|holder| holder.chunk.as_ref())
                        .map(Chunk::get_stage_id);
                    if actual_stage.is_some_and(|stage| stage >= node.stage as u8) {
                        if let Some(holder) = self.chunk_map.get_mut(&node.pos) {
                            holder.current_stage = holder
                                .current_stage
                                .max(StagedChunkEnum::from(actual_stage.expect("checked above")));
                            let task_slot = &mut holder.tasks[node.stage as usize];
                            if *task_slot == task.1 {
                                *task_slot = NodeKey::null();
                            }
                        }
                        self.drop_node(task.1);
                        continue;
                    }

                    // Cancel/drop task if chunk is out of range or no longer needed by any target/dependency
                    let effective_target = self
                        .chunk_map
                        .get(&node.pos)
                        .map_or(StagedChunkEnum::None, |h| {
                            h.target_stage.max(h.dependency_stage)
                        });

                    if node.stage > effective_target {
                        if let Some(holder) = self.chunk_map.get_mut(&node.pos) {
                            let task_slot = &mut holder.tasks[node.stage as usize];
                            if *task_slot == task.1 {
                                *task_slot = NodeKey::null();
                            }
                        }
                        self.drop_node(task.1);
                        continue;
                    }

                    if node.stage == StagedChunkEnum::Empty {
                        self.running_task_count += 1;
                        let holder = self.chunk_map.get_mut(&node.pos).expect("holder exists");
                        debug_assert!(holder.occupied.is_null());
                        debug_assert_eq!(holder.current_stage, StagedChunkEnum::None);
                        let occupy = self.graph.nodes.insert(Node::new(
                            ChunkPos::new(i32::MAX, i32::MAX),
                            StagedChunkEnum::None,
                        ));
                        let effective_target = holder.target_stage.max(holder.dependency_stage);
                        for &task in &holder.tasks
                            [(holder.current_stage as usize + 1)..=(effective_target as usize)]
                        {
                            self.graph.add_edge(occupy, task);
                        }
                        holder.occupied = occupy;

                        io_batch.push(node.pos);
                        if io_batch.len() >= 4
                            && self
                                .io_read
                                .blocking_send(std::mem::take(&mut io_batch))
                                .is_err()
                        {
                            info!("IO read thread closed, saving remaining chunks...");
                            self.save_all_chunk(true, level);
                            break 'out2;
                        }
                    } else {
                        // Send any pending IO batch before starting generation
                        if !io_batch.is_empty()
                            && self
                                .io_read
                                .blocking_send(std::mem::take(&mut io_batch))
                                .is_err()
                        {
                            info!("IO read thread closed, saving remaining chunks...");
                            self.save_all_chunk(true, level);
                            break 'out2;
                        }

                        let write_radius = node.stage.get_write_radius();

                        // Pre-validate that every chunk in the read area has its data present
                        // before we snapshot neighbors or swap the write area out.
                        if let Some(missing) = self.first_missing_chunk(node.pos, node.stage) {
                            if let Some(n) = self.graph.nodes.get_mut(task.1) {
                                n.in_queue = false;
                                n.in_flight = false;
                            }
                            self.waiting_for_chunks.park(task.1, missing);
                            continue;
                        }

                        let prepared =
                            node.stage == StagedChunkEnum::Features && prepared_floors_enabled();
                        if prepared && self.wait_for_prepared_reads(node.pos, task.1) {
                            continue;
                        }
                        let mut cache = Cache::new(
                            node.pos.x - write_radius,
                            node.pos.y - write_radius,
                            write_radius << 1 | 1,
                        );

                        if prepared {
                            self.fill_prepared_reads(node.pos, &mut cache);
                        }
                        if node.stage == StagedChunkEnum::Surface {
                            let mut neighborhood =
                                SurfaceBiomeNeighborhood::new(node.pos.x, node.pos.y);
                            for dx in -1..=1 {
                                for dz in -1..=1 {
                                    let holder = self
                                        .chunk_map
                                        .get(&node.pos.add_raw(dx, dz))
                                        .expect("surface biome dependency holder exists");
                                    let chunk = holder
                                        .chunk
                                        .as_ref()
                                        .expect("surface biome dependency is available");
                                    assert!(
                                        neighborhood.push_chunk(chunk),
                                        "surface biome dependency has an incomplete palette"
                                    );
                                }
                            }
                            cache.set_surface_biomes(neighborhood);
                        }

                        let occupy = self.graph.nodes.insert(Node::new(
                            ChunkPos::new(i32::MAX, i32::MAX),
                            StagedChunkEnum::None,
                        ));
                        let mut occupy_targets: rustc_hash::FxHashSet<NodeKey> =
                            rustc_hash::FxHashSet::default();

                        for dx in -write_radius..=write_radius {
                            for dy in -write_radius..=write_radius {
                                let new_pos = node.pos.add_raw(dx, dy);
                                let holder =
                                    self.chunk_map.get_mut(&new_pos).expect("holder exists");
                                let mut tmp = None;
                                swap(&mut tmp, &mut holder.chunk);
                                let Some(tmp) = tmp else {
                                    panic!(
                                        "Missing chunk for position {:?} while processing generation task for {:?} stage {:?}",
                                        new_pos, node.pos, node.stage
                                    )
                                };
                                match tmp {
                                    Chunk::Level(chunk) => {
                                        cache.chunks.push(Chunk::Level(chunk));
                                    }
                                    Chunk::Proto(chunk) => {
                                        cache.chunks.push(Chunk::Proto(chunk));
                                    }
                                }

                                debug_assert!(holder.occupied.is_null());

                                let mut cur_edge = holder.occupied_by;
                                let mut prev_edge = EdgeKey::null();
                                let mut change_head = None;
                                while !cur_edge.is_null() {
                                    let edge = self.graph.edges.get(cur_edge).expect("edge exists");
                                    if self.graph.nodes.contains_key(edge.to) {
                                        prev_edge = cur_edge;
                                        cur_edge = edge.next;
                                        if occupy_targets.insert(edge.to) {
                                            self.graph.add_edge(occupy, edge.to);
                                        }
                                    } else {
                                        let next = edge.next;
                                        self.graph.edges.remove(cur_edge);
                                        cur_edge = next;
                                        if prev_edge.is_null() {
                                            change_head = Some(next);
                                        } else {
                                            self.graph
                                                .edges
                                                .get_mut(prev_edge)
                                                .expect("edge exists")
                                                .next = next;
                                        }
                                    }
                                }
                                if let Some(next) = change_head {
                                    holder.occupied_by = next;
                                }

                                holder.occupied = occupy;
                            }
                        }

                        self.running_task_count += 1;
                        self.running_gen_count += 1;
                        self.heap_trim_pending = true;
                        let pos = node.pos;
                        let stage = node.stage;
                        let send_chunk = self.send_chunk.clone();
                        let level = level.clone();

                        self.generation_pool.spawn(move || {
                            let result = crate::chunk_system::worker_logic::run_generation(
                                pos, cache, stage, &level,
                            );
                            let _ = send_chunk.send((pos, result));
                        });
                    }
                }
            }

            // Flush any remaining IO batch
            if !io_batch.is_empty()
                && self
                    .io_read
                    .blocking_send(std::mem::take(&mut io_batch))
                    .is_err()
            {
                info!("IO read thread closed, saving remaining chunks...");
                self.save_all_chunk(true, level);
            }

            // 5. Wait for work or results
            if self.queue.is_empty() {
                if self.running_task_count > 0 {
                    match self.recv_chunk.recv_timeout(Duration::from_millis(5)) {
                        Ok((pos, data)) => {
                            self.receive_chunk(pos, data);
                            let _ = self.resort_work(self.send_level.get());
                        }
                        Err(crossbeam::channel::RecvTimeoutError::Timeout) => {
                            // Periodically check LevelChannel for new requests
                            let _ = self.resort_work(self.send_level.get());
                        }
                        Err(crossbeam::channel::RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    // No tasks in flight, check for any unblocked waiting tasks or stranded ready tasks
                    if self.dependency_gc_pending {
                        self.garbage_collect_dependencies();
                    }
                    self.check_waiting_tasks();
                    let restored = if self.queue.is_empty() {
                        Self::restore_ready_tasks(
                            &mut self.graph,
                            &mut self.queue,
                            &self.chunk_map,
                            &self.last_level,
                            &self.last_high_priority,
                            &self.waiting_for_chunks,
                            &self.blocked_stages,
                        )
                    } else {
                        0
                    };
                    if restored > 0 || !self.queue.is_empty() {
                        if restored > 0 {
                            debug!(
                                "Restored {restored} stranded ready chunk tasks to generation queue"
                            );
                        }
                        if self.queue_dirty {
                            self.sort_queue();
                            self.queue_dirty = false;
                        }
                        continue;
                    }
                    if self.blocked_stages.is_empty() {
                        debug_assert!(self.debug_check());
                    }
                    debug_assert_eq!(self.running_task_count, 0);
                    let changes = self.send_level.wait_and_get(level);
                    if matches!(changes, (None, None)) {
                        level.world_gen().trim_idle_workers();
                    }
                    let _ = self.resort_work(changes);
                }
                if self.queue_dirty {
                    self.sort_queue();
                    self.queue_dirty = false;
                }
            } else if self.running_gen_count >= self.max_in_flight
                || self.running_task_count >= self.max_in_flight + 64
            {
                // Queue has tasks, but we are at maximum in-flight capacity.
                // Wait for an in-flight worker to finish instead of busy-spinning.
                match self.recv_chunk.recv_timeout(Duration::from_millis(5)) {
                    Ok((pos, data)) => {
                        self.receive_chunk(pos, data);
                        let _ = self.resort_work(self.send_level.get());
                    }
                    Err(crossbeam::channel::RecvTimeoutError::Timeout) => {
                        let _ = self.resort_work(self.send_level.get());
                    }
                    Err(crossbeam::channel::RecvTimeoutError::Disconnected) => break,
                }
                if self.queue_dirty {
                    self.sort_queue();
                    self.queue_dirty = false;
                }
            }
        }
        info!(
            "schedule: waiting for {} generation tasks to finish",
            self.running_task_count
        );
        let mut wait_iterations = 0;
        let max_wait_iterations = 100; // 5 seconds max wait
        while self.running_task_count > 0 && wait_iterations < max_wait_iterations {
            if let Ok((pos, data)) = self.recv_chunk.try_recv() {
                self.receive_chunk(pos, data);
                wait_iterations = 0;
            } else {
                wait_iterations += 1;
                if wait_iterations % 20 == 0 {
                    warn!(
                        "Still waiting for {} tasks to complete (waited {}ms)",
                        self.running_task_count,
                        wait_iterations * 50
                    );
                }
                thread::sleep(Duration::from_millis(50));
            }
        }

        if self.running_task_count > 0 {
            warn!(
                "Cancelling {} in-flight generation tasks",
                self.running_task_count
            );
            let mut nodes_to_drop = Vec::new();

            for holder in self.chunk_map.values_mut() {
                for task in &mut holder.tasks {
                    if !task.is_null() {
                        nodes_to_drop.push(*task);
                        *task = NodeKey::null();
                    }
                }

                if !holder.occupied.is_null()
                    && let Some(node) = self.graph.nodes.get(holder.occupied)
                    && node.pos.x == i32::MAX
                    && node.pos.y == i32::MAX
                {
                    nodes_to_drop.push(holder.occupied);
                    holder.occupied = NodeKey::null();
                }

                self.graph.drop_edge_chain(holder.occupied_by);
                holder.occupied_by = EdgeKey::null();
            }

            for node_key in nodes_to_drop {
                self.drop_node(node_key);
            }

            self.running_task_count = 0;
            self.running_gen_count = 0;
        }

        drop(self.io_write);

        let unreleased_count = self.graph.nodes.len();
        if unreleased_count > 0 {
            warn!(
                "Cleaning up {} unreleased nodes from incomplete tasks",
                unreleased_count
            );
        }
        self.graph.edges.clear();
    }

    fn debug_check(&self) -> bool {
        if !self.graph.nodes.is_empty() {
            for (key, value) in &self.graph.nodes {
                error!("unrelease node {key:?}: {value:?}");
            }
            panic!("nodes count error");
        }
        for (pos, holder) in &self.chunk_map {
            for i in &holder.tasks {
                debug_assert!(i.is_null());
            }
            debug_assert_eq!(
                holder.target_stage,
                StagedChunkEnum::level_to_stage(
                    *self.last_level.get(pos).unwrap_or(&ChunkLoading::MAX_LEVEL)
                )
            );
            let effective = holder.target_stage.max(holder.dependency_stage);
            debug_assert!(holder.current_stage >= effective);
            debug_assert!(holder.occupied.is_null());
            if holder.current_stage != StagedChunkEnum::None {
                debug_assert_eq!(
                    holder.chunk.as_ref().expect("chunk exists").get_stage_id(),
                    holder.current_stage as u8
                );
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_missing_in_map(
        present: &HashSetType<ChunkPos>,
        pos: ChunkPos,
        radius: i32,
    ) -> Option<ChunkPos> {
        for dx in -radius..=radius {
            for dy in -radius..=radius {
                let neighbor = pos.add_raw(dx, dy);
                if !present.contains(&neighbor) {
                    return Some(neighbor);
                }
            }
        }
        None
    }

    #[test]
    fn watched_blocker_index_wakes_all_tasks_in_arbitrary_arrival_order() {
        let mut graph = DAG::default();
        let mut index = WaitingTaskIndex::default();
        let mut present = HashSetType::default();

        // Park a 10x10 grid of radius-1 tasks before any neighbor chunks exist.
        let mut task_positions = HashMapType::default();
        let mut removed_key = NodeKey::null();
        for x in 0..10 {
            for z in 0..10 {
                let pos = ChunkPos::new(x, z);
                let key = graph
                    .nodes
                    .insert(Node::new(pos, StagedChunkEnum::Features));
                if removed_key.is_null() {
                    removed_key = key;
                }
                task_positions.insert(key, pos);
                let missing = first_missing_in_map(&present, pos, 1);
                assert!(missing.is_some());
                if let Some(missing) = missing {
                    index.park(key, missing);
                }
            }
        }

        // Remove one task early to test eager `by_blocker` cleanup while other tasks remain parked.
        assert!(!removed_key.is_null());
        let removed_blocker = index.blocker_of.get(&removed_key).copied();
        assert!(removed_blocker.is_some());
        assert!(index.remove(removed_key));
        assert!(!index.contains(removed_key));
        if let Some(blocker) = removed_blocker {
            assert!(
                !index
                    .by_blocker
                    .get(&blocker)
                    .is_some_and(|waiters| waiters.contains(&removed_key))
            );
        }

        // Deliver every chunk in the covered (-1..=10)x(-1..=10) region in a scrambled order.
        let mut arrivals: Vec<ChunkPos> = (-1..=10)
            .flat_map(|x| (-1..=10).map(move |z| ChunkPos::new(x, z)))
            .collect();
        arrivals.sort_by_key(|p| (p.x * 31 + p.y * 17).rem_euclid(97));

        let mut woken = HashSetType::default();
        for arrived in arrivals {
            present.insert(arrived);
            if let Some(candidates) = index.take_blocked_on(arrived) {
                for key in candidates {
                    if !index.contains(key) {
                        continue;
                    }
                    let pos = task_positions[&key];
                    if let Some(next_missing) = first_missing_in_map(&present, pos, 1) {
                        assert_ne!(next_missing, arrived);
                        index.repark(key, next_missing);
                    } else {
                        assert!(index.remove(key));
                        assert!(woken.insert(key));
                    }
                }
            }
        }

        assert!(index.is_empty());
        assert_eq!(woken.len(), 99);
        assert!(!woken.contains(&removed_key));
        index.shrink_to_fit();
        assert!(index.by_blocker.is_empty());
    }
}
