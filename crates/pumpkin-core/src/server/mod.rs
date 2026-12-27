use crate::block::registry::BlockRegistry;
use crate::command::commands::default_dispatcher;
use crate::command::commands::defaultgamemode::DefaultGamemode;
use crate::data::VanillaData;
use crate::data::datapack::DatapackManager;
use crate::data::player_server::ServerPlayerData;
use crate::entity::player::simulated_player::SimulatedPlayer;
use crate::entity::{EntityBase, NBTStorage};
use crate::item::registry::ItemRegistry;
use crate::net::authentication::fetch_mojang_public_keys;
use crate::net::{ClientPlatform, DisconnectReason, EncryptionError, GameProfile, PlayerConfig};
use crate::plugin::PluginManager;
use crate::plugin::loader::PluginLoader;
use crate::plugin::player::player_login::PlayerLoginEvent;
use crate::plugin::server::server_broadcast::ServerBroadcastEvent;
use crate::server::tick_rate_manager::ServerTickRateManager;
use crate::world::WorldPortal;
use crate::world::custom_bossbar::CustomBossbars;
use crate::{
    command::node::dispatcher::CommandDispatcher, entity::player::Player, world::World,
    world::map::MapManager,
};
use arc_swap::ArcSwap;
use connection_cache::{CachedBranding, CachedStatus};
use key_store::KeyStore;
use pumpkin_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
use pumpkin_data::dimension::Dimension;
use pumpkin_data::world::{EMOTE_COMMAND, SAY_COMMAND};
use pumpkin_util::permission::PermissionManager;
use pumpkin_util::text::color::NamedColor;
use pumpkin_world::generation::feature::features::tree::trunk::PRESERVED_TREE_SOIL_TAG;
use pumpkin_world::world::WorldPortalExt;
use pumpkin_world::{generation::worldgen_overrides::WorldgenOverrides, level::Level};
use tracing::{debug, error, info, warn};

use pumpkin_protocol::java::client::login::CEncryptionRequest;
use pumpkin_protocol::java::client::play::{CChangeDifficulty, CTabList};
use pumpkin_protocol::{ClientPacket, java::client::config::CPluginMessage};
use pumpkin_util::Difficulty;
use pumpkin_util::GameMode;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;
use pumpkin_world::world_info::anvil::{
    AnvilLevelInfo, LEVEL_DAT_BACKUP_FILE_NAME, LEVEL_DAT_FILE_NAME,
};
use pumpkin_world::world_info::{
    DataPacks, LevelData, WorldInfoError, WorldInfoReader, WorldInfoWriter,
};
use rand::seq::IndexedRandom;
use rayon::prelude::*;
use rsa::PublicKey as RsaPublicKey;
use std::fs;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32};
use std::{future::Future, sync::atomic::Ordering, time::Duration};
use tokio::sync::OnceCell;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[cfg(feature = "gametest")]
pub mod builtin_test_functions;
mod connection_cache;
pub(crate) mod debug_profiler;
pub mod enchantment;
mod key_store;
pub mod perf_profiler;
pub mod recipe;
pub mod scheduler;
pub mod seasonal_events;
#[cfg(feature = "gametest")]
pub mod server_test_manager;
#[cfg(feature = "gametest")]
pub mod structure_editor;
#[cfg(feature = "gametest")]
mod test_environment;
mod tick_boundary;
pub mod tick_rate_manager;
pub mod ticker;

#[cfg(feature = "gametest")]
pub use pumpkin_gametest::{GameTestOutcome, GameTestOutcomeStatus, GameTestReporter};
pub use recipe::RecipeManager;
#[cfg(feature = "gametest")]
pub use server_test_manager::{GameTestBatchReport, GameTestRetryOptions, GameTestRunRequest};

use crate::data::advancement_data::AdvancementManager;

/// A bounded request for a guarded cross-world player movement.
pub struct GuardedDimensionTeleport {
    pub source: Arc<World>,
    pub destination: Arc<World>,
    pub position: Vector3<f64>,
    pub yaw: f32,
    pub pitch: f32,
    pub expected_points: i32,
    pub cost: i32,
}

struct DimensionCompletion<F: FnOnce(bool)>(Option<F>);

impl<F: FnOnce(bool)> DimensionCompletion<F> {
    fn report(mut self, moved: bool) {
        if let Some(complete) = self.0.take() {
            complete(moved);
        }
    }
}

impl<F: FnOnce(bool)> Drop for DimensionCompletion<F> {
    fn drop(&mut self) {
        if let Some(complete) = self.0.take() {
            complete(false);
        }
    }
}

fn guarded_transfer_available(player: &Player, source: &World, destination: &World) -> bool {
    let entity = player.get_entity();
    !entity.is_removed()
        && player.living_entity.is_alive()
        && entity.get_vehicle().is_none()
        && !entity.has_passengers()
        && player.can_change_world(source, destination)
}

/// Represents a Minecraft server instance.
#[repr(C)]
pub struct Server {
    pub basic_config: BasicConfiguration,
    pub advanced_config: AdvancedConfiguration,
    pub telemetry_config: TelemetryConfig,
    /// Tracks active and completed player session durations for anonymous telemetry.
    pub telemetry_sessions: crate::telemetry::TelemetrySessionTracker,

    pub data: VanillaData,

    /// Plugin manager
    pub plugin_manager: Arc<PluginManager>,

    /// Permission manager for the server.
    pub permission_manager: Arc<PermissionManager>,

    /// Handles cryptographic keys for secure communication.
    key_store: OnceCell<Arc<KeyStore>>,
    /// Bedrock OIDC provider keys, fetched on startup for 1.26.10+ token validation.
    pub bedrock_oidc_keys: Arc<OnceCell<(String, pumpkin_auth::jwt::Jwks)>>,
    /// Cached Bedrock server private key (process-lifetime). Generated on first Bedrock login and reused.
    /// Manages server status information.
    listing: std::sync::Mutex<CachedStatus>,
    /// Saves server branding information.
    branding: CachedBranding,
    /// Saves and dispatches commands to appropriate handlers.
    pub command_dispatcher: ArcSwap<CommandDispatcher>,
    /// Block behaviour.
    pub block_registry: Arc<BlockRegistry>,
    /// Item behaviour.
    pub item_registry: Arc<ItemRegistry>,
    /// Manages multiple worlds within the server.
    pub worlds: ArcSwap<Vec<Arc<World>>>,
    pub scoreboard: Arc<std::sync::Mutex<crate::world::scoreboard::Scoreboard>>,
    // World workers run in parallel; cross-world publication waits until they join.
    dimension_transfers: crossbeam::queue::SegQueue<Box<dyn FnOnce() + Send>>,
    /// All the dimensions that exist on the server.
    pub dimensions: Vec<Dimension>,
    /// Assigns unique IDs to containers.
    container_id: AtomicU32,
    pub recipe_manager: Arc<recipe::RecipeManager>,
    pub datapack_manager: Arc<crate::data::datapack::DatapackManager>,
    #[cfg(feature = "gametest")]
    game_test_state: server_test_manager::GameTestServerState,
    #[cfg(feature = "gametest")]
    game_test_driver: server_test_manager::GameTestDriver,
    pub enchantment_manager: Arc<enchantment::EnchantmentManager>,
    /// Assigns unique IDs to maps.
    map_id: AtomicI32,
    /// Mojang's public keys, used for chat session signing
    /// Pulled from Mojang API on startup
    pub mojang_public_keys: ArcSwap<Vec<RsaPublicKey>>,
    /// The server's custom bossbars
    pub bossbars: std::sync::Mutex<CustomBossbars>,
    /// Manages all maps on the server
    pub map_manager: MapManager,
    /// The default gamemode when a player joins the server (reset every restart)
    pub defaultgamemode: std::sync::Mutex<DefaultGamemode>,
    /// Manages player data storage
    pub player_data_storage: ServerPlayerData,
    /// Command storage for `/data` command
    pub command_storage:
        std::sync::Mutex<std::collections::HashMap<String, pumpkin_nbt::compound::NbtCompound>>,
    /// Global server stopwatches
    pub stopwatches: std::sync::Mutex<crate::world::stopwatches::Stopwatches>,
    /// Global server random sequences
    pub random_sequences: std::sync::Mutex<crate::world::random_sequences::RandomSequences>,
    // Manages player advancement
    pub advancement_manager: Arc<AdvancementManager>,
    // Whether the server whitelist is on or off
    pub white_list: AtomicBool,
    /// Manages the server's tick rate, freezing, and sprinting
    pub tick_rate_manager: Arc<ServerTickRateManager>,
    /// Stores the duration of the last 100 ticks for performance analysis
    pub tick_times_nanos: std::sync::Mutex<[i64; 100]>,
    /// Aggregated tick times for efficient rolling average calculation
    pub aggregated_tick_times_nanos: AtomicI64,
    /// Total number of ticks processed by the server
    pub tick_count: AtomicI32,
    tick_boundary: tick_boundary::TickBoundary,
    /// Owns the server-wide tick profiling session used by `/debug`.
    pub(crate) debug_profiler: debug_profiler::DebugProfiler,
    /// The metrics recording session driven by `/perf`
    pub perf_profiler: perf_profiler::PerfProfiler,
    /// Random unique Server ID used by Bedrock Edition
    pub server_guid: u64,
    /// Player idle timeout in minutes (0 = disabled)
    pub player_idle_timeout: AtomicI32,
    /// Manages scheduled tasks (e.g. from plugins)
    /// Manages scheduled datapack functions (`/schedule`)
    pub scheduled_functions: Arc<crate::server::scheduler::ScheduledFunctionQueue>,
    tasks: TaskTracker,
    pub runtime: tokio::runtime::Handle,
    /// Dedicated Rayon thread pool for synchronous world and entity simulation (ticks).
    pub simulation_pool: Arc<rayon::ThreadPool>,
    /// Dedicated Rayon thread pool for background CPU computation (RSA, Bedrock crypto, compression).
    pub compute_pool: Arc<rayon::ThreadPool>,
    pub management_hub: Arc<crate::net::management::hub::ManagementHub>,
    /// Cancelled when this server should stop. A child of [`crate::STOP_INTERRUPT`], so a
    /// process-wide stop reaches it, while an integrated server can stop without ending the
    /// process.
    pub stop_token: CancellationToken,
    /// Set once shutdown closes admission, so the shutdown kick pass sees every admitted player.
    admission_closed: std::sync::RwLock<bool>,
    /// Stores the latest available Pumpkin release if the startup update checker found a newer version.
    pub available_update: std::sync::OnceLock<crate::update_checker::GitHubRelease>,

