use crate::chunk_system::{ChunkListener, ChunkLoading, GenerationSchedule, IOLock, LevelChannel};
use crate::entity_uuid_ledger::{EntityUuidLedger, SavedEntityUuidLocation, record_uuids};
use crate::generation::generator::WorldGenerator;
use crate::lighting::DynamicLightEngine;
use crate::world_info::data_files::read_world_gen_settings;
use crate::{
    chunk::{
        ChunkData, ChunkEntityData, ChunkReadingError,
        format::{TerrainInfo, anvil::SingleChunkDataSerializer},
        io::{
            Dirtiable, FileIO, LoadedData,
            converter::{ChunkConversionError, RegionFormat, convert_folder},
            file_manager::{ChunkFileManager, LevelFileIO, RegionRead},
        },
        palette::has_random_ticking_fluid,
    },
    generation::{
        get_world_gen_with_overrides, get_world_gen_with_runtime_settings,
        worldgen_overrides::{RuntimeNoiseSettings, WorldgenOverrides},
    },
    tick::{OrderedTick, ScheduledTick, TickPriority, order},
    world::WorldPortalExt,
};
use arc_swap::{ArcSwap, ArcSwapOption};
use crossbeam::queue::SegQueue;
use dashmap::{DashMap, Entry};
use pumpkin_config::{chunk::ChunkConfig, lighting::LightingEngineConfig, world::LevelConfig};
use pumpkin_data::biome::Biome;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::noise_settings::NoiseSettings;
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
pub(crate) struct SnapshotEpochs(
    Mutex<FxHashMap<Vector2<i32>, (usize, u64)>>,
    // Separate lock: a live reader may consult admission while holding the public-map shard.
    // The snapshot transition lock deliberately takes that shard in the opposite order.
    Mutex<FxHashMap<Vector2<i32>, usize>>,
);

#[must_use = "keep the position closed until the old public map entry has been removed"]
pub(crate) struct EvictingChunk<'a> {
    epochs: &'a SnapshotEpochs,
    pos: Vector2<i32>,
}

impl Drop for EvictingChunk<'_> {
    fn drop(&mut self) {
        let mut retiring = self
            .epochs
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = retiring.get_mut(&self.pos) {
            *count -= 1;
            if *count == 0 {
                retiring.remove(&self.pos);
            }
        }
    }
}

impl SnapshotEpochs {
    pub(crate) fn begin_eviction(&self, pos: Vector2<i32>) -> EvictingChunk<'_> {
        let mut retiring = self
            .1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *retiring.entry(pos).or_default() += 1;
        EvictingChunk { epochs: self, pos }
    }

    fn eviction_in_progress(&self, pos: Vector2<i32>) -> bool {
        self.1
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&pos)
    }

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

/// Flushes world-owned chunk state (such as live block entities) into `chunk`
/// immediately before it is persisted or unloaded.
pub trait ChunkSaveHook: Send + Sync {
    fn before_chunk_save(&self, chunk: &ChunkData, unloading: bool);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadedChunkChange {
    Loaded(Vector2<i32>),
    Unloaded(Vector2<i32>),
}

pub type ChunkSaver = LevelFileIO<ChunkData>;

pub type EntitySaver = LevelFileIO<ChunkEntityData>;

/// Generation parameters needed by lighting and storage before any terrain is generated.
struct LevelGeneration {
    dimension: Dimension,
    dimension_type_id: i32,
    seed: Seed,
    is_flat: bool,
    noise_settings: &'static NoiseSettings,
    generator: Option<Arc<WorldGenerator>>,
    deferred: Option<WorldGenInit>,
}

/// The `Level` module provides functionality for working with chunks within or outside a Minecraft world.
///
/// Key features include:
///
/// - **Chunk Loading:** Efficiently loads chunks from disk.
/// - **Chunk Caching:** Stores accessed chunks in memory for faster access.
/// - **Chunk Generation:** Generates new chunks on-demand using a specified `WorldGenerator`.
///
/// For more details on world generation, refer to the `WorldGenerator` module.
struct WorldGenInit {
    seed: Seed,
    dimension: Dimension,
    is_flat: bool,
    flat_layers: Vec<crate::generation::generator::FlatLayer>,
    flat_biome: String,
    generator_settings_name: Option<String>,
    biome_source: Option<crate::world_info::BiomeSource>,
    structure_overrides: Option<Vec<String>>,
    runtime_settings: Option<RuntimeNoiseSettings>,
}

impl WorldGenInit {
    fn configured(
        seed: Seed,
        dimension: Dimension,
        generator: Option<&crate::world_info::Generator>,
        worldgen: Option<&WorldgenOverrides>,
    ) -> Self {
        let mut is_flat = false;
        let mut flat_layers = Vec::new();
        let mut flat_biome = "minecraft:plains".to_string();
        let mut generator_settings_name: Option<String> = None;
        let mut biome_source: Option<crate::world_info::BiomeSource> = None;
        let mut structure_overrides: Option<Vec<String>> = None;

        if let Some(generator) = generator {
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

        let runtime_settings = (!is_flat)
            .then(|| {
                worldgen.and_then(|overrides| {
                    overrides.settings(generator_settings_name.as_deref(), &dimension)
                })
            })
            .flatten();
        Self {
            seed,
            dimension,
            is_flat,
            flat_layers,
            flat_biome,
            generator_settings_name,
            biome_source,
            structure_overrides,
            runtime_settings,
        }
    }

    fn build(self) -> WorldGenerator {
        get_world_gen_with_runtime_settings(
            self.seed,
            self.dimension,
            self.is_flat,
            self.flat_layers,
            self.flat_biome,
            self.generator_settings_name.as_deref(),
            self.biome_source.as_ref(),
            self.structure_overrides.as_deref(),
            self.runtime_settings.as_ref(),
        )
    }
}

/// `FlatLevelSource.getSeaLevel()` in Java 26.3: flat worlds ignore their noise settings.
pub const FLAT_SEA_LEVEL: i32 = -63;

pub struct Level {
    pub seed: Seed,
    biome_zoom_seed: i64,
    pub world_portal: ArcSwap<Option<Arc<dyn WorldPortalExt>>>,
    pub chunk_save_hook: ArcSwap<Option<Weak<dyn ChunkSaveHook>>>,
    pub level_folder: Arc<LevelFolder>,
    pub lighting_config: LightingEngineConfig,

    /// Counts the number of ticks that have been scheduled for this world
    schedule_tick_counts: AtomicU64,

    // Chunks that are paired with chunk watchers. When a chunk is no longer watched, it is removed
    // from the loaded chunks map and sent to the underlying ChunkIO
    pub loaded_chunks: Arc<DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>>,
    pub(crate) io_lock: crate::chunk_system::IOLock,
    pub(crate) loaded_chunk_changes: Arc<SegQueue<LoadedChunkChange>>,
    pub(crate) loaded_chunk_deltas: Arc<SegQueue<LoadedChunkChange>>,
    pub loaded_chunks_gen: Arc<AtomicU64>,
    pub(crate) snapshot_epochs: Arc<SnapshotEpochs>,
    pub(crate) block_io_lock: IOLock,
    pub(crate) before_chunk_unload: Arc<OnceLock<Box<BeforeChunkUnload>>>,
    pub(crate) finishing_veins: Mutex<FxHashSet<Vector2<i32>>>,
    loaded_entity_chunks: Arc<DashMap<Vector2<i32>, SyncEntityChunk, FxBuildHasher>>,
    entity_uuids: EntityUuidLedger,
    saved_entity_uuids: Arc<EntityUuidLedger>,
    active_snapshot_uuids: EntityUuidLedger,
    // Ordinary loading can fall back to an empty chunk after an I/O error.
    // That fallback is not authoritative enough for durable publication.
    failed_entity_reads: dashmap::DashSet<Vector2<i32>, FxBuildHasher>,
    pub chunks_with_scheduled_ticks: Arc<dashmap::DashSet<Vector2<i32>, FxBuildHasher>>,
    pub chunk_loading: Mutex<ChunkLoading>,

