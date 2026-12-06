use crate::chunk_system::{ChunkListener, ChunkLoading, GenerationSchedule, IOLock, LevelChannel};
use crate::entity_uuid_ledger::{EntityUuidLedger, SavedEntityUuidLocation, record_uuids};
use crate::generation::generator::WorldGenerator;
use crate::lighting::DynamicLightEngine;
use crate::world_info::data_files::read_world_gen_settings;
use crate::{
    chunk::{
        ChunkData, ChunkEntityData, ChunkReadingError,
        format::anvil::SingleChunkDataSerializer,
        io::{
            Dirtiable, FileIO, LoadedData,
            file_manager::{ChunkFileManager, LevelFileIO},
        },
        palette::has_random_ticking_fluid,
    },
    generation::{get_world_gen_with_overrides, worldgen_overrides::WorldgenOverrides},
    tick::{OrderedTick, ScheduledTick, TickPriority, order},
    world::WorldPortalExt,
};
use arc_swap::ArcSwap;
use crossbeam::queue::SegQueue;
use dashmap::{DashMap, Entry};
use pumpkin_config::{chunk::ChunkConfig, lighting::LightingEngineConfig, world::LevelConfig};
use pumpkin_data::biome::Biome;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::{Block, BlockStateId, block_state::has_random_ticks, fluid::Fluid};
use pumpkin_util::math::{position::BlockPos, vector2::Vector2};
use pumpkin_util::world_seed::Seed;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};
// use tokio::runtime::Handle;
use tokio::{
    select,
    sync::{
        MutexGuard,
        mpsc::{self, Receiver},
        oneshot,
    },
    task::JoinHandle,
};
use tokio_util::task::TaskTracker;

pub type SyncChunk = Arc<ChunkData>;
pub type SyncEntityChunk = Arc<ChunkEntityData>;
pub(crate) type BeforeChunkUnload = dyn Fn(&ChunkData) + Send + Sync;

/// Track publication changes only for positions with an outstanding snapshot
/// reader. The lock also orders publication and save-queue admission with the
/// reader's initial and final live-map checks. No lock is held across I/O.
#[derive(Default)]
pub(crate) struct SnapshotEpochs(Mutex<FxHashMap<Vector2<i32>, (usize, u64)>>);

impl SnapshotEpochs {
    pub(crate) fn transition<R>(&self, pos: Vector2<i32>, change: impl FnOnce() -> R) -> R {
        let mut epochs = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = change();
        if let Some((_, revision)) = epochs.get_mut(&pos) {
            *revision = revision.wrapping_add(1);
        }
        result
    }

    fn watch(&self, pos: Vector2<i32>) -> SnapshotWatch<'_> {
        let mut epochs = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        epochs.entry(pos).or_default().0 += 1;
        SnapshotWatch { epochs: self, pos }
    }
}

struct SnapshotWatch<'a> {
    epochs: &'a SnapshotEpochs,
    pos: Vector2<i32>,
}