    // world stuff which maybe should be put into a struct
    pub level_info: Arc<ArcSwap<LevelData>>,
    world_info_writer: Arc<dyn WorldInfoWriter>,
    /// Optional custom payload negotiation before the Java resource-pack offer.
    pub java_configuration_extension:
        std::sync::OnceLock<crate::net::java::pending::JavaConfigurationExtension>,
    /// Optional transfer for clients which negotiated the capability and accepted the active pack.
    pub java_configuration_pack_transfer:
        std::sync::OnceLock<crate::net::java::pending::JavaConfigurationPackTransfer>,
}

type WorldRecoveryHook = fn(&Server) -> bool;
static WORLD_RECOVERY_HOOK: std::sync::OnceLock<WorldRecoveryHook> = std::sync::OnceLock::new();

/// Install before constructing a server. Recovery runs before datapack load,
/// listener creation, and the ticker.
pub fn install_world_recovery_hook(hook: WorldRecoveryHook) -> bool {
    WORLD_RECOVERY_HOOK.set(hook).is_ok()
}

impl Server {
    #[expect(clippy::too_many_lines)]
    pub async fn new(
        basic_config: BasicConfiguration,
        advanced_config: AdvancedConfiguration,
        telemetry_config: TelemetryConfig,
        vanilla_data: VanillaData,
        plugin_loaders: Vec<Arc<dyn PluginLoader>>,
    ) -> Result<Arc<Self>, WorldInfoError> {
        let permission_manager = Arc::new(PermissionManager::new());
        // First register the default commands. After that, plugins can put in their own.
        let command_dispatcher = ArcSwap::from_pointee(default_dispatcher(
            &permission_manager,
            &advanced_config.commands,
        ));

        crate::command::set_broadcast_console_to_ops(
            advanced_config.commands.broadcast_console_to_ops,
        );

        let world_path = basic_config.get_world_path();

        let block_registry = super::block::registry::default_registry();

        let level_info = match AnvilLevelInfo.read_world_info(&world_path) {
            Ok(mut level_info) => {
                DatapackManager::configure_world_packs(&world_path, &mut level_info, false);
                let dat_path = world_path.join(LEVEL_DAT_FILE_NAME);
                if dat_path.exists() {
                    let backup_path = world_path.join(LEVEL_DAT_BACKUP_FILE_NAME);
                    if let Err(err) = fs::copy(&dat_path, &backup_path) {
                        warn!("Failed to create backup {LEVEL_DAT_BACKUP_FILE_NAME}: {err}");
                    }
                }
                level_info
            }
            Err(WorldInfoError::InfoNotFound) => {
                warn!(
                    "No {LEVEL_DAT_FILE_NAME} in {}, creating a new world with seed {}",
                    world_path.display(),
                    basic_config.seed.0 as i64
                );
                let mut default_data =
                    LevelData::from_seed(basic_config.seed, &Dimension::OVERWORLD);
                if basic_config.hardcore {
                    default_data.difficulty = Difficulty::Hard;
                    default_data.difficulty_locked = true;
                }
                default_data.data_packs = DataPacks {
                    enabled: basic_config.initial_enabled_packs.clone(),
                    disabled: basic_config.initial_disabled_packs.clone(),
                };
                DatapackManager::configure_world_packs(&world_path, &mut default_data, true);
                AnvilLevelInfo.write_world_info(&default_data, &world_path)?;
                default_data
            }
            Err(
                error @ (WorldInfoError::UnsupportedDataVersion(_)
                | WorldInfoError::UnsupportedLevelVersion(_)),
            ) => {
                error!("Failed to load world info!");
                error!("{error}");
                error!("Unsupported world version! See the logs for more info.");
                return Err(error);
            }
            Err(error) => {
                error!("Failed to load the world data in {}!", world_path.display());
                error!("{error}");
                error!(
                    "Refusing to continue: a default world would generate different terrain on top of the existing region files. Restore {LEVEL_DAT_FILE_NAME} from {LEVEL_DAT_BACKUP_FILE_NAME}, which also holds a copy of the world seed, or move the world folder aside to start a new world."
                );
                error!("Failed to load the world data! See the logs for more info.");
                return Err(error);
            }
        };

        let mut level_info = level_info;
        if basic_config.hardcore {
            level_info.difficulty = Difficulty::Hard;
            level_info.difficulty_locked = true;
            if let Err(err) = AnvilLevelInfo.write_world_info(&level_info, &world_path) {
                error!("Failed to persist hardcore difficulty fix: {err}");
            }
        }

        let seed = level_info.world_gen_settings.seed;
        let level_info = Arc::new(ArcSwap::new(Arc::new(level_info)));

        let listing = std::sync::Mutex::new(CachedStatus::new(
            &basic_config,
            &advanced_config.networking.java.motd,
            advanced_config.networking.java.max_players,
        ));
        let defaultgamemode = std::sync::Mutex::new(DefaultGamemode {
            gamemode: basic_config.default_gamemode,
        });
        let players_dir = world_path.join("players");
        let player_data_storage = ServerPlayerData::new(
            players_dir.join("data"),
            Duration::from_secs(advanced_config.player_data.save_player_cron_interval),
            advanced_config.player_data.save_player_data,
        );
        let advancement_manager = Arc::new(AdvancementManager::new(
            players_dir.clone(),
            advanced_config.advancement.enabled,
            advanced_config.advancement.save_advancements,
        ));
        let white_list = AtomicBool::new(basic_config.white_list);

        let tick_rate_manager = Arc::new(ServerTickRateManager::new(basic_config.tps));

        let dimensions = {
            let mut dimensions = vec![Dimension::OVERWORLD];
            if basic_config.allow_nether {
                dimensions.push(Dimension::THE_NETHER);
            }
            if basic_config.allow_end {
                dimensions.push(Dimension::THE_END);
            }
            dimensions
        };
        let recipe_manager = Arc::new(recipe::RecipeManager::new());
        let datapack_manager = Arc::new(crate::data::datapack::DatapackManager::new());
        let enabled_packs = level_info.load().data_packs.enabled.clone();
        datapack_manager.load_all(&world_path, &enabled_packs, &recipe_manager);
        let mut packs = datapack_manager.get_loaded_packs();
        packs.sort_by_key(|pack| {
            enabled_packs
                .iter()
                .position(|id| id == &pack.id || id == &pack.name)
        });
        let mut worldgen = WorldgenOverrides::default();
        for pack in &packs {
            if let Some(archive) = &pack.archive {
                let files = archive
                    .paths()
                    .into_iter()
                    .filter(|path| WorldgenOverrides::is_worldgen_path(path))
                    .filter_map(|path| archive.read(&path).map(|bytes| (path, bytes)));
                worldgen.add_virtual_files(files);
            } else {
                worldgen.add_pack_dir(&pack.root_path);
            }
        }
        let biomes = datapack_manager.get_dynamic_registry_entries("minecraft:worldgen/biome");
        worldgen.set_biome_tags(datapack_manager.worldgen_biome_tags(&biomes));
        let has_biome_overrides = worldgen.has_biome_generation_overrides();
        if has_biome_overrides
            || datapack_manager
                .get_tag("block", PRESERVED_TREE_SOIL_TAG)
                .is_some()
        {
            worldgen.set_block_tags(datapack_manager.worldgen_block_tags());
        }
        if has_biome_overrides {
            worldgen
                .install_biomes(&biomes)
                .map_err(WorldInfoError::DeserializationError)?;
        }
        worldgen
            .install_structures()
            .map_err(WorldInfoError::DeserializationError)?;
        let dimensions = worldgen
            .resolve_dimensions(
                dimensions,
                &level_info.load().world_gen_settings.dimensions,
                &datapack_manager.get_dynamic_registry_entries("minecraft:dimension_type"),
            )
            .map_err(WorldInfoError::DeserializationError)?;
        datapack_manager.freeze_worldgen_registries();
        // The provisional generator for a new world's spawn precedes datapack loading.
        pumpkin_world::generation::native_biomes::enable();
        info!(
            "Enabled dimensions: {:?}",
            dimensions
                .iter()
                .map(|d| d.minecraft_name)
                .collect::<Vec<_>>()
        );

        let management_settings = Arc::new(crate::net::management::hub::ManagementSettings::new(
            &basic_config,
            &advanced_config,
            &advanced_config.networking.management,
        ));
        let management_hub = Arc::new(crate::net::management::hub::ManagementHub::new(
            management_settings,
        ));

        let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let simulation_threads = cpus.clamp(1, 8);
        let simulation_pool = Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(simulation_threads)
                .thread_name(|i| format!("Simulation-{i}"))
                .build()
                .map_err(|e| WorldInfoError::IoError(std::io::Error::other(e)))?,
        );
        let compute_threads = (cpus / 2).clamp(2, 8);
        let compute_pool = Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(compute_threads)
                .thread_name(|i| format!("Compute-{i}"))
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
                .map_err(|e| WorldInfoError::IoError(std::io::Error::other(e)))?,
        );

        let scoreboard = crate::world::scoreboard::Scoreboard::load_saved(&world_path)?;
        let map_manager = MapManager::for_world(&world_path);
        let server = Self {
            basic_config,
            advanced_config,
            telemetry_config,
            telemetry_sessions: crate::telemetry::TelemetrySessionTracker::default(),
            data: vanilla_data,
            plugin_manager: Arc::new(PluginManager::new(plugin_loaders)),
            permission_manager,
            container_id: 0.into(),
            recipe_manager,
            datapack_manager,
            #[cfg(feature = "gametest")]
            game_test_state: server_test_manager::GameTestServerState::default(),
            #[cfg(feature = "gametest")]
            game_test_driver: server_test_manager::GameTestDriver::default(),
            enchantment_manager: Arc::new(enchantment::EnchantmentManager::new()),
            map_id: level_info
                .load()
                .map_id
                .max(map_manager.next_id_floor())
                .into(),
            worlds: ArcSwap::from_pointee(vec![]),
            scoreboard: Arc::new(std::sync::Mutex::new(scoreboard)),
            dimension_transfers: crossbeam::queue::SegQueue::new(),
            dimensions,
            command_dispatcher,
            block_registry: block_registry.clone(),
            item_registry: super::item::items::default_registry(),
            key_store: OnceCell::new(),
            bedrock_oidc_keys: Arc::new(OnceCell::new()),
            listing,
            branding: CachedBranding::new(),
            bossbars: std::sync::Mutex::new(CustomBossbars::new()),
            map_manager,
            defaultgamemode,
            player_data_storage,
            command_storage: std::sync::Mutex::new(std::collections::HashMap::new()),
            stopwatches: std::sync::Mutex::new(crate::world::stopwatches::Stopwatches::new()),
            random_sequences: std::sync::Mutex::new(
                crate::world::random_sequences::RandomSequences::new(),
            ),
            advancement_manager,
            white_list,
            tick_rate_manager,
            tick_times_nanos: std::sync::Mutex::new([0; 100]),
            aggregated_tick_times_nanos: AtomicI64::new(0),
            tick_count: AtomicI32::new(0),
            tick_boundary: tick_boundary::TickBoundary::default(),
            debug_profiler: debug_profiler::DebugProfiler::new(),
            perf_profiler: perf_profiler::PerfProfiler::default(),
            tasks: TaskTracker::new(),
            stop_token: crate::STOP_INTERRUPT.child_token(),
            admission_closed: std::sync::RwLock::new(false),
            runtime: tokio::runtime::Handle::current(),
            simulation_pool,
            compute_pool,
            scheduled_functions: Arc::new(crate::server::scheduler::ScheduledFunctionQueue::new()),
            server_guid: rand::random(),
            player_idle_timeout: AtomicI32::new(0),
            mojang_public_keys: ArcSwap::from_pointee(Vec::new()),
            world_info_writer: Arc::new(AnvilLevelInfo),
            java_configuration_extension: std::sync::OnceLock::new(),
            java_configuration_pack_transfer: std::sync::OnceLock::new(),
            level_info,
            management_hub,
            available_update: std::sync::OnceLock::new(),
        };
        let server = Arc::new(server);

        // Fetch / generate keys in background tasks to avoid blocking startup
        let server_clone = server.clone();
        server.spawn_task(async move {
            let key_store = Arc::new(KeyStore::new());
            let _ = server_clone.key_store.set(key_store);
        });

        if server.basic_config.allow_chat_reports {
            let server_clone = server.clone();
            server.spawn_task(async move {
                let auth_config = server_clone
                    .advanced_config
                    .networking
                    .java
                    .authentication
                    .clone();
                let keys = fetch_mojang_public_keys(&auth_config)
                    .await
                    .unwrap_or_else(|e| {
                        error!("Failed to fetch Mojang keys: {e}");
                        Vec::new()
                    });
                server_clone.mojang_public_keys.store(Arc::new(keys));
            });
        }

        if server.advanced_config.networking.bedrock.online_mode
            && server
                .advanced_config
                .networking
                .bedrock
                .authentication
                .enabled
        {
            let server_clone = server.clone();
            server.spawn_task(async move {
                let auth = server_clone
                    .advanced_config
                    .networking
                    .bedrock
                    .authentication
                    .clone();
                let keys = match pumpkin_auth::jwt::fetch_oidc_jwks(
                    auth.url.as_deref(),
                    auth.connect_timeout,
                    auth.read_timeout,
                )
                .await
                {
                    Ok(keys) => keys,
                    Err(error) => {
                        error!("Failed to fetch Bedrock OIDC keys: {error}");
                        (String::new(), pumpkin_auth::jwt::Jwks { keys: Vec::new() })
                    }
                };
                let _ = server_clone.bedrock_oidc_keys.set(keys);
            });
        }

        let mut worlds_vec = Vec::new();
        for dim in &server.dimensions {
            info!(
                "Loading {}",
                TextComponent::text(dim.minecraft_name.to_string())
                    .color_named(NamedColor::DarkGreen)
                    .to_pretty_console()
            );
            let config = Arc::new(server.advanced_config.world.clone());
            let dim = server
                .datapack_manager
                .with_dimension_type_attributes(dim.clone());
            let level = Level::from_root_folder_with_overrides(
                &config,
                world_path.clone(),
                seed,
                dim.clone(),
                Some(&worldgen),
            );
            let world = World::load_before_activation(
                level.clone(),
                server.level_info.clone(),
                dim,
                block_registry.clone(),
                Arc::downgrade(&server),
            );
            let portal: Arc<dyn WorldPortalExt> = Arc::new(WorldPortal(world.clone()));
            level.world_portal.store(Arc::new(Some(portal)));
            worlds_vec.push(world);
        }

        // Recovery needs the world registry, but must precede both persisted
        // force tickets and plugin callbacks that can load or mutate chunks.
        if let Some(recover) = WORLD_RECOVERY_HOOK.get() {
            server.worlds.store(Arc::new(worlds_vec.clone()));
            if !recover(&server) {
                server.stop();
                return Err(WorldInfoError::IoError(std::io::Error::other(
                    "durable world transfer recovery failed; refusing to start",
                )));
            }
        }
        for world in &worlds_vec {
            world.activate_saved_force_tickets();
        }

        // TODO: Refactor startup to share the resolved Overworld generator with these callbacks
        // while keeping world publication after them. Until then, Nether and End callbacks can
        // see the saved generator's flatness when a datapack overrides the Overworld.
        for world in &worlds_vec {
            let mut world_init_event =
                crate::plugin::api::events::world::world_init::WorldInitEvent::new(world.clone());
            world_init_event = server.plugin_manager.fire(&server, world_init_event).await;

            let mut world_load_event =
                crate::plugin::api::events::world::world_load::WorldLoadEvent::new(world.clone());
            world_load_event = server.plugin_manager.fire(&server, world_load_event).await;
        }

        if WORLD_RECOVERY_HOOK.get().is_none() {
            server.worlds.store(Arc::new(worlds_vec));
        }

        info!("All worlds loaded successfully.");

        let source = crate::command::CommandSender::Console.into_source(&server);
        let _ = server
            .datapack_manager
            .execute_function(&server, &source, "#minecraft:load");

        Ok(server)
    }

    /// Spawns a task associated with this server. All tasks spawned with this method are awaited
    /// when the server stops. This means tasks should complete in a reasonable (no looping) amount of time.
    pub fn spawn_task<F>(&self, task: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.tasks.spawn_on(task, &self.runtime)
    }

    /// Enqueue a guarded player transfer after destination loading and cancellable admission.
    /// The callbacks must use the supplied scopes. Validation is read-only, and settlement
    /// may only take the already-prepared inventory participant's nonblocking locks.
    pub fn request_guarded_dimension_teleport(
        self: &Arc<Self>,
        player: Arc<Player>,
        request: GuardedDimensionTeleport,
        validate: impl FnOnce(&Player, &World, &World) -> bool + Send + 'static,
        settle_hand: impl FnOnce(&Player) -> bool + Send + 'static,
        complete: impl FnOnce(bool) + Send + 'static,
    ) {
        let GuardedDimensionTeleport {
            expected_points,
            cost,
            ..
        } = request;
        self.request_guarded_dimension_teleport_with(
            player,
            request,
            validate,
            move |player, _, _, publish| {
                let commit = || {
                    if !settle_hand(player) {
                        return false;
                    }
                    publish();
                    true
                };
                if cost == 0 {
                    commit()
                } else {
                    player.compare_experience_balance_with(expected_points, -cost, commit)
                }
            },
            complete,
        );
    }

    /// Run a settlement under the guarded player transfer fence before world publication.
    /// The settlement owns resource accounting and may persist the accepted player image.
    /// Call the supplied publisher exactly once after settlement accepts. A rejected settlement must leave it unused.
    pub fn request_guarded_dimension_teleport_with(
        self: &Arc<Self>,
        player: Arc<Player>,
        request: GuardedDimensionTeleport,
        validate: impl FnOnce(&Player, &World, &World) -> bool + Send + 'static,
        settle: impl FnOnce(&Player, &World, &World, &mut dyn FnMut()) -> bool + Send + 'static,
        complete: impl FnOnce(bool) + Send + 'static,
    ) {
        use crate::plugin::api::events::player::player_change_world::PlayerChangeWorldEvent;
        use pumpkin_util::math::vector2::Vector2;

        let completion = DimensionCompletion(Some(complete));
        let GuardedDimensionTeleport {
            source,
            destination,
            position,
            yaw,
            pitch,
            expected_points,
            cost,
        } = request;
        if Arc::ptr_eq(&source, &destination)
            || cost < 0
            || expected_points < cost
            || ![position.x, position.y, position.z]
                .into_iter()
                .all(|v| v.is_finite() && v.abs() < 30_000_000.0)
            || !yaw.is_finite()
            || !pitch.is_finite()
        {
            return;
        }
        let server = self.clone();
        self.spawn_task(async move {
            let chunk = Vector2::new(
                (position.x.floor() as i32) >> 4,
                (position.z.floor() as i32) >> 4,
            );
            let ticket = destination.chunk_load_ticket(chunk, true);
            tokio::select! {
                () = server.stop_token.cancelled() => return,
                () = source.level.cancel_token.cancelled() => return,
                () = destination.level.cancel_token.cancelled() => return,
                () = destination.level.get_or_fetch_chunk(chunk, |_| ()) => {}
            }
            if !guarded_transfer_available(&player, &source, &destination) {
                return;
            }
            let event = PlayerChangeWorldEvent::new(
                player.clone(),
                source.clone(),
                destination.clone(),
                position,
                yaw,
                pitch,
            );
            let event = server.plugin_manager.fire(&server, event).await;
            if event.cancelled
                || !Arc::ptr_eq(&event.new_world, &destination)
                || event.position != position
                || event.yaw != yaw
                || event.pitch != pitch
                || !player.allow_local_teleport(position)
            {
                return;
            }

            let queued = server.clone();
            server.dimension_transfers.push(Box::new(move || {
                if queued.stop_token.is_cancelled() || !validate(&player, &source, &destination) {
                    return;
                }
                // Travel v1 and disconnect use this same membership gate.
                let Ok(mut transfer) = player.dimension_transfer.clone().try_lock_owned() else {
                    return;
                };
                if !guarded_transfer_available(&player, &source, &destination) {
                    return;
                }
                let mut chunk_batch_epoch = None;
                let accepted = settle(&player, &source, &destination, &mut || {
                    if chunk_batch_epoch.is_some() {
                        return;
                    }
                    // All removal paths for this player hold the same transfer lock.
                    source.detach_player(&player);
                    player.get_entity().reset_portal_cooldown();
                    chunk_batch_epoch = Some(player.attach_to_world(&event, &mut transfer));
                });
                debug_assert_eq!(accepted, chunk_batch_epoch.is_some());
                let Some(chunk_batch_epoch) = chunk_batch_epoch else {
                    return;
                };
                completion.report(true);
                let sync = queued.clone();
                queued.spawn_task(async move {
                    let _ticket = ticket;
                    player
                        .finish_world_teleport(&sync, event, transfer, chunk_batch_epoch, true)
                        .await;
                });
            }));
        });
    }

    /// Transfer an entity to a loaded world, retaining the destination chunk until completion.
    /// The completion runs on the runtime and reports whether the transfer occurred.
    pub fn request_dimension_teleport(
        self: &Arc<Self>,
        source: Arc<World>,
        entity_id: i32,
        destination: Arc<World>,
        position: Vector3<f64>,
        rotation: (f32, f32),
        complete: impl FnOnce(bool) + Send + 'static,
    ) {
        self.request_dimension_teleport_with(
            source,
            entity_id,
            destination,
            position,
            rotation,
            None,
            complete,
        );
    }

    /// Settle a non-player tree after destination activation and before movement.
    #[allow(
        clippy::too_many_arguments,
        reason = "dimension teleport plus a settlement callback"
    )]
    pub fn request_dimension_teleport_with(
        self: &Arc<Self>,
        source: Arc<World>,
        entity_id: i32,
        destination: Arc<World>,
        position: Vector3<f64>,
        rotation: (f32, f32),
        settle: Option<crate::world::EntityTreeSettlement>,
        complete: impl FnOnce(bool) + Send + 'static,
    ) {
        let server = self.clone();
        self.spawn_task(async move {
            let transferred = server
                .dimension_teleport(source, entity_id, destination, position, rotation, settle)
                .await;
            complete(transferred);
        });
    }

    async fn dimension_teleport(
        self: &Arc<Self>,
        source: Arc<World>,
        entity_id: i32,
        destination: Arc<World>,
        position: Vector3<f64>,
        rotation: (f32, f32),
        settle: Option<crate::world::EntityTreeSettlement>,
    ) -> bool {
        use crate::plugin::player::player_changed_world::PlayerChangedWorldEvent;
        use pumpkin_util::math::vector2::Vector2;

        let pos = Vector2::new(
            (position.x.floor() as i32) >> 4,
            (position.z.floor() as i32) >> 4,
        );
        if self.stop_token.is_cancelled() || destination.level.cancel_token.is_cancelled() {
            return false;
        }
        let _ticket = destination.chunk_load_ticket(pos, true);
        tokio::select! {
            () = self.stop_token.cancelled() => return false,
            () = destination.level.cancel_token.cancelled() => return false,
            () = destination.level.get_or_fetch_chunk(pos, |_| ()) => {}
        }
        // Activating saved entities before publication avoids introducing a duplicate UUID.
        let chunk = tokio::select! {
            () = self.stop_token.cancelled() => return false,
            () = destination.level.cancel_token.cancelled() => return false,
            result = destination.level.get_entity_chunk_checked(pos) => match result {
                Ok(chunk) => chunk,
                Err(_) => return false,
            },
        };
        let _ = destination.activate_entity_chunk(&chunk).await;

        let Some(tree) = source.dimension_transfer_tree(entity_id) else {
            return false;
        };
        let same_world = Arc::ptr_eq(&source, &destination);
        if !self
            .approve_dimension_transfer(&source, &destination, &tree.players, position, rotation)
            .await
        {
            return false;
        }

        let (send, mut receive) = tokio::sync::oneshot::channel();
        let stop = self.stop_token.clone();
        let claimed = Arc::new(AtomicBool::new(false));
        let commit_claim = claimed.clone();
        let from = source.clone();
        let to = destination.clone();
        self.dimension_transfers.push(Box::new(move || {
            let result = if !commit_claim.swap(true, Ordering::AcqRel) && !stop.is_cancelled() {
                from.transfer_entity_tree(&tree, &to, position, rotation, settle)
            } else {
                None
            };
            let _ = send.send(result);
        }));
        let result = tokio::select! {
            result = &mut receive => result.ok().flatten(),
            () = self.stop_token.cancelled() => {
                if claimed.swap(true, Ordering::AcqRel) {
                    // The tick claimed the operation. Report its actual outcome.
                    receive.await.ok().flatten()
                } else {
                    None
                }
            },
        };
        let Some(arrival) = result else {
            return false;
        };
        if !same_world {
            if !arrival.unwatched.is_empty() {
                source.remove_entities_in_chunks(&arrival.unwatched).await;
                source.level.clean_entity_chunks(&arrival.unwatched);
            }
            for player in arrival.players {
                self.plugin_manager
                    .fire(
                        self,
                        PlayerChangedWorldEvent {
                            player,
                            from_world: source.clone(),
                            to_world: destination.clone(),
                            cancelled: false,
                        },
                    )
                    .await;
            }
        }
        true
    }

    async fn approve_dimension_transfer(
        self: &Arc<Self>,
        source: &Arc<World>,
        destination: &Arc<World>,
        players: &[Arc<Player>],
        position: Vector3<f64>,
        (yaw, pitch): (f32, f32),
    ) -> bool {
        use crate::plugin::player::{
            player_change_world::PlayerChangeWorldEvent, player_teleport::PlayerTeleportEvent,
        };

        for player in players {
            if !Arc::ptr_eq(source, destination) {
                let change = self
                    .plugin_manager
                    .fire(
                        self,
                        PlayerChangeWorldEvent::new(
                            player.clone(),
                            source.clone(),
                            destination.clone(),
                            position,
                            yaw,
                            pitch,
                        ),
                    )
                    .await;
                if change.cancelled
                    || !Arc::ptr_eq(&change.new_world, destination)
                    || change.position != position
                    || change.yaw != yaw
                    || change.pitch != pitch
                {
                    return false;
                }
            }
            let teleport = self
                .plugin_manager
                .fire(
                    self,
                    PlayerTeleportEvent::new(player.clone(), player.position(), position),
                )
                .await;
            if teleport.cancelled {
                return false;
            }
        }
        true
    }

    pub fn get_world_from_dimension(&self, dimension: &Dimension) -> Arc<World> {
        let worlds = self.worlds.load();
        worlds
            .iter()
            .find(|w| w.dimension.minecraft_name == dimension.minecraft_name)
            .cloned()
            .or_else(|| worlds.first().cloned())
            .unwrap_or_else(|| {
                error!("No default world exists");
                std::process::exit(1);
            })
    }

    pub fn create_world(self: &Arc<Self>, name: String, dimension: Dimension) -> Arc<World> {
        {
            let worlds = self.worlds.load();
            let world = worlds
                .iter()
                .find(|w| w.get_world_name() == name && w.dimension == dimension)
                .cloned();
            if let Some(world) = world {
                return world;
            }
        }

        let world_path = self.basic_config.get_world_path().join(name);
        let registry = self.block_registry.clone();
        let l_info = self.level_info.clone();
        let weak = Arc::downgrade(self);
        let config = Arc::new(self.advanced_config.world.clone());
        let seed = self.level_info.load().world_gen_settings.seed;

        let dimension = self
            .datapack_manager
            .with_dimension_type_attributes(dimension);
        let level =
            pumpkin_world::dimension::into_level(dimension.clone(), &config, world_path, seed);
        let world = World::load(level.clone(), l_info, dimension, registry, weak);
        let portal: Arc<dyn WorldPortalExt> = Arc::new(WorldPortal(world.clone()));
        level.world_portal.store(Arc::new(Some(portal)));
        self.worlds.rcu(|worlds| {
            let mut new_worlds = (**worlds).clone();
            new_worlds.push(world.clone());
            new_worlds
        });
        let event =
            crate::plugin::api::events::world::world_init::WorldInitEvent::new(world.clone());
        self.plugin_manager.fire_blocking(self, event);
        world
    }

    pub async fn unload_world(&self, name: &str) -> Result<(), String> {
        let worlds = self.worlds.load();
        let world_to_unload = worlds
            .iter()
            .find(|w| w.get_world_name() == name || w.dimension.minecraft_name == name)
            .cloned()
            .ok_or_else(|| format!("World '{name}' not found"))?;

        if let Some(first_world) = worlds.first()
            && Arc::ptr_eq(first_world, &world_to_unload)
        {
            return Err("Cannot unload the primary/default world".to_string());
        }

        let player_count = world_to_unload.players.load().len();
        if player_count > 0 {
            return Err(format!(
                "Cannot unload world '{name}': {player_count} players are still in this world"
            ));
        }

        world_to_unload.shutdown().await;
        world_to_unload.unload().await;

        self.worlds.rcu(|w_list| {
            let mut new_list = (**w_list).clone();
            new_list.retain(|w| !Arc::ptr_eq(w, &world_to_unload));
            new_list
        });

        Ok(())
    }

    pub fn save_world_info(&self) -> Result<(), WorldInfoError> {
        let mut level_data = (**self.level_info.load()).clone();
        if let Some(overworld) = self
            .worlds
            .load()
            .iter()
            .find(|world| world.dimension.minecraft_name == Dimension::OVERWORLD.minecraft_name)
        {
            let time = overworld
                .level_time
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            level_data.day_time = time.time_of_day;
            level_data.game_time = time.world_age;
        }
        self.scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save(&self.basic_config.get_world_path())?;
        self.map_manager.save_dirty()?;
        self.world_info_writer
            .write_world_info(&level_data, &self.basic_config.get_world_path())
    }

    pub fn reload_datapacks(&self, server: &Arc<Self>) {
        let enabled_packs = self.level_info.load().data_packs.enabled.clone();
        let world_path = self.basic_config.get_world_path();
        self.datapack_manager
            .load_all(&world_path, &enabled_packs, &self.recipe_manager);

        let players = self.get_all_players();
        let mut encoded_effect_tags = None;
        for player in &players {
            if let Some(client) = player.client.java()
                && client.version.load() == pumpkin_util::version::JavaMinecraftVersion::V_26_3
            {
                let packet_data = encoded_effect_tags.get_or_insert_with(|| {
                    let sets = self.datapack_manager.network_mob_effect_tags();
                    let packet =
                        pumpkin_protocol::java::client::play::CUpdateTagsPlay::mob_effects(&sets);
                    crate::net::java::JavaClient::serialize_packet_for_version(
                        &packet,
                        pumpkin_data::packet::CURRENT_MC_VERSION,
                    )
                    .ok()
                });
                if let Some(data) = packet_data.as_ref() {
                    client.try_enqueue_packet_data(data.clone());
                }
            }
        }
        // A load function may grant an item that references a newly declared tag.
        let source = crate::command::CommandSender::Console.into_source(server);
        let _ = self
            .datapack_manager
            .execute_function(server, &source, "#minecraft:load");

        for player in &players {
            player.reload_recipe_inputs(self);
        }
        if self.advanced_config.recipe.send_recipes {
            self.recipe_manager
                .enqueue_recipe_book_chunks(true, &players);
        }
    }

    #[must_use]
    pub fn get_known_packs<'a>(
        &self,
        server_version: &'a str,
        loaded_packs: &'a [crate::data::datapack::LoadedDatapack],
    ) -> Vec<pumpkin_protocol::KnownPack<'a>> {
        self.datapack_manager
            .get_known_packs(self, server_version, loaded_packs)
    }

    #[must_use]
    pub fn get_enabled_features(&self) -> Vec<&'static str> {
        DatapackManager::get_enabled_features(self)
    }

    #[must_use]
    pub fn is_feature_enabled(&self, feature: &str) -> bool {
        DatapackManager::is_feature_enabled(self, feature)
    }

    pub async fn save_all(&self) -> Result<(), String> {
        self.save_all_with_flush(false).await
    }

    pub async fn save_all_with_flush(&self, flush: bool) -> Result<(), String> {
        self.management_hub.broadcast_server_saving();

        if let Err(err) = self.save_world_info() {
            error!("Failed to save world info: {err}");
            return Err(format!("Failed to save world info: {err}"));
        }

        if let Err(err) = self.player_data_storage.save_all_players(self) {
            error!("Failed to save player data: {err}");
            return Err(format!("Failed to save player data: {err}"));
        }

        if let Err(err) = self
            .advancement_manager
            .save_all_players(&self.get_all_players())
            .await
        {
            error!("Failed to save player advancements: {err}");
            return Err(format!("Failed to save player advancements: {err}"));
        }

        for world in self.worlds.load().iter() {
            world.save().await;
            if flush {
                world.level.save_and_flush().await?;
            }
        }

        self.management_hub.broadcast_server_saved();

        Ok(())
    }

    /// Adds a new player to the server.
    ///
    /// This function takes an `Arc<Client>` representing the connected client and performs the following actions:
    ///
    /// 1. Generates a new entity ID for the player.
    /// 2. Determines the player's gamemode (defaulting to Survival if not specified in configuration).
    /// 3. **(TODO: Select default from config)** Selects the world for the player (currently uses the first world).
    /// 4. Creates a new `Player` instance using the provided information.
    /// 5. Adds the player to the chosen world.
    /// 6. **(TODO: Config if we want increase online)** Optionally updates server listing information based on the player's configuration.
    ///
    /// # Arguments
    ///
    /// * `client`: An `Arc<Client>` representing the connected client.
    ///
    /// # Returns
    ///
    /// A tuple containing:
    ///
    /// - `Arc<Player>`: A reference to the newly created player object.
    /// - `Arc<World>`: A reference to the world the player was added to.
    ///
    /// # Note
    ///
    /// You still have to spawn the `Player` in a `World` to let them join and make them visible.
    fn load_player_world(
        &self,
        id: &uuid::Uuid,
    ) -> Option<(Arc<World>, Option<pumpkin_nbt::compound::NbtCompound>)> {
        let first_world = self.worlds.load().first().cloned()?;
        let Some(data) = self.player_data_storage.load_data(id).ok()? else {
            return Some((first_world, None));
        };
        let Some(dimension_key) = data.get_string("Dimension") else {
            return Some((first_world, Some(data)));
        };
        if let Some(world) = self
            .worlds
            .load()
            .iter()
            .find(|world| world.dimension.minecraft_name == dimension_key)
        {
            Some((world.clone(), Some(data)))
        } else {
            warn!("Invalid dimension key in player data: {dimension_key}");
            Some((first_world, Some(data)))
        }
    }

    pub fn add_player(
        self: &Arc<Self>,
        client: Arc<ClientPlatform>,
        profile: GameProfile,
        config: Option<PlayerConfig>,
    ) -> Option<(Arc<Player>, Arc<World>)> {
        let gamemode = self
            .defaultgamemode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .gamemode;

        let (world, nbt) = self.load_player_world(&profile.id)?;

        let mut player = Player::new(
            client,
            profile,
            config.clone().unwrap_or_default(),
            &world,
            gamemode,
        );

        if let Some(mut nbt_data) = nbt {
            player.read_nbt(&mut nbt_data);
            // The data file itself proves this is a returning player. Older Bedrock
            // sessions could persist HasPlayedBefore as false and mask a valid Pos.
            player.has_played_before.store(true, Ordering::Relaxed);
        }

        // Wrap in Arc after data is loaded
        let player = Arc::new(player);
        // Joining already sends play packets, which must reach `PacketSentEvent` for translation.
        player.client.set_player(player.clone());
        let player_clone = player.clone();
        self.spawn_task(async move {
            let properties = player_clone.gameprofile.properties.load().clone();
            if let Some(mut skin) = Player::fetch_skin(&properties).await {
                if skin.skin_id == "Standard_Custom" {
                    let skin_id = format!("pumpkin:{}", player_clone.gameprofile.id);
                    skin.skin_id.clone_from(&skin_id);
                    skin.full_id = skin_id;
                }
                player_clone.bedrock_skin.store(Arc::new(skin));
            }
        });
        {
            let mut advancements = player
                .advancements
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(e) = advancements.load() {
                warn!("Error loading player {}: {e}", player.gameprofile.id);
            }
            advancements.player = Arc::downgrade(&player);
        };

        self.admit_new_player(player, world, config)
    }

    fn admit_new_player(
        self: &Arc<Self>,
        player: Arc<Player>,
        world: Arc<World>,
        config: Option<PlayerConfig>,
    ) -> Option<(Arc<Player>, Arc<World>)> {
        send_cancellable_blocking! {{
            self;
            &mut PlayerLoginEvent::new(player.clone(), TextComponent::text("You have been kicked from the server"));
            'after: {
                player.screen_handler_sync_handler.store_player(player.clone());
                if !self.admit_player(&world, &player) {
                    player.kick(DisconnectReason::Shutdown, &TextComponent::text("Server stopped"));
                    player.client.clear_player();
                    return None;
                }
                Some({
                    if player.client.should_persist_player_data() {
                        let mut user_cache = self
                            .data
                            .user_cache
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        user_cache.upsert(player.gameprofile.id, player.gameprofile.name.clone());
                    }

                    // TODO: Config if we want increase online
                    if let Some(config) = config {
                        // TODO: Config so we can also just ignore this hehe
                        if config.server_listing {
                            self.listing
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .add_player(&player);
                        }
                    }

                    let player_dto = crate::net::management::dto::PlayerDto::new(
                        Some(player.gameprofile.id),
                        Some(player.gameprofile.name.clone()),
                    );
                    self.management_hub.broadcast_player_joined(&player_dto);
                    if self.telemetry_config.enabled
                        && !matches!(player.client.as_ref(), ClientPlatform::SimulatedPlayer(_))
                    {
                        self.telemetry_sessions.record_join(player.gameprofile.id);
                    }

                    (player, world)
                })
            }

            'cancelled: {
                player.kick(DisconnectReason::Kicked, &event.kick_message);
                player.client.clear_player();
                None
            }
        }}
    }

    /// Admits a simulated player whose profile and state are discarded on disconnect.
    pub async fn spawn_simulated_player(
        self: &Arc<Self>,
        world: &Arc<World>,
        name: &str,
        position: Vector3<f64>,
        gamemode: GameMode,
    ) -> Result<Arc<SimulatedPlayer>, String> {
        self.spawn_simulated_player_with_persistence(world, name, position, gamemode, false)
            .await
    }

    /// Admits a simulated player with optional persistence.
    ///
    /// Persistent players use a stable UUID based on their name and restore saved data, subject
    /// to the server's save settings. The supplied world and position are used on each spawn.
    pub async fn spawn_simulated_player_with_persistence(
        self: &Arc<Self>,
        world: &Arc<World>,
        name: &str,
        position: Vector3<f64>,
        gamemode: GameMode,
        persistent: bool,
    ) -> Result<Arc<SimulatedPlayer>, String> {
        if name.is_empty() || name.len() > 16 || name.chars().any(char::is_control) {
            return Err("Invalid simulated player name".to_string());
        }
        if !position.x.is_finite() || !position.y.is_finite() || !position.z.is_finite() {
            return Err("Invalid simulated player position".to_string());
        }
        if !self
            .worlds
            .load()
            .iter()
            .any(|candidate| Arc::ptr_eq(candidate, world))
        {
            return Err("Simulated player world is not loaded by this server".to_string());
        }
        let id = if persistent {
            uuid::Uuid::new_v3(
                &uuid::Uuid::NAMESPACE_OID,
                format!("pumpkin:simulated_player:{}", name.to_ascii_lowercase()).as_bytes(),
            )
        } else {
            uuid::Uuid::new_v4()
        };
        let profile = GameProfile {
            id,
            name: name.to_string(),
            properties: ArcSwap::new(Arc::new(Vec::new())),
            profile_actions: None,
        };
        let config = PlayerConfig {
            server_listing: false,
            ..PlayerConfig::default()
        };
        let mut player = Player::new(
            Arc::new(ClientPlatform::simulated_player(persistent)),
            profile,
            config.clone(),
            world,
            gamemode,
        );
        if persistent {
            let server = self.clone();
            player = self
                .runtime
                .spawn_blocking(move || {
                    if let Some(mut data) = server
                        .player_data_storage
                        .load_data(&id)
                        .map_err(|error| error.to_string())?
                    {
                        player.read_nbt(&mut data);
                    }
                    let mut advancements = player
                        .advancements
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Err(error) = advancements.load() {
                        warn!("Error loading player {id}: {error}");
                    }
                    drop(advancements);
                    Ok::<_, String>(player)
                })
                .await
                .map_err(|error| format!("Failed to load simulated player: {error}"))??;
        }
        if self.get_player_by_name(name).is_some() {
            return Err(format!("Player '{name}' is already online"));
        }
        let player = Arc::new(player);
        player.tab_list_listed.store(false, Ordering::Relaxed);
        player.living_entity.entity.set_pos(position);
        player.has_played_before.store(true, Ordering::Relaxed);
        player.on_screen_handler_opened(&player.player_screen_handler);
        player
            .advancements
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .player = Arc::downgrade(&player);

        let Some((player, world)) = self.admit_new_player(player, world.clone(), Some(config))
        else {
            return Err("Simulated player login was cancelled".to_string());
        };
        world.announce_player_join(&player, self).await;
        Ok(Arc::new(SimulatedPlayer::new(player, Arc::downgrade(self))))
    }

    pub(crate) async fn disconnect_simulated_player(
        self: &Arc<Self>,
        player: &Arc<Player>,
    ) -> Result<(), String> {
        if !player
            .world()
            .get_player_by_uuid(player.gameprofile.id)
            .is_some_and(|current| Arc::ptr_eq(&current, player))
        {
            return Ok(());
        }
        player.remove().await;
        self.remove_player(player);
        if !player.client.should_persist_player_data() {
            return Ok(());
        }

        let save_player = player.clone();
        let server = self.clone();
        self.runtime
            .spawn_blocking(move || server.player_data_storage.handle_player_leave(&save_player))
            .await
            .map_err(|error| format!("Failed to save simulated player: {error}"))?
            .map_err(|error| format!("Failed to save simulated player data: {error}"))?;
        self.advancement_manager
            .save_player(player)
            .await
            .map_err(|error| format!("Failed to save simulated player advancements: {error}"))
    }

    pub fn remove_player(&self, player: &Player) {
        if self.telemetry_config.enabled {
            self.telemetry_sessions.record_leave(player);
        }
        let player_dto = crate::net::management::dto::PlayerDto::new(
            Some(player.gameprofile.id),
            Some(player.gameprofile.name.clone()),
        );
        self.management_hub.broadcast_player_left(&player_dto);

        player.increment_stat(
            pumpkin_data::statistic::StatisticCategory::Custom,
            pumpkin_data::statistic::CustomStatistic::LeaveGame as i32,
            1,
        );
        // TODO: Config if we want decrease online
        self.listing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_player(player);
    }

    /// Adds player to `world` unless shutdown already closed admission.
    fn admit_player(&self, world: &World, player: &Arc<Player>) -> bool {
        let lock_admission = || {
            self.admission_closed
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let mut closed = lock_admission();
        let immediate_respawn = if let Some(client) = player.client.java() {
            if *closed {
                return false;
            }
            // Packet observers may run during enqueue. Release the lock before dispatch.
            drop(closed);
            let immediate_respawn = world.queue_java_login(client, player, self);
            closed = lock_admission();
            Some(immediate_respawn)
        } else {
            None
        };
        let admitted = !*closed && world.add_player(player).is_ok();
        drop(closed);
        if admitted && immediate_respawn.is_some() {
            world.sync_immediate_respawn(player, immediate_respawn);
        }
        admitted
    }

    /// Refuses all later joins. Returns once every join in progress is in a world
    pub fn close_admission(&self) {
        *self
            .admission_closed
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
    }

    /// Asks this server to stop: the ticker ends and a standalone server stops accepting
    /// connections and shuts down.
    pub fn stop(&self) {
        self.stop_token.cancel();
    }

    pub async fn shutdown(&self) {
        self.management_hub.broadcast_server_stopping();

        #[cfg(feature = "gametest")]
        server_test_manager::stop_game_tests(self);
        #[cfg(feature = "gametest")]
        self.game_test_driver.shutdown().await;

        self.tasks.close();
        debug!("Awaiting tasks for server");
        self.tasks.wait().await;
        debug!("Done awaiting tasks for server");
        while self.dimension_transfers.pop().is_some() {}

        info!("Starting worlds");
        futures::future::join_all(self.worlds.load().iter().map(|world| world.shutdown())).await;
        if let Err(err) = self.save_world_info() {
            error!("Failed to save level.dat: {err}");
        }
        info!("Completed worlds");
    }

    /// Broadcasts a packet to all players in all worlds.
    ///
    /// This function sends the specified packet to every connected player in every world managed by the server.
    ///
    /// # Arguments
    ///
    /// * `packet`: A reference to the packet to be broadcast. The packet must implement the `ClientPacket` trait.
    pub fn broadcast_packet_all<P: ClientPacket>(&self, packet: &P) {
        for world in self.worlds.load().iter() {
            world.broadcast_packet_all(packet);
        }
    }

    /// Broadcasts custom server links to all players on the server.
    pub fn broadcast_server_links(&self, links: &[pumpkin_protocol::Link<'_>]) {
        let packet = pumpkin_protocol::java::client::play::CPlayServerLinks::new(links);
        self.broadcast_packet_all(&packet);
    }

    pub fn broadcast_tab_list_header_footer(&self, header: &TextComponent, footer: &TextComponent) {
        let packet = CTabList::new(header, footer);
        for world in self.worlds.load().iter() {
            for player in world.players.load().iter() {
                *player
                    .tab_list_header
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = header.clone();
                *player
                    .tab_list_footer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = footer.clone();
            }
            world.broadcast_packet_all(&packet);
        }
    }

    pub fn broadcast_message(
        self: &Arc<Self>,
        message: &TextComponent,
        sender_name: &TextComponent,
        chat_type: u8,
        target_name: Option<&TextComponent>,
    ) {
        let mut event = ServerBroadcastEvent::new(message.clone(), sender_name.clone());
        event = self.plugin_manager.fire_blocking(self, event);
        if !event.cancelled {
            // Command broadcasts use unsigned messages. Log the accepted text once,
            // even for a console command with no players connected.
            let decoration = match chat_type {
                SAY_COMMAND => Some(pumpkin_data::chat_type::ChatType::SayCommand),
                EMOTE_COMMAND => Some(pumpkin_data::chat_type::ChatType::EmoteCommand),
                _ => None,
            };
            if let Some(kind) = decoration {
                let line = TextComponent::translate(
                    kind.translation_key(),
                    [event.sender.clone(), event.message.clone()],
                );
                info!("[Not Secure] {}", line.get_text());
            }
            for world in self.worlds.load().iter() {
                world.broadcast_message(&event.message, &event.sender, chat_type, target_name);
            }
        }
    }

    pub fn broadcast_chat_message(
        self: &Arc<Self>,
        message: &crate::net::chat::PlayerChatMessage,
        is_filtered: impl Fn(&crate::entity::player::Player) -> bool,
        sender_player: Option<&Arc<crate::entity::player::Player>>,
        chat_type: pumpkin_protocol::codec::var_int::VarInt,
        sender_name: &TextComponent,
        target_name: Option<&TextComponent>,
    ) {
        for world in self.worlds.load().iter() {
            world.broadcast_chat_message(
                message,
                &is_filtered,
                sender_player,
                chat_type,
                sender_name,
                target_name,
            );
        }
    }

    /// Gets the current difficulty of the server.
    pub fn get_difficulty(&self) -> Difficulty {
        self.level_info.load().difficulty
    }

    /// Sets the difficulty of the server.
    ///
    /// This function updates the difficulty level of the server and broadcasts the change to all players.
    /// It also iterates through all worlds to ensure the difficulty is applied consistently.
    /// If `force_update` is `Some(true)`, the difficulty will be set regardless of the current state.
    /// If `force_update` is `Some(false)` or `None`, the difficulty will only be updated if it is not locked.
    ///
    /// # Arguments
    ///
    /// * `difficulty`: The new difficulty level to set. This should be one of the variants of the `Difficulty` enum.
    /// * `force_update`: An optional boolean that, if set to `Some(true)`, forces the difficulty to be updated even if it is currently locked.
    ///
    /// # Note
    ///
    /// This function does not handle the actual mob spawn options update, which is a TODO item for future implementation.
    pub fn set_difficulty(&self, difficulty: Difficulty, force_update: bool) {
        let current_info = self.level_info.load();
        if current_info.difficulty_locked && !force_update {
            return;
        }

        let new_difficulty = if self.basic_config.hardcore {
            Difficulty::Hard
        } else {
            difficulty
        };

        let mut new_info = (**current_info).clone();

        new_info.difficulty = new_difficulty;
        let locked = new_info.difficulty_locked;
        self.level_info.store(Arc::new(new_info));

        for world in self.worlds.load().iter() {
            world.set_difficulty(new_difficulty);
            world.broadcast_editioned(
                &CChangeDifficulty::new(new_difficulty as u8, locked),
                &pumpkin_protocol::bedrock::client::CSetDifficulty {
                    difficulty: (new_difficulty as u32).into(),
                },
            );
        }
    }

    /// Sets the difficulty lock status of the server and broadcasts the update to all players.
    pub fn set_difficulty_locked(&self, locked: bool) {
        let current_info = self.level_info.load();
        let mut new_info = (**current_info).clone();
        new_info.difficulty_locked = locked;
        let difficulty = new_info.difficulty;
        self.level_info.store(Arc::new(new_info));

        for world in self.worlds.load().iter() {
            world.broadcast_editioned(
                &CChangeDifficulty::new(difficulty as u8, locked),
                &pumpkin_protocol::bedrock::client::CSetDifficulty {
                    difficulty: (difficulty as u32).into(),
                },
            );
        }
    }

    /// Searches for a player by their username across all worlds.
    ///
    /// This function iterates through each world managed by the server and attempts to find a player with the specified username.
    /// If a player is found in any world, it returns an `Arc<Player>` reference to that player. Otherwise, it returns `None`.
    ///
    /// # Arguments
    ///
    /// * `name`: The username of the player to search for.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<Player>>` containing the player if found, or `None` if not found.
    pub fn get_player_by_name(&self, name: &str) -> Option<Arc<Player>> {
        for world in self.worlds.load().iter() {
            if let Some(player) = world.get_player_by_name(name) {
                return Some(player);
            }
        }
        None
    }

    pub fn get_players_by_ip(&self, ip: IpAddr) -> Vec<Arc<Player>> {
        let mut players = Vec::<Arc<Player>>::new();

        for world in self.worlds.load().iter() {
            for player in world.players.load().iter() {
                if player.client.remote_ip() == Some(ip) {
                    players.push(player.clone());
                }
            }
        }

        players
    }

    /// Returns all players from all worlds.
    pub fn get_all_players(&self) -> Vec<Arc<Player>> {
        let mut players = Vec::<Arc<Player>>::new();

        for world in self.worlds.load().iter() {
            players.extend(world.players.load().iter().cloned());
        }

        players
    }

    pub fn for_each_player<F>(&self, mut f: F)
    where
        F: FnMut(&Arc<Player>),
    {
        let worlds = self.worlds.load();

        for world in worlds.iter() {
            let players = world.players.load();
            for player in players.iter() {
                f(player);
            }
        }
    }

    /// Returns a random player from any of the worlds, or `None` if all worlds are empty.
    pub fn get_random_player(&self) -> Option<Arc<Player>> {
        let players = self.get_all_players();
        players.choose(&mut rand::rng()).map(Arc::<_>::clone)
    }

    /// Searches for a player by their UUID across all worlds.
    ///
    /// This function iterates through each world managed by the server and attempts to find a player with the specified UUID.
    /// If a player is found in any world, it returns an `Arc<Player>` reference to that player. Otherwise, it returns `None`.
    ///
    /// # Arguments
    ///
    /// * `id`: The UUID of the player to search for.
    ///
    /// # Returns
    ///
    /// An `Option<Arc<Player>>` containing the player if found, or `None` if not found.
    pub fn get_player_by_uuid(&self, id: uuid::Uuid) -> Option<Arc<Player>> {
        for world in self.worlds.load().iter() {
            if let Some(player) = world.get_player_by_uuid(id) {
                return Some(player);
            }
        }
        None
    }

    /// Counts connected players across all worlds, excluding simulated players.
    ///
    /// This function iterates through each world and counts connected network players.
    ///
    /// # Returns
    ///
    /// The number of connected network players.
    pub fn get_player_count(&self) -> usize {
        let mut count = 0;
        for world in self.worlds.load().iter() {
            count += world
                .players
                .load()
                .iter()
                .filter(|player| {
                    !matches!(player.client.as_ref(), ClientPlatform::SimulatedPlayer(_))
                })
                .count();
        }
        count
    }

    /// Similar to [`Server::get_player_count`] >= n, but may be more efficient since it stops its iteration through all worlds as soon as n players were found.
    pub fn has_n_players(&self, n: usize) -> bool {
        let mut count = 0;
        for world in self.worlds.load().iter() {
            count += world
                .players
                .load()
                .iter()
                .filter(|player| {
                    !matches!(player.client.as_ref(), ClientPlatform::SimulatedPlayer(_))
                })
                .count();
            if count >= n {
                return true;
            }
        }
        false
    }

    /// Returns the maximum number of players allowed on the server.
    #[must_use]
    pub const fn max_players(&self) -> u32 {
        self.advanced_config.networking.java.max_players
    }

    /// Starts the background telemetry task if enabled in configuration.
    pub fn start_telemetry(self: &Arc<Self>) {
        crate::telemetry::start_telemetry(self.clone());
    }

    /// Starts the background update checker task if enabled in configuration.
    pub fn start_update_checker(self: &Arc<Self>) {
        crate::update_checker::start_update_checker(self);
    }

    /// Notifies a joining player in chat if they are an operator and a Pumpkin update is available.
    pub fn notify_update_if_op(&self, player: &Player) {
        crate::update_checker::notify_update_if_op(self, player);
    }

    /// Generates a new container id.
    pub fn new_container_id(&self) -> u32 {
        self.container_id.fetch_add(1, Ordering::SeqCst)
    }

    /// Generates a new map id.
    pub fn next_map_id(&self) -> Option<i32> {
        let id = self
            .map_id
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |id| id.checked_add(1))
            .ok()?;
        self.level_info.rcu(|level_info| {
            let mut new_level_info = (**level_info).clone();
            new_level_info.map_id = self.map_id.load(Ordering::SeqCst);
            new_level_info
        });
        Some(id)
    }

    pub const fn get_branding(&self) -> CPluginMessage<'_> {
        self.branding.get_branding()
    }

    pub const fn get_status(&self) -> &std::sync::Mutex<CachedStatus> {
        &self.listing
    }

    async fn get_or_init_key_store(&self) -> &Arc<KeyStore> {
        self.key_store
            .get_or_init(|| async {
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.compute_pool.spawn(move || {
                    let _ = tx.send(Arc::new(KeyStore::new()));
                });
                rx.await.unwrap_or_else(|_| Arc::new(KeyStore::new()))
            })
            .await
    }

    pub async fn encryption_request<'a>(
        &'a self,
        verification_token: &'a [u8; 4],
        should_authenticate: bool,
    ) -> CEncryptionRequest<'a> {
        self.get_or_init_key_store().await.encryption_request(
            "",
            verification_token,
            should_authenticate,
        )
    }

    pub async fn decrypt(&self, data: &[u8]) -> Result<Vec<u8>, EncryptionError> {
        let key_store = self.get_or_init_key_store().await.clone();
        let data = data.to_vec();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.compute_pool.spawn(move || {
            let _ = tx.send(key_store.decrypt(&data));
        });
        rx.await.map_err(|_| EncryptionError::FailedDecrypt)?
    }

    pub fn digest_secret(&self, secret: &[u8]) -> String {
        self.key_store.get().map_or_else(
            || KeyStore::new().get_digest(secret),
            |key_store| key_store.get_digest(secret),
        )
    }

    /// Vanilla `ServerCommonPacketListenerImpl.suspendFlushing`. Returns the suspended players.
    fn suspend_player_flushes(&self) -> Vec<Arc<Player>> {
        let mut suspended = Vec::new();
        self.for_each_player(|player| {
            if let Some(java) = player.client.java() {
                java.suspend_flushing();
                suspended.push(player.clone());
            }
        });
        suspended
    }

    /// Vanilla `resumeFlushing` / `Connection.flushChannel` at tick end (~50ms).
    /// Resumes the suspended set, not a fresh world scan
    /// off-tick respawn or world change can leave a player in no world's list at tick end.
    fn resume_player_flushes(suspended: &[Arc<Player>]) {
        for player in suspended {
            if let Some(java) = player.client.java() {
                java.resume_flushing();
            }
        }
    }

    /// Main server tick method. This now handles both player/network ticking (which always runs)
    /// and world/game logic ticking (which is affected by freeze state).
    pub fn tick(self: &Arc<Self>) {
        self.simulation_pool.install(|| {
            // Do not flush mid-tick; `Flush` is `flushChannel`.
            let suspended = self.suspend_player_flushes();
            if self.tick_rate_manager.runs_game_elements() {
                self.tick_worlds();
                // Always run player and network ticking, even when game is frozen
            } else {
                self.sync_game_time();
                self.tick_players_and_network();
            }
            for _ in 0..self.dimension_transfers.len() {
                if let Some(transfer) = self.dimension_transfers.pop() {
                    transfer();
                }
            }
            self.flush_pending_block_updates();
            Self::resume_player_flushes(&suspended);
        });
    }

    fn flush_pending_block_updates(&self) {
        for world in self.worlds.load().iter() {
            world.flush_block_updates();
            world.flush_light_updates();
        }
    }

    /// Ticks essential server functions that must run even when the game is frozen.
    /// This includes player ticking (network, keep-alives) and flushing world updates to clients.
    pub fn tick_players_and_network(self: &Arc<Self>) {
        let worlds = self.worlds.load();

        for world in worlds.iter() {
            world.flush_block_updates();
            world.flush_synced_block_events();
            world.update_active_chunks();

            let players = world.players.load();
            if players.len() <= 16 {
                for player in players.iter() {
                    player.process_inbound_packets();
                }
                for player in players.iter() {
                    player.tick(self);
                }
            } else {
                players.par_iter().for_each(|player| {
                    player.process_inbound_packets();
                });
                players.par_iter().for_each(|player| {
                    player.tick(self);
                });
            }
        }
    }

    /// Ticks the game logic for all worlds. This is the part that is affected by `/tick freeze`.
    pub fn tick_worlds(self: &Arc<Self>) {
        let source = crate::command::CommandSender::Console
            .into_source(self)
            .with_silent();
        let _ = self
            .datapack_manager
            .execute_function(self, &source, "#minecraft:tick");

        self.plugin_manager.tick_loaders(self);
        self.scheduled_functions.tick(
            self,
            self.tick_count.load(std::sync::atomic::Ordering::Relaxed) as u64,
        );

        self.sync_game_time();

        let worlds = self.worlds.load();
        let active_worlds = worlds
            .iter()
            .filter(|world| {
                !world.players.load().is_empty() || world.level.loaded_chunk_count() > 0
            })
            .count();
        let samples: Vec<_> = if active_worlds > 1 {
            worlds.par_iter().map(|world| world.tick(self)).collect()
        } else {
            worlds.iter().map(|world| world.tick(self)).collect()
        };
        // Drop-in block callbacks can change the world. Run them in dimension order
        // once world workers have joined, and recheck each sampled state at dispatch.
        for (world, samples) in worlds.iter().zip(samples) {
            world.dispatch_content_random_ticks(samples);
        }

        // Global tasks
        self.player_data_storage.tick(self);
    }

    /// Vanilla `tickChildren` "timeSync": every 20 ticks, also while frozen.
    /// Sync before `tickTime()`. `tick_count + 1` is this vanilla tick.
    fn sync_game_time(&self) {
        if self.tick_count.load(Ordering::Relaxed).wrapping_add(1) % 20 == 0
            && let Some(overworld) =
                self.worlds.load().iter().find(|world| {
                    world.dimension.minecraft_name == Dimension::OVERWORLD.minecraft_name
                })
        {
            overworld.force_game_time_synchronization(self);
        }
    }

    /// A read-only snapshot between complete dedicated ticker iterations.
    ///
    /// Game time can advance before blocking tick-end handlers finish. A frozen
    /// acknowledgement or the last sprint report alone is not this fence.
    /// The receipt describes this snapshot, not a promise that another controller
    /// cannot subsequently unfreeze the server.
    pub(crate) fn completed_frozen_game_time(&self) -> Option<i64> {
        self.tick_boundary.snapshot(|| {
            let manager = &self.tick_rate_manager;
            let frozen_idle =
                || manager.is_frozen() && !manager.is_stepping_forward() && !manager.is_sprinting();
            if !frozen_idle() {
                return None;
            }
            let worlds = self.worlds.load();
            let overworld = worlds.iter().find(|world| {
                world.dimension.minecraft_name == Dimension::OVERWORLD.minecraft_name
            })?;
            let age = overworld.get_world_age();
            frozen_idle().then_some(age)
        })
    }

    /// Updates the tick time statistics with the duration of the last tick.
    pub fn update_tick_times(&self, tick_duration_nanos: i64) {
        let tick_count = self.tick_count.fetch_add(1, Ordering::Relaxed);
        let index = (tick_count % 100) as usize;

        let mut tick_times = self
            .tick_times_nanos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old_time = tick_times[index];
        tick_times[index] = tick_duration_nanos;
        drop(tick_times);

        self.aggregated_tick_times_nanos
            .fetch_add(tick_duration_nanos - old_time, Ordering::Relaxed);

        let target_tick_nanos = self.tick_rate_manager.nanoseconds_per_tick();
        let idle_nanos = target_tick_nanos.saturating_sub(tick_duration_nanos);

        let sample_slice = [
            tick_duration_nanos.max(target_tick_nanos),
            tick_duration_nanos,
            0,
            idle_nanos,
        ];
        let packet = pumpkin_protocol::java::client::play::CDebugSample::new(
            &sample_slice,
            pumpkin_protocol::codec::var_int::VarInt(0),
        );
        for world in self.worlds.load().iter() {
            let players = world.players.load();
            let recipients = players
                .iter()
                .filter(|player| {
                    player.subscribed_debug_sample.load(Ordering::Relaxed)
                        && player.permission_lvl.load() >= pumpkin_util::PermissionLvl::Two
                })
                .filter_map(|player| player.client.java());
            World::broadcast_java_clients(&packet, recipients);
        }
    }

    /// Gets the rolling average tick time over the last 100 ticks, in nanoseconds.
    pub fn get_average_tick_time_nanos(&self) -> i64 {
        let tick_count = self.tick_count.load(Ordering::Relaxed);
        let sample_size = (tick_count as usize).min(100);
        if sample_size == 0 {
            return 0;
        }
        self.aggregated_tick_times_nanos.load(Ordering::Relaxed) / sample_size as i64
    }

    /// Returns the average Milliseconds Per Tick (MSPT).
    pub fn get_mspt(&self) -> f64 {
        let avg_nanos = self.get_average_tick_time_nanos();
        // Convert nanoseconds to decimal milliseconds
        avg_nanos as f64 / 1_000_000.0
    }

    /// Returns the Ticks Per Second (TPS).
    pub fn get_tps(&self) -> f64 {
        let mspt = self.get_mspt();
        if mspt <= 0.0 {
            return 0.0;
        }
        1000.0 / mspt
    }

    /// Returns a copy of the last 100 tick times.
    pub fn get_tick_times_nanos_copy(&self) -> [i64; 100] {
        *self
            .tick_times_nanos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub async fn register_service(self: &Arc<Self>, service_name: String) {
        let service_event =
            crate::plugin::api::events::server::service_register::ServiceRegisterEvent::new(
                service_name,
            );
        self.plugin_manager.fire(self, service_event).await;
    }

    pub async fn unregister_service(self: &Arc<Self>, service_name: String) {
        let service_event =
            crate::plugin::api::events::server::service_unregister::ServiceUnregisterEvent::new(
                service_name,
            );
        self.plugin_manager.fire(self, service_event).await;
    }

    pub async fn tab_complete(self: &Arc<Self>, buffer: String, completions: Vec<String>) {
        let tab_event = crate::plugin::api::events::server::tab_complete::TabCompleteEvent::new(
            buffer,
            completions,
        );
        self.plugin_manager.fire(self, tab_event).await;
    }

    pub async fn enable_plugin(self: &Arc<Self>, plugin_name: String) {
        let enable_event =
            crate::plugin::api::events::server::plugin_enable::PluginEnableEvent::new(plugin_name);
        self.plugin_manager.fire(self, enable_event).await;
    }

    pub async fn disable_plugin(self: &Arc<Self>, plugin_name: String) {
        let disable_event =
            crate::plugin::api::events::server::plugin_disable::PluginDisableEvent::new(
                plugin_name,
            );
        self.plugin_manager.fire(self, disable_event).await;
    }
}