    chunk_watchers: Arc<DashMap<Vector2<i32>, usize, FxBuildHasher>>,

    pub chunk_saver: Arc<ChunkSaver>,
    entity_saver: Arc<EntitySaver>,
    // Orders activation, snapshots and ordinary region writes with durable checkpoints.
    entity_checkpoint_gate: tokio::sync::Mutex<()>,
    // Separate, test-only admission barrier: never lend the real checkpoint gate.
    #[cfg(any(test, feature = "checkpoint-test-control"))]
    periodic_entity_flush_admission: tokio::sync::Mutex<()>,

    world_gen: ArcSwapOption<WorldGenerator>,
    world_gen_init: Mutex<Option<WorldGenInit>>,
    pub dimension: Dimension,
    pub noise_settings: &'static NoiseSettings,
    /// The generator's sea level: the noise settings' value, or Java's `FlatLevelSource` -63.
    pub sea_level: i32,
    pub dimension_type_id: i32,

    /// Handles runtime lighting updates
    pub light_engine: DynamicLightEngine,

    /// Tracks tasks associated with this world instance
    tasks: TaskTracker,
    pub rt_handle: OnceLock<tokio::runtime::Handle>,
    pub chunk_system_tasks: TaskTracker,
    /// Notification that interrupts tasks for shutdown
    pub cancel_token: CancellationToken,

    self_weak: Weak<Self>,
    chunk_system_started: AtomicBool,
    pub shut_down_chunk_system: AtomicBool,
    pub should_save: AtomicBool,
    pub(crate) flush_requests: SegQueue<oneshot::Sender<Result<(), String>>>,
    pub should_unload: AtomicBool,
    /// Whether periodic autosaving is enabled. Toggled by `/save-off` and `/save-on`;
    /// a manual `/save-all` still saves while this is `false`.
    pub save_enabled: AtomicBool,
    /// Number of ticks between autosave checks. If 0, autosave is disabled.
    pub autosave_ticks: u64,
    /// Server-side distant terrain LOD streaming config (up to 2,048 chunks).
    pub distant_lod_config: pumpkin_config::world::DistantLodConfig,
    /// Bounded cache of saved/loaded chunk surface summaries for distant LOD overlays.
    pub lod_surface_cache: Arc<crate::lod::LodSurfaceCache>,
    /// Skip writing freshly generated chunks that were never modified by players or gameplay.
    pub elide_untouched_chunks: bool,

    pending_entity_generations:
        Arc<DashMap<Vector2<i32>, Vec<oneshot::Sender<SyncEntityChunk>>, FxBuildHasher>>,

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

/// Defers unload of a generated vein's owner while its pending work is
/// recorded, or of a neighboring chunk while water can flow into it.
pub struct VeinOwner<'a> {
    level: &'a Level,
    pos: Vector2<i32>,
}

impl Drop for VeinOwner<'_> {
    fn drop(&mut self) {
        self.level
            .finishing_veins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.pos);
    }
}

impl LevelFolder {
    pub fn open(
        root_folder: PathBuf,
        dimension: &Dimension,
        chunk_config: &ChunkConfig,
    ) -> Result<Self, ChunkConversionError> {
        let dim_folder = Level::dimension_folder(&root_folder, dimension);
        let region_folder = dim_folder.join("region");
        let entities_folder = dim_folder.join("entities");
        let poi_folder = dim_folder.join("poi");

        std::fs::create_dir_all(&region_folder)?;
        std::fs::create_dir_all(&entities_folder)?;
        std::fs::create_dir_all(&poi_folder)?;

        let target_format = RegionFormat::from_config(chunk_config);
        for folder in [&region_folder, &entities_folder] {
            let stats = convert_folder(folder, chunk_config, true).inspect_err(|err| {
                error!(
                    "Failed converting region files in {} to {} format: {err}",
                    folder.display(),
                    target_format.name()
                );
            })?;
            if stats.regions_converted > 0 {
                info!(
                    "Converted {} region(s) ({} chunk(s)) in {} to {} format",
                    stats.regions_converted,
                    stats.chunks_converted,
                    folder.display(),
                    target_format.name()
                );
            }
        }

        Ok(Self {
            root_folder,
            dim_folder,
            region_folder,
            entities_folder,
            poi_folder,
        })
    }
}

struct FetchTicket<'a> {
    level: &'a Level,
    pos: Vector2<i32>,
}

impl Drop for FetchTicket<'_> {
    fn drop(&mut self) {
        let mut loading = self
            .level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loading.remove_force_ticket(self.pos);
        loading.send_change();
    }
}

impl Level {
    #[must_use]
    pub fn dimension_folder(root_folder: &std::path::Path, dimension: &Dimension) -> PathBuf {
        let (namespace, name) = match dimension.minecraft_name.split_once(':') {
            Some((ns, n)) => (ns, n),
            None => ("minecraft", dimension.minecraft_name),
        };

        // 26.2 canonical layout: root_folder/dimensions/<namespace>/<name>
        let canonical_dim_folder = root_folder.join("dimensions").join(namespace).join(name);

        // Check if canonical 26.2 folder exists, or fall back to pre-26.2 legacy folders
        if canonical_dim_folder.exists() {
            canonical_dim_folder
        } else if dimension.minecraft_name == Dimension::OVERWORLD.minecraft_name
            && root_folder.join("region").exists()
        {
            root_folder.to_path_buf()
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
        }
    }

    pub fn from_root_folder(
        level_config: &LevelConfig,
        root_folder: PathBuf,
        seed: i64,
        dimension: Dimension,
    ) -> std::io::Result<Arc<Self>> {
        Self::from_root_folder_with_overrides(level_config, root_folder, seed, dimension, None)
    }

    /// Opens a level using its enabled datapack noise resources.
    pub fn from_root_folder_with_overrides(
        level_config: &LevelConfig,
        root_folder: PathBuf,
        seed: i64,
        dimension: Dimension,
        worldgen: Option<&WorldgenOverrides>,
    ) -> std::io::Result<Arc<Self>> {
        let folder = LevelFolder::open(root_folder, &dimension, &level_config.chunk).map_err(
            |err| match err {
                ChunkConversionError::Io(err) => err,
                other => std::io::Error::other(other),
            },
        )?;
        let settings = worldgen
            .and_then(|overrides| overrides.dimension(dimension.minecraft_name))
            .or_else(|| {
                read_world_gen_settings(&folder.root_folder)
                    .and_then(|mut settings| settings.dimensions.remove(dimension.minecraft_name))
            });
        let dimension_type_id = worldgen
            .and_then(|overrides| overrides.dimension_type_id(dimension.minecraft_name))
            .unwrap_or(i32::from(dimension.id));
        let init = WorldGenInit::configured(
            Seed(seed as u64),
            dimension,
            settings.as_ref().map(|settings| &settings.generator),
            worldgen,
        );
        let noise_settings = init
            .runtime_settings
            .as_ref()
            .map(|runtime| runtime.settings)
            .or_else(|| {
                init.generator_settings_name
                    .as_deref()
                    .and_then(NoiseSettings::from_name)
            })
            .unwrap_or_else(|| NoiseSettings::from_dimension(&init.dimension));
        Ok(Self::from_folder(
            level_config,
            folder,
            LevelGeneration {
                dimension: init.dimension.clone(),
                dimension_type_id,
                seed: init.seed,
                is_flat: init.is_flat,
                noise_settings,
                generator: None,
                deferred: Some(init),
            },
        ))
    }