impl Drop for SnapshotWatch<'_> {
    fn drop(&mut self) {
        let mut epochs = self
            .epochs
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((readers, _)) = epochs.get_mut(&self.pos) {
            *readers -= 1;
            if *readers == 0 {
                epochs.remove(&self.pos);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadedChunkChange {
    Loaded(Vector2<i32>),
    Unloaded(Vector2<i32>),
}

pub type ChunkSaver = LevelFileIO<ChunkData>;

pub type EntitySaver = LevelFileIO<ChunkEntityData>;

/// The `Level` module provides functionality for working with chunks within or outside a Minecraft world.
///
/// Key features include:
///
/// - **Chunk Loading:** Efficiently loads chunks from disk.
/// - **Chunk Caching:** Stores accessed chunks in memory for faster access.
/// - **Chunk Generation:** Generates new chunks on-demand using a specified `WorldGenerator`.
///
/// For more details on world generation, refer to the `WorldGenerator` module.
pub struct Level {
    pub seed: Seed,
    pub world_portal: ArcSwap<Option<Arc<dyn WorldPortalExt>>>,
    pub level_folder: Arc<LevelFolder>,
    pub lighting_config: LightingEngineConfig,

    /// Counts the number of ticks that have been scheduled for this world
    schedule_tick_counts: AtomicU64,

    // Chunks that are paired with chunk watchers. When a chunk is no longer watched, it is removed
    // from the loaded chunks map and sent to the underlying ChunkIO
    pub loaded_chunks: Arc<DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>>,
    pub(crate) loaded_chunk_changes: Arc<SegQueue<LoadedChunkChange>>,
    pub(crate) snapshot_epochs: Arc<SnapshotEpochs>,
    pub(crate) block_io_lock: IOLock,
    pub(crate) before_chunk_unload: Arc<OnceLock<Box<BeforeChunkUnload>>>,
    loaded_entity_chunks: Arc<DashMap<Vector2<i32>, SyncEntityChunk, FxBuildHasher>>,
    entity_uuids: EntityUuidLedger,
    saved_entity_uuids: Arc<EntityUuidLedger>,
    active_snapshot_uuids: EntityUuidLedger,
    // Ordinary loading can fall back to an empty chunk after an I/O error.
    // That fallback is not authoritative enough for durable publication.
    failed_entity_reads: dashmap::DashSet<Vector2<i32>, FxBuildHasher>,
    pub chunks_with_scheduled_ticks: Arc<dashmap::DashSet<Vector2<i32>>>,
    pub chunk_loading: Mutex<ChunkLoading>,

    chunk_watchers: Arc<DashMap<Vector2<i32>, usize>>,

    pub chunk_saver: Arc<ChunkSaver>,
    entity_saver: Arc<EntitySaver>,
    // Orders activation, snapshots and ordinary region writes with durable checkpoints.
    entity_checkpoint_gate: tokio::sync::Mutex<()>,

    pub world_gen: ArcSwap<WorldGenerator>,
    pub dimension_type_id: i32,

    /// Handles runtime lighting updates
    pub light_engine: DynamicLightEngine,

    /// Tracks tasks associated with this world instance
    tasks: TaskTracker,
    pub rt_handle: OnceLock<tokio::runtime::Handle>,
    pub chunk_system_tasks: TaskTracker,
    /// Notification that interrupts tasks for shutdown
    pub cancel_token: CancellationToken,

    pub shut_down_chunk_system: AtomicBool,
    pub should_save: AtomicBool,
    pub(crate) flush_requests: SegQueue<oneshot::Sender<Result<(), String>>>,
    pub should_unload: AtomicBool,
    /// Whether periodic autosaving is enabled. Toggled by `/save-off` and `/save-on`;
    /// a manual `/save-all` still saves while this is `false`.
    pub save_enabled: AtomicBool,
    /// Number of ticks between autosave checks. If 0, autosave is disabled.
    pub autosave_ticks: u64,

    pending_entity_generations: Arc<DashMap<Vector2<i32>, Vec<oneshot::Sender<SyncEntityChunk>>>>,

    pub level_channel: Arc<LevelChannel>,
    pub thread_tracker: Mutex<Vec<thread::JoinHandle<()>>>,
    pub chunk_listener: Arc<ChunkListener>,
}

pub struct TickData {
    pub block_ticks: Vec<OrderedTick<&'static Block>>,
    pub fluid_ticks: Vec<OrderedTick<&'static Fluid>>,
    pub random_ticks: Vec<RandomTickSample>,
    pub content_random_ticks: Vec<(BlockPos, BlockStateId)>,
}

#[derive(Clone, Copy)]
pub struct RandomTickSample {
    pub position: BlockPos,
    pub tick_block: bool,
    pub tick_fluid: bool,
}

pub struct LevelFolder {
    pub root_folder: PathBuf,
    pub dim_folder: PathBuf,
    pub region_folder: PathBuf,
    pub entities_folder: PathBuf,
    pub poi_folder: PathBuf,
}

impl Level {
    #[must_use]
    pub fn from_root_folder(
        level_config: &LevelConfig,
        root_folder: PathBuf,
        seed: i64,
        dimension: Dimension,
    ) -> Arc<Self> {
        Self::from_root_folder_with_overrides(level_config, root_folder, seed, dimension, None)
    }

    /// Opens a level using its enabled datapack noise resources.
    #[must_use]
    #[expect(clippy::too_many_lines)]
    pub fn from_root_folder_with_overrides(
        level_config: &LevelConfig,
        root_folder: PathBuf,
        seed: i64,
        dimension: Dimension,
        worldgen: Option<&WorldgenOverrides>,
    ) -> Arc<Self> {
        let (namespace, name) = match dimension.minecraft_name.split_once(':') {
            Some((ns, n)) => (ns, n),
            None => ("minecraft", dimension.minecraft_name),
        };

        // 26.2 canonical layout: root_folder/dimensions/<namespace>/<name>
        let canonical_dim_folder = root_folder.join("dimensions").join(namespace).join(name);

        // Check if canonical 26.2 folder exists, or fall back to pre-26.2 legacy folders
        let dim_folder = if canonical_dim_folder.exists() {
            canonical_dim_folder
        } else if dimension.minecraft_name == Dimension::OVERWORLD.minecraft_name
            && root_folder.join("region").exists()
        {
            root_folder.clone()
        } else if dimension.minecraft_name == Dimension::THE_NETHER.minecraft_name
            && root_folder.join("DIM-1").join("region").exists()
        {
            root_folder.join("DIM-1")
        } else if dimension.minecraft_name == Dimension::THE_END.minecraft_name
            && root_folder.join("DIM1").join("region").exists()
        {
            root_folder.join("DIM1")
        } else {
            canonical_dim_folder
        };

        let region_folder = dim_folder.join("region");
        let entities_folder = dim_folder.join("entities");
        let poi_folder = dim_folder.join("poi");

        let _ = std::fs::create_dir_all(&region_folder);
        let _ = std::fs::create_dir_all(&entities_folder);
        let _ = std::fs::create_dir_all(&poi_folder);

        let level_folder = Arc::new(LevelFolder {
            root_folder,
            dim_folder,
            region_folder,
            entities_folder,
            poi_folder,
        });

        let mut is_flat = false;
        let mut flat_layers = Vec::new();
        let mut flat_biome = "minecraft:plains".to_string();
        let mut generator_settings_name: Option<String> = None;
        let mut biome_source: Option<crate::world_info::BiomeSource> = None;
        let mut structure_overrides: Option<Vec<String>> = None;

        let dim_settings = worldgen
            .and_then(|overrides| overrides.dimension(dimension.minecraft_name))
            .or_else(|| {
                read_world_gen_settings(&level_folder.root_folder)
                    .and_then(|mut settings| settings.dimensions.remove(dimension.minecraft_name))
            });
        if let Some(dim_settings) = dim_settings {
            let generator = &dim_settings.generator;
            biome_source.clone_from(&generator.biome_source);

            if generator.generator_type == "minecraft:flat" {
                is_flat = true;
                let flat_settings = generator
                    .settings
                    .as_ref()
                    .and_then(crate::world_info::GeneratorSettings::as_flat_settings)
                    .or_else(|| {
                        crate::world_info::FlatLevelGeneratorPreset::from_name("classic_flat")
                            .map(|p| p.settings)
                    });
                if let Some(flat_settings) = flat_settings {
                    flat_layers = flat_settings.to_flat_layers();
                    structure_overrides = flat_settings.structure_overrides_vec();
                    flat_biome = flat_settings.biome;
                }
            } else if let Some(crate::world_info::GeneratorSettings::Reference(s)) =
                &generator.settings
            {
                generator_settings_name = Some(s.clone());
            }
        }

        let dimension_type_id = worldgen
            .and_then(|overrides| overrides.dimension_type_id(dimension.minecraft_name))
            .unwrap_or(i32::from(dimension.id));
        let dim_min_y = dimension.min_y;
        let dim_height = dimension.height;
        let seed = Seed(seed as u64);
        let world_gen: Arc<WorldGenerator> = Arc::new(get_world_gen_with_overrides(
            seed,
            dimension,
            is_flat,
            flat_layers,
            flat_biome,
            generator_settings_name.as_deref(),
            biome_source.as_ref(),
            structure_overrides.as_deref(),
            worldgen,
        ));
        if let Some(cache) = world_gen.global_structure_cache() {
            cache.ensure_strongholds_generated();
        }

        let target_format =
            crate::chunk::io::converter::RegionFormat::from_config(&level_config.chunk);
        let mut entity_conversion_failed = false;
        for folder in [&level_folder.region_folder, &level_folder.entities_folder] {
            match crate::chunk::io::converter::convert_folder(folder, &level_config.chunk, true) {
                Ok(stats) if stats.regions_converted > 0 => {
                    info!(
                        "Converted {} region(s) ({} chunk(s)) in {} to {} format",
                        stats.regions_converted,
                        stats.chunks_converted,
                        folder.display(),
                        target_format.name()
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    entity_conversion_failed |= folder == &level_folder.entities_folder;
                    error!(
                        "Failed converting region files in {} to {} format: {err}",
                        folder.display(),
                        target_format.name()
                    );
                }
            }
        }

        let chunk_saver = match &level_config.chunk {
            ChunkConfig::Linear => Arc::new(ChunkSaver::Linear(ChunkFileManager::new(()))),
            ChunkConfig::Anvil(config) => {
                Arc::new(ChunkSaver::Anvil(ChunkFileManager::new(config.clone())))
            }
            ChunkConfig::Pump => Arc::new(ChunkSaver::Pump(ChunkFileManager::new(()))),
        };
        let entity_uuids = EntityUuidLedger::open(&level_folder.entities_folder);
        let saved_entity_uuids = Arc::new(entity_uuids.copy());
        if entity_conversion_failed {
            saved_entity_uuids.invalidate();
        }
        let encode = |chunk: &ChunkEntityData| chunk.serialize_with(record_uuids);
        let entity_saver = match &level_config.chunk {
            ChunkConfig::Linear => Arc::new(EntitySaver::Linear(
                ChunkFileManager::new(()).with_entity_index(saved_entity_uuids.clone(), encode),
            )),
            ChunkConfig::Anvil(config) => Arc::new(EntitySaver::Anvil(
                ChunkFileManager::new(config.clone())
                    .with_entity_index(saved_entity_uuids.clone(), encode),
            )),
            ChunkConfig::Pump => Arc::new(EntitySaver::Pump(
                ChunkFileManager::new(()).with_entity_index(saved_entity_uuids.clone(), encode),
            )),
        };

        let pending_entity_generations = Arc::new(DashMap::new());
        let level_channel = Arc::new(LevelChannel::new());
        let thread_tracker = Mutex::new(Vec::new());
        let listener = Arc::new(ChunkListener::new());
        let rt_handle = OnceLock::new();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _ = rt_handle.set(handle);
        }

        let level_ref = Arc::new(Self {
            seed,
            world_portal: ArcSwap::new(Arc::new(None)),
            world_gen: ArcSwap::new(world_gen),
            dimension_type_id,
            level_folder,
            lighting_config: level_config.lighting,
            light_engine: DynamicLightEngine::new(dim_min_y, dim_min_y + dim_height),
            chunk_saver,
            entity_saver,
            entity_checkpoint_gate: tokio::sync::Mutex::new(()),
            schedule_tick_counts: AtomicU64::new(0),
            loaded_chunks: Arc::default(),
            loaded_chunk_changes: Arc::new(SegQueue::new()),
            snapshot_epochs: Arc::default(),
            block_io_lock: Arc::new((Mutex::default(), tokio::sync::Notify::new())),
            before_chunk_unload: Arc::new(OnceLock::new()),
            loaded_entity_chunks: Arc::default(),
            entity_uuids,
            saved_entity_uuids,
            active_snapshot_uuids: EntityUuidLedger::empty(),
            failed_entity_reads: dashmap::DashSet::default(),
            chunks_with_scheduled_ticks: Arc::new(dashmap::DashSet::new()),
            chunk_loading: Mutex::new(ChunkLoading::new(level_channel.clone())),
            chunk_watchers: Arc::new(DashMap::new()),
            tasks: TaskTracker::new(),
            rt_handle,
            chunk_system_tasks: TaskTracker::new(),
            cancel_token: CancellationToken::new(),
            shut_down_chunk_system: AtomicBool::new(false),
            should_save: AtomicBool::new(false),
            flush_requests: SegQueue::new(),
            should_unload: AtomicBool::new(false),
            save_enabled: AtomicBool::new(true),
            autosave_ticks: level_config.autosave_ticks,
            pending_entity_generations,
            level_channel: level_channel.clone(),
            thread_tracker,
            chunk_listener: listener.clone(),
        });

        GenerationSchedule::create(
            4,
            level_ref.clone(),
            level_channel,
            listener,
            level_ref
                .thread_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut(),
        );

        level_ref
    }

    /// Snapshots live block entities before the chunk scheduler unpublishes a level chunk.
    pub fn before_chunk_unload(&self, callback: impl Fn(&ChunkData) + Send + Sync + 'static) {
        self.before_chunk_unload.get_or_init(|| Box::new(callback));
    }

    pub fn set_world_gen(&self, generator: Arc<WorldGenerator>) {
        self.world_gen.store(generator);
    }

    #[must_use]
    pub fn world_gen(&self) -> Arc<WorldGenerator> {
        self.world_gen.load_full()
    }

    pub fn spawn_entity_generation(self: &Arc<Self>, pos: Vector2<i32>) {
        let arc_chunk = self
            .loaded_entity_chunks
            .entry(pos)
            .or_insert_with(|| {
                Arc::new(ChunkEntityData {
                    x: pos.x,
                    z: pos.y,
                    data: std::sync::Mutex::new(Vec::new()),
                    live: AtomicBool::new(false),
                    dirty: AtomicBool::new(false),
                })
            })
            .clone();

        if let Some((_, waiters)) = self.pending_entity_generations.remove(&pos) {
            for tx in waiters {
                let _ = tx.send(arc_chunk.clone());
            }
        }
    }

    /// Spawns a task associated with this world. All tasks spawned with this method are awaited
    /// when the client. This means tasks should complete in a reasonable (no looping) amount of time.
    pub fn spawn_task<F>(&self, task: F) -> Option<JoinHandle<F::Output>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        if let Some(handle) = self.rt_handle.get() {
            Some(self.tasks.spawn_on(task, handle))
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _ = self.rt_handle.set(handle.clone());
            Some(self.tasks.spawn_on(task, &handle))
        } else {
            None
        }
    }

    pub async fn shutdown(&self) {
        let world_id = self.level_folder.root_folder.display();
        info!("Saving level ({})...", world_id);
        self.cancel_token.cancel();
        self.shut_down_chunk_system.store(true, Ordering::Relaxed);
        self.level_channel.notify();

        self.tasks.close();
        self.chunk_system_tasks.close();

        let handles = {
            let mut lock = self
                .thread_tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock.drain(..).collect::<Vec<_>>()
        };

        let handle_count = handles.len();
        info!("Joining {} threads for {}...", handle_count, world_id);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = std::thread::Builder::new()
            .name("Thread-Joiner".into())
            .spawn(move || {
                let mut failed_count = 0;
                for handle in handles {
                    if handle.join().is_err() {
                        failed_count += 1;
                    }
                }
                let _ = tx.send(failed_count);
            });

        match timeout(Duration::from_secs(3), rx).await {
            Ok(Ok(failed_count)) => {
                if failed_count > 0 {
                    warn!(
                        "{} threads failed to join properly for {}.",
                        failed_count, world_id
                    );
                }
            }
            Ok(Err(_)) => {
                warn!("Thread join task panicked for {}.", world_id);
            }
            Err(_) => {
                warn!("Timed out waiting for threads to join for {}.", world_id);
            }
        }

        self.tasks.wait().await;
        self.chunk_system_tasks.wait().await;

        let gate = self.lock_entity_checkpoint().await;
        // save all chunks currently in memory
        let chunks_to_write = self
            .loaded_entity_chunks
            .iter()
            .map(|chunk| (*chunk.key(), chunk.value().clone()))
            .collect::<Vec<_>>();
        self.loaded_entity_chunks.clear();

        self.write_entity_chunks(&gate, chunks_to_write).await;

        info!("Flushing chunk data to disk for {}...", world_id);
        if let Err(err) = self.chunk_saver.flush_all().await {
            error!("Failed flushing chunk data: {err}");
        }
        info!("Flushing entity data to disk for {}...", world_id);
        if let Err(err) = self.entity_saver.flush_all().await {
            error!("Failed flushing entity data: {err}");
        }
    }

    /// Waits for the chunk scheduler and region writer to persist a manual save.
    pub async fn save_and_flush(&self) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.flush_requests.push(tx);
        self.level_channel.notify();
        tokio::select! {
            result = rx => result.map_err(|_| "Region writer stopped".to_owned())?,
            () = self.cancel_token.cancelled() => Err("World is shutting down".to_owned()),
        }
    }

    pub(crate) async fn flush_saved_regions(&self) -> Result<(), String> {
        let save_entities = async {
            let _gate = self.lock_entity_checkpoint().await;
            let entities = self
                .loaded_entity_chunks
                .iter()
                .map(|chunk| (*chunk.key(), chunk.value().clone()))
                .collect();
            self.entity_saver
                .save_chunks(&self.level_folder, entities)
                .await
                .map_err(|err| err.to_string())?;
            self.entity_saver.flush_all().await
        };
        let (chunks, entities) = tokio::join!(self.chunk_saver.flush_all(), save_entities);
        chunks.and(entities)
    }

    /// Writes region files whose saved chunks have waited long enough.
    pub async fn flush_due_regions(&self) {
        self.chunk_saver.flush_due().await;
        let _gate = self.lock_entity_checkpoint().await;
        self.entity_saver.flush_due().await;
    }

    pub fn loaded_chunk_count(&self) -> usize {
        self.loaded_chunks.len()
    }

    pub fn list_cached(&self) {
        for entry in self.loaded_chunks.iter() {
            debug!("In map: {:?}", entry.key());
        }
    }

    /// Marks chunks as "watched" by a unique player. When no players are watching a chunk,
    /// it is removed from memory. Should only be called on chunks the player was not watching
    /// before
    pub fn mark_chunks_as_newly_watched(&self, chunks: &[Vector2<i32>]) {
        for chunk in chunks {
            self.chunk_watchers
                .entry(*chunk)
                .and_modify(|count| *count = count.saturating_add(1))
                .or_insert(1);
        }
    }

    /// Marks chunks no longer "watched" by a unique player. When no players are watching a chunk,
    /// it is removed from memory. Should only be called on chunks the player was watching before
    pub fn mark_chunks_as_not_watched(
        &self,
        chunks: impl IntoIterator<Item = impl std::borrow::Borrow<Vector2<i32>>>,
    ) -> Vec<Vector2<i32>> {
        let mut chunks_to_clean = Vec::new();

        for chunk in chunks {
            let chunk = chunk.borrow();
            if let Entry::Occupied(mut entry) = self.chunk_watchers.entry(*chunk) {
                *entry.get_mut() = entry.get().saturating_sub(1);
                if *entry.get() == 0 {
                    entry.remove();
                    chunks_to_clean.push(*chunk);
                }
            }
        }

        chunks_to_clean
    }

    /// Returns whether the chunk should be removed from memory
    #[inline]
    pub fn mark_chunk_as_not_watched(&self, chunk: Vector2<i32>) -> bool {
        !self.mark_chunks_as_not_watched([chunk]).is_empty()
    }

    /// A player watcher or direct loading ticket keeps this chunk's entities in memory.
    pub fn is_chunk_retained(&self, chunk: &Vector2<i32>) -> bool {
        self.chunk_watchers
            .get(chunk)
            .is_some_and(|count| *count != 0)
            || self.has_loading_ticket(*chunk)
    }

    fn has_loading_ticket(&self, chunk: Vector2<i32>) -> bool {
        self.chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ticket
            .contains_key(&chunk)
    }

    pub fn clean_entity_chunks(
        self: &Arc<Self>,
        chunks: impl IntoIterator<Item = impl std::borrow::Borrow<Vector2<i32>>>,
    ) {
        let mut chunks_to_process: Vec<_> = chunks
            .into_iter()
            .filter_map(|pos_borrow| {
                let pos = pos_borrow.borrow();
                let watchers = self.chunk_watchers.entry(*pos);
                if matches!(&watchers, Entry::Occupied(entry) if *entry.get() != 0) {
                    return None;
                }

                let loading = self
                    .chunk_loading
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if loading.ticket.contains_key(pos) {
                    return None;
                }

                self.loaded_entity_chunks
                    .get(pos)
                    .map(|chunk| (*pos, chunk.clone()))
            })
            .collect();

        if chunks_to_process.is_empty() {
            return;
        }

        let level = self.clone();
        self.spawn_task(async move {
            let gate = level.lock_entity_checkpoint().await;
            // Another cleanup may have evicted a queued handle before this task ran.
            chunks_to_process.retain(|(pos, saved)| {
                level
                    .get_entity_chunk_sync(pos)
                    .is_some_and(|current| Arc::ptr_eq(&current, saved))
            });
            debug!("Writing {} entity chunks to disk", chunks_to_process.len());
            level
                .write_entity_chunks(&gate, chunks_to_process.clone())
                .await;

            for (pos, saved_chunk) in chunks_to_process {
                let watchers = level.chunk_watchers.entry(pos);
                if matches!(&watchers, Entry::Occupied(entry) if *entry.get() != 0) {
                    continue;
                }

                let loading = level
                    .chunk_loading
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if loading.ticket.contains_key(&pos)
                    || saved_chunk.live.load(Ordering::Acquire)
                    || saved_chunk.is_dirty()
                {
                    continue;
                }

                if let Entry::Occupied(entry) = level.loaded_entity_chunks.entry(pos)
                    && Arc::ptr_eq(entry.get(), &saved_chunk)
                {
                    entry.remove();
                    level.replace_active_entity_snapshot_uuids(pos, &[]);
                }
            }
        });
    }

    pub fn get_tick_data(
        &self,
        active_chunks: &FxHashSet<Vector2<i32>>,
        random_tick_speed: i64,
    ) -> TickData {
        let samples_per_section = random_tick_speed.max(0);

        let mut ticks = TickData {
            block_ticks: Vec::new(),
            fluid_ticks: Vec::new(),
            random_ticks: Vec::with_capacity(active_chunks.len() * 3),
            content_random_ticks: Vec::new(),
        };

        // 1. Process active chunks (random ticks, block entities)
        for pos in active_chunks {
            if let Some(chunk) = self.loaded_chunks.get(pos) {
                let chunk = chunk.value();
                let chunk_x_base = chunk.x * 16;
                let chunk_z_base = chunk.z * 16;
                // Use the bitmask to skip sections
                let mut ticking_sections = chunk.section.randomly_ticking_sections().peekable();
                if ticking_sections.peek().is_some() {
                    let sections = chunk
                        .section
                        .block_sections
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let min_y = chunk.section.min_y;

                    for i in ticking_sections {
                        let y_base = min_y + (i as i32 * 16);
                        for _ in 0..samples_per_section {
                            let r = rand::random::<u32>();
                            let x_offset = (r & 0xF) as usize;
                            let z_offset = (r >> 8 & 0xF) as usize;
                            let y_in_section = ((r >> 4) & 0xF) as usize;

                            let block_state_id = sections[i].get(x_offset, y_in_section, z_offset);
                            let tick_block = has_random_ticks(block_state_id);
                            let tick_fluid = has_random_ticking_fluid(block_state_id);
                            let custom_block = tick_block && !block_state_id.is_vanilla();
                            let position = BlockPos::new(
                                chunk_x_base + x_offset as i32,
                                y_base + y_in_section as i32,
                                chunk_z_base + z_offset as i32,
                            );
                            if custom_block {
                                ticks.content_random_ticks.push((position, block_state_id));
                            }
                            let tick_block = tick_block && !custom_block;
                            if tick_block || tick_fluid {
                                ticks.random_ticks.push(RandomTickSample {
                                    position,
                                    tick_block,
                                    tick_fluid,
                                });
                            }
                        }
                    }
                }
            }
        }

        // 2. Process chunks with scheduled ticks
        // We collect keys first to avoid holding DashSet shard lock while accessing loaded_chunks (deadlock risk)
        let scheduled_chunk_pos: Vec<_> = self
            .chunks_with_scheduled_ticks
            .iter()
            .map(|p| *p)
            .collect();
        for pos in scheduled_chunk_pos {
            if let Some(chunk) = self.loaded_chunks.get(&pos) {
                let chunk = chunk.value();
                let mut block = chunk.block_ticks.step_tick();
                let mut fluid = chunk.fluid_ticks.step_tick();
                let pending = chunk.block_ticks.has_ticks() || chunk.fluid_ticks.has_ticks();
                if pending || !block.is_empty() || !fluid.is_empty() {
                    // The remaining delays and the removal of dispatched ticks are save data.
                    chunk.mark_dirty(true);
                }
                ticks.block_ticks.append(&mut block);
                ticks.fluid_ticks.append(&mut fluid);

                // Remove from set if it no longer has ticks
                if !pending {
                    self.chunks_with_scheduled_ticks.remove(&pos);
                }
            } else {
                self.chunks_with_scheduled_ticks.remove(&pos); // Chunk unloaded
            }
        }

        ticks.block_ticks.sort_unstable();
        ticks.fluid_ticks.sort_unstable();

        ticks
    }

    pub fn clean_entity_chunk(self: &Arc<Self>, chunk: &Vector2<i32>) {
        self.clean_entity_chunks([*chunk]);
    }

    pub fn is_chunk_watched(&self, chunk: &Vector2<i32>) -> bool {
        self.chunk_watchers.get(chunk).is_some()
    }

    pub fn clean_memory(self: &Arc<Self>) -> Vec<Vector2<i32>> {
        self.chunk_watchers.retain(|_, watcher| *watcher != 0);
        let ticketed: FxHashSet<_> = self
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ticket
            .keys()
            .copied()
            .collect();

        // The eviction task locks watchers before entity chunks.
        let mut entity_chunks_to_remove: Vec<_> = self
            .loaded_entity_chunks
            .iter()
            .map(|entry| *entry.key())
            .collect();
        entity_chunks_to_remove
            .retain(|pos| !self.chunk_watchers.contains_key(pos) && !ticketed.contains(pos));

        // We do not clean them here because we want the caller to save any active entities in them first.

        // if the difference is too big, we can shrink the loaded chunks
        // (1024 chunks is the equivalent to a 32x32 chunks area)
        if self.chunk_watchers.capacity() - self.chunk_watchers.len() >= 4096 {
            self.chunk_watchers.shrink_to_fit();
        }

        if self.loaded_chunks.capacity() - self.loaded_chunks.len() >= 4096 {
            self.loaded_chunks.shrink_to_fit();
        }

        if self.loaded_entity_chunks.capacity() - self.loaded_entity_chunks.len() >= 4096 {
            self.loaded_entity_chunks.shrink_to_fit();
        }
        entity_chunks_to_remove
    }

    pub async fn get_or_fetch_chunk<R, F: Fn(&SyncChunk) -> R>(
        self: &Arc<Self>,
        pos: Vector2<i32>,
        f: F,
    ) -> R {
        // Check if already in memory
        if let Some(res) = self.read_chunk_sync(&pos, &f) {
            return res;
        }
        let chunk = self.fetch_chunk(pos).await;
        if self
            .snapshot_epochs
            .transition(pos, || self.loaded_chunks.insert(pos, chunk.clone()))
            .is_none()
        {
            self.loaded_chunk_changes
                .push(LoadedChunkChange::Loaded(pos));
        }
        if chunk.block_ticks.has_ticks() || chunk.fluid_ticks.has_ticks() {
            self.chunks_with_scheduled_ticks.insert(pos);
        }
        f(&chunk)
    }

    /// List regions of the active terrain storage format. This performs blocking directory I/O.
    pub fn saved_regions(&self) -> std::io::Result<Vec<Vector2<i32>>> {
        use crate::chunk::io::converter::{RegionFormat, parse_region_file_name};
        let format = match self.chunk_saver.as_ref() {
            LevelFileIO::Anvil(_) => RegionFormat::Anvil,
            LevelFileIO::Linear(_) => RegionFormat::Linear,
            LevelFileIO::Pump(_) => RegionFormat::Pump,
        };
        let entries = match std::fs::read_dir(&self.level_folder.region_folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut regions = Vec::new();
        for entry in entries {
            let entry = entry?;
            if let Some((region, candidate)) =
                entry.file_name().to_str().and_then(parse_region_file_name)
                && candidate == format
                && entry.file_type()?.is_file()
            {
                regions.push(region);
            }
        }
        regions.sort_unstable_by_key(|pos| (pos.x, pos.y));
        Ok(regions)
    }

    /// Observe terrain statuses without loading, generating, or activating chunks.
    /// The outer option is unknown, the inner option is absent.
    pub async fn region_chunk_statuses(
        &self,
        region: Vector2<i32>,
    ) -> [Option<Option<pumpkin_data::chunk::ChunkStatus>>; 1024] {
        use crate::chunk::io::region_chunk_index;
        let mut statuses = self
            .chunk_saver
            .region_chunk_statuses(&self.level_folder, region)
            .await;
        for z in 0..32 {
            for x in 0..32 {
                let pos = Vector2::new(region.x * 32 + x, region.y * 32 + z);
                if let Some(chunk) = self.loaded_chunks.get(&pos) {
                    statuses[region_chunk_index(pos)] = Some(Some(chunk.status));
                }
            }
        }
        statuses
    }

    /// Snapshot the existing saved and staged chunk coordinates in this dimension.
    pub async fn saved_chunk_positions(&self) -> Result<Vec<Vector2<i32>>, ChunkReadingError> {
        self.chunk_saver
            .generated_positions(&self.level_folder)
            .await
