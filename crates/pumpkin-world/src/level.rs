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
    }

    /// Returns whether the chunk at `pos` is currently loaded in memory or exists on disk.
    pub async fn is_chunk_generated(&self, pos: Vector2<i32>) -> bool {
        if self.is_chunk_loaded(&pos) {
            return true;
        }
        self.chunk_saver
            .is_chunk_generated(&self.level_folder, pos)
            .await
    }

    /// Deletes an unloaded chunk (and its entity chunk) from disk storage.
    /// Returns `false` if the chunk is currently loaded or did not exist on disk.
    pub async fn delete_chunk(&self, pos: Vector2<i32>) -> bool {
        let _gate = self.lock_entity_checkpoint().await;
        if self.is_chunk_loaded(&pos) {
            return false;
        }
        let chunk_deleted = self.chunk_saver.delete_chunk(&self.level_folder, pos).await;
        let entity_deleted = self
            .entity_saver
            .delete_chunk(&self.level_folder, pos)
            .await;
        if entity_deleted {
            self.replace_dormant_entity_uuids(pos, &[]);
            self.replace_active_entity_snapshot_uuids(pos, &[]);
        }
        chunk_deleted || entity_deleted
    }

    /// The last terrain write in Unix seconds. Returns no timestamp when
    /// unavailable, including when the format does not record per-chunk times.
    pub async fn saved_chunk_timestamp(&self, pos: Vector2<i32>) -> Option<u64> {
        self.chunk_saver
            .saved_chunk_timestamp(&self.level_folder, pos)
            .await
    }

    pub fn replace_dormant_entity_uuids(
        &self,
        pos: Vector2<i32>,
        records: &[pumpkin_nbt::compound::NbtCompound],
    ) {
        self.entity_uuids.replace_chunk(pos, records);
    }

    pub fn entity_uuid_present_or_unknown(
        &self,
        id: uuid::Uuid,
        live: impl FnOnce() -> bool,
    ) -> bool {
        self.entity_uuids.contains_or_unknown(id, live)
    }

    pub fn reserve_unloading_entity_uuids(&self) -> crate::UnloadingUuids<'_> {
        self.entity_uuids.unload()
    }

    /// Locate dormant UUID records without loading or activating their chunks.
    /// None means the index cannot establish a reliable answer.
    pub fn dormant_entity_locations(&self, id: uuid::Uuid) -> Option<Vec<Vector2<i32>>> {
        self.entity_uuids.dormant_locations(id)
    }

    /// Take the live snapshot under the unload reservation lock.
    pub fn entity_uuid_locations<T>(
        &self,
        id: uuid::Uuid,
        live: impl FnOnce() -> T,
    ) -> Option<(T, Vec<Vector2<i32>>)> {
        self.entity_uuids.locations(id, live)
    }

    pub fn loaded_chunk_changes(&self) -> impl Iterator<Item = LoadedChunkChange> + '_ {
        std::iter::from_fn(|| self.loaded_chunk_changes.pop())
    }

    async fn fetch_chunk(self: &Arc<Self>, pos: Vector2<i32>) -> SyncChunk {
        let recv = self.chunk_listener.add_single_chunk_listener(pos);

        {
            let mut lock = self
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock.add_force_ticket(pos);
            lock.send_change();
        };

        let chunk = recv
            .await
            .unwrap_or_else(|_| ChunkData::empty_sync(pos.x, pos.y));

        {
            let mut lock = self
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock.remove_force_ticket(pos);
            lock.send_change();
        };

        chunk
    }

    async fn load_single_entity_chunk(
        &self,
        pos: Vector2<i32>,
        exact: bool,
    ) -> Result<(SyncEntityChunk, bool), ChunkReadingError> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        if exact {
            self.entity_saver
                .fetch_chunks_with(&self.level_folder, &[pos], tx, ChunkEntityData::from_bytes)
                .await;
        } else {
            self.entity_saver
                .fetch_chunks(&self.level_folder, &[pos], tx)
                .await;
        }

        match rx.recv().await {
            Some(LoadedData::Loaded(chunk)) => Ok((chunk, false)),
            Some(LoadedData::Missing(_)) => Err(ChunkReadingError::ChunkNotExist),
            Some(LoadedData::Error((_, err))) => {
                self.failed_entity_reads.insert(pos);
                Err(err)
            }
            None => {
                self.failed_entity_reads.insert(pos);
                Err(ChunkReadingError::IoError(std::io::Error::other(
                    "entity chunk read ended without a result",
                )))
            }
        }
    }

    fn cache_entity_chunk(&self, pos: Vector2<i32>, chunk: SyncEntityChunk) -> SyncEntityChunk {
        self.loaded_entity_chunks
            .entry(pos)
            .or_insert(chunk)
            .clone()
    }

    pub fn receive_entity_chunks(
        self: &Arc<Self>,
        chunks: Vec<Vector2<i32>>,
    ) -> Receiver<(Weak<ChunkEntityData>, bool)> {
        let (sender, receiver) = mpsc::channel(64);
        let level = self.clone();

        self.spawn_task(async move {
            let cancel_notifier = level.cancel_token.cancelled();

            let fetch_task = async {
                let to_fetch: Vec<_> = chunks
                    .iter()
                    .filter(|pos| {
                        level.loaded_entity_chunks.get(pos).is_none_or(|chunk| {
                            let _ = sender.try_send((Arc::downgrade(chunk.value()), false));
                            false // Don't fetch
                        })
                    })
                    .copied()
                    .collect();

                if !to_fetch.is_empty() {
                    let (tx, mut rx) = tokio::sync::mpsc::channel::<
                        LoadedData<SyncEntityChunk, ChunkReadingError>,
                    >(to_fetch.len());

                    level
                        .entity_saver
                        .fetch_chunks(&level.level_folder, &to_fetch, tx)
                        .await;

                    while let Some(data) = rx.recv().await {
                        if let LoadedData::Error((pos, error)) = &data {
                            level.failed_entity_reads.insert(*pos);
                            warn!("Failed to load entity chunk {},{}: {error}", pos.x, pos.y);
                        }
                        match data {
                            LoadedData::Loaded(chunk) => {
                                let pos = Vector2::new(chunk.x, chunk.z);
                                let chunk = level.cache_entity_chunk(pos, chunk);
                                let _ = sender.send((Arc::downgrade(&chunk), true)).await;
                            }
                            LoadedData::Missing(pos) | LoadedData::Error((pos, _)) => {
                                let (tx, rx) = oneshot::channel();
                                match level.pending_entity_generations.entry(pos) {
                                    dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                                        entry.get_mut().push(tx);
                                    }
                                    dashmap::mapref::entry::Entry::Vacant(entry) => {
                                        entry.insert(vec![tx]);
                                        level.spawn_entity_generation(pos);
                                    }
                                }
                                let sender_clone = sender.clone();
                                level.spawn_task(async move {
                                    if let Ok(chunk) = rx.await {
                                        let _ =
                                            sender_clone.send((Arc::downgrade(&chunk), true)).await;
                                    }
                                });
                            }
                        }
                    }
                }
            };

            select! {
                () = cancel_notifier => {},
                () = fetch_task => {}
            }
        });

        receiver
    }

    pub async fn get_entity_chunk(self: &Arc<Self>, pos: Vector2<i32>) -> SyncEntityChunk {
        if let Some(chunk) = self.loaded_entity_chunks.get(&pos) {
            return chunk.clone();
        }

        match self.load_single_entity_chunk(pos, false).await {
            Ok((chunk, _)) => self.cache_entity_chunk(pos, chunk),
            Err(err) => {
                if !matches!(err, ChunkReadingError::ChunkNotExist) {
                    warn!("Failed to load entity chunk {},{}: {err}", pos.x, pos.y);
                }
                let (tx, rx) = oneshot::channel();
                match self.pending_entity_generations.entry(pos) {
                    dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                        entry.get_mut().push(tx);
                    }
                    dashmap::mapref::entry::Entry::Vacant(entry) => {
                        entry.insert(vec![tx]);
                        self.spawn_entity_generation(pos);
                    }
                }
                rx.await.unwrap_or_else(|_| {
                    self.cache_entity_chunk(
                        pos,
                        Arc::new(ChunkEntityData {
                            x: pos.x,
                            z: pos.y,
                            data: std::sync::Mutex::new(Vec::new()),
                            live: AtomicBool::new(false),
                            dirty: AtomicBool::new(false),
                        }),
                    )
                })
            }
        }
    }

    /// Fetch the canonical entity chunk without treating a read error as an
    /// empty region. The caller must retain the chunk while writing it.
    pub async fn get_entity_chunk_checked(
        &self,
        pos: Vector2<i32>,
    ) -> Result<SyncEntityChunk, ChunkReadingError> {
        self.get_entity_checkpoint_chunk(pos, false).await
    }

    /// The dismount journal needs a strict read so malformed Anvil positions
    /// cannot look like absent destination entries.
    pub async fn get_entity_checkpoint_chunk(
        &self,
        pos: Vector2<i32>,
        exact: bool,
    ) -> Result<SyncEntityChunk, ChunkReadingError> {
        if self.failed_entity_reads.contains(&pos) {
            return Err(ChunkReadingError::IoError(std::io::Error::other(
                "entity chunk has a prior failed read; durable publication requires an authoritative record",
            )));
        }
        if let Some(chunk) = self.get_entity_chunk_sync(&pos) {
            return Ok(chunk);
        }
        let chunk = match self.load_single_entity_chunk(pos, exact).await {
            Ok((chunk, _)) => chunk,
            Err(ChunkReadingError::ChunkNotExist) => Arc::new(ChunkEntityData {
                x: pos.x,
                z: pos.y,
                data: std::sync::Mutex::new(Vec::new()),
                live: AtomicBool::new(false),
                dirty: AtomicBool::new(false),
            }),
            Err(error) => return Err(error),
        };
        let chunk = self.cache_entity_chunk(pos, chunk);
        if self.failed_entity_reads.contains(&pos) {
            return Err(ChunkReadingError::IoError(std::io::Error::other(
                "entity chunk read failed during concurrent loading",
            )));
        }
        Ok(chunk)
    }

    pub fn get_block_state(&self, position: &BlockPos) -> BlockStateId {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        let id = self
            .read_chunk_sync(&chunk_coordinate, |chunk| {
                chunk.section.get_block_absolute_y(
                    relative.x as usize,
                    relative.y,
                    relative.z as usize,
                )
            })
            .flatten();

        id.unwrap_or(Block::VOID_AIR.default_state.id)
    }

    pub fn set_block_state(
        &self,
        position: &BlockPos,
        block_state_id: BlockStateId,
    ) -> BlockStateId {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        self.read_chunk_sync(&chunk_coordinate, |chunk| {
            let replaced_block_state_id = chunk.set_block_absolute_y(
                relative.x as usize,
                relative.y,
                relative.z as usize,
                block_state_id,
            );
            if replaced_block_state_id != block_state_id {
                chunk.mark_dirty(true);
            }
            replaced_block_state_id
        })
        .unwrap_or(Block::VOID_AIR.default_state.id)
    }

    pub async fn write_chunks(&self, chunks_to_write: Vec<(Vector2<i32>, SyncChunk)>) {
        if chunks_to_write.is_empty() {
            return;
        }

        let chunk_saver = self.chunk_saver.clone();
        let level_folder = self.level_folder.clone();

        trace!("Sending chunks to ChunkIO {:}", chunks_to_write.len());
        if let Err(error) = chunk_saver
            .save_chunks(&level_folder, chunks_to_write)
            .await
        {
            error!("Failed writing Chunk to disk {error}");
        }
    }

    /// Fetch a saved chunk without generating terrain or publishing it into
    /// the active chunk map. Callers must fence concurrent chunk activation.
    pub async fn fetch_saved_chunk(
        &self,
        pos: Vector2<i32>,
    ) -> Result<Option<SyncChunk>, ChunkReadingError> {
        let (tx, mut rx) = mpsc::channel(1);
        self.chunk_saver
            .fetch_chunks(&self.level_folder, &[pos], tx)
            .await;
        match rx.recv().await {
            Some(LoadedData::Loaded(chunk)) => Ok(Some(chunk)),
            Some(LoadedData::Missing(_)) => Ok(None),
            Some(LoadedData::Error((_, err))) => Err(err),
            None => Err(ChunkReadingError::IoError(std::io::Error::other(
                "chunk read ended without a result",
            ))),
        }
    }

    /// Read a live or saved full-chunk image without tickets, generation or
    /// publication. The live inspection runs under the loaded-map read guard;
    /// it must not reacquire that guard or modify the world. Queued unload saves
    /// are ordered before the read, and a concurrent live chunk supersedes disk.
    /// Repeated conflicting transitions return an error rather than stale data.
    pub async fn read_chunk_snapshot<R>(
        &self,
        pos: Vector2<i32>,
        inspect: impl Fn(&ChunkData, bool) -> R,
    ) -> Result<Option<R>, ChunkReadingError> {
        let _watch = self.snapshot_epochs.watch(pos);
        let pending_save = || {
            self.block_io_lock
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&pos)
        };
        for _ in 0..4 {
            let notified = self.block_io_lock.1.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (revision, pending) = {
                let epochs = self
                    .snapshot_epochs
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(live) = self.loaded_chunks.get(&pos) {
                    drop(epochs);
                    return Ok(Some(inspect(live.value(), true)));
                }
                (
                    epochs.get(&pos).map(|(_, revision)| *revision),
                    pending_save(),
                )
            };
            if pending {
                tokio::select! {
                    () = &mut notified => {},
                    () = self.cancel_token.cancelled() => break,
                    () = tokio::time::sleep(Duration::from_secs(2)) => break,
                }
                continue;
            }
            let (tx, mut rx) = mpsc::channel(1);
            self.chunk_saver
                .fetch_chunks_with(&self.level_folder, &[pos], tx, ChunkData::from_bytes_exact)
                .await;
            let saved = match rx.recv().await {
                Some(LoadedData::Loaded(chunk)) => Ok(Some(chunk)),
                Some(LoadedData::Missing(_)) => Ok(None),
                Some(LoadedData::Error((_, err))) => Err(err),
                None => Err(ChunkReadingError::IoError(std::io::Error::other(
                    "chunk read ended without a result",
                ))),
            };
            {
                let epochs = self
                    .snapshot_epochs
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(live) = self.loaded_chunks.get(&pos) {
                    drop(epochs);
                    return Ok(Some(inspect(live.value(), true)));
                }
                if epochs.get(&pos).map(|(_, revision)| *revision) != revision || pending_save() {
                    continue;
                }
            }
            return saved.map(|chunk| chunk.map(|chunk| inspect(&chunk, false)));
        }
        Err(ChunkReadingError::IoError(std::io::Error::other(
            "chunk changed during snapshot",
        )))
    }

    /// Flush the exact fenced chunk snapshot and acknowledge the region write.
    pub async fn write_chunk_durable(
        &self,
        pos: Vector2<i32>,
        chunk: SyncChunk,
    ) -> Result<(), crate::chunk::ChunkWritingError> {
        self.chunk_saver
            .save_chunk_durable(&self.level_folder, pos, chunk)
            .await
    }

    /// Fence activation and ordinary entity saves for a lifecycle operation.
    pub async fn lock_entity_checkpoint(&self) -> MutexGuard<'_, ()> {
        self.entity_checkpoint_gate.lock().await
    }

    pub fn try_entity_checkpoint(&self) -> Option<MutexGuard<'_, ()>> {
        self.entity_checkpoint_gate.try_lock().ok()
    }

    async fn write_entity_chunks(
        &self,
        _gate: &MutexGuard<'_, ()>,
        chunks_to_write: Vec<(Vector2<i32>, SyncEntityChunk)>,
    ) {
        if chunks_to_write.is_empty() {
            return;
        }

        let chunk_saver = self.entity_saver.clone();
        let level_folder = self.level_folder.clone();

        trace!("Sending chunks to ChunkIO {:}", chunks_to_write.len());
        if let Err(error) = chunk_saver
            .save_chunks(&level_folder, chunks_to_write)
            .await
        {
            error!("Failed writing Chunk to disk {error}");
        }
    }

    /// Persist an entity chunk with an explicit disk acknowledgement.
    /// The guard also excludes ordinary queue admission and region writes.
    pub async fn write_entity_chunk_durable(
        &self,
        _gate: &MutexGuard<'_, ()>,
        pos: Vector2<i32>,
        chunk: SyncEntityChunk,
    ) -> Result<(), crate::chunk::ChunkWritingError> {
        if self.failed_entity_reads.contains(&pos) {
            return Err(crate::chunk::ChunkWritingError::IoError(
                std::io::Error::other("cannot publish into an entity chunk with a failed read"),
            ));
        }
        self.entity_saver
            .save_chunk_durable(&self.level_folder, pos, chunk)
            .await
    }

    pub fn is_chunk_loaded(&self, coordinates: &Vector2<i32>) -> bool {
        self.loaded_chunks.contains_key(coordinates)
    }

    /// Read the saved image without consuming or replacing the live chunk's cache.
    /// The caller first drains queued saves and checks UUID locations under the same guard.
    pub async fn active_passenger_checkpoint_chunk(
        &self,
        gate: &MutexGuard<'_, ()>,
        pos: Vector2<i32>,
    ) -> Result<SyncEntityChunk, String> {
        let Some(cached) = self.get_entity_chunk_sync(&pos) else {
            return Err("missing active entity chunk".into());
        };
        if !cached.live.load(Ordering::Acquire) || self.failed_entity_reads.contains(&pos) {
            return Err("unavailable active entity chunk checkpoint".into());
        }
        self.saved_entity_checkpoint_chunk(gate, pos).await
    }

    /// Drain admitted snapshots without submitting any dirty cache entries.
    pub async fn drain_entity_checkpoint_writes(
        &self,
        _gate: &MutexGuard<'_, ()>,
    ) -> Result<(), String> {
        self.entity_saver.flush_all().await
    }

    /// Read a detached, strict saved image under the checkpoint gate.
    pub async fn saved_entity_checkpoint_chunk(
        &self,
        _gate: &MutexGuard<'_, ()>,
        pos: Vector2<i32>,
    ) -> Result<SyncEntityChunk, String> {
        if self.failed_entity_reads.contains(&pos) {
            return Err("unavailable saved entity chunk checkpoint".into());
        }
        match self.load_single_entity_chunk(pos, true).await {
            Ok((chunk, _)) => Ok(chunk),
            Err(ChunkReadingError::ChunkNotExist) => Ok(Arc::new(ChunkEntityData {
                x: pos.x,
                z: pos.y,
                data: Mutex::new(Vec::new()),
                live: AtomicBool::new(false),
                dirty: AtomicBool::new(false),
            })),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Locate saved UUIDs after draining admitted writes under the checkpoint gate.
    /// The result includes active and dormant chunks regardless of their cached snapshot.
    pub fn unique_saved_entity_uuid_location(
        &self,
        _gate: &MutexGuard<'_, ()>,
        id: uuid::Uuid,
    ) -> SavedEntityUuidLocation {
        self.saved_entity_uuids.unique_location(id)
    }

    /// Track active snapshot identities so a later ordinary save cannot reintroduce
    /// a participant from a stale snapshot outside the transaction's chunks.
    pub fn replace_active_entity_snapshot_uuids(
        &self,
        pos: Vector2<i32>,
        records: &[pumpkin_nbt::compound::NbtCompound],
    ) {
        self.active_snapshot_uuids.replace_chunk(pos, records);
    }

    pub fn dirty_active_entity_uuid_locations(
        &self,
        _gate: &MutexGuard<'_, ()>,
        id: uuid::Uuid,
    ) -> Option<Vec<Vector2<i32>>> {
        let mut positions = self.active_snapshot_uuids.dormant_locations(id)?;
        positions.retain(|pos| {
            self.get_entity_chunk_sync(pos)
                .is_some_and(|chunk| chunk.live.load(Ordering::Acquire) && chunk.is_dirty())
        });
        Some(positions)
    }

    pub fn read_chunk_sync<R, F: FnOnce(&SyncChunk) -> R>(
        &self,
        coordinates: &Vector2<i32>,
        f: F,
    ) -> Option<R> {
        self.loaded_chunks.get(coordinates).map(|x| f(x.value()))
    }

    pub fn read_entity_chunk_sync<R, F: Fn(&SyncEntityChunk) -> R>(
        &self,
        coordinates: &Vector2<i32>,
        f: F,
    ) -> Option<R> {
        self.loaded_entity_chunks
            .get(coordinates)
            .map(|x| f(x.value()))
    }

    pub fn get_rough_biome(&self, position: &BlockPos) -> &'static Biome {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        let id = self.read_chunk_sync(&chunk_coordinate, |chunk| {
            chunk.section.get_rough_biome_absolute_y(
                relative.x as usize,
                relative.y,
                relative.z as usize,
            )
        });
        Biome::from_id(id.flatten().unwrap_or(0)).unwrap_or(&Biome::THE_VOID)
    }

    /// Resolve the same seeded quart cell as vanilla's block-position biome lookup.
    /// No chunks are loaded and missing palette entries are not replaced by defaults.
    #[must_use]
    pub fn get_biome_if_loaded(&self, position: &BlockPos) -> Option<&'static Biome> {
        if !self.loaded_chunks.contains_key(&position.chunk_position()) {
            return None;
        }
        let generator = self.world_gen.load();
        let dimension = generator.dimension();
        let quart = crate::generation::biome::get_biome_blend(
            dimension.min_y,
            dimension.height,
            generator.biome_mixer_seed(),
            position.0.x,
            position.0.y,
            position.0.z,
        );
        let sample = BlockPos::new(quart.x << 2, quart.y << 2, quart.z << 2);
        let (chunk_pos, relative) = sample.chunk_and_chunk_relative_position();
        let id = self.read_chunk_sync(&chunk_pos, |chunk| {
            chunk.section.get_rough_biome_absolute_y(
                relative.x as usize,
                relative.y,
                relative.z as usize,
            )
        })??;
        Biome::from_id(id)
    }

    pub fn with_structure_spawn_bounds<R>(
        &self,
        position: &BlockPos,
        f: impl FnOnce(&[crate::chunk::ChunkStructureBounds]) -> R,
    ) -> Option<R> {
        let chunk_pos = position.chunk_position();
        let chunk = self.loaded_chunks.get(&chunk_pos)?.value().clone();
        let bounds = chunk.structure_spawn_bounds.get_or_init(|| {
            let world_gen = self.world_gen.load();
            let crate::generation::generator::WorldGenerator::Noise(noise_gen) = &**world_gen
            else {
                return Box::new([]);
            };
            let references = crate::ProtoChunk::structure_references_in_chunk(
                noise_gen,
                chunk.x,
                chunk.z,
                chunk.section.min_y,
                (chunk.section.count * crate::chunk::palette::BlockPalette::SIZE) as u16,
                |key| {
                    !pumpkin_data::structures::Structure::get(&key)
                        .spawn_overrides
                        .is_empty()
                },
            );
            crate::chunk::ChunkStructureBounds::from_collectors(
                chunk.x,
                chunk.z,
                references.iter().map(|(k, col)| (*k, col.as_ref())),
            )
        });
        Some(f(bounds))
    }

    pub fn get_entity_chunk_sync(&self, pos: &Vector2<i32>) -> Option<SyncEntityChunk> {
        self.loaded_entity_chunks
            .get(pos)
            .map(|x| x.value().clone())
    }

    #[must_use]
    pub fn live_entity_chunk_positions(&self) -> Vec<Vector2<i32>> {
        self.loaded_entity_chunks
            .iter()
            .filter(|entry| entry.value().live.load(Ordering::Relaxed))
            .map(|entry| *entry.key())
            .collect()
    }

    pub async fn get_or_fetch_entity_chunk<R, F: Fn(&SyncEntityChunk) -> R>(
        self: &Arc<Self>,
        pos: Vector2<i32>,
        f: F,
    ) -> R {
        if let Some(res) = self.read_entity_chunk_sync(&pos, &f) {
            return res;
        }
        let chunk = self.get_entity_chunk(pos).await;
        f(&chunk)
    }

    pub fn try_get_entity_chunk(
        &self,
        coordinates: Vector2<i32>,
    ) -> Option<dashmap::mapref::one::Ref<'_, Vector2<i32>, Arc<ChunkEntityData>>> {
        self.loaded_entity_chunks.try_get(&coordinates).try_unwrap()
    }

    /// Reserves tick orders for `entities` entities; entity `i` starts at
    /// `first + i * ORDERS_PER_ENTITY`.
    pub fn reserve_entity_tick_orders(&self, entities: usize) -> u64 {
        self.schedule_tick_counts.fetch_add(
            entities as u64 * order::ORDERS_PER_ENTITY,
            Ordering::Relaxed,
        )
    }

    pub fn schedule_block_tick(
        &self,
        block: &Block,
        block_pos: BlockPos,
        delay: i32,
        priority: TickPriority,
    ) -> bool {
        let tick_order = order::next_entity_order()
            .unwrap_or_else(|| self.schedule_tick_counts.fetch_add(1, Ordering::Relaxed));
        let scheduled_tick = ScheduledTick {
            delay,
            position: block_pos,
            priority,
            // SAFETY: `block` is a valid reference that outlives this function call for scheduling.
            value: unsafe { &*std::ptr::from_ref::<Block>(block) },
        };

        let chunk_pos = block_pos.chunk_position();
        let loaded = self
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk.block_ticks.schedule_tick(&scheduled_tick, tick_order);
                chunk.mark_dirty(true);
            })
            .is_some();
        if loaded {
            self.chunks_with_scheduled_ticks.insert(chunk_pos);
        }
        loaded
    }

    pub fn schedule_fluid_tick(
        &self,
        fluid: &'static Fluid,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        let tick_order = order::next_entity_order()
            .unwrap_or_else(|| self.schedule_tick_counts.fetch_add(1, Ordering::Relaxed));
        let scheduled_tick = ScheduledTick {
            delay: i32::from(delay),
            position: block_pos,
            priority,
            value: fluid,
        };

        let chunk_pos = block_pos.chunk_position();
        if self
            .read_chunk_sync(&chunk_pos, |chunk| {
                chunk.fluid_ticks.schedule_tick(&scheduled_tick, tick_order);
                chunk.mark_dirty(true);
            })
            .is_some()
        {
            self.chunks_with_scheduled_ticks.insert(chunk_pos);
        }
    }

    pub fn is_block_tick_scheduled(&self, block_pos: &BlockPos, block: &Block) -> bool {
        self.read_chunk_sync(&block_pos.chunk_position(), |chunk| {
            chunk.block_ticks.is_scheduled(*block_pos, block)
        })
        .unwrap_or(false)
    }

    pub fn is_fluid_tick_scheduled(&self, block_pos: &BlockPos, fluid: &Fluid) -> bool {
        self.read_chunk_sync(&block_pos.chunk_position(), |chunk| {
            chunk.fluid_ticks.is_scheduled(*block_pos, fluid)
        })
        .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_config::world::LevelConfig;
    use pumpkin_nbt::compound::NbtCompound;
    use tempfile::TempDir;

    #[tokio::test]
    async fn saved_chunk_snapshot_reads_dormant_data_and_prefers_live_without_loading() {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let pos = Vector2::new(100, -100);
        let saved = ChunkData::empty_sync(pos.x, pos.y);
        saved.set_block_absolute_y(2, 64, 3, Block::STONE.default_state.id);
        saved.mark_dirty(true);
        level.write_chunks(vec![(pos, saved)]).await;
        let read = |chunk: &ChunkData, live| (chunk.section.get_block_absolute_y(2, 64, 3), live);
        let count = level.loaded_chunk_count();
        assert_eq!(
            level.read_chunk_snapshot(pos, read).await.unwrap(),
            Some((Some(Block::STONE.default_state.id), false))
        );
        assert!(!level.is_chunk_loaded(&pos));
        assert_eq!(level.loaded_chunk_count(), count);
        assert_eq!(
            level
                .read_chunk_snapshot(Vector2::new(101, -100), read)
                .await
                .unwrap(),
            None
        );
        let live = ChunkData::empty_sync(pos.x, pos.y);
        live.set_block_absolute_y(2, 64, 3, Block::DIRT.default_state.id);
        level
            .snapshot_epochs
            .transition(pos, || level.loaded_chunks.insert(pos, live));
        assert_eq!(
            level.read_chunk_snapshot(pos, read).await.unwrap(),
            Some((Some(Block::DIRT.default_state.id), true))
        );
        level
            .snapshot_epochs
            .transition(pos, || level.loaded_chunks.remove(&pos));
        level.shutdown().await;
    }

    #[tokio::test]
    async fn snapshot_does_not_read_stale_disk_while_unload_save_is_pending() {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let pos = Vector2::new(120, -120);
        let saved = ChunkData::empty_sync(pos.x, pos.y);
        saved.set_block_absolute_y(2, 64, 3, Block::STONE.default_state.id);
        saved.mark_dirty(true);
        level.write_chunks(vec![(pos, saved)]).await;
        level.block_io_lock.0.lock().unwrap().insert(pos, 1);
        let reader = level.clone();
        let task = tokio::spawn(async move {
            reader
                .read_chunk_snapshot(pos, |chunk, live| {
                    (chunk.section.get_block_absolute_y(2, 64, 3), live)
                })
                .await
        });
        // Wait for the reader to establish its watch while the save is pending.
        tokio::time::timeout(Duration::from_secs(1), async {
            while !level.snapshot_epochs.0.lock().unwrap().contains_key(&pos) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!task.is_finished());
        let live = ChunkData::empty_sync(pos.x, pos.y);
        live.set_block_absolute_y(2, 64, 3, Block::DIRT.default_state.id);
        level
            .snapshot_epochs
            .transition(pos, || level.loaded_chunks.insert(pos, live));
        level.block_io_lock.0.lock().unwrap().remove(&pos);
        level.block_io_lock.1.notify_waiters();
        assert_eq!(
            task.await.unwrap().unwrap(),
            Some((Some(Block::DIRT.default_state.id), true))
        );
        assert!(level.snapshot_epochs.0.lock().unwrap().is_empty());
        level
            .snapshot_epochs
            .transition(pos, || level.loaded_chunks.remove(&pos));
        level.shutdown().await;
    }

    #[tokio::test]
    async fn manual_flush_persists_block_and_live_entity_chunks_before_shutdown() {
        let folder = TempDir::new().unwrap();
        let config = LevelConfig::default();
        let level = Level::from_root_folder(
            &config,
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let pos = Vector2::new(0, 0);
        let block_chunk = ChunkData::empty_sync(0, 0);
        block_chunk.set_block_absolute_y(0, 64, 0, Block::STONE.default_state.id);
        block_chunk.mark_dirty(true);
        level.write_chunks(vec![(pos, block_chunk)]).await;

        level.spawn_entity_generation(pos);
        let entity_chunk = level.get_entity_chunk(pos).await;
        entity_chunk.data.lock().unwrap().push(NbtCompound::new());
        entity_chunk.mark_dirty(true);

        level.save_and_flush().await.unwrap();

        // A new reader must see the checkpoint while the original level is still running.
        let reopened = Level::from_root_folder(
            &config,
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let (tx, mut rx) = mpsc::channel(1);
        reopened
            .chunk_saver
            .fetch_chunks(&reopened.level_folder, &[pos], tx)
            .await;
        let Some(LoadedData::Loaded(saved_block)) = rx.recv().await else {
            panic!("block chunk was not persisted");
        };
        assert_eq!(
            saved_block.section.get_block_absolute_y(0, 64, 0),
            Some(Block::STONE.default_state.id)
        );
        let saved = reopened.get_entity_chunk(pos).await;
        assert_eq!(saved.data.lock().unwrap().len(), 1);
        reopened.shutdown().await;
        level.shutdown().await;
    }

    #[tokio::test]
    async fn ordinary_entity_writer_holds_checkpoint_fence_after_dirty_check() {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let pos = Vector2::new(0, 0);
        let chunk = level.get_entity_chunk(pos).await;
        chunk.live.store(true, Ordering::Release);
        let mut record = NbtCompound::new();
        record.put_int("Age", 1);
        chunk.data.lock().unwrap().push(record.clone());
        chunk.mark_dirty(true);

        let (resume, reached) = level.entity_saver.pause_next_save_after_dirty_check();
        let writer = tokio::spawn({
            let level = level.clone();
            async move { level.flush_saved_regions().await }
        });
        timeout(Duration::from_secs(5), reached)
            .await
            .unwrap()
            .unwrap();
        assert!(level.try_entity_checkpoint().is_none());
        let competing_writer = level.flush_saved_regions();
        tokio::pin!(competing_writer);
        assert!(futures::poll!(&mut competing_writer).is_pending());
        assert!(chunk.is_dirty());

        resume.send(()).unwrap();
        writer.await.unwrap().unwrap();
        competing_writer.await.unwrap();
        let gate = level.lock_entity_checkpoint().await;
        let checkpoint = level
            .active_passenger_checkpoint_chunk(&gate, pos)
            .await
            .unwrap();
        record.put_int("Age", 2);
        *checkpoint.data.lock().unwrap() = vec![record.clone()];
        level
            .write_entity_chunk_durable(&gate, pos, checkpoint)
            .await
            .unwrap();
        drop(gate);
        level.flush_saved_regions().await.unwrap();

        let reopened = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let saved = reopened.get_entity_chunk(pos).await;
        assert_eq!(*saved.data.lock().unwrap(), vec![record]);
        reopened.shutdown().await;
        level.shutdown().await;
    }

    #[tokio::test]
    async fn cleaning_entity_chunk_keeps_it_cached_until_saved() {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let pos = Vector2::new(0, 0);
        level.spawn_entity_generation(pos);
        let chunk = level.get_entity_chunk(pos).await;
        chunk.data.lock().unwrap().push(NbtCompound::new());
        chunk.mark_dirty(true);

        level.clean_entity_chunks([pos]);
        let cached = level.get_entity_chunk_sync(&pos).unwrap();
        assert!(Arc::ptr_eq(&chunk, &cached));

        level.shutdown().await;
        let reopened = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let saved = reopened.get_entity_chunk(pos).await;
        assert_eq!(saved.data.lock().unwrap().len(), 1);
        reopened.shutdown().await;
    }

    #[tokio::test]
    async fn durable_publication_rejects_a_cached_failed_read_fallback() {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let pos = Vector2::new(0, 0);
        std::fs::create_dir_all(&level.level_folder.entities_folder).unwrap();
        std::fs::write(
            level.level_folder.entities_folder.join("r.0.0.pump"),
            b"invalid region",
        )
        .unwrap();
        let fallback = level.get_entity_chunk(pos).await;
        assert!(fallback.data.lock().unwrap().is_empty());
        assert!(level.get_entity_chunk_checked(pos).await.is_err());
        assert!(
            level
                .write_entity_chunk_durable(&level.lock_entity_checkpoint().await, pos, fallback)
                .await
                .is_err()
        );
        level.shutdown().await;
    }

    #[tokio::test]
    async fn generating_entity_chunk_twice_keeps_existing_records() {
        let folder = TempDir::new().unwrap();
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            folder.path().to_path_buf(),
            0,
            Dimension::OVERWORLD,
        );
        let pos = Vector2::new(0, 0);

        level.spawn_entity_generation(pos);
        let first = level.get_entity_chunk(pos).await;
        first.data.lock().unwrap().push(NbtCompound::new());
        first.mark_dirty(true);

        level.spawn_entity_generation(pos);
        let cached = level.get_entity_chunk(pos).await;
        assert!(Arc::ptr_eq(&first, &cached));
        assert_eq!(cached.data.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn dimension_paths_26_2() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();
        let config = LevelConfig::default();

        let overworld_level =
            Level::from_root_folder(&config, root.clone(), 0, Dimension::OVERWORLD);
        assert_eq!(
            overworld_level.level_folder.dim_folder,
            root.join("dimensions").join("minecraft").join("overworld")
        );
        assert_eq!(
            overworld_level.level_folder.region_folder,
            root.join("dimensions")
                .join("minecraft")
                .join("overworld")
                .join("region")
        );

        let nether_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_NETHER);
        assert_eq!(
            nether_level.level_folder.dim_folder,
            root.join("dimensions").join("minecraft").join("the_nether")
        );

        let end_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_END);
        assert_eq!(
            end_level.level_folder.dim_folder,
            root.join("dimensions").join("minecraft").join("the_end")
        );
    }

    #[tokio::test]
    async fn legacy_dimension_fallback() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().to_path_buf();
        let config = LevelConfig::default();

        // Create legacy directories
        std::fs::create_dir_all(root.join("region")).unwrap();
        std::fs::create_dir_all(root.join("DIM-1").join("region")).unwrap();
        std::fs::create_dir_all(root.join("DIM1").join("region")).unwrap();

        let overworld_level =
            Level::from_root_folder(&config, root.clone(), 0, Dimension::OVERWORLD);
        assert_eq!(overworld_level.level_folder.dim_folder, root);

        let nether_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_NETHER);
        assert_eq!(nether_level.level_folder.dim_folder, root.join("DIM-1"));

        let end_level = Level::from_root_folder(&config, root.clone(), 0, Dimension::THE_END);
        assert_eq!(end_level.level_folder.dim_folder, root.join("DIM1"));
    }
}