    #[must_use]
    pub fn configured_generator(
        seed: Seed,
        dimension: Dimension,
        generator: Option<&crate::world_info::Generator>,
    ) -> Arc<WorldGenerator> {
        Arc::new(WorldGenInit::configured(seed, dimension, generator, None).build())
    }

    #[must_use]
    pub fn from_folder_with_world_generator(
        level_config: &LevelConfig,
        folder: LevelFolder,
        world_gen: Arc<WorldGenerator>,
    ) -> Arc<Self> {
        let dimension = world_gen.dimension().clone();
        let dimension_type_id = i32::from(dimension.id);
        let noise_settings = world_gen.vanilla().map_or_else(
            || NoiseSettings::from_dimension(&dimension),
            |vanilla| vanilla.settings,
        );
        Self::from_folder(
            level_config,
            folder,
            LevelGeneration {
                dimension,
                dimension_type_id,
                seed: Seed(world_gen.seed()),
                is_flat: matches!(world_gen.as_ref(), WorldGenerator::Flat(_)),
                noise_settings,
                generator: Some(world_gen),
                deferred: None,
            },
        )
    }

    fn entity_saver(
        chunk_config: &ChunkConfig,
        saved_entity_uuids: &Arc<EntityUuidLedger>,
    ) -> Arc<EntitySaver> {
        let encode = |chunk: &ChunkEntityData| chunk.serialize_with(record_uuids);
        match chunk_config {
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
        }
    }

    fn from_folder(
        level_config: &LevelConfig,
        folder: LevelFolder,
        generation: LevelGeneration,
    ) -> Arc<Self> {
        let level_folder = Arc::new(folder);
        let LevelGeneration {
            dimension,
            dimension_type_id,
            seed,
            is_flat,
            noise_settings,
            generator,
            deferred,
        } = generation;
        let dim_min_y = dimension.min_y;
        let dim_height = dimension.height;

        let chunk_saver = match &level_config.chunk {
            ChunkConfig::Linear => Arc::new(ChunkSaver::Linear(ChunkFileManager::new(()))),
            ChunkConfig::Anvil(config) => {
                Arc::new(ChunkSaver::Anvil(ChunkFileManager::new(config.clone())))
            }
            ChunkConfig::Pump => Arc::new(ChunkSaver::Pump(ChunkFileManager::new(()))),
        };
        let entity_uuids = EntityUuidLedger::open(&level_folder.entities_folder);
        let saved_entity_uuids = Arc::new(entity_uuids.copy());
        let entity_saver = Self::entity_saver(&level_config.chunk, &saved_entity_uuids);

        let pending_entity_generations =
            Arc::new(DashMap::with_hasher_and_shard_amount(FxBuildHasher, 4));
        let level_channel = Arc::new(LevelChannel::new());
        let thread_tracker = Mutex::new(Vec::new());
        let listener = Arc::new(ChunkListener::new());
        let rt_handle = OnceLock::new();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let _ = rt_handle.set(handle);
        }

        let _ = level_config.chunk_io_threads;
        let level_ref = Arc::new_cyclic(|self_weak| Self {
            seed,
            biome_zoom_seed: crate::biome::hash_seed(seed.0),
            world_portal: ArcSwap::new(Arc::new(None)),
            world_gen: ArcSwapOption::from(generator),
            world_gen_init: Mutex::new(deferred),
            dimension,
            noise_settings,
            sea_level: if is_flat {
                FLAT_SEA_LEVEL
            } else {
                noise_settings.sea_level
            },
            dimension_type_id,
            chunk_save_hook: ArcSwap::new(Arc::new(None)),
            level_folder,
            lighting_config: level_config.lighting,
            elide_untouched_chunks: level_config.elide_untouched_chunks,
            light_engine: DynamicLightEngine::new(dim_min_y, dim_min_y + dim_height),
            chunk_saver,
            entity_saver,
            entity_checkpoint_gate: tokio::sync::Mutex::new(()),
            #[cfg(any(test, feature = "checkpoint-test-control"))]
            periodic_entity_flush_admission: tokio::sync::Mutex::new(()),
            schedule_tick_counts: AtomicU64::new(0),
            loaded_chunks: Arc::default(),
            io_lock: Arc::default(),
            loaded_chunk_changes: Arc::new(SegQueue::new()),
            loaded_chunk_deltas: Arc::new(SegQueue::new()),
            loaded_chunks_gen: Arc::new(AtomicU64::new(0)),
            snapshot_epochs: Arc::default(),
            block_io_lock: Arc::new((Mutex::default(), tokio::sync::Notify::new())),
            before_chunk_unload: Arc::new(OnceLock::new()),
            finishing_veins: Mutex::default(),
            loaded_entity_chunks: Arc::default(),
            entity_uuids,
            saved_entity_uuids,
            active_snapshot_uuids: EntityUuidLedger::empty(),
            failed_entity_reads: dashmap::DashSet::default(),
            chunks_with_scheduled_ticks: Arc::new(dashmap::DashSet::with_hasher(FxBuildHasher)),
            chunk_loading: Mutex::new(ChunkLoading::new(level_channel.clone())),
            chunk_watchers: Arc::new(DashMap::with_hasher(FxBuildHasher)),
            tasks: TaskTracker::new(),
            rt_handle,
            chunk_system_tasks: TaskTracker::new(),
            cancel_token: CancellationToken::new(),
            self_weak: self_weak.clone(),
            chunk_system_started: AtomicBool::new(false),
            shut_down_chunk_system: AtomicBool::new(false),
            should_save: AtomicBool::new(false),
            flush_requests: SegQueue::new(),
            should_unload: AtomicBool::new(false),
            save_enabled: AtomicBool::new(true),
            autosave_ticks: level_config.autosave_ticks,
            distant_lod_config: level_config.distant_lod,
            lod_surface_cache: Arc::new(crate::lod::LodSurfaceCache::new(
                level_config.distant_lod.effective_max_cached_chunks(),
            )),
            pending_entity_generations,
            level_channel: level_channel.clone(),
            thread_tracker,
            chunk_listener: listener,
        });

        level_channel.attach_level(Arc::downgrade(&level_ref));

        level_ref
    }

    /// Snapshots live block entities before the chunk scheduler unpublishes a level chunk.
    pub fn before_chunk_unload(&self, callback: impl Fn(&ChunkData) + Send + Sync + 'static) {
        self.before_chunk_unload.get_or_init(|| Box::new(callback));
    }

    pub fn ensure_chunk_system_started(&self) {
        if self.chunk_system_started.load(Ordering::Acquire)
            || self.shut_down_chunk_system.load(Ordering::Relaxed)
        {
            return;
        }
        let mut tracker = self
            .thread_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.chunk_system_started.load(Ordering::Relaxed)
            || self.shut_down_chunk_system.load(Ordering::Relaxed)
        {
            return;
        }
        let Some(level_ref) = self.self_weak.upgrade() else {
            return;
        };
        GenerationSchedule::create(
            4,
            level_ref,
            self.level_channel.clone(),
            self.chunk_listener.clone(),
            tracker.as_mut(),
        );
        self.chunk_system_started.store(true, Ordering::Release);
    }

    pub(crate) fn chunk_save_hook(&self) -> Option<Arc<dyn ChunkSaveHook>> {
        self.chunk_save_hook
            .load()
            .as_ref()
            .as_ref()
            .and_then(Weak::upgrade)
    }

    pub fn set_world_gen(&self, generator: Arc<WorldGenerator>) {
        let mut init = self
            .world_gen_init
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *init = None;
        self.world_gen.store(Some(generator));
    }

    /// Atomically replaces the generator with `update(current)`; `update` may run more than
    /// once when another update races it.
    pub fn update_world_gen(
        &self,
        mut update: impl FnMut(&Arc<WorldGenerator>) -> Arc<WorldGenerator>,
    ) {
        let initial = self.world_gen();
        self.world_gen
            .rcu(|current| Some(update(current.as_ref().unwrap_or(&initial))));
    }

    #[must_use]
    pub(crate) fn world_gen_if_initialized(&self) -> Option<Arc<WorldGenerator>> {
        self.world_gen.load_full()
    }

    pub(crate) fn evict_idle_io_caches(&self) {
        self.chunk_saver.evict_idle();
        self.entity_saver.evict_idle();
    }

    /// Records a chunk's 4x4 surface summary into the distant LOD overlay cache.
    pub fn record_chunk_lod(&self, chunk: &ChunkData) {
        if self.distant_lod_config.is_enabled() {
            self.lod_surface_cache.record_chunk(chunk);
        }
    }

    /// Samples a `32x32` clipmap LOD tile for this level using SIMD terrain/biome estimation
    /// overlaid with any cached saved/loaded chunks.
    #[must_use]
    pub fn sample_lod_tile(&self, key: crate::lod::LodTileKey) -> crate::lod::LodTile {
        let world_gen = self.world_gen();
        crate::lod::sample_lod_tile(&world_gen, &self.lod_surface_cache, key)
    }

    pub fn world_gen(&self) -> Arc<WorldGenerator> {
        if let Some(generator) = self.world_gen.load_full() {
            return generator;
        }
        let mut init_guard = self
            .world_gen_init
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(generator) = self.world_gen.load_full() {
            return generator;
        }
        let generator = Arc::new(init_guard.take().map_or_else(
            || {
                get_world_gen_with_overrides(
                    self.seed,
                    self.dimension.clone(),
                    false,
                    Vec::new(),
                    String::new(),
                    None,
                    None,
                    None,
                    None,
                )
            },
            WorldGenInit::build,
        ));
        self.world_gen.store(Some(generator.clone()));
        generator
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

        if !handles.is_empty() {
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

        self.flush_all_regions().await;
    }

    /// Syncs block and entity region files and closes those with no pending I/O.
    pub async fn flush_all_regions(&self) {
        let world_id = self.level_folder.root_folder.display();
        info!("Flushing chunk and entity data to disk for {}...", world_id);
        let (chunk_res, entity_res) =
            tokio::join!(self.chunk_saver.flush_all(), self.entity_saver.flush_all());
        if let Err(err) = chunk_res {
            error!("Failed flushing chunk data: {err}");
        }
        if let Err(err) = entity_res {
            error!("Failed flushing entity data: {err}");
        }
        self.evict_idle_io_caches();
    }

    /// Waits for the chunk scheduler and region writer to persist a manual save.
    pub async fn save_and_flush(&self) -> Result<(), String> {
        if !self.chunk_system_started.load(Ordering::Acquire) {
            return self.flush_saved_regions().await;
        }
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
        #[cfg(any(test, feature = "checkpoint-test-control"))]
        let _periodic_admission = self.periodic_entity_flush_admission.lock().await;
        let _gate = self.lock_entity_checkpoint().await;
        self.entity_saver.flush_due().await;
    }

    /// Wait for any in-flight periodic entity flush and prevent later ones until
    /// the returned guard is dropped. Does not acquire the entity checkpoint.
    /// Release before awaiting the scheduler, manual flush or world shutdown.
    #[cfg(any(test, feature = "checkpoint-test-control"))]
    #[doc(hidden)]
    pub async fn pause_periodic_entity_flush_for_test(&self) -> MutexGuard<'_, ()> {
        self.periodic_entity_flush_admission.lock().await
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

    #[inline]
    fn sample_chunk_random_ticks(
        chunk: &ChunkData,
        samples_per_section: usize,
        lcg: &mut u32,
        ticks: &mut TickData,
    ) {
        let mut ticking_sections = chunk.section.randomly_ticking_sections().peekable();
        if ticking_sections.peek().is_none() {
            return;
        }
        let chunk_x_base = chunk.x * 16;
        let chunk_z_base = chunk.z * 16;
        let sections = chunk
            .section
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let min_y = chunk.section.min_y;

        for i in ticking_sections {
            let y_base = min_y + (i as i32 * 16);
            if let crate::chunk::palette::PalettedContainer::Homogeneous(block_state_id) =
                sections[i]
            {
                let tick_block =
                    block_state_id != BlockStateId::AIR && has_random_ticks(block_state_id);
                let tick_fluid =
                    block_state_id != BlockStateId::AIR && has_random_ticking_fluid(block_state_id);
                if !(tick_block || tick_fluid) {
                    for _ in 0..samples_per_section {
                        *lcg = lcg.wrapping_mul(3).wrapping_add(1_013_904_223);
                    }
                    continue;
                }
                let custom_block = tick_block && !block_state_id.is_vanilla();
                let vanilla_tick_block = tick_block && !custom_block;
                sections[i].sample_random_ticks(
                    lcg,
                    samples_per_section,
                    |x_off, y_in, z_off, _| {
                        let position = BlockPos::new(
                            chunk_x_base + x_off as i32,
                            y_base + y_in as i32,
                            chunk_z_base + z_off as i32,
                        );
                        if custom_block {
                            ticks.content_random_ticks.push((position, block_state_id));
                        }
                        if vanilla_tick_block || tick_fluid {
                            ticks.random_ticks.push(RandomTickSample {
                                position,
                                tick_block: vanilla_tick_block,
                                tick_fluid,
                            });
                        }
                    },
                );
                continue;
            }
            sections[i].sample_random_ticks(
                lcg,
                samples_per_section,
                |x_off, y_in, z_off, block_state_id| {
                    if block_state_id == BlockStateId::AIR {
                        return;
                    }
                    let tick_block = has_random_ticks(block_state_id);
                    let tick_fluid = has_random_ticking_fluid(block_state_id);
                    if !(tick_block || tick_fluid) {
                        return;
                    }
                    let custom_block = tick_block && !block_state_id.is_vanilla();
                    let position = BlockPos::new(
                        chunk_x_base + x_off as i32,
                        y_base + y_in as i32,
                        chunk_z_base + z_off as i32,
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
                },
            );
        }
    }

    pub fn get_tick_data(
        &self,
        active_chunks: &FxHashSet<Vector2<i32>>,
        random_tick_speed: i64,
    ) -> TickData {
        let samples_per_section = random_tick_speed.max(0) as usize;
        let mut ticks = TickData {
            block_ticks: Vec::new(),
            fluid_ticks: Vec::new(),
            random_ticks: Vec::with_capacity(active_chunks.len() * 3),
            content_random_ticks: Vec::new(),
        };

        if samples_per_section > 0 && !active_chunks.is_empty() {
            let mut lcg = rand::RngExt::random::<u32>(&mut rand::rng());
            for pos in active_chunks {
                if let Some(chunk) = self.loaded_chunks.get(pos) {
                    Self::sample_chunk_random_ticks(
                        chunk.value(),
                        samples_per_section,
                        &mut lcg,
                        &mut ticks,
                    );
                }
            }
        }
        self.collect_scheduled_ticks(&mut ticks);
        ticks
    }

    fn prune_empty_tick_chunk(&self, pos: Vector2<i32>) {
        if let Some(chunk) = self.loaded_chunks.get(&pos) {
            // Enqueue releases the queue lock before registering the chunk.
            self.chunks_with_scheduled_ticks.remove_if(&pos, |_| {
                !chunk.block_ticks.has_ticks() && !chunk.fluid_ticks.has_ticks()
            });
        } else if let dashmap::mapref::entry::Entry::Vacant(_entry) = self.loaded_chunks.entry(pos)
        {
            self.chunks_with_scheduled_ticks.remove(&pos);
        }
    }

    pub fn get_tick_data_for_chunks(
        &self,
        active_chunks: &[(Vector2<i32>, SyncChunk)],
        random_tick_speed: i64,
    ) -> TickData {
        let samples_per_section = random_tick_speed.max(0) as usize;
        let mut ticks = TickData {
            block_ticks: Vec::new(),
            fluid_ticks: Vec::new(),
            random_ticks: if samples_per_section > 0 {
                Vec::with_capacity((active_chunks.len() / 16).max(64))
            } else {
                Vec::new()
            },
            content_random_ticks: Vec::new(),
        };

        if samples_per_section > 0 && !active_chunks.is_empty() {
            if active_chunks.len() >= 1_024 {
                use rayon::prelude::{IndexedParallelIterator, ParallelIterator, ParallelSlice};
                type RandomTickBatch = (Vec<RandomTickSample>, Vec<(BlockPos, BlockStateId)>);
                let seed_base = rand::RngExt::random::<u32>(&mut rand::rng());
                let batches: Vec<RandomTickBatch> = active_chunks
                    .par_chunks(256)
                    .enumerate()
                    .map(|(chunk_idx, slice)| {
                        let mut local = TickData {
                            block_ticks: Vec::new(),
                            fluid_ticks: Vec::new(),
                            random_ticks: Vec::with_capacity(slice.len() * 3),
                            content_random_ticks: Vec::new(),
                        };
                        let mut lcg =
                            seed_base.wrapping_add((chunk_idx as u32).wrapping_mul(0x9E37_79B9));
                        for (_, chunk) in slice {
                            Self::sample_chunk_random_ticks(
                                chunk,
                                samples_per_section,
                                &mut lcg,
                                &mut local,
                            );
                        }
                        (local.random_ticks, local.content_random_ticks)
                    })
                    .collect();
                for (mut random_ticks, mut content_random_ticks) in batches {
                    ticks.random_ticks.append(&mut random_ticks);
                    ticks.content_random_ticks.append(&mut content_random_ticks);
                }
            } else {
                let mut lcg = rand::RngExt::random::<u32>(&mut rand::rng());
                for (_, chunk) in active_chunks {
                    Self::sample_chunk_random_ticks(
                        chunk,
                        samples_per_section,
                        &mut lcg,
                        &mut ticks,
                    );
                }
            }
        }
        self.collect_scheduled_ticks(&mut ticks);
        ticks
    }

    fn collect_scheduled_ticks(&self, ticks: &mut TickData) {
        // 2. Process chunks with scheduled ticks
        // We collect keys first to avoid holding DashSet shard lock while accessing loaded_chunks (deadlock risk)
        if !self.chunks_with_scheduled_ticks.is_empty() {
            let scheduled_chunk_pos: Vec<_> = self
                .chunks_with_scheduled_ticks
                .iter()
                .map(|p| *p)
                .collect();
            if scheduled_chunk_pos.len() >= 2_048 {
                use rayon::prelude::{ParallelIterator, ParallelSlice};
                let batches: Vec<_> = scheduled_chunk_pos
                    .par_chunks(256)
                    .map(|slice| {
                        let mut local_block = Vec::new();
                        let mut local_fluid = Vec::new();
                        let mut to_remove = Vec::new();
                        for &pos in slice {
                            if let Some(chunk) = self.loaded_chunks.get(&pos) {
                                let chunk = chunk.value();
                                let (mut block, save_blocks) = chunk.block_ticks.step_for_save();
                                let (mut fluid, save_fluids) = chunk.fluid_ticks.step_for_save();
                                let pending =
                                    chunk.block_ticks.has_ticks() || chunk.fluid_ticks.has_ticks();
                                if save_blocks || save_fluids {
                                    chunk.mark_dirty(true);
                                }
                                local_block.append(&mut block);
                                local_fluid.append(&mut fluid);
                                if !pending {
                                    to_remove.push(pos);
                                }
                            } else {
                                to_remove.push(pos);
                            }
                        }
                        (local_block, local_fluid, to_remove)
                    })
                    .collect();
                for (mut block, mut fluid, to_remove) in batches {
                    ticks.block_ticks.append(&mut block);
                    ticks.fluid_ticks.append(&mut fluid);
                    for pos in to_remove {
                        self.prune_empty_tick_chunk(pos);
                    }
                }
            } else {
                for pos in scheduled_chunk_pos {
                    if let Some(chunk) = self.loaded_chunks.get(&pos) {
                        let chunk = chunk.value();
                        let (mut block, save_blocks) = chunk.block_ticks.step_for_save();
                        let (mut fluid, save_fluids) = chunk.fluid_ticks.step_for_save();
                        let pending =
                            chunk.block_ticks.has_ticks() || chunk.fluid_ticks.has_ticks();
                        if save_blocks || save_fluids {
                            // The remaining delays and the removal of dispatched ticks are save data.
                            chunk.mark_dirty(true);
                        }
                        ticks.block_ticks.append(&mut block);
                        ticks.fluid_ticks.append(&mut fluid);

                        // Remove from set if it no longer has ticks
                        if !pending {
                            self.chunks_with_scheduled_ticks.remove_if(&pos, |_| {
                                !chunk.block_ticks.has_ticks() && !chunk.fluid_ticks.has_ticks()
                            });
                        }
                    } else {
                        self.prune_empty_tick_chunk(pos);
                    }
                }
            }

            if ticks.block_ticks.len() > 1 {
                ticks.block_ticks.sort_unstable();
            }
            if ticks.fluid_ticks.len() > 1 {
                ticks.fluid_ticks.sort_unstable();
            }
        }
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
        // Preserve the infallible API without publishing or saving a replacement chunk.
        self.try_get_or_fetch_chunk(pos, &f)
            .await
            .unwrap_or_else(|| f(&ChunkData::empty_sync(pos.x, pos.y)))
    }

    /// Returns None if a saved chunk cannot load, for example when its biome is unavailable.
    pub async fn try_get_or_fetch_chunk<R, F: Fn(&SyncChunk) -> R>(
        self: &Arc<Self>,
        pos: Vector2<i32>,
        f: F,
    ) -> Option<R> {
        if let Some(res) = self.read_chunk_sync(&pos, &f) {
            return Some(res);
        }
        let chunk = self.fetch_chunk(pos).await?;
        if self
            .snapshot_epochs
            .transition(pos, || self.loaded_chunks.insert(pos, chunk.clone()))
            .is_none()
        {
            self.loaded_chunk_changes
                .push(LoadedChunkChange::Loaded(pos));
            self.loaded_chunk_deltas
                .push(LoadedChunkChange::Loaded(pos));
            self.loaded_chunks_gen.fetch_add(1, Ordering::Release);
        }
        if chunk.block_ticks.has_ticks() || chunk.fluid_ticks.has_ticks() {
            self.chunks_with_scheduled_ticks.insert(pos);
        }
        Some(f(&chunk))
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
        self.region_snapshot(region, RegionRead::Status)
            .await
            .map(|slot| slot.map(|chunk| chunk.map(|info| info.status)))
    }

    /// As for `region_chunk_statuses`, including save metadata and whether
    /// a loaded or queued chunk superseded the underlying record.
    pub async fn region_chunk_info(
        &self,
        region: Vector2<i32>,
    ) -> [Option<Option<TerrainInfo>>; 1024] {
        self.region_snapshot(region, RegionRead::Metadata).await
    }

    async fn region_snapshot(
        &self,
        region: Vector2<i32>,
        read: RegionRead,
    ) -> [Option<Option<TerrainInfo>>; 1024] {
        use crate::chunk::io::region_chunk_index;
        let mut statuses = self
            .chunk_saver
            .region_chunk_info(&self.level_folder, region, read)
            .await;
        for z in 0..32 {
            for x in 0..32 {
                let pos = Vector2::new(region.x * 32 + x, region.y * 32 + z);
                if let Some(chunk) = self.loaded_chunks.get(&pos) {
                    statuses[region_chunk_index(pos)] =
                        Some(Some(TerrainInfo::in_memory(chunk.status)));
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

    #[inline]
    #[must_use]
    pub fn has_loaded_chunk_changes(&self) -> bool {
        !self.loaded_chunk_changes.is_empty()
    }

    pub fn loaded_chunk_changes(&self) -> impl Iterator<Item = LoadedChunkChange> + '_ {
        std::iter::from_fn(|| self.loaded_chunk_changes.pop())
    }

    pub fn drain_loaded_chunk_deltas(&self) -> impl Iterator<Item = LoadedChunkChange> + '_ {
        std::iter::from_fn(|| self.loaded_chunk_deltas.pop())
    }

    async fn fetch_chunk(self: &Arc<Self>, pos: Vector2<i32>) -> Option<SyncChunk> {
        let recv = self.chunk_listener.add_single_chunk_listener(pos);

        {
            let mut lock = self
                .chunk_loading
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lock.add_force_ticket(pos);
            lock.send_change();
        };

        let _ticket = FetchTicket { level: self, pos };
        // The scheduler drops listeners for chunks waiting on a plugin.
        recv.await
            .ok()?
            .inspect_err(|err| {
                error!("Failed to fetch chunk ({}, {}): {err}", pos.x, pos.y);
            })
            .ok()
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
                            LoadedData::Error((pos, err)) if err.is_unsupported_data_version() => {
                                tracing::error!(
                                    "Refusing to load entity chunk ({}, {}) (leaving stored chunk untouched): {err}",
                                    pos.x,
                                    pos.y
                                );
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
            Err(err) if err.is_unsupported_data_version() => {
                error!(
                    "Refusing to load entity chunk ({}, {}) (leaving stored chunk untouched): {err}",
                    pos.x, pos.y
                );
                // Return an uncached empty chunk so callers cannot save over the stored chunk.
                Arc::new(ChunkEntityData {
                    x: pos.x,
                    z: pos.y,
                    data: std::sync::Mutex::new(Vec::new()),
                    live: AtomicBool::new(false),
                    dirty: AtomicBool::new(false),
                })
            }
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

    #[must_use]
    pub const fn biome_zoom_seed(&self) -> i64 {
        self.biome_zoom_seed
    }

    #[must_use]
    pub fn biome_zoom(&self) -> crate::biome::cached_chunk_resolver::BiomeZoom {
        crate::biome::cached_chunk_resolver::BiomeZoom {
            loaded_chunks: Arc::clone(&self.loaded_chunks),
            seed: self.biome_zoom_seed,
        }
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

    /// Persist loaded terrain and entity records before publishing dependent dimension data.
    pub async fn save_chunk_snapshot(
        &self,
        positions: &[Vector2<i32>],
    ) -> Result<(), crate::chunk::ChunkWritingError> {
        let hook = self.chunk_save_hook();
        let mut terrain = Vec::new();
        let mut entities = Vec::new();
        for &pos in positions {
            if let Some(chunk) = self
                .loaded_chunks
                .get(&pos)
                .map(|entry| entry.value().clone())
            {
                if let Some(hook) = &hook {
                    hook.before_chunk_save(&chunk, false);
                }
                terrain.push((pos, chunk));
            } else if self
                .io_lock
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&pos)
            {
                // The unload hook or writer still owns the only copy. A later save can retry.
                return Err(crate::chunk::ChunkWritingError::IoError(
                    std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "Arena chunk is being saved",
                    ),
                ));
            }
            if let Some(chunk) = self.get_entity_chunk_sync(&pos) {
                entities.push((pos, chunk));
            }
        }
        self.set_save_time(terrain.iter().map(|(_, chunk)| chunk));
        self.chunk_saver
            .save_chunks(&self.level_folder, terrain)
            .await?;
        self.chunk_saver.sync_regions(positions).await?;
        self.entity_saver
            .save_chunks(&self.level_folder, entities)
            .await?;
        self.entity_saver.sync_regions(positions).await
    }

    /// Record the game's clock once per terrain save batch. PUMP has no
    /// `LastUpdate` field. Keep its binary format and hot write path unchanged.
    fn set_save_time<'a>(&self, chunks: impl Iterator<Item = &'a SyncChunk>) {
        if matches!(self.chunk_saver.as_ref(), LevelFileIO::Pump(_)) {
            return;
        }
        let portal = self.world_portal.load_full();
        let Some(tick) = portal.as_ref().as_ref().and_then(|world| world.game_time()) else {
            return;
        };
        for chunk in chunks {
            chunk
                .preserved_tags
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put_long("LastUpdate", tick);
        }
    }

    pub async fn write_chunks(&self, chunks_to_write: Vec<(Vector2<i32>, SyncChunk)>) {
        if chunks_to_write.is_empty() {
            return;
        }

        self.set_save_time(chunks_to_write.iter().map(|(_, chunk)| chunk));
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
        self.set_save_time(std::iter::once(&chunk));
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

    /// Reserve before checking identity. The scheduler checks this set and
    /// removes the published chunk in the same critical section.
    /// Returns None if already reserved or no longer published with this
    /// identity. Drop the reservation before awaiting other work.
    #[must_use = "keep the reservation until the generated water update completes"]
    pub fn reserve_vein_owner(&self, owner: &SyncChunk) -> Option<VeinOwner<'_>> {
        let pos = Vector2::new(owner.x, owner.z);
        if !self
            .finishing_veins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pos)
        {
            return None;
        }
        let guard = VeinOwner { level: self, pos };
        (self.read_chunk_sync(&pos, |loaded| Arc::ptr_eq(loaded, owner)) == Some(true))
            .then_some(guard)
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

    /// Admission fence for transient state changes that must not begin after the live
    /// block-entity snapshot. Call inside the matching `read_chunk_sync` map guard.
    pub fn chunk_eviction_in_progress(&self, pos: &Vector2<i32>) -> bool {
        self.snapshot_epochs.eviction_in_progress(*pos)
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
        self.get_rough_biome_id(position)
            .map_or(&Biome::THE_VOID, |id| {
                Biome::from_id(id).unwrap_or(&Biome::PLAINS)
            })
    }

    pub fn get_rough_biome_id(&self, position: &BlockPos) -> Option<u8> {
        let (chunk_coordinate, relative) = position.chunk_and_chunk_relative_position();
        let id = self.read_chunk_sync(&chunk_coordinate, |chunk| {
            chunk.section.get_rough_biome_absolute_y(
                relative.x as usize,
                relative.y,
                relative.z as usize,
            )
        });
        id.flatten()
    }

    /// Resolves a block biome using the same quart cells as the chunk sent to the client.
    #[must_use]
    pub fn try_get_biome(&self, position: &BlockPos) -> Option<&'static Biome> {
        let origin = position.chunk_position();
        let chunk = self.read_chunk_sync(&origin, Arc::clone)?;
        self.biome_in_chunk(position, &chunk)
    }

    /// Resolve a seeded biome when the caller already holds the containing chunk.
    #[must_use]
    pub fn biome_in_chunk(&self, position: &BlockPos, chunk: &ChunkData) -> Option<&'static Biome> {
        let origin = position.chunk_position();
        debug_assert_eq!((origin.x, origin.y), (chunk.x, chunk.z));
        let min_y = chunk.section.min_y;
        let max_y = min_y + (chunk.section.count as i32) * 16 - 1;
        let quart = crate::generation::biome::get_biome_blend_unclamped(
            self.biome_zoom_seed,
            position.0.x,
            position.0.y.clamp(min_y, max_y),
            position.0.z,
        );
        let target = Vector2::new(quart.x >> 2, quart.z >> 2);
        if target != origin
            && let Some(neighbor) = self.read_chunk_sync(&target, Arc::clone)
        {
            return Biome::from_id(
                neighbor
                    .section
                    .get_noise_biome_quart(quart.x, quart.y, quart.z)?,
            );
        }

        // CachedChunkBiomeResolver extends the nearest edge for unloaded neighbors.
        let x = origin.x << 2;
        let z = origin.y << 2;
        Biome::from_id(chunk.section.get_noise_biome_quart(
            quart.x.clamp(x, x + 3),
            quart.y,
            quart.z.clamp(z, z + 3),
        )?)
    }

    /// Resolves the biome at `position` using vanilla's Voronoi `BiomeManager.getBiome` zoom,
    /// falling back to `THE_VOID` when unloaded.
    #[must_use]
    pub fn get_biome(&self, position: &BlockPos) -> &'static Biome {
        self.try_get_biome(position).unwrap_or(&Biome::THE_VOID)
    }

    /// Resolve the same seeded quart cell as vanilla's block-position biome lookup.
    /// No chunks are loaded and missing palette entries are not replaced by defaults.
    #[must_use]
    pub fn get_biome_if_loaded(&self, position: &BlockPos) -> Option<&'static Biome> {
        if !self.loaded_chunks.contains_key(&position.chunk_position()) {
            return None;
        }
        let generator = self.world_gen();
        let dimension = generator.dimension();
        let quart = crate::generation::biome::get_biome_blend(
            dimension.min_y as i8,
            dimension.height as u16,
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

    pub fn with_chunk_structure_spawn_bounds<R>(
        &self,
        chunk: &ChunkData,
        f: impl FnOnce(&[crate::chunk::ChunkStructureBounds]) -> R,
    ) -> R {
        let bounds = chunk.structure_spawn_bounds().get_or_init(|| {
            let world_gen = self.world_gen();
            let Some(references) = world_gen.with_structure_context(|ctx| {
                crate::ProtoChunk::structure_references_in_chunk(
                    ctx,
                    chunk.x,
                    chunk.z,
                    chunk.section.min_y,
                    (chunk.section.count * crate::chunk::palette::BlockPalette::SIZE) as u16,
                    |key| {
                        !matches!(key, pumpkin_data::structures::StructureKeys::Custom(_))
                            && crate::chunk::caches_spawn_bounds(key)
                    },
                )
            }) else {
                return Box::new([]);
            };
            let mut bounds = crate::chunk::ChunkStructureBounds::from_vanilla_collectors(
                chunk.x,
                chunk.z,
                references.iter().map(|(k, col)| (*k, col.as_ref())),
            );
            chunk.extend_saved_custom_spawn_bounds(&mut bounds);
            bounds.into_boxed_slice()
        });
        f(bounds)
    }

    pub fn with_structure_spawn_bounds<R>(
        &self,
        position: &BlockPos,
        f: impl FnOnce(&[crate::chunk::ChunkStructureBounds]) -> R,
    ) -> Option<R> {
        let chunk_pos = position.chunk_position();
        let chunk = self.loaded_chunks.get(&chunk_pos)?.value().clone();
        Some(self.with_chunk_structure_spawn_bounds(&chunk, f))
    }

    pub fn get_entity_chunk_sync(&self, pos: &Vector2<i32>) -> Option<SyncEntityChunk> {
        self.loaded_entity_chunks
            .get(pos)
            .map(|x| x.value().clone())
    }

    #[must_use]
    pub fn live_entity_chunk_positions(&self) -> Vec<Vector2<i32>> {
        let mut live = Vec::new();
        let mut dormant = Vec::new();
        for entry in self.loaded_entity_chunks.iter() {
            if entry.live.load(Ordering::Acquire) {
                live.push(*entry.key());
            } else {
                dormant.push((*entry.key(), entry.value().clone()));
            }
        }
        // Never wait on activation while holding a map shard.
        for (pos, chunk) in dormant {
            if chunk.is_live_for_save() {
                live.push(pos);
            }
        }
        live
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

    #[inline]
    pub fn next_tick_order(&self) -> u64 {
        self.schedule_tick_counts.fetch_add(1, Ordering::Relaxed)
    }

    pub fn schedule_block_tick(
        &self,
        block: &'static Block,
        block_pos: BlockPos,
        delay: i32,
        priority: TickPriority,
    ) -> bool {
        self.schedule_block_tick_inner(block, block_pos, delay, priority, true)
    }

    /// Linked blocks check their own support on load. Their neighbor recheck
    /// alone does not require rewriting a clean chunk.
    pub fn schedule_block_recheck(&self, block: &'static Block, block_pos: BlockPos) {
        self.schedule_block_tick_inner(block, block_pos, 1, TickPriority::Normal, false);
    }

    fn schedule_block_tick_inner(
        &self,
        block: &'static Block,
        block_pos: BlockPos,
        delay: i32,
        priority: TickPriority,
        persist: bool,
    ) -> bool {
        let tick_order = order::next_entity_order().unwrap_or_else(|| self.next_tick_order());
        let scheduled_tick = ScheduledTick {
            delay,
            position: block_pos,
            priority,
            value: block,
        };

        let chunk_pos = block_pos.chunk_position();
        if let Some(was_empty) = self.read_chunk_sync(&chunk_pos, |chunk| {
            if !persist {
                return chunk
                    .block_ticks
                    .schedule_recheck(&scheduled_tick, tick_order);
            }
            let was_empty = chunk
                .block_ticks
                .schedule_tick_returning_was_empty(&scheduled_tick, tick_order);
            if !chunk.is_dirty() {
                chunk.mark_dirty(true);
            }
            was_empty
        }) {
            if was_empty && !self.chunks_with_scheduled_ticks.contains(&chunk_pos) {
                self.chunks_with_scheduled_ticks.insert(chunk_pos);
            }
            return true;
        }
        false
    }

    pub fn schedule_fluid_tick(
        &self,
        fluid: &'static Fluid,
        block_pos: BlockPos,
        delay: u8,
        priority: TickPriority,
    ) {
        let tick_order = order::next_entity_order().unwrap_or_else(|| self.next_tick_order());
        let scheduled_tick = ScheduledTick {
            delay: i32::from(delay),
            position: block_pos,
            priority,
            value: fluid,
        };

        let chunk_pos = block_pos.chunk_position();
        if let Some(was_empty) = self.read_chunk_sync(&chunk_pos, |chunk| {
            let was_empty = chunk
                .fluid_ticks
                .schedule_tick_returning_was_empty(&scheduled_tick, tick_order);
            if !chunk.is_dirty() {
                chunk.mark_dirty(true);
            }
            was_empty
        }) && was_empty
            && !self.chunks_with_scheduled_ticks.contains(&chunk_pos)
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

#[test]
fn level_open_propagates_storage_errors_without_overwriting_a_file() -> std::io::Result<()> {
    let folder = tempfile::tempdir()?;
    let root = folder.path();
    let dimension = Dimension::OVERWORLD;
    let path = Level::dimension_folder(root, &dimension);
    std::fs::create_dir_all(&path)?;
    let occupied = path.join("region");
    std::fs::write(&occupied, b"existing data")?;
    let config = LevelConfig::default();
    assert!(matches!(
        LevelFolder::open(root.to_owned(), &dimension, &config.chunk),
        Err(ChunkConversionError::Io(_))
    ));
    assert!(Level::from_root_folder(&config, root.to_owned(), 0, dimension).is_err());
    assert_eq!(std::fs::read(occupied)?, b"existing data");
    Ok(())
}

#[tokio::test]
async fn saved_pump_chunk_waits_for_its_custom_biome() -> Result<(), Box<dyn std::error::Error>> {
    use crate::{biome::custom, chunk::palette::BiomePalette};
    use std::time::Duration;

    let folder = tempfile::tempdir()?;
    let level = Level::from_root_folder(
        &LevelConfig::default(),
        folder.path().to_path_buf(),
        0,
        Dimension::OVERWORLD,
    )?;
    let old_id = 243;
    let new_id = 244;
    let name = "pumpkin_test:late_pump_biome";
    let pos = Vector2::new(0, 0);
    let marker = Block::DIAMOND_BLOCK.default_state.id;
    custom::register(old_id, name);
    let saved = ChunkData::empty_sync(0, 0);
    saved.light_populated.store(true, Ordering::Relaxed);
    saved
        .section
        .biome_sections
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)[0] = BiomePalette::Homogeneous(old_id);
    saved.set_block_absolute_y(0, 64, 0, marker);
    saved.mark_dirty(true);
    level.write_chunks(vec![(pos, saved)]).await;
    level.chunk_saver.flush_all().await?;

    // An unavailable biome must release the force ticket without publishing
    // an empty replacement over the saved terrain.
    custom::register(old_id, "pumpkin_test:late_pump_reused_id");
    let fetch = level.try_get_or_fetch_chunk(pos, Arc::clone);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), fetch)
            .await?
            .is_none()
    );
    assert!(!level.is_chunk_loaded(&pos));

    custom::register(new_id, name);
    let loaded = tokio::time::timeout(
        Duration::from_secs(5),
        level.try_get_or_fetch_chunk(pos, Arc::clone),
    )
    .await?
    .ok_or("saved chunk missing after biome registration")?;
    assert_eq!(loaded.section.get_block_absolute_y(0, 64, 0), Some(marker));
    assert_eq!(
        loaded.section.get_rough_biome_absolute_y(0, -64, 0),
        Some(new_id)
    );
    level.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod transient_admission_tests {
    use super::*;

    #[test]
    fn late_cell_writes_refuse_the_pre_unpublish_gap_then_allow_a_new_public_chunk() {
        let epochs = SnapshotEpochs::default();
        let pos = Vector2::new(4, -7);
        let public = dashmap::DashMap::new();
        let original = ChunkData::empty_sync(pos.x, pos.y);
        let old = pumpkin_data::Block::AIR.default_state.id;
        let changed = pumpkin_data::Block::STONE.default_state.id;
        public.insert(pos, Arc::clone(&original));
        let claim = || {
            let live = public.get(&pos)?;
            live.set_block_absolute_y_if(1, 72, 1, changed, |s| {
                s == old && !epochs.eviction_in_progress(pos)
            })
        };
        let lease = epochs.begin_eviction(pos);
        // The old terrain is still public, as it is between pre-unload callback and removal.
        assert!(claim().is_none());
        assert_eq!(original.section.get_block_absolute_y(1, 72, 1), Some(old));
        // A fallback publisher must not reopen the position before the original
        // removal finishes, even if it installs another concrete chunk allocation.
        let replacement = ChunkData::empty_sync(pos.x, pos.y);
        epochs.transition(pos, || public.insert(pos, Arc::clone(&replacement)));
        assert!(claim().is_none());
        epochs.transition(pos, || public.remove(&pos));
        drop(lease);
        assert!(claim().is_none()); // an uncached old handle cannot start a world write
        epochs.transition(pos, || public.insert(pos, Arc::clone(&replacement)));
        assert_eq!(claim(), Some(old));
        assert_eq!(
            replacement.section.get_block_absolute_y(1, 72, 1),
            Some(changed)
        );
        assert_eq!(original.section.get_block_absolute_y(1, 72, 1), Some(old));
    }

    #[test]
    fn exact_position_remains_fenced_through_overlapping_departures() {
        let epochs = SnapshotEpochs::default();
        let departing = Vector2::new(4, -7);
        let neighboring = Vector2::new(5, -7);
        let first = epochs.begin_eviction(departing);
        assert!(epochs.eviction_in_progress(departing));
        assert!(!epochs.eviction_in_progress(neighboring));
        let second = epochs.begin_eviction(departing);
        drop(first);
        assert!(epochs.eviction_in_progress(departing));
        drop(second);
        assert!(!epochs.eviction_in_progress(departing));
    }
}

#[cfg(test)]
mod periodic_entity_flush_admission_tests {
    use super::*;

    #[tokio::test]
    async fn pause_drains_and_releases_flushes() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let level = Level::from_root_folder(
            &LevelConfig::default(),
            root.path().to_path_buf(),
            3085,
            Dimension::OVERWORLD,
        )?;
        let deadline = Duration::from_secs(5);
        // No scheduler or region entries: the actual terrain flush has no I/O
        // to await. Holding the real gate makes the admitted entity flush wait.
        let held = level
            .try_entity_checkpoint()
            .ok_or("fresh entity checkpoint is occupied")?;
        let mut first = std::pin::pin!(level.flush_due_regions());
        assert!(futures::poll!(first.as_mut()).is_pending());
        assert!(level.periodic_entity_flush_admission.try_lock().is_err());

        let mut pause = std::pin::pin!(level.pause_periodic_entity_flush_for_test());
        assert!(futures::poll!(pause.as_mut()).is_pending());
        drop(held);
        timeout(deadline, first).await?;
        let pause = timeout(deadline, pause).await?;
        assert!(level.try_entity_checkpoint().is_some());

        // A subsequent flush waits on admission, not the real checkpoint.
        let mut second = std::pin::pin!(level.flush_due_regions());
        assert!(futures::poll!(second.as_mut()).is_pending());
        assert!(level.try_entity_checkpoint().is_some());
        drop(pause);
        timeout(deadline, second).await?;
        assert!(level.periodic_entity_flush_admission.try_lock().is_ok());
        assert!(level.try_entity_checkpoint().is_some());
        Ok(())
    }
}
