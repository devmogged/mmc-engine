pub mod advancement_loader;
pub mod context_provider_loader;
pub mod damage_type_loader;
mod dimension_type;
pub mod dynamic_registry_loader;
pub mod dynamic_registry_manager;
pub mod function_loader;
pub mod item_modifier_loader;
mod loot_modifier_loader;
pub mod loot_table_loader;
pub mod predicate_loader;
pub mod recipe_loader;
pub mod slot_source_loader;
pub mod structure_loader;
pub mod tag_loader;
#[cfg(feature = "gametest")]
pub mod test_loader;
pub mod trade_loader;
pub mod virtual_pack;

pub use virtual_pack::{DatapackArchive, DatapackLoadMemo};

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use pumpkin_world::world_info::{DEFAULT_ENABLED_DATA_PACK, LevelData, feature_flags};
use rayon::prelude::*;
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicU64, Ordering},
};
use tracing::{error, info, warn};

use pumpkin_data::damage::DamageType;
use pumpkin_data::registry::RegistryEntryData;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_nbt::{NbtCompound, nbt_compress::read_gzip_compound_tag};
use pumpkin_protocol::codec::recipe::DynamicRecipe;
use pumpkin_util::loot_table::DynamicLootTable;

use crate::command::context::command_source::CommandSource;
use crate::server::Server;
use crate::server::recipe::{RecipeManager, RecipeOwner};
use crate::world::loot::LootTableHandle;

use self::context_provider_loader::ContextProviderRegistry;
use self::damage_type_loader::{DamageTypeDefinition, DamageTypeEntry, DamageTypeRegistry};
#[cfg(feature = "gametest")]
use self::test_loader::{
    TestInstance, TestInstanceRegistry, load_test_instances_from_dir, to_registry_entry,
};
use self::trade_loader::{DynamicVillagerTradeSet, TradeRegistry};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownPackData {
    pub namespace: String,
    pub id: String,
    pub version: String,
}

#[derive(Clone)]
pub struct LoadedDatapack {
    pub id: String,
    pub name: String,
    pub description: String,
    pub pack_format: u32,
    pub root_path: PathBuf,
    pub archive: Option<Arc<dyn DatapackArchive>>,
    pub recipe_count: usize,
    pub function_count: usize,
    pub known_packs: Vec<KnownPackData>,
}

impl fmt::Debug for LoadedDatapack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoadedDatapack")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("description", &self.description)
            .field("pack_format", &self.pack_format)
            .field("root_path", &self.root_path)
            .field("has_archive", &self.archive.is_some())
            .field("recipe_count", &self.recipe_count)
            .field("function_count", &self.function_count)
            .field("known_packs", &self.known_packs)
            .finish()
    }
}

impl LoadedDatapack {
    /// Reads a pack-relative file (e.g. `data/mod/recipe/foo.json`) from either the virtual
    /// archive or `root_path` on disk.
    #[must_use]
    pub fn read_file(&self, rel_path: &str) -> Option<Vec<u8>> {
        if let Some(archive) = &self.archive {
            return archive.read(rel_path);
        }
        fs::read(self.root_path.join(rel_path)).ok()
    }

    /// Reads a UTF-8 pack-relative file from either the virtual archive or `root_path`.
    #[must_use]
    pub fn read_to_string(&self, rel_path: &str) -> Option<String> {
        self.read_file(rel_path)
            .and_then(|bytes| String::from_utf8(bytes).ok())
    }

    /// Lists all pack-relative paths starting with `prefix` (e.g. `data/mod/recipe/`).
    #[must_use]
    pub fn list_under(&self, prefix: &str) -> Vec<String> {
        fn collect(root: &Path, dir: &Path, out: &mut Vec<String>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if entry_is_dir(&entry) {
                    collect(root, &path, out);
                } else if let Ok(rel) = path.strip_prefix(root) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        if let Some(archive) = &self.archive {
            return archive
                .paths()
                .into_iter()
                .filter(|path| path.starts_with(prefix))
                .collect();
        }
        let mut out = Vec::new();
        let trimmed = prefix.trim_end_matches('/');
        let start = self.root_path.join(trimmed);
        if start.is_dir() {
            collect(&self.root_path, &start, &mut out);
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatapackInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub pack_format: u32,
    pub is_enabled: bool,
    pub recipe_count: usize,
    pub function_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DatapackEnablePosition {
    First,
    Last,
    Before(String),
    After(String),
}

type KnownPacksPacketCache = ((u64, u64), Vec<((bool, bool), Arc<[Bytes]>)>);

pub struct DatapackManager {
    loaded_packs: RwLock<Vec<LoadedDatapack>>,
    /// Bumped after every `load_all`, so content mods can tell their datapack view changed.
    generation: AtomicU64,
    known_packs_packets: Mutex<Option<KnownPacksPacketCache>>,
    functions: RwLock<HashMap<String, Arc<[String]>>>,
    function_tags: RwLock<HashMap<String, Vec<String>>>,
    has_tick_functions: std::sync::atomic::AtomicBool,
    #[cfg(feature = "gametest")]
    test_instances: RwLock<TestInstanceRegistry>,
    context_int_providers: RwLock<ContextProviderRegistry>,
    context_float_providers: RwLock<ContextProviderRegistry>,
    damage_types: RwLock<DamageTypeRegistry>,
    loot_tables: RwLock<loot_modifier_loader::LootRegistry>,
    dynamic_registries: RwLock<HashMap<String, HashMap<String, RegistryEntryData>>>,
    pub dynamic_registry_manager: Arc<dynamic_registry_manager::DynamicRegistryManager>,
    trade_registry: RwLock<TradeRegistry>,
    advancements: RwLock<HashMap<String, advancement_loader::DynamicAdvancementDefinition>>,
    predicates: RwLock<HashMap<String, serde_json::Value>>,
    item_modifiers: RwLock<HashMap<String, serde_json::Value>>,
    slot_sources: RwLock<HashMap<String, serde_json::Value>>,
    tags: RwLock<HashMap<String, HashMap<String, tag_loader::DynamicTagEntry>>>,
}

fn share_function_bodies(
    functions: HashMap<String, Vec<String>>,
) -> HashMap<String, Arc<[String]>> {
    functions
        .into_iter()
        .map(|(name, lines)| (name, lines.into()))
        .collect()
}

/// Maximum nested functions per command chain. Far below vanilla's `maxCommandChainLength`
/// (65536): each level costs stack frames and a Rust stack overflow aborts the process.
pub const MAX_FUNCTION_CHAIN_DEPTH: usize = 256;

/// Maximum dispatched commands per chain (vanilla `maxCommandChainLength` default).
/// Depth alone cannot bound a fanning chain, which grows exponentially without nesting deep.
pub const MAX_FUNCTION_CHAIN_COMMANDS: usize = 65536;

thread_local! {
    /// How many functions the current thread is currently executing, nested.
    static FUNCTION_CHAIN_DEPTH: Cell<usize> = const { Cell::new(0) };
    /// How many command lines the current chain has dispatched so far.
    static FUNCTION_CHAIN_COMMANDS: Cell<usize> = const { Cell::new(0) };
    /// Depth limit tripped somewhere in the chain; tells every level to stop.
    static FUNCTION_CHAIN_HIT_DEPTH_LIMIT: Cell<bool> = const { Cell::new(false) };
    /// Command budget tripped somewhere in the chain; tells every level to stop.
    static FUNCTION_CHAIN_HIT_COMMAND_LIMIT: Cell<bool> = const { Cell::new(false) };
}

/// Why a function could not be executed.
#[derive(Debug, PartialEq, Eq)]
pub enum FunctionRunError {
    /// The function or function tag does not exist, or could not be read.
    Unknown(String),
    /// The command chain already nested [`MAX_FUNCTION_CHAIN_DEPTH`] functions.
    ChainLimitExceeded,
    /// The command chain dispatched [`MAX_FUNCTION_CHAIN_COMMANDS`] commands.
    CommandChainLimitExceeded,
}

impl fmt::Display for FunctionRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(reason) => f.write_str(reason),
            Self::ChainLimitExceeded => write!(
                f,
                "Maximum number of nested function calls reached ({MAX_FUNCTION_CHAIN_DEPTH})"
            ),
            Self::CommandChainLimitExceeded => write!(
                f,
                "Maximum number of commands in a function chain reached ({MAX_FUNCTION_CHAIN_COMMANDS})"
            ),
        }
    }
}

/// Counts nested function entries on this thread; the guard releases its level on drop.
struct FunctionChainGuard;

impl FunctionChainGuard {
    fn enter() -> Result<Self, FunctionRunError> {
        FUNCTION_CHAIN_DEPTH.with(|depth| {
            if depth.get() >= MAX_FUNCTION_CHAIN_DEPTH {
                FUNCTION_CHAIN_HIT_DEPTH_LIMIT.with(|hit| hit.set(true));
                return Err(FunctionRunError::ChainLimitExceeded);
            }
            depth.set(depth.get() + 1);
            Ok(Self)
        })
    }

    /// Records one dispatched line against the chain budget; false means stop the chain.
    fn count_command() -> bool {
        FUNCTION_CHAIN_COMMANDS.with(|commands| {
            let count = commands.get() + 1;
            commands.set(count);
            if count > MAX_FUNCTION_CHAIN_COMMANDS {
                FUNCTION_CHAIN_HIT_COMMAND_LIMIT.with(|hit| hit.set(true));
                return false;
            }
            true
        })
    }
}

impl Drop for FunctionChainGuard {
    fn drop(&mut self) {
        // Only ever dropped after a successful `enter`, so the depth cannot underflow.
        let outermost = FUNCTION_CHAIN_DEPTH.with(|depth| {
            let outer = depth.get() - 1;
            depth.set(outer);
            outer
        });
        if outermost == 0 {
            // Outermost chain ended; reset the budget and fail flags for the next chain.
            FUNCTION_CHAIN_COMMANDS.with(|commands| commands.set(0));
            FUNCTION_CHAIN_HIT_DEPTH_LIMIT.with(|hit| hit.set(false));
            FUNCTION_CHAIN_HIT_COMMAND_LIMIT.with(|hit| hit.set(false));
        }
    }
}

/// True while inside a nested function call; nested calls must not report their own result.
#[must_use]
pub fn is_nested_function_call() -> bool {
    FUNCTION_CHAIN_DEPTH.with(Cell::get) > 0
}

fn effect_tag_contains(
    tags: &HashMap<String, tag_loader::DynamicTagEntry>,
    tag: &str,
    effect: &pumpkin_data::effect::StatusEffect,
    depth: u8,
) -> bool {
    if depth > 32 {
        return false;
    }
    let name = (!tag.contains(':')).then(|| format!("minecraft:{tag}"));
    let Some(tag) = tags.get(name.as_deref().unwrap_or(tag)) else {
        return false;
    };
    tag.operations().fold(false, |present, (value, remove)| {
        let matches = value.strip_prefix('#').map_or_else(
            || crate::entity::effect::resolve_status_effect(value) == Some(effect),
            |nested| effect_tag_contains(tags, nested, effect, depth + 1),
        );
        if matches { !remove } else { present }
    })
}

impl Default for DatapackManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DatapackManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            loaded_packs: RwLock::new(Vec::new()),
            generation: AtomicU64::new(0),
            known_packs_packets: Mutex::new(None),
            functions: RwLock::new(HashMap::new()),
            function_tags: RwLock::new(HashMap::new()),
            has_tick_functions: std::sync::atomic::AtomicBool::new(false),
            #[cfg(feature = "gametest")]
            test_instances: RwLock::new(HashMap::new()),
            context_int_providers: RwLock::new(HashMap::new()),
            context_float_providers: RwLock::new(HashMap::new()),
            damage_types: RwLock::new(HashMap::new()),
            loot_tables: RwLock::new(loot_modifier_loader::LootRegistry::default()),
            dynamic_registries: RwLock::new(HashMap::new()),
            dynamic_registry_manager: Arc::new(
                dynamic_registry_manager::DynamicRegistryManager::new(
                    pumpkin_data::packet::CURRENT_MC_VERSION,
                ),
            ),
            trade_registry: RwLock::new(TradeRegistry::new()),
            advancements: RwLock::new(HashMap::new()),
            predicates: RwLock::new(HashMap::new()),
            item_modifiers: RwLock::new(HashMap::new()),
            slot_sources: RwLock::new(HashMap::new()),
            tags: RwLock::new(HashMap::new()),
        }
    }

    pub fn load_all(
        &self,
        world_path: &Path,
        enabled_packs: &[String],
        recipe_manager: &RecipeManager,
    ) {
        self.load_all_with_dimensions(world_path, enabled_packs, recipe_manager, None);
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn load_all_with_dimensions(
        &self,
        world_path: &Path,
        enabled_packs: &[String],
        recipe_manager: &RecipeManager,
        dimension_definitions: Option<&mut HashMap<String, serde_json::Value>>,
    ) {
        let datapacks_dir = world_path.join("datapacks");
        structure_loader::clear_dynamic_worldgen_data();
        let mut loaded_packs_vec = Vec::new();
        let mut all_recipes: Vec<TrackedRecipe> = Vec::new();
        let mut all_functions: HashMap<String, Vec<String>> = HashMap::new();
        let function_count = function_loader::load_test_functions(&mut all_functions);
        if function_count > 0 {
            info!("Loaded {function_count} function(s)");
        }
        let mut all_function_tags: HashMap<String, Vec<String>> = HashMap::new();
        #[cfg(feature = "gametest")]
        let mut all_test_instances: TestInstanceRegistry = HashMap::new();
        let mut all_context_int_providers: ContextProviderRegistry = HashMap::new();
        let mut all_context_float_providers: ContextProviderRegistry = HashMap::new();
        let mut all_damage_type_defs: HashMap<String, DamageTypeDefinition> = HashMap::new();
        let mut all_loot_tables: HashMap<String, loot_modifier_loader::LootTableEntry> =
            HashMap::new();

        // Embedded test instances are compile-time constants and always load,
        // so on-disk packs can override them by id.
        #[cfg(feature = "gametest")]
        {
            let embedded_count = test_loader::load_embedded_test_instances(&mut all_test_instances);
            if embedded_count > 0 {
                info!("Loaded {embedded_count} embedded test instance(s)");
            }
        }
        let (embedded_ints, embedded_floats) =
            context_provider_loader::load_embedded_context_providers(
                &mut all_context_int_providers,
                &mut all_context_float_providers,
            );
        if embedded_ints > 0 || embedded_floats > 0 {
            info!(
                "Loaded {embedded_ints} int and {embedded_floats} float embedded context provider(s)"
            );
        }
        let mut all_dynamic_registries: HashMap<String, HashMap<String, RegistryEntryData>> =
            HashMap::new();
        #[cfg(feature = "gametest")]
        {
            let environment_count = test_loader::load_test_environments(
                all_dynamic_registries
                    .entry("minecraft:test_environment".to_string())
                    .or_default(),
            );
            if environment_count > 0 {
                info!("Loaded {environment_count} environment(s)");
            }
        }
        let mut all_trade_registry = TradeRegistry::new();
        let mut all_advancements: HashMap<
            String,
            advancement_loader::DynamicAdvancementDefinition,
        > = HashMap::new();
        let mut all_predicates: HashMap<String, serde_json::Value> = HashMap::new();
        let mut all_item_modifiers: HashMap<String, serde_json::Value> = HashMap::new();
        let mut all_slot_sources: HashMap<String, serde_json::Value> = HashMap::new();
        let mut all_tags: HashMap<String, HashMap<String, tag_loader::DynamicTagEntry>> =
            HashMap::new();
        if let Some(items) = BUILTIN_ITEM_TAGS.get() {
            all_tags.insert("item".to_owned(), items.clone());
        }

        let mut acc = PackContentAccumulators {
            filters: Vec::new(),
            recipes: &mut all_recipes,
            functions: &mut all_functions,
            function_tags: &mut all_function_tags,
            #[cfg(feature = "gametest")]
            test_instances: &mut all_test_instances,
            damage_types: &mut all_damage_type_defs,
            context_int_providers: &mut all_context_int_providers,
            context_float_providers: &mut all_context_float_providers,
            loot_tables: &mut all_loot_tables,
            dynamic_registries: &mut all_dynamic_registries,
            dimension_definitions,
            trade_registry: &mut all_trade_registry,
            advancements: &mut all_advancements,
            predicates: &mut all_predicates,
            item_modifiers: &mut all_item_modifiers,
            slot_sources: &mut all_slot_sources,
            tags: &mut all_tags,
        };

        load_builtin_datapacks(&mut acc, &mut loaded_packs_vec);
        load_enabled_packs(
            &datapacks_dir,
            enabled_packs,
            &mut acc,
            &mut loaded_packs_vec,
        );
        let blocked_vanilla_recipes = blocked_generated_recipes(&acc.filters);
        let additions = loot_modifier_loader::load(&loaded_packs_vec);

        let damage_type_registry = build_damage_type_registry(all_damage_type_defs);

        let (recipes, owners) = resolve_recipe_overrides(all_recipes);
        recipe_manager.set_datapack_recipes_with_owners(recipes, blocked_vanilla_recipes, owners);
        pumpkin_protocol::codec::recipe::clear_recipe_str_interner();
        let all_functions = share_function_bodies(all_functions);
        *self
            .functions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_functions;
        let has_tick = all_function_tags
            .get("minecraft:tick")
            .is_some_and(|entries| !entries.is_empty());
        *self
            .function_tags
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_function_tags;
        self.has_tick_functions
            .store(has_tick, std::sync::atomic::Ordering::Release);
        #[cfg(feature = "gametest")]
        let _ = std::mem::replace(
            &mut *self
                .test_instances
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            all_test_instances,
        );
        *self
            .context_int_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_context_int_providers;
        *self
            .context_float_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_context_float_providers;
        // Vanilla only reloads loot, predicates, modifiers, advancements and recipes. Biomes,
        // damage types and the other synced registries keep their startup contents, so the raw
        // IDs clients, chunks and plugins hold stay valid.
        for (id, entry) in &damage_type_registry {
            all_dynamic_registries
                .entry("minecraft:damage_type".to_string())
                .or_default()
                .insert(id.clone(), entry.to_registry_entry());
        }
        let mut install_enchantments = false;
        if let Err(err) = self.dynamic_registry_manager.apply_custom_registries(
            all_dynamic_registries,
            |mut registries, preserved| {
                register_command_damage_types(&damage_type_registry);
                *self
                    .damage_types
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = damage_type_registry;
                let mut current = self
                    .dynamic_registries
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for &id in preserved {
                    for key in [id, id.trim_start_matches("minecraft:")] {
                        registries.remove(key);
                        if let Some(entries) = current.remove(key) {
                            registries.insert(key.to_owned(), entries);
                        }
                    }
                }
                install_enchantments = self.generation() == 0
                    && registries
                        .get("minecraft:enchantment")
                        .is_some_and(|entries| !entries.is_empty());
                *current = registries;
            },
        ) {
            tracing::error!("Failed to load dynamic registries (biome limit is 256): {err:?}");
        }
        if install_enchantments {
            pumpkin_data::enchantment_registry::install(
                &self.get_dynamic_registry_entries("minecraft:enchantment"),
            );
        }
        let damage_types = self
            .damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tag_loader::publish_overlay(&all_tags, |name| {
            damage_type_loader::registry_id(&damage_types, name)
        });
        drop(damage_types);
        *self
            .loot_tables
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            loot_modifier_loader::LootRegistry {
                tables: all_loot_tables,
                additions,
            };

        *self
            .trade_registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_trade_registry;
        let registered = advancement_loader::register_datapack_advancements(&all_advancements);
        if registered > 0 {
            tracing::info!("Added {registered} datapack advancements to the advancement tree");
        }
        for def in all_advancements.values_mut() {
            def.tree_json = None;
            def.criteria.shrink_to_fit();
        }
        all_advancements.shrink_to_fit();
        all_predicates.shrink_to_fit();
        all_item_modifiers.shrink_to_fit();
        all_slot_sources.shrink_to_fit();
        all_tags.shrink_to_fit();
        *self
            .advancements
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_advancements;
        *self
            .predicates
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_predicates;
        *self
            .item_modifiers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_item_modifiers;
        *self
            .slot_sources
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_slot_sources;
        *self
            .tags
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_tags;
        pumpkin_data::banner_pattern_registry::replace(
            self.get_dynamic_registry_entries("minecraft:banner_pattern")
                .into_iter()
                .map(|entry| entry.entry_id)
                .collect(),
            self.network_banner_pattern_tags(),
        );
        // Publish the pack order and its generation together. Resource readers
        // must not observe a new order labelled with the previous generation.
        let mut loaded = self
            .loaded_packs
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *loaded = loaded_packs_vec;
        self.generation.fetch_add(1, Ordering::Release);
    }

    #[must_use]
    pub fn get_predicate(&self, id: &str) -> Option<serde_json::Value> {
        let guard = self
            .predicates
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let full_id = if id.contains(':') {
            id.to_string()
        } else {
            format!("minecraft:{id}")
        };
        guard
            .get(&full_id)
            .or_else(|| guard.get(id))
            .cloned()
            .or_else(|| {
                pumpkin_data::loot_table::get_loot_predicate(&full_id)
                    .or_else(|| pumpkin_data::loot_table::get_loot_predicate(id))
                    .cloned()
            })
    }

    #[must_use]
    pub fn get_predicate_ids(&self) -> Vec<String> {
        let guard = self
            .predicates
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = guard.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    #[must_use]
    pub fn get_item_modifier(&self, id: &str) -> Option<serde_json::Value> {
        let guard = self
            .item_modifiers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let full_id = if id.contains(':') {
            id.to_string()
        } else {
            format!("minecraft:{id}")
        };
        guard.get(&full_id).or_else(|| guard.get(id)).cloned()
    }

    #[must_use]
    pub fn get_item_modifier_ids(&self) -> Vec<String> {
        let guard = self
            .item_modifiers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = guard.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    #[must_use]
    pub fn get_slot_source(&self, id: &str) -> Option<serde_json::Value> {
        let guard = self
            .slot_sources
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let full_id = if id.contains(':') {
            id.to_string()
        } else {
            format!("minecraft:{id}")
        };
        guard.get(&full_id).or_else(|| guard.get(id)).cloned()
    }

    #[must_use]
    pub fn get_slot_source_ids(&self) -> Vec<String> {
        let guard = self
            .slot_sources
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = guard.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    /// The merged datapack tag, with whether a pack replaced it.
    #[must_use]
    pub fn get_tag(&self, category: &str, tag_id: &str) -> Option<tag_loader::DynamicTagEntry> {
        let guard = self
            .tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cat_map = guard.get(category)?;
        let full_id = if tag_id.contains(':') {
            tag_id.to_string()
        } else {
            format!("minecraft:{tag_id}")
        };
        cat_map
            .get(&full_id)
            .or_else(|| cat_map.get(tag_id))
            .cloned()
    }

    #[must_use]
    pub fn get_tag_values(&self, category: &str, tag_id: &str) -> Option<Vec<String>> {
        self.get_tag(category, tag_id).map(|entry| entry.values)
    }

    /// Test a mob-effect tag from the loaded datapacks, including nested entries and removals.
    pub fn status_effect_tag_contains(
        &self,
        tag: &str,
        effect: &pumpkin_data::effect::StatusEffect,
    ) -> bool {
        let tags = self
            .tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tags) = tags.get("mob_effect") else {
            return false;
        };
        effect_tag_contains(tags, tag, effect, 0)
    }

    /// Stock 26.3 only knows the built-in effect registry. Keep empty tag names;
    /// never send internal IDs for a server-only registered effect.
    pub(crate) fn network_mob_effect_tags(&self) -> std::collections::BTreeMap<String, Vec<u16>> {
        use pumpkin_data::effect::StatusEffect;
        let tags = self
            .tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tags) = tags.get("mob_effect") else {
            return std::collections::BTreeMap::new();
        };
        let holders: std::collections::BTreeMap<_, _> = tags
            .values()
            .flat_map(|tag| &tag.values)
            .filter_map(|name| {
                StatusEffect::from_name(name.strip_prefix("minecraft:").unwrap_or(name))
            })
            .map(|effect| (u16::from(effect.id), effect))
            .collect();
        tags.keys()
            .map(|name| {
                let ids = holders
                    .iter()
                    .filter_map(|(&id, &effect)| {
                        effect_tag_contains(tags, name, effect, 0).then_some(id)
                    })
                    .collect();
                (name.clone(), ids)
            })
            .collect()
    }

    #[must_use]
    pub fn get_tags_for_category(&self, category: &str) -> HashMap<String, Vec<String>> {
        let guard = self
            .tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(category).map_or_else(HashMap::new, |cat_map| {
            cat_map
                .iter()
                .map(|(k, v)| (k.clone(), v.values.clone()))
                .collect()
        })
    }

    pub(crate) fn worldgen_biome_tags(
        &self,
        registry: &[RegistryEntryData],
    ) -> std::collections::BTreeMap<String, Vec<u16>> {
        use pumpkin_data::tag::RegistryKey;

        let ids: std::collections::HashMap<_, _> = registry
            .iter()
            .enumerate()
            .filter_map(|(id, entry)| Some((entry.entry_id.as_str(), u16::try_from(id).ok()?)))
            .collect();
        self.worldgen_tags("worldgen/biome", RegistryKey::WorldgenBiome, |name| {
            ids.get(name)
                .or_else(|| ids.get(format!("minecraft:{name}").as_str()))
                .copied()
        })
    }

    /// Item tags as seen by a vanilla client, whose registry contains only carrier items.
    pub(crate) fn network_item_tags(&self) -> std::collections::BTreeMap<String, Vec<u16>> {
        use pumpkin_data::{item::Item, tag::RegistryKey};

        let mut tags = self.worldgen_tags("item", RegistryKey::Item, |name| {
            Item::from_registry_key(name).map(|item| item.id)
        });
        for ids in tags.values_mut() {
            ids.retain_mut(|id| {
                let Some(item) = Item::from_id(*id) else {
                    return false;
                };
                *id = item.vanilla_view().id;
                true
            });
            ids.sort_unstable();
            ids.dedup();
        }
        tags
    }

    pub(crate) fn network_enchantment_tags(&self) -> std::collections::BTreeMap<String, Vec<u16>> {
        self.worldgen_tags(
            "enchantment",
            pumpkin_data::tag::RegistryKey::Enchantment,
            |name| {
                u16::try_from(self.get_dynamic_registry_raw_id("minecraft:enchantment", name)?).ok()
            },
        )
    }

    /// Banner pattern tags are ordered: loom button indices refer to this exact sequence.
    pub(crate) fn network_banner_pattern_tags(
        &self,
    ) -> std::collections::BTreeMap<String, Vec<u16>> {
        use pumpkin_data::tag::RegistryKey;

        let tags = self
            .tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let empty = HashMap::new();
        let category_tags = tags.get("banner_pattern").unwrap_or(&empty);
        let key = RegistryKey::BannerPattern;
        let lookup = |name: &str| {
            u16::try_from(self.get_dynamic_registry_raw_id("minecraft:banner_pattern", name)?).ok()
        };
        tag_loader::tag_names(category_tags, key)
            .map(|name| {
                let mut ids = Vec::new();
                tag_loader::resolve_tag(category_tags, key, lookup, name, 0, &mut ids);
                let mut seen = std::collections::HashSet::new();
                ids.retain(|id| seen.insert(*id));
                (name.to_owned(), ids)
            })
            .collect()
    }

    pub(crate) fn worldgen_block_tags(&self) -> std::collections::BTreeMap<String, Vec<u16>> {
        self.worldgen_tags("block", pumpkin_data::tag::RegistryKey::Block, |name| {
            pumpkin_data::Block::from_registry_key(name).map(|block| block.id.as_u16())
        })
    }

    /// Client-visible block tags keep their names even when all members are native blocks.
    pub(crate) fn network_block_tags(&self) -> std::collections::BTreeMap<String, Vec<u16>> {
        use pumpkin_data::{BlockId, content::client_climbable_carriers, tag};

        let mut tags = self.worldgen_block_tags();
        for ids in tags.values_mut() {
            ids.retain(|&id| id < BlockId::COUNT);
        }
        let carriers = client_climbable_carriers();
        if !carriers.is_empty() {
            if tags.is_empty() {
                tags = tag::get_latest_map(tag::RegistryKey::Block)
                    .entries()
                    .map(|(&name, value)| (name.to_owned(), value.1.to_vec()))
                    .collect();
            }
            let ids = tags
                .entry(tag::Block::MINECRAFT_CLIMBABLE.2.to_owned())
                .or_default();
            ids.extend_from_slice(carriers);
            ids.sort_unstable();
            ids.dedup();
        }
        tags
    }

    pub(crate) fn network_damage_type_tags(&self) -> std::collections::BTreeMap<String, Vec<u16>> {
        let registry = self
            .damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.worldgen_tags(
            "damage_type",
            pumpkin_data::tag::RegistryKey::DamageType,
            |name| damage_type_loader::registry_id(&registry, name),
        )
    }

    fn worldgen_tags(
        &self,
        category: &str,
        registry: pumpkin_data::tag::RegistryKey,
        id: impl Fn(&str) -> Option<u16> + Copy,
    ) -> std::collections::BTreeMap<String, Vec<u16>> {
        let tags = self
            .tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(category_tags) = tags.get(category) else {
            return std::collections::BTreeMap::new();
        };
        tag_loader::tag_names(category_tags, registry)
            .map(|name| {
                let mut ids = Vec::new();
                tag_loader::resolve_tag(category_tags, registry, id, name, 0, &mut ids);
                ids.sort_unstable();
                ids.dedup();
                (name.to_owned(), ids)
            })
            .collect()
    }

    pub fn get_advancement(
        &self,
        id: &str,
    ) -> Option<advancement_loader::DynamicAdvancementDefinition> {
        self.advancements
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    pub fn get_advancement_ids(&self) -> Vec<String> {
        self.advancements
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Changes after every datapack load, including `/reload`.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn get_loaded_packs(&self) -> Vec<LoadedDatapack> {
        self.loaded_packs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Return the ordered pack list only for the requested completed generation.
    pub fn get_loaded_packs_at(&self, generation: u64) -> Option<Vec<LoadedDatapack>> {
        let loaded = self
            .loaded_packs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (generation != 0 && self.generation() == generation).then(|| loaded.clone())
    }

    pub fn get_functions(&self) -> HashMap<String, Vec<String>> {
        self.functions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(name, lines)| (name.clone(), lines.to_vec()))
            .collect()
    }

    #[cfg(feature = "gametest")]
    pub fn get_test_instance(&self, name: &str) -> Option<TestInstance> {
        self.test_instances
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    #[cfg(feature = "gametest")]
    pub fn get_test_instance_names(&self) -> Vec<String> {
        let test_instances = self
            .test_instances
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = test_instances.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    #[must_use]
    pub fn get_context_int_provider(&self, id: &str) -> Option<NbtTag> {
        self.context_int_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    #[must_use]
    pub fn get_context_float_provider(&self, id: &str) -> Option<NbtTag> {
        self.context_float_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    #[must_use]
    pub fn get_context_int_provider_names(&self) -> Vec<String> {
        let providers = self
            .context_int_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = providers.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    #[must_use]
    pub fn get_context_float_provider_names(&self) -> Vec<String> {
        let providers = self
            .context_float_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = providers.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    pub fn insert_context_int_provider(&self, id: String, tag: NbtTag) {
        self.context_int_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, tag);
    }

    pub fn insert_context_float_provider(&self, id: String, tag: NbtTag) {
        self.context_float_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, tag);
    }

    #[must_use]
    pub fn get_loot_table(&self, key: &str) -> Option<LootTableHandle> {
        self.loot_tables
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
    }

    #[must_use]
    pub fn get_loot_table_names(&self) -> Vec<String> {
        let guard = self
            .loot_tables
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = guard.tables.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    pub fn insert_loot_table(&self, key: String, table: Arc<DynamicLootTable>) {
        self.loot_tables
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tables
            .insert(key, loot_modifier_loader::LootTableEntry::parsed(table));
    }

    pub fn remove_loot_table(&self, key: &str) {
        self.loot_tables
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .tables
            .remove(key);
    }

    #[must_use]
    pub fn get_damage_type(&self, id: &str) -> Option<DamageType> {
        let guard = self
            .damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let full_id = if id.contains(':') {
            id.to_string()
        } else {
            format!("minecraft:{id}")
        };
        guard
            .get(&full_id)
            .or_else(|| guard.get(id))
            .map(|e| e.damage_type)
    }

    #[must_use]
    pub fn get_damage_type_names(&self) -> Vec<String> {
        let guard = self
            .damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = guard.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    #[must_use]
    pub fn get_damage_type_registry_map(&self) -> HashMap<String, DamageTypeEntry> {
        self.damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn get_all_damage_type_registry_entries(&self) -> Vec<RegistryEntryData> {
        let guard = self
            .damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut entries: Vec<RegistryEntryData> = guard
            .values()
            .map(DamageTypeEntry::to_registry_entry)
            .collect();
        entries.sort_by(|a, b| a.entry_id.cmp(&b.entry_id));
        entries
    }

    #[must_use]
    pub fn merge_damage_type_entries(
        &self,
        vanilla_entries: &[RegistryEntryData],
    ) -> Vec<RegistryEntryData> {
        let guard = self
            .damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        merge_damage_type_entries(vanilla_entries, &guard)
    }

    #[must_use]
    pub fn merge_registry_entries(
        &self,
        registry_id: &str,
        vanilla_entries: &[RegistryEntryData],
    ) -> Vec<RegistryEntryData> {
        let guard = self
            .dynamic_registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let custom = guard
            .get(registry_id)
            .or_else(|| guard.get(&format!("minecraft:{registry_id}")))
            .or_else(|| {
                registry_id
                    .strip_prefix("minecraft:")
                    .and_then(|r| guard.get(r))
            });
        custom.map_or_else(
            || vanilla_entries.iter().map(clone_registry_entry).collect(),
            |custom| {
                dynamic_registry_loader::merge_dynamic_registry_entries(vanilla_entries, custom)
            },
        )
    }

    #[must_use]
    pub fn get_custom_registry_entry(
        &self,
        registry_id: &str,
        entry_id: &str,
    ) -> Option<RegistryEntryData> {
        let guard = self
            .dynamic_registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let custom_map = guard
            .get(registry_id)
            .or_else(|| guard.get(&format!("minecraft:{registry_id}")))
            .or_else(|| {
                registry_id
                    .strip_prefix("minecraft:")
                    .and_then(|r| guard.get(r))
            })?;
        custom_map.get(entry_id).map(clone_registry_entry)
    }

    #[must_use]
    pub fn get_custom_registry_entries(&self, registry_id: &str) -> Vec<RegistryEntryData> {
        let guard = self
            .dynamic_registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let custom_map = guard
            .get(registry_id)
            .or_else(|| guard.get(&format!("minecraft:{registry_id}")))
            .or_else(|| {
                registry_id
                    .strip_prefix("minecraft:")
                    .and_then(|r| guard.get(r))
            });
        custom_map.map_or_else(Vec::new, |entries| {
            let mut list: Vec<_> = entries.values().map(clone_registry_entry).collect();
            list.sort_by(|a, b| a.entry_id.cmp(&b.entry_id));
            list
        })
    }

    #[must_use]
    pub fn get_dynamic_registry_ids(&self) -> Vec<String> {
        let guard = self
            .dynamic_registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ids: Vec<_> = guard.keys().cloned().collect();
        ids.sort();
        ids
    }

    #[must_use]
    pub fn get_dynamic_registry_raw_id(&self, registry_id: &str, entry_id: &str) -> Option<u32> {
        self.dynamic_registry_manager
            .get_raw_id(registry_id, entry_id)
    }

    #[must_use]
    pub fn get_dynamic_registry_entry_id(&self, registry_id: &str, raw_id: u32) -> Option<String> {
        self.dynamic_registry_manager
            .get_entry_id(registry_id, raw_id)
    }

    #[must_use]
    pub fn get_dynamic_registry_entry_data(
        &self,
        registry_id: &str,
        entry_id: &str,
    ) -> Option<Box<[u8]>> {
        self.dynamic_registry_manager
            .get_entry_data(registry_id, entry_id)
    }

    #[must_use]
    pub fn get_dynamic_registry_entries(&self, registry_id: &str) -> Vec<RegistryEntryData> {
        self.dynamic_registry_manager
            .get_registry_entries(registry_id)
    }

    pub fn register_dynamic_registry_entry(
        &self,
        registry_id: &str,
        entry_id: String,
        data: Box<[u8]>,
        max_raw_id: u32,
    ) -> Result<u32, dynamic_registry_manager::RegisterEntryError> {
        self.dynamic_registry_manager
            .register_entry(registry_id, entry_id, data, max_raw_id)
    }

    #[must_use]
    pub fn has_dynamic_registry_entry(&self, registry_id: &str, entry_id: &str) -> bool {
        self.dynamic_registry_manager
            .contains_entry(registry_id, entry_id)
    }

    /// Keeps the synced biome and dimension type IDs used by running worlds across a resource reload.
    pub(crate) fn freeze_worldgen_registries(&self) {
        self.dynamic_registry_manager.freeze_worldgen_registries();
    }

    #[must_use]
    pub fn get_all_synced_registries(&self) -> Vec<pumpkin_data::registry::Registry> {
        self.get_all_synced_registries_for_known_packs(false)
    }

    #[must_use]
    pub fn get_all_synced_registries_for_known_packs(
        &self,
        client_knows_vanilla_core: bool,
    ) -> Vec<pumpkin_data::registry::Registry> {
        #[cfg_attr(not(feature = "gametest"), allow(unused_mut))]
        let mut registries = self
            .dynamic_registry_manager
            .get_synced_registries_for_client(client_knows_vanilla_core);
        #[cfg(feature = "gametest")]
        if let Some(test_instances) = registries
            .iter_mut()
            .find(|registry| registry.registry_id == "minecraft:test_instance")
        {
            test_instances.registry_entries = self.get_test_instance_registry_entries();
        }
        registries
    }

    fn known_packs_stamp(&self) -> (u64, u64) {
        (
            self.generation.load(Ordering::Acquire),
            self.dynamic_registry_manager.revision(),
        )
    }

    /// Returns the pre-encoded `CRegistryData` and `CUpdateTags` packets for the Java
    /// configuration known-packs exchange, cached until datapacks or dynamic registries change.
    #[must_use]
    pub fn encoded_known_packs_packets(
        &self,
        client_knows_vanilla_core: bool,
        include_mob_effect_tags: bool,
    ) -> Arc<[Bytes]> {
        let key = (client_knows_vanilla_core, include_mob_effect_tags);
        let stamp = self.known_packs_stamp();
        {
            let cache = self
                .known_packs_packets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((cached_stamp, entries)) = cache.as_ref()
                && *cached_stamp == stamp
                && let Some((_, packets)) = entries.iter().find(|(k, _)| *k == key)
            {
                return Arc::clone(packets);
            }
        }

        let version = pumpkin_data::packet::CURRENT_MC_VERSION;
        let synced = self.get_all_synced_registries_for_known_packs(client_knows_vanilla_core);
        let mut encoded = Vec::with_capacity(synced.len() + 1);
        for reg in &synced {
            let packet = pumpkin_protocol::java::client::config::CRegistryData::new(
                &reg.registry_id,
                &reg.registry_entries,
            );
            match crate::net::java::JavaClient::serialize_packet_for_version(&packet, version) {
                Ok(bytes) => encoded.push(bytes),
                Err(err) => error!("Failed to write CRegistryData packet: {err:?}"),
            }
        }

        let mut tags = Vec::new();
        for &tag_key in pumpkin_data::tag::RegistryKey::NETWORK_KEYS {
            if pumpkin_data::tag::get_registry_key_tags(version, tag_key)
                .is_some_and(|map| !map.is_empty())
            {
                tags.push(tag_key);
            }
        }
        let block_tags = self.network_block_tags();
        let item_tags = self.network_item_tags();
        let enchantment_tags = self.network_enchantment_tags();
        let banner_pattern_tags = self.network_banner_pattern_tags();
        let mob_effect_tags = if include_mob_effect_tags {
            self.network_mob_effect_tags()
        } else {
            std::collections::BTreeMap::new()
        };
        let damage_type_tags = self.network_damage_type_tags();
        let update_tags = pumpkin_protocol::java::client::config::CUpdateTags::new(&tags)
            .with_block_tags(&block_tags)
            .with_item_tags(&item_tags)
            .with_enchantment_tags(&enchantment_tags)
            .with_banner_pattern_tags(&banner_pattern_tags)
            .with_mob_effect_tags(&mob_effect_tags)
            .with_damage_type_tags(&damage_type_tags);
        match crate::net::java::JavaClient::serialize_packet_for_version(&update_tags, version) {
            Ok(bytes) => encoded.push(bytes),
            Err(err) => error!("Failed to write CUpdateTags packet: {err:?}"),
        }

        let packets: Arc<[Bytes]> = Arc::from(encoded);
        let mut cache = self
            .known_packs_packets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.known_packs_stamp() == stamp {
            if cache
                .as_ref()
                .is_some_and(|(cached_stamp, _)| *cached_stamp != stamp)
            {
                *cache = None;
            }
            let (_, entries) = cache.get_or_insert((stamp, Vec::new()));
            if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| *k == key) {
                *existing = Arc::clone(&packets);
            } else {
                entries.push((key, Arc::clone(&packets)));
            }
        }
        packets
    }

    #[must_use]
    pub fn is_in_tag(&self, category: &str, tag_id: &str, entry_id: &str) -> bool {
        let guard = self
            .tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let category = category.strip_prefix("minecraft:").unwrap_or(category);
        if let Some(cat_tags) = guard.get(category) {
            let tag_id = tag_id.strip_prefix('#').unwrap_or(tag_id);
            let full_tag = if tag_id.contains(':') {
                tag_id.to_string()
            } else {
                format!("minecraft:{tag_id}")
            };
            if let Some(tag_entry) = cat_tags.get(&full_tag).or_else(|| cat_tags.get(tag_id)) {
                let full_entry = if entry_id.contains(':') {
                    entry_id.to_string()
                } else {
                    format!("minecraft:{entry_id}")
                };
                return tag_entry
                    .values
                    .iter()
                    .any(|v| v == &full_entry || v == entry_id);
            }
        }
        false
    }

    #[must_use]
    pub fn get_tag_entries(&self, category: &str, tag_id: &str) -> Option<Vec<String>> {
        let guard = self
            .tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let category = category.strip_prefix("minecraft:").unwrap_or(category);
        let cat_tags = guard.get(category)?;
        let tag_id = tag_id.strip_prefix('#').unwrap_or(tag_id);
        let full_tag = if tag_id.contains(':') {
            tag_id.to_string()
        } else {
            format!("minecraft:{tag_id}")
        };
        let tag_entry = cat_tags.get(&full_tag).or_else(|| cat_tags.get(tag_id))?;
        Some(tag_entry.values.clone())
    }

    #[must_use]
    pub fn get_villager_trade_set(
        &self,
        profession: &str,
        level: i32,
    ) -> Option<DynamicVillagerTradeSet> {
        let registry = self
            .trade_registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.get_villager_trade_set(profession, level)
    }

    #[must_use]
    pub fn get_wandering_trader_trade_set(&self, tier: &str) -> Option<DynamicVillagerTradeSet> {
        let registry = self
            .trade_registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.get_wandering_trader_trade_set(tier)
    }

    #[must_use]
    pub fn get_trade_set(&self, key: &str) -> Option<DynamicVillagerTradeSet> {
        let registry = self
            .trade_registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.resolve_trade_set(key)
    }

    /// Returns datapack test instances in the protocol's synced-registry entry format.
    /// The vanilla Test Instance Block renderer resolves required/padding/base rotation
    /// through this registry using the controller's `data.test` resource key.
    #[cfg(feature = "gametest")]
    pub fn get_test_instance_registry_entries(&self) -> Vec<RegistryEntryData> {
        let test_instances = self
            .test_instances
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut entries: Vec<_> = test_instances
            .iter()
            .map(|(id, instance)| to_registry_entry(id.clone(), instance))
            .collect();
        entries.sort_unstable_by(|left, right| left.entry_id.cmp(&right.entry_id));
        entries
    }

    /// Returns the list of known packs for client configuration / pack synchronization,
    /// matching vanilla's `server.getResourceManager().listPacks().flatMap(p -> p.location().knownPackInfo().stream())`.
    pub fn get_known_packs<'a>(
        &self,
        server: &Server,
        server_version: &'a str,
        loaded_packs: &'a [LoadedDatapack],
    ) -> Vec<pumpkin_protocol::KnownPack<'a>> {
        use pumpkin_protocol::KnownPack;

        let mut known_packs = Vec::new();

        // 1. Primary vanilla core pack
        known_packs.push(KnownPack {
            namespace: "minecraft",
            id: "core",
            version: server_version,
        });

        // 2. Built-in feature packs that are enabled, vanilla `KnownPack.vanilla(id)`
        let enabled_packs = Self::get_enabled_packs(server);
        for pack_name in &enabled_packs {
            let Some(feature_pack) = loaded_packs
                .iter()
                .find(|pack| pack.id == *pack_name && !pack.id.starts_with("file/"))
            else {
                continue;
            };
            let pack = KnownPack {
                namespace: "minecraft",
                id: &feature_pack.id,
                version: server_version,
            };
            if !known_packs
                .iter()
                .any(|p| p.namespace == pack.namespace && p.id == pack.id)
            {
                known_packs.push(pack);
            }
        }

        // 3. Loaded packs with known_pack info from pack.mcmeta
        for pack in loaded_packs {
            for kp in &pack.known_packs {
                let p = KnownPack {
                    namespace: &kp.namespace,
                    id: &kp.id,
                    version: &kp.version,
                };
                if !known_packs.iter().any(|existing| {
                    existing.namespace == p.namespace
                        && existing.id == p.id
                        && existing.version == p.version
                }) {
                    known_packs.push(p);
                }
            }
        }

        known_packs
    }

    /// Vanilla `WorldDataConfiguration.enabledFeatures`: fixed when the world loads.
    #[must_use]
    pub fn get_enabled_features(server: &Server) -> Vec<&'static str> {
        server
            .level_info
            .load()
            .enabled_features
            .iter()
            .filter_map(|feature| feature_flags::ALL.iter().find(|flag| **flag == feature))
            .copied()
            .collect()
    }

    #[must_use]
    pub fn is_feature_enabled(server: &Server, feature: &str) -> bool {
        server.level_info.load().is_feature_enabled(feature)
    }

    /// The flags `pack` requests that this world doesn't have; vanilla won't enable it then.
    /// `None` when vanilla can't read the pack at all.
    #[must_use]
    pub fn missing_features(server: &Server, pack: &str) -> Option<Vec<&'static str>> {
        if Self::is_embedded_pack(pack) {
            return Some(Vec::new());
        }
        let available = available_packs(&server.basic_config.get_world_path(), false);
        let pack = available.iter().find(|available| available.id == pack)?;
        Some(missing_flags(
            &pack.requested_features,
            &server.level_info.load().enabled_features,
        ))
    }

    /// Vanilla `DataPackCommand.getPack`: a feature pack that requests flags can't be disabled.
    #[must_use]
    pub fn is_feature_pack(pack: &str) -> bool {
        feature_packs().iter().any(|feature_pack| {
            feature_pack.id == pack && !feature_pack.requested_features.is_empty()
        })
    }

    /// Vanilla `MinecraftServer.configurePackRepository`: the packs and features `level` runs
    /// with. A new world allows every feature, an existing one only the features it was saved
    /// with, which it also keeps.
    pub fn configure_world_packs(world_path: &Path, level: &mut LevelData, new_world: bool) {
        let available = available_packs(world_path, true);
        let legacy = !new_world && level.enabled_features_missing;
        if legacy {
            enable_legacy_pack_features(level, &available);
        }
        let saved: Vec<&'static str> = level
            .enabled_features
            .iter()
            .filter_map(|feature| {
                let flag = feature_flags::ALL.iter().find(|flag| **flag == feature);
                if flag.is_none() {
                    warn!("Unknown feature flag: {feature}");
                }
                flag.copied()
            })
            .collect();
        let allowed: Vec<&'static str> = if new_world {
            feature_flags::ALL.to_vec()
        } else {
            saved.clone()
        };
        let forced = if new_world { Vec::new() } else { saved };

        let features_of = |id: &str| {
            available
                .iter()
                .find(|pack| pack.id == id)
                .map(|pack| pack.requested_features.as_slice())
        };
        let mut selected: Vec<String> = Vec::new();
        for id in &level.data_packs.enabled {
            if selected.contains(id) {
                continue;
            }
            if features_of(id).is_some() {
                selected.push(id.clone());
            } else if let Some(pack) = legacy_feature_pack(id, &available).filter(|_| legacy) {
                // Takes the alias's place, so the pack keeps its load order.
                if !selected.contains(&pack.id) {
                    info!("Using feature pack {} for data pack {id}", pack.id);
                    selected.push(pack.id.clone());
                }
            } else if is_world_archive_pack(world_path, id) {
                warn!("Can't load data pack {id}, Pumpkin only loads folder packs");
                selected.push(id.clone());
            } else if !Self::is_embedded_pack(id) {
                warn!("Missing data pack {id}");
            }
        }
        for pack in &available {
            let id = &pack.id;
            if level.data_packs.disabled.contains(id) {
                continue;
            }
            let is_selected = selected.contains(id);
            let missing = missing_flags(&pack.requested_features, &allowed);
            if !is_selected && pack.source.should_add_automatically() {
                if missing.is_empty() {
                    info!("Found new data pack {id}, loading it automatically");
                    selected.push(id.clone());
                } else {
                    info!(
                        "Found new data pack {id}, but can't load it due to missing features {}",
                        missing.join(", ")
                    );
                }
            }
            if is_selected && !missing.is_empty() {
                warn!(
                    "Pack {id} requires features {} that are not enabled for this world, disabling pack.",
                    missing.join(", ")
                );
                selected.retain(|pack| pack != id);
            }
        }
        if selected.is_empty() {
            info!("No datapacks selected, forcing vanilla");
            selected.push(DEFAULT_ENABLED_DATA_PACK.to_owned());
        }

        enable_forced_feature_packs(&mut selected, &forced, &available);

        let mut features = vec![feature_flags::VANILLA];
        for feature in selected
            .iter()
            .filter_map(|id| features_of(id))
            .flatten()
            .chain(&forced)
        {
            if !features.contains(feature) {
                features.push(feature);
            }
        }
        level.data_packs.disabled = disabled_packs(
            world_path,
            &available,
            &selected,
            &level.data_packs.disabled,
        );
        level.data_packs.enabled = selected;
        level.enabled_features = features.into_iter().map(str::to_owned).collect();
    }

    /// Loads a Java Edition structure NBT from generated data or enabled datapacks.
    ///
    /// Structure identifiers are resource locations such as
    /// `minecraft:village/plains/houses/plains_small_house_1`. Both the current
    /// `structure` directory and the legacy `structures` directory are checked.
    pub async fn load_structure(
        &self,
        world_path: &Path,
        resource_location: &str,
    ) -> Result<NbtCompound, String> {
        let (namespace, path) = parse_structure_resource_location(resource_location)?;
        let generated_root = world_path.join("generated");
        let pack_sources = {
            let loaded_packs = self
                .loaded_packs
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loaded_packs
                .iter()
                .rev()
                .map(|pack| (pack.root_path.clone(), pack.archive.clone()))
                .collect::<Vec<_>>()
        };
        let namespace = namespace.to_string();
        let path = path.to_string();
        let resource_location = resource_location.to_string();

        tokio::task::spawn_blocking(move || {
            let candidate = generated_root
                .join(&namespace)
                .join("structure")
                .join(format!("{path}.nbt"));
            if candidate.is_file() {
                let display_path = candidate.display();
                let file = fs::File::open(&candidate).map_err(|error| {
                    format!("Failed to open structure '{display_path}': {error}")
                })?;
                return read_gzip_compound_tag(file).map_err(|error| {
                    format!("Failed to parse structure '{display_path}': {error}")
                });
            }
            // Runtime datapacks override embedded resources.
            for (root, archive) in pack_sources {
                for structure_dir in ["structure", "structures"] {
                    if let Some(archive) = &archive {
                        let rel = format!("data/{namespace}/{structure_dir}/{path}.nbt");
                        if let Some(bytes) = archive.read(&rel) {
                            return read_gzip_compound_tag(std::io::Cursor::new(bytes)).map_err(
                                |error| format!("Failed to parse structure '{rel}': {error}"),
                            );
                        }
                        continue;
                    }
                    let candidate = root
                        .join("data")
                        .join(&namespace)
                        .join(structure_dir)
                        .join(format!("{path}.nbt"));

                    if candidate.is_file() {
                        let display_path = candidate.display();
                        let file = fs::File::open(&candidate).map_err(|error| {
                            format!("Failed to open structure '{display_path}': {error}")
                        })?;

                        return read_gzip_compound_tag(file).map_err(|error| {
                            format!("Failed to parse structure '{display_path}': {error}")
                        });
                    }
                }
            }

            // Fall back to compile-time embedded structures.
            let structure_id = format!("{namespace}:{path}");
            if let Some(template) =
                pumpkin_world::generation::structure::template::get_template(&structure_id)
            {
                return Ok(template.save());
            }

            Err(format!(
                "Structure '{resource_location}' was not found in any enabled datapack or embedded resources"
            ))
        })
        .await
        .map_err(|error| format!("Structure loader task failed: {error}"))?
    }

    /// Saves a structure NBT under the world's generated data directory.
    pub async fn save_generated_structure(
        &self,
        world_path: &Path,
        resource_location: &str,
        structure: NbtCompound,
    ) -> Result<PathBuf, String> {
        let (namespace, path) = parse_structure_resource_location(resource_location)?;
        let file_path = world_path
            .join("generated")
            .join(namespace)
            .join("structure")
            .join(format!("{path}.nbt"));
        tokio::task::spawn_blocking(move || {
            let parent = file_path
                .parent()
                .ok_or_else(|| "Structure has no parent directory".to_string())?;
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            let file = fs::File::create(&file_path).map_err(|error| error.to_string())?;
            pumpkin_nbt::nbt_compress::write_gzip_compound_tag(
                structure,
                std::io::BufWriter::new(file),
            )
            .map_err(|error| error.to_string())?;
            Ok(file_path)
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub fn get_function_names(&self) -> Vec<String> {
        let fns = self
            .functions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tags = self
            .function_tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names = Vec::with_capacity(fns.len() + tags.len());
        names.extend(fns.keys().cloned());
        for tag in tags.keys() {
            names.push(format!("#{tag}"));
        }
        names
    }

    /// Runs every line of a function or function tag; also the single place chains are bounded.
    /// Lock-free check for whether `#minecraft:tick` has any functions registered.
    #[inline]
    #[must_use]
    pub fn has_tick_functions(&self) -> bool {
        self.has_tick_functions
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn execute_function(
        &self,
        server: &Arc<Server>,
        source: &CommandSource,
        name: &str,
    ) -> Result<usize, FunctionRunError> {
        let Ok(_guard) = FunctionChainGuard::enter() else {
            return Err(FunctionRunError::ChainLimitExceeded);
        };

        self.visit_function_lines(name, |line| {
            server
                .command_dispatcher
                .load()
                .handle_command(source, line);
        })
    }

    fn visit_function_lines(
        &self,
        name: &str,
        mut visit: impl FnMut(&str),
    ) -> Result<usize, FunctionRunError> {
        let (functions_to_run, is_tag) = if let Some(tag_name) = name.strip_prefix('#') {
            let tags = self
                .function_tags
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(fns) = tags.get(tag_name) else {
                return Err(FunctionRunError::Unknown(format!(
                    "Unknown function tag: #{tag_name}"
                )));
            };
            (fns.clone(), true)
        } else {
            (vec![name.to_string()], false)
        };

        let functions = {
            let all_fns = self
                .functions
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut functions = Vec::with_capacity(functions_to_run.len());
            for fn_id in functions_to_run {
                let Some(lines) = all_fns.get(&fn_id) else {
                    if !is_tag {
                        return Err(FunctionRunError::Unknown(format!(
                            "Unknown function: {fn_id}"
                        )));
                    }
                    continue;
                };
                functions.push(Arc::clone(lines));
            }
            functions
        };

        let mut total_executed = 0;
        for lines in functions {
            if let Some(error) = Self::boundary_limit() {
                return Err(error);
            }
            for line in lines.iter() {
                if let Some(error) = Self::boundary_limit() {
                    return Err(error);
                }
                if !FunctionChainGuard::count_command() {
                    return Err(FunctionRunError::CommandChainLimitExceeded);
                }
                visit(line);
                total_executed += 1;
                if let Some(error) = Self::boundary_limit() {
                    return Err(error);
                }
            }
        }

        Ok(total_executed)
    }

    fn boundary_limit() -> Option<FunctionRunError> {
        if FUNCTION_CHAIN_HIT_COMMAND_LIMIT.with(Cell::get) {
            return Some(FunctionRunError::CommandChainLimitExceeded);
        }
        if FUNCTION_CHAIN_HIT_DEPTH_LIMIT.with(Cell::get) {
            return Some(FunctionRunError::ChainLimitExceeded);
        }
        None
    }

    #[must_use]
    pub fn is_embedded_pack(name: &str) -> bool {
        pumpkin_world::generation::structure::template::all_embedded_datapack_names()
            .contains(&name)
    }

    pub fn get_all_known_packs(server: &Server) -> Vec<String> {
        let mut packs: Vec<String> =
            pumpkin_world::generation::structure::template::all_embedded_datapack_names()
                .iter()
                .map(|name| (*name).to_owned())
                .collect();

        for pack in available_packs(&server.basic_config.get_world_path(), false) {
            if !packs.contains(&pack.id) {
                packs.push(pack.id);
            }
        }
        packs
    }

    pub fn get_enabled_packs(server: &Server) -> Vec<String> {
        // Compile-time embedded datapacks cannot be disabled at runtime, so
        // expose them as permanently enabled.
        let mut packs: Vec<String> =
            pumpkin_world::generation::structure::template::all_embedded_datapack_names()
                .iter()
                .map(|name| (*name).to_owned())
                .collect();

        // Zip packs stay in `level.dat` for vanilla, but Pumpkin can't load them.
        let world_path = server.basic_config.get_world_path();
        for pack in &server.level_info.load().data_packs.enabled {
            if !is_world_archive_pack(&world_path, pack)
                && !packs.iter().any(|existing| existing == pack)
            {
                packs.push(pack.clone());
            }
        }

        packs
    }

    pub fn get_available_packs(server: &Server) -> Vec<String> {
        let enabled = Self::get_enabled_packs(server);
        let level_info = server.level_info.load();
        // Vanilla lists only packs this world's features allow.
        available_packs(&server.basic_config.get_world_path(), false)
            .into_iter()
            .filter(|pack| {
                !enabled.contains(&pack.id)
                    && missing_flags(&pack.requested_features, &level_info.enabled_features)
                        .is_empty()
            })
            .map(|pack| pack.id)
            .collect()
    }

    pub fn find_pack_name(server: &Server, input: &str) -> Option<String> {
        Self::resolve_pack_name(&Self::get_all_known_packs(server), input)
    }

    /// The pack `/datapack disable` targets. Vanilla drops a pack that became unreadable from the
    /// selection on reload, but Pumpkin keeps it in `DataPacks.Enabled`, so it stays removable.
    pub fn find_pack_to_disable(server: &Server, input: &str) -> Option<String> {
        Self::find_pack_name(server, input)
            .or_else(|| Self::resolve_pack_name(&Self::get_enabled_packs(server), input))
    }

    /// Resolves `input` to one of `known`, also matching a world pack's name without `file/`.
    fn resolve_pack_name(known: &[String], input: &str) -> Option<String> {
        if let Some(p) = known.iter().find(|p| *p == input) {
            return Some(p.clone());
        }
        let file_input = format!("file/{input}");
        if let Some(p) = known.iter().find(|p| **p == file_input) {
            return Some(p.clone());
        }
        if let Some(p) = known
            .iter()
            .find(|p| p.strip_prefix("file/") == Some(input))
        {
            return Some(p.clone());
        }
        None
    }

    pub fn get_pack_info(server: &Server, name_or_id: &str) -> Option<DatapackInfo> {
        let resolved_name = Self::find_pack_name(server, name_or_id)?;
        let enabled_packs = Self::get_enabled_packs(server);
        let loaded = server.datapack_manager.get_loaded_packs();
        Some(Self::pack_info(
            server,
            &resolved_name,
            &enabled_packs,
            &loaded,
        ))
    }

    /// Details of the known pack `resolved_name`.
    fn pack_info(
        server: &Server,
        resolved_name: &str,
        enabled_packs: &[String],
        loaded: &[LoadedDatapack],
    ) -> DatapackInfo {
        let is_enabled = enabled_packs.iter().any(|pack| pack == resolved_name);
        if let Some(pack) = loaded.iter().find(|p| p.id == resolved_name) {
            return DatapackInfo {
                id: pack.id.clone(),
                name: pack.name.clone(),
                description: pack.description.clone(),
                pack_format: pack.pack_format,
                is_enabled,
                recipe_count: pack.recipe_count,
                function_count: pack.function_count,
            };
        }

        let (id, name, description, pack_format) = if resolved_name == "vanilla" {
            (
                "vanilla".to_string(),
                "vanilla".to_string(),
                "The default data pack".to_string(),
                pumpkin_data::game_version::DATA_PACK_FORMAT_MAJOR as u32,
            )
        } else if Self::is_embedded_pack(resolved_name) {
            (
                resolved_name.to_owned(),
                resolved_name.to_owned(),
                format!("Embedded datapack: {resolved_name}"),
                pumpkin_data::game_version::DATA_PACK_FORMAT_MAJOR as u32,
            )
        } else if let Some(stripped) = resolved_name.strip_prefix("file/") {
            let pack_path = server
                .basic_config
                .get_world_path()
                .join("datapacks")
                .join(stripped);
            let (desc, format, _) = read_pack_mcmeta(&pack_path);
            (resolved_name.to_owned(), stripped.to_string(), desc, format)
        } else {
            (
                resolved_name.to_owned(),
                resolved_name.to_owned(),
                format!("Bundled datapack: {resolved_name}"),
                61,
            )
        };

        DatapackInfo {
            id,
            name,
            description,
            pack_format,
            is_enabled,
            recipe_count: 0,
            function_count: 0,
        }
    }

    /// Details of `packs`, already resolved ids, without rescanning the packs per entry.
    fn pack_infos(server: &Server, packs: &[String]) -> Vec<DatapackInfo> {
        let enabled_packs = Self::get_enabled_packs(server);
        let loaded = server.datapack_manager.get_loaded_packs();
        packs
            .iter()
            .map(|pack| Self::pack_info(server, pack, &enabled_packs, &loaded))
            .collect()
    }

    pub fn list_all_packs(server: &Server) -> Vec<DatapackInfo> {
        Self::pack_infos(server, &Self::get_all_known_packs(server))
    }

    pub fn list_enabled_packs(server: &Server) -> Vec<DatapackInfo> {
        Self::pack_infos(server, &Self::get_enabled_packs(server))
    }

    pub fn list_available_packs(server: &Server) -> Vec<DatapackInfo> {
        Self::pack_infos(server, &Self::get_available_packs(server))
    }

    pub fn is_pack_enabled(server: &Server, name: &str) -> bool {
        let Some(resolved) = Self::find_pack_name(server, name) else {
            return false;
        };
        Self::get_enabled_packs(server).contains(&resolved)
    }

    pub fn enable_pack(
        server: &Arc<Server>,
        name: &str,
        position: DatapackEnablePosition,
    ) -> Result<(), String> {
        let Some(resolved_name) = Self::find_pack_name(server, name) else {
            return Err(format!("Unknown datapack '{name}'"));
        };

        let enabled = Self::get_enabled_packs(server);
        if enabled.contains(&resolved_name) {
            return Err(format!("Datapack '{resolved_name}' is already enabled"));
        }
        let Some(missing) = Self::missing_features(server, &resolved_name) else {
            return Err(format!("Unknown datapack '{resolved_name}'"));
        };
        if !missing.is_empty() {
            return Err(no_flags_error(&resolved_name, &missing));
        }

        let target = resolved_name;
        match position {
            DatapackEnablePosition::First => {
                server.level_info.rcu(|level_info| {
                    let mut new_info = (**level_info).clone();
                    new_info.data_packs.disabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.insert(0, target.clone());
                    new_info
                });
            }
            DatapackEnablePosition::Last => {
                server.level_info.rcu(|level_info| {
                    let mut new_info = (**level_info).clone();
                    new_info.data_packs.disabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.push(target.clone());
                    new_info
                });
            }
            DatapackEnablePosition::Before(existing_name) => {
                let Some(existing_pack) = Self::find_pack_name(server, &existing_name) else {
                    return Err(format!("Unknown existing datapack '{existing_name}'"));
                };
                if !enabled.contains(&existing_pack) {
                    return Err(format!("Datapack '{existing_pack}' is not enabled"));
                }
                server.level_info.rcu(|level_info| {
                    let mut new_info = (**level_info).clone();
                    new_info.data_packs.disabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.retain(|p| p != &target);
                    if let Some(idx) = new_info
                        .data_packs
                        .enabled
                        .iter()
                        .position(|p| p == &existing_pack)
                    {
                        new_info.data_packs.enabled.insert(idx, target.clone());
                    } else {
                        new_info.data_packs.enabled.push(target.clone());
                    }
                    new_info
                });
            }
            DatapackEnablePosition::After(existing_name) => {
                let Some(existing_pack) = Self::find_pack_name(server, &existing_name) else {
                    return Err(format!("Unknown existing datapack '{existing_name}'"));
                };
                if !enabled.contains(&existing_pack) {
                    return Err(format!("Datapack '{existing_pack}' is not enabled"));
                }
                server.level_info.rcu(|level_info| {
                    let mut new_info = (**level_info).clone();
                    new_info.data_packs.disabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.retain(|p| p != &target);
                    if let Some(idx) = new_info
                        .data_packs
                        .enabled
                        .iter()
                        .position(|p| p == &existing_pack)
                    {
                        new_info.data_packs.enabled.insert(idx + 1, target.clone());
                    } else {
                        new_info.data_packs.enabled.push(target.clone());
                    }
                    new_info
                });
            }
        }

        if let Err(err) = server.save_world_info() {
            tracing::error!("Failed to save world info: {err}");
        }

        server.reload_datapacks(server);
        Ok(())
    }

    pub fn disable_pack(server: &Arc<Server>, name: &str) -> Result<(), String> {
        let Some(target_pack) = Self::find_pack_to_disable(server, name) else {
            return Err(format!("Unknown datapack '{name}'"));
        };

        let enabled = Self::get_enabled_packs(server);
        if !enabled.contains(&target_pack) {
            return Err(format!("Datapack '{target_pack}' is not enabled"));
        }

        if Self::is_embedded_pack(&target_pack) {
            return Err(format!(
                "Cannot disable embedded datapack '{target_pack}' because it is compiled into the server"
            ));
        }
        if Self::is_feature_pack(&target_pack) {
            return Err(format!(
                "Pack '{target_pack}' cannot be disabled, since it is part of an enabled flag!"
            ));
        }
        // Vanilla `DataPackCommand.getPack` checks the flags when disabling too.
        if let Some(missing) = Self::missing_features(server, &target_pack)
            && !missing.is_empty()
        {
            return Err(no_flags_error(&target_pack, &missing));
        }

        let target = target_pack;
        server.level_info.rcu(|level_info| {
            let mut new_info = (**level_info).clone();
            new_info.data_packs.enabled.retain(|p| p != &target);
            if !new_info.data_packs.disabled.contains(&target) {
                new_info.data_packs.disabled.push(target.clone());
            }
            new_info
        });

        if let Err(err) = server.save_world_info() {
            tracing::error!("Failed to save world info: {err}");
        }

        server.reload_datapacks(server);
        Ok(())
    }

    pub fn reload(server: &Arc<Server>) -> Result<(), String> {
        server.reload_datapacks(server);
        Ok(())
    }

    pub fn execute_function_from_console(
        server: &Arc<Server>,
        name: &str,
    ) -> Result<usize, String> {
        let source = crate::command::CommandSender::Console.into_source(server);
        server
            .datapack_manager
            .execute_function(server, &source, name)
            .map_err(|error| error.to_string())
    }
}

fn parse_structure_resource_location(resource_location: &str) -> Result<(&str, &str), String> {
    let (namespace, raw_path) = resource_location
        .split_once(':')
        .unwrap_or(("minecraft", resource_location));

    if namespace.is_empty()
        || namespace.bytes().all(|byte| byte == b'.')
        || !namespace.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-' | b'.')
        })
    {
        return Err(format!(
            "Invalid structure namespace in '{resource_location}'"
        ));
    }

    let path = raw_path.strip_suffix(".nbt").unwrap_or(raw_path);
    if path.is_empty()
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment.bytes().all(|byte| byte == b'.'))
        || !path.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'_' | b'-' | b'.' | b'/')
        })
    {
        return Err(format!("Invalid structure path in '{resource_location}'"));
    }

    Ok((namespace, path))
}

fn build_damage_type_registry(
    mut all_damage_type_defs: HashMap<String, DamageTypeDefinition>,
) -> DamageTypeRegistry {
    let mut damage_type_registry: DamageTypeRegistry = HashMap::new();
    let mut next_custom_id = 51u8;

    let mut sorted_ids: Vec<String> = all_damage_type_defs.keys().cloned().collect();
    sorted_ids.sort();

    for id in sorted_ids {
        let Some(def) = all_damage_type_defs.remove(&id) else {
            continue;
        };
        let numeric_id = id
            .strip_prefix("minecraft:")
            .and_then(DamageType::from_name)
            .map_or_else(
                || {
                    let nid = next_custom_id;
                    next_custom_id = next_custom_id.saturating_add(1);
                    nid
                },
                |vanilla_dt| vanilla_dt.id,
            );

        let dt = damage_type_loader::to_damage_type(numeric_id, &def);
        let nbt_data = damage_type_loader::to_registry_nbt_bytes(&def);

        damage_type_registry.insert(
            id.clone(),
            DamageTypeEntry {
                id,
                numeric_id,
                definition: def,
                damage_type: dt,
                nbt_data,
            },
        );
    }

    damage_type_registry
}

fn register_command_damage_types(registry: &DamageTypeRegistry) {
    let mut names: Vec<_> = registry.keys().cloned().collect();
    names.sort();
    let mut static_map: HashMap<String, &'static DamageType> = HashMap::new();
    for id in &names {
        let path = id.split_once(':').map_or(id.as_str(), |(_, p)| p);
        let damage_type = Box::leak(Box::new(registry[id].damage_type));
        static_map.insert(id.clone(), damage_type);
        static_map.insert(path.to_string(), damage_type);
    }

    pumpkin_command::argument_types::resource::register_dynamic_damage_types(
        Box::new(move |req_id: &str| static_map.get(req_id).copied()),
        names,
    );
}

#[derive(Clone)]
struct TrackedRecipe {
    recipe: DynamicRecipe,
    owner: Option<RecipeOwner>,
}

impl TrackedRecipe {
    fn recipe_id(&self) -> Option<&str> {
        self.recipe.recipe_id()
    }
}

struct PackContentAccumulators<'a> {
    filters: Vec<ResourceFilter>,
    recipes: &'a mut Vec<TrackedRecipe>,
    functions: &'a mut HashMap<String, Vec<String>>,
    function_tags: &'a mut HashMap<String, Vec<String>>,
    #[cfg(feature = "gametest")]
    test_instances: &'a mut TestInstanceRegistry,
    damage_types: &'a mut HashMap<String, DamageTypeDefinition>,
    context_int_providers: &'a mut ContextProviderRegistry,
    context_float_providers: &'a mut ContextProviderRegistry,
    loot_tables: &'a mut HashMap<String, loot_modifier_loader::LootTableEntry>,
    dynamic_registries: &'a mut HashMap<String, HashMap<String, RegistryEntryData>>,
    dimension_definitions: Option<&'a mut HashMap<String, serde_json::Value>>,
    trade_registry: &'a mut TradeRegistry,
    advancements: &'a mut HashMap<String, advancement_loader::DynamicAdvancementDefinition>,
    predicates: &'a mut HashMap<String, serde_json::Value>,
    item_modifiers: &'a mut HashMap<String, serde_json::Value>,
    slot_sources: &'a mut HashMap<String, serde_json::Value>,
    tags: &'a mut HashMap<String, HashMap<String, tag_loader::DynamicTagEntry>>,
}

#[derive(Default, Clone, Copy)]
struct PackContentCounts {
    recipes: usize,
    functions: usize,
    test_instances: usize,
    damage_types: usize,
    int_providers: usize,
    float_providers: usize,
    loot_tables: usize,
    structures: usize,
    template_pools: usize,
    processor_lists: usize,
    dynamic_registries: usize,
    trade_sets: usize,
    trades: usize,
    trade_tags: usize,
    advancements: usize,
    predicates: usize,
    item_modifiers: usize,
    slot_sources: usize,
    tags: usize,
}

/// The bundled copies of the vanilla jar's `data/minecraft/datapacks`, which hold the feature
/// packs, in lookup order.
fn bundled_datapacks_dirs() -> Vec<PathBuf> {
    let sub = "assets/datapack/data/minecraft/datapacks";
    let mut dirs = vec![
        PathBuf::from(sub),
        PathBuf::from(format!("../{sub}")),
        PathBuf::from(format!("../../{sub}")),
    ];
    if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
        dirs.push(Path::new(&manifest_dir).join(format!("../../{sub}")));
    }
    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        dirs.extend(
            exe_dir
                .ancestors()
                .take(5)
                .map(|ancestor| ancestor.join(sub)),
        );
    }
    dirs.retain(|dir| dir.is_dir());
    dirs
}

#[derive(Clone)]
enum BuiltinPackSource {
    Dir(PathBuf),
    Archive {
        archive: Arc<dyn DatapackArchive>,
        recipe_owner: Option<RecipeOwner>,
    },
}

static BUILTIN_DATAPACKS: RwLock<Vec<(String, BuiltinPackSource)>> = RwLock::new(Vec::new());

static BUILTIN_ITEM_TAGS: std::sync::OnceLock<HashMap<String, tag_loader::DynamicTagEntry>> =
    std::sync::OnceLock::new();

/// Install item tags before the first world loads.
///
/// Datapacks may add, remove or replace members on each reload.
/// Returns false if the tags were already installed.
#[must_use]
pub fn install_builtin_item_tags(tags: impl IntoIterator<Item = (String, Vec<String>)>) -> bool {
    let entries = tags
        .into_iter()
        .map(|(id, values)| {
            let entry = tag_loader::DynamicTagEntry {
                id: id.clone(),
                values,
                ..Default::default()
            };
            (id, entry)
        })
        .collect();
    BUILTIN_ITEM_TAGS.set(entries).is_ok()
}

/// Adds a datapack folder that loads with every world, before the world's own datapacks, the
/// way a Fabric server loads each mod's `data/`. Call it before the server starts.
pub fn register_builtin_datapack(id: String, path: PathBuf) {
    BUILTIN_DATAPACKS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((id, BuiltinPackSource::Dir(path)));
}

/// Adds a virtual/archive-backed datapack that loads with every world without extracting loose
/// files to disk. Call it before the server starts.
pub fn register_builtin_datapack_archive(id: String, archive: Arc<dyn DatapackArchive>) {
    register_builtin_archive(id, archive, None);
}

/// Register an archive whose successfully parsed, winning recipes can be
/// distinguished from other packages or higher-priority world datapacks.
///
/// An opaque token represents this registration, not its display name or
/// resource namespace, and survives the archive's immutable load snapshots.
#[must_use]
pub fn register_owned_builtin_datapack_archive(
    id: String,
    archive: Arc<dyn DatapackArchive>,
) -> RecipeOwner {
    let owner = RecipeOwner::new();
    register_builtin_archive(id, archive, Some(owner.clone()));
    owner
}

fn register_builtin_archive(
    id: String,
    archive: Arc<dyn DatapackArchive>,
    recipe_owner: Option<RecipeOwner>,
) {
    BUILTIN_DATAPACKS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((
            id,
            BuiltinPackSource::Archive {
                archive,
                recipe_owner,
            },
        ));
}

struct OwnedPackLoad {
    id: String,
    pack_path: PathBuf,
    archive: Option<Arc<dyn DatapackArchive>>,
    description: String,
    pack_format: u32,
    known_packs: Vec<KnownPackData>,
    counts: PackContentCounts,
    filters: Vec<ResourceFilter>,
    recipes: Vec<TrackedRecipe>,
    functions: HashMap<String, Vec<String>>,
    function_tags: HashMap<String, Vec<String>>,
    #[cfg(feature = "gametest")]
    test_instances: TestInstanceRegistry,
    damage_types: HashMap<String, DamageTypeDefinition>,
    context_int_providers: ContextProviderRegistry,
    context_float_providers: ContextProviderRegistry,
    loot_tables: HashMap<String, loot_modifier_loader::LootTableEntry>,
    dynamic_registries: HashMap<String, HashMap<String, RegistryEntryData>>,
    dimension_definitions: Option<HashMap<String, serde_json::Value>>,
    trade_registry: TradeRegistry,
    advancements: HashMap<String, advancement_loader::DynamicAdvancementDefinition>,
    predicates: HashMap<String, serde_json::Value>,
    item_modifiers: HashMap<String, serde_json::Value>,
    slot_sources: HashMap<String, serde_json::Value>,
    tags: HashMap<String, HashMap<String, tag_loader::DynamicTagEntry>>,
    structure_dirs: Vec<(String, PathBuf)>,
    template_pool_dirs: Vec<(String, PathBuf)>,
    processor_list_dirs: Vec<(String, PathBuf)>,
    virtual_structures: virtual_pack::DeferredVirtualStructures,
}

fn merge_tag_entry(
    existing: &mut tag_loader::DynamicTagEntry,
    incoming: tag_loader::DynamicTagEntry,
) {
    if incoming.replace {
        *existing = incoming;
        return;
    }
    let offset = existing.values.len();
    existing.values.extend(incoming.values);
    existing.removals.extend(
        incoming
            .removals
            .into_iter()
            .map(|(pos, v)| (pos + offset, v)),
    );
}

fn pin_builtin_archives(packs: &mut [(String, BuiltinPackSource)]) {
    let mut memo = DatapackLoadMemo::default();
    for (_, source) in packs {
        // The registry lock is already released. Select once before either parsing
        // path and retain this very same Arc in LoadedDatapack for later reads.
        if let BuiltinPackSource::Archive { archive, .. } = source
            && let Some(snapshot) = archive.snapshot_for_load(&mut memo)
        {
            *archive = snapshot;
        }
    }
}

#[cfg(test)]
mod archive_snapshot_tests {
    use super::*;
    use std::sync::atomic::{AtomicU8, Ordering};

    struct Snapshot(u8);

    impl DatapackArchive for Snapshot {
        fn paths(&self) -> Vec<String> {
            vec!["data/fixture/recipe/marked.json".to_owned()]
        }

        fn read(&self, path: &str) -> Option<Vec<u8>> {
            (path == "data/fixture/recipe/marked.json").then_some(vec![self.0])
        }
    }

    struct Dynamic(AtomicU8);

    impl DatapackArchive for Dynamic {
        fn snapshot_for_load(&self, _: &mut DatapackLoadMemo) -> Option<Arc<dyn DatapackArchive>> {
            Some(Arc::new(Snapshot(self.0.load(Ordering::Relaxed))))
        }

        fn paths(&self) -> Vec<String> {
            panic!("parse the pinned snapshot, not the mutable source")
        }

        fn read(&self, _: &str) -> Option<Vec<u8>> {
            panic!("read the pinned snapshot, not the mutable source")
        }
    }

    fn archives(packs: &[(String, BuiltinPackSource)]) -> Vec<&Arc<dyn DatapackArchive>> {
        packs
            .iter()
            .map(|(_, source)| match source {
                BuiltinPackSource::Archive { archive, .. } => archive,
                BuiltinPackSource::Dir(_) => panic!("expected archive fixture"),
            })
            .collect()
    }

    #[test]
    fn shared_inputs_and_misses_are_captured_once_per_load() {
        let mut memo = DatapackLoadMemo::default();
        let key = "fixture:shared-config";
        let miss = "fixture:missing-config";
        let first = memo.capture_bytes(key, || Some(Arc::from(b"first".as_slice())));
        assert_eq!(first.as_deref(), Some(b"first".as_slice()));
        assert!(memo.capture_bytes(miss, || None).is_none());
        let not_read = || panic!("already captured for this load");
        let same = memo.capture_bytes(key, not_read);
        assert!(first.zip(same).is_some_and(|(a, b)| Arc::ptr_eq(&a, &b)));
        assert!(memo.capture_bytes(miss, not_read).is_none());
        assert_eq!(
            DatapackLoadMemo::default()
                .capture_bytes(key, || Some(Arc::from(b"next".as_slice())))
                .as_deref(),
            Some(b"next".as_slice()),
        );
    }

    #[test]
    fn reload_keeps_the_same_archive_for_parse_and_retained_reads() {
        let rewriting = Arc::new(Dynamic(AtomicU8::new(7)));
        let unchanged: Arc<dyn DatapackArchive> = Arc::new(Snapshot(42));
        let owner = RecipeOwner::new();
        let registered = [
            (
                "dynamic".to_owned(),
                BuiltinPackSource::Archive {
                    archive: rewriting.clone(),
                    recipe_owner: Some(owner.clone()),
                },
            ),
            (
                "static".to_owned(),
                BuiltinPackSource::Archive {
                    archive: unchanged.clone(),
                    recipe_owner: None,
                },
            ),
        ];
        let mut old_generation = registered.clone();
        pin_builtin_archives(&mut old_generation);
        let old = archives(&old_generation);
        assert!(Arc::ptr_eq(old[1], &unchanged));
        let listed = old[0].read_all();
        rewriting.0.store(9, Ordering::Relaxed);
        assert_eq!(old[0].read(&listed[0].0).as_ref(), Some(&listed[0].1));
        let mut next_generation = registered;
        pin_builtin_archives(&mut next_generation);
        let next = archives(&next_generation);
        assert_eq!(next[0].read(&listed[0].0), Some(vec![9]));
        assert_eq!(old[0].read(&listed[0].0), Some(vec![7]));
        for generation in [&old_generation, &next_generation] {
            assert!(matches!(
                &generation[0].1,
                BuiltinPackSource::Archive { recipe_owner: Some(actual), .. }
                    if actual.same(&owner)
            ));
        }
    }
}

#[allow(clippy::too_many_lines)]
fn load_builtin_datapacks(
    acc: &mut PackContentAccumulators<'_>,
    loaded_packs_vec: &mut Vec<LoadedDatapack>,
) {
    let packs = BUILTIN_DATAPACKS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    load_builtin_datapacks_from(packs, acc, loaded_packs_vec);
}

#[allow(clippy::too_many_lines)]
fn load_builtin_datapacks_from(
    mut packs: Vec<(String, BuiltinPackSource)>,
    acc: &mut PackContentAccumulators<'_>,
    loaded_packs_vec: &mut Vec<LoadedDatapack>,
) {
    pin_builtin_archives(&mut packs);
    if packs.len() <= 1 {
        for (id, source) in packs {
            let (pack_path, archive, description, pack_format, known_packs, counts) = match source {
                BuiltinPackSource::Dir(pack_path) => {
                    let (description, pack_format, known_packs) = read_pack_mcmeta(&pack_path);
                    let counts = load_pack_contents(&pack_path, acc);
                    (
                        pack_path,
                        None,
                        description,
                        pack_format,
                        known_packs,
                        counts,
                    )
                }
                BuiltinPackSource::Archive {
                    archive,
                    recipe_owner,
                } => {
                    let files = archive.read_all();
                    let (description, pack_format, known_packs) = files
                        .iter()
                        .find(|(path, _)| path == "pack.mcmeta")
                        .and_then(|(_, raw)| std::str::from_utf8(raw).ok())
                        .map_or_else(
                            || (String::new(), 61, Vec::new()),
                            |text| parse_pack_mcmeta(text.strip_prefix('\u{feff}').unwrap_or(text)),
                        );
                    let mut deferred = virtual_pack::DeferredVirtualStructures::default();
                    let mut counts = virtual_pack::load_virtual_pack_contents(
                        &id,
                        &files,
                        acc,
                        &mut deferred,
                        recipe_owner.as_ref(),
                    );
                    deferred.register_all(&mut counts);
                    (
                        PathBuf::new(),
                        Some(archive),
                        description,
                        pack_format,
                        known_packs,
                        counts,
                    )
                }
            };
            info!(
                "Loaded built-in datapack '{id}': {} recipe(s), {} loot table(s), {} tag(s), {} advancement(s), {} function(s)",
                counts.recipes,
                counts.loot_tables,
                counts.tags,
                counts.advancements,
                counts.functions,
            );
            loaded_packs_vec.push(LoadedDatapack {
                name: id.clone(),
                id,
                description,
                pack_format,
                root_path: pack_path,
                archive,
                recipe_count: counts.recipes,
                function_count: counts.functions,
                known_packs,
            });
        }
        return;
    }

    let collect_dimensions = acc.dimension_definitions.is_some();
    let loaded: Vec<OwnedPackLoad> = packs
        .into_par_iter()
        .map(|(id, source)| {
            let mut recipes = Vec::new();
            let mut functions = HashMap::new();
            let mut function_tags = HashMap::new();
            #[cfg(feature = "gametest")]
            let mut test_instances = TestInstanceRegistry::new();
            let mut damage_types = HashMap::new();
            let mut context_int_providers = ContextProviderRegistry::new();
            let mut context_float_providers = ContextProviderRegistry::new();
            let mut loot_tables = HashMap::new();
            let mut dynamic_registries = HashMap::new();
            let mut dimension_definitions = collect_dimensions.then(HashMap::new);
            let mut trade_registry = TradeRegistry::default();
            let mut advancements = HashMap::new();
            let mut predicates = HashMap::new();
            let mut item_modifiers = HashMap::new();
            let mut slot_sources = HashMap::new();
            let mut tags = HashMap::new();
            let mut structure_dirs = Vec::new();
            let mut template_pool_dirs = Vec::new();
            let mut processor_list_dirs = Vec::new();
            let mut virtual_structures = virtual_pack::DeferredVirtualStructures::default();
            let mut local_acc = PackContentAccumulators {
                filters: Vec::new(),
                recipes: &mut recipes,
                functions: &mut functions,
                function_tags: &mut function_tags,
                #[cfg(feature = "gametest")]
                test_instances: &mut test_instances,
                damage_types: &mut damage_types,
                context_int_providers: &mut context_int_providers,
                context_float_providers: &mut context_float_providers,
                loot_tables: &mut loot_tables,
                dynamic_registries: &mut dynamic_registries,
                dimension_definitions: dimension_definitions.as_mut(),
                trade_registry: &mut trade_registry,
                advancements: &mut advancements,
                predicates: &mut predicates,
                item_modifiers: &mut item_modifiers,
                slot_sources: &mut slot_sources,
                tags: &mut tags,
            };
            let (pack_path, archive, description, pack_format, known_packs, counts) = match source {
                BuiltinPackSource::Dir(pack_path) => {
                    let (description, pack_format, known_packs) = read_pack_mcmeta(&pack_path);
                    let counts = load_pack_contents_inner(
                        &pack_path,
                        &mut local_acc,
                        Some((
                            &mut structure_dirs,
                            &mut template_pool_dirs,
                            &mut processor_list_dirs,
                        )),
                    );
                    (
                        pack_path,
                        None,
                        description,
                        pack_format,
                        known_packs,
                        counts,
                    )
                }
                BuiltinPackSource::Archive {
                    archive,
                    recipe_owner,
                } => {
                    let files = archive.read_all();
                    let (description, pack_format, known_packs) = files
                        .iter()
                        .find(|(path, _)| path == "pack.mcmeta")
                        .and_then(|(_, raw)| std::str::from_utf8(raw).ok())
                        .map_or_else(
                            || (String::new(), 61, Vec::new()),
                            |text| parse_pack_mcmeta(text.strip_prefix('\u{feff}').unwrap_or(text)),
                        );
                    let counts = virtual_pack::load_virtual_pack_contents(
                        &id,
                        &files,
                        &mut local_acc,
                        &mut virtual_structures,
                        recipe_owner.as_ref(),
                    );
                    (
                        PathBuf::new(),
                        Some(archive),
                        description,
                        pack_format,
                        known_packs,
                        counts,
                    )
                }
            };
            let filters = local_acc.filters;
            OwnedPackLoad {
                id,
                pack_path,
                archive,
                description,
                pack_format,
                known_packs,
                counts,
                filters,
                recipes,
                functions,
                function_tags,
                #[cfg(feature = "gametest")]
                test_instances,
                damage_types,
                context_int_providers,
                context_float_providers,
                loot_tables,
                dynamic_registries,
                dimension_definitions,
                trade_registry,
                advancements,
                predicates,
                item_modifiers,
                slot_sources,
                tags,
                structure_dirs,
                template_pool_dirs,
                processor_list_dirs,
                virtual_structures,
            }
        })
        .collect();

    for mut pack in loaded {
        if !pack.filters.is_empty() {
            acc.recipes.retain(|recipe| {
                recipe
                    .recipe_id()
                    .is_none_or(|id| !pack.filters.iter().any(|filter| filter.matches_recipe(id)))
            });
            acc.filters.extend(pack.filters);
        }
        acc.recipes.extend(pack.recipes);
        acc.functions.extend(pack.functions);
        for (tag_id, entries) in pack.function_tags {
            acc.function_tags.entry(tag_id).or_default().extend(entries);
        }
        #[cfg(feature = "gametest")]
        acc.test_instances.extend(pack.test_instances);
        acc.damage_types.extend(pack.damage_types);
        acc.context_int_providers.extend(pack.context_int_providers);
        acc.context_float_providers
            .extend(pack.context_float_providers);
        acc.loot_tables.extend(pack.loot_tables);
        for (reg_id, entries) in pack.dynamic_registries {
            acc.dynamic_registries
                .entry(reg_id)
                .or_default()
                .extend(entries);
        }
        if let (Some(dst), Some(src)) = (
            acc.dimension_definitions.as_deref_mut(),
            pack.dimension_definitions,
        ) {
            dst.extend(src);
        }
        acc.trade_registry
            .trade_sets
            .extend(pack.trade_registry.trade_sets);
        acc.trade_registry.trades.extend(pack.trade_registry.trades);
        for (tag_id, entries) in pack.trade_registry.trade_tags {
            acc.trade_registry
                .trade_tags
                .entry(tag_id)
                .or_default()
                .extend(entries);
        }
        acc.advancements.extend(pack.advancements);
        acc.predicates.extend(pack.predicates);
        acc.item_modifiers.extend(pack.item_modifiers);
        acc.slot_sources.extend(pack.slot_sources);
        for (category, entries) in pack.tags {
            let dst_cat = acc.tags.entry(category).or_default();
            for (tag_id, entry) in entries {
                match dst_cat.entry(tag_id) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(entry);
                    }
                    std::collections::hash_map::Entry::Occupied(mut slot) => {
                        merge_tag_entry(slot.get_mut(), entry);
                    }
                }
            }
        }
        for (ns, st_dir) in pack.structure_dirs {
            pack.counts.structures += structure_loader::load_structures_from_dir(&ns, &st_dir);
        }
        for (ns, pool_dir) in pack.template_pool_dirs {
            pack.counts.template_pools +=
                structure_loader::load_template_pools_from_dir(&ns, &pool_dir);
        }
        for (ns, proc_dir) in pack.processor_list_dirs {
            pack.counts.processor_lists +=
                structure_loader::load_processor_lists_from_dir(&ns, &proc_dir);
        }
        pack.virtual_structures.register_all(&mut pack.counts);
        info!(
            "Loaded built-in datapack '{}': {} recipe(s), {} loot table(s), {} tag(s), {} advancement(s), {} function(s)",
            pack.id,
            pack.counts.recipes,
            pack.counts.loot_tables,
            pack.counts.tags,
            pack.counts.advancements,
            pack.counts.functions,
        );
        loaded_packs_vec.push(LoadedDatapack {
            name: pack.id.clone(),
            id: pack.id,
            description: pack.description,
            pack_format: pack.pack_format,
            root_path: pack.pack_path,
            archive: pack.archive,
            recipe_count: pack.counts.recipes,
            function_count: pack.counts.functions,
            known_packs: pack.known_packs,
        });
    }
}

/// The folder packs in a world's `datapacks` directory, by folder name.
fn world_pack_dirs(datapacks_dir: &Path) -> Vec<(String, PathBuf)> {
    if !datapacks_dir.is_dir() {
        return Vec::new();
    }
    let entries = match fs::read_dir(datapacks_dir) {
        Ok(entries) => entries,
        Err(error) => {
            warn!(
                "Failed to read datapacks directory '{}': {error}",
                datapacks_dir.display()
            );
            return Vec::new();
        }
    };
    entries
        .flatten()
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            )
        })
        .filter(|(name, path)| !name.starts_with('.') && path.is_dir())
        .collect()
}

/// Loads the enabled world and feature packs in `DataPacks.Enabled` order, so a later pack
/// overrides an earlier one like in vanilla `MultiPackResourceManager`.
fn load_enabled_packs(
    datapacks_dir: &Path,
    enabled_packs: &[String],
    acc: &mut PackContentAccumulators<'_>,
    loaded_packs_vec: &mut Vec<LoadedDatapack>,
) {
    let world_packs = world_pack_dirs(datapacks_dir);
    let feature_packs = feature_packs();
    for id in enabled_packs {
        // Vanilla ids: `minecart_improvements` is a feature pack, `file/minecart_improvements`
        // a world pack.
        let (name, pack_path, kind) = if let Some(name) = id.strip_prefix("file/") {
            let Some((_, path)) = world_packs.iter().find(|(dir, _)| dir == name) else {
                continue;
            };
            if read_pack_features(id, path).is_none() {
                continue;
            }
            (name, path.clone(), "datapack")
        } else if let Some(path) = feature_packs
            .iter()
            .find(|pack| pack.id == *id)
            .and_then(|pack| pack.path.clone())
        {
            (id.as_str(), path, "bundled datapack")
        } else {
            continue;
        };

        let (description, pack_format, known_packs) = read_pack_mcmeta(&pack_path);
        let counts = load_pack_contents(&pack_path, acc);
        info!(
            "Loaded {kind} '{name}': {} recipe(s), {} function(s), {} test instance(s), {} damage type(s), {} int provider(s), {} float provider(s), {} loot table(s), {} structure(s), {} template pool(s), {} processor list(s), {} dynamic registry entry/entries, {} trade set(s), {} trade(s), {} advancement(s), {} predicate(s), {} tag(s)",
            counts.recipes,
            counts.functions,
            counts.test_instances,
            counts.damage_types,
            counts.int_providers,
            counts.float_providers,
            counts.loot_tables,
            counts.structures,
            counts.template_pools,
            counts.processor_lists,
            counts.dynamic_registries,
            counts.trade_sets,
            counts.trades,
            counts.advancements,
            counts.predicates,
            counts.tags,
        );
        loaded_packs_vec.push(LoadedDatapack {
            id: id.clone(),
            name: name.to_owned(),
            description,
            pack_format,
            root_path: pack_path,
            archive: None,
            recipe_count: counts.recipes,
            function_count: counts.functions,
            known_packs,
        });
    }
}

type DeferredStructureDirs<'a> = (
    &'a mut Vec<(String, PathBuf)>,
    &'a mut Vec<(String, PathBuf)>,
    &'a mut Vec<(String, PathBuf)>,
);

/// Loads recipes, functions, function tags, test instances, damage types, context number providers,
/// and loot tables from a single datapack directory, returning per-pack counts as [`PackContentCounts`].
fn load_pack_contents(
    pack_path: &Path,
    acc: &mut PackContentAccumulators<'_>,
) -> PackContentCounts {
    load_pack_contents_inner(pack_path, acc, None)
}

#[allow(clippy::too_many_lines)]
fn load_pack_contents_inner(
    pack_path: &Path,
    acc: &mut PackContentAccumulators<'_>,
    mut deferred_structures: Option<DeferredStructureDirs<'_>>,
) -> PackContentCounts {
    let filters = read_resource_filters(pack_path);
    if !filters.is_empty() {
        // Only the resources contributed by earlier packs are visible here.
        acc.recipes.retain(|recipe| {
            recipe
                .recipe_id()
                .is_none_or(|id| !filters.iter().any(|filter| filter.matches_recipe(id)))
        });
        acc.filters.extend(filters);
    }
    let data_dir = pack_path.join("data");
    let mut counts = PackContentCounts::default();
    let bundle = load_pack_json_bundle(pack_path, &data_dir);
    let mut recipe_entries: Vec<(&str, &str, &str)> = Vec::new();
    let mut loot_table_entries: Vec<(&str, &str, &str)> = Vec::new();
    let mut advancement_entries: Vec<(&str, &str, &str)> = Vec::new();
    let mut predicate_map: HashMap<(&str, &str), &str> = HashMap::new();
    let mut remaining_prefetched: HashMap<PathBuf, String> = HashMap::new();
    for entry in &bundle.entries {
        let (rel, content) = bundle.entry_strs(entry);
        let mut parts = rel.splitn(3, '/');
        if let (Some(ns), Some(cat), Some(rest)) = (parts.next(), parts.next(), parts.next()) {
            let stem = strip_json_ext(rest);
            match cat {
                "recipe" | "recipes" => {
                    recipe_entries.push((ns, stem, content));
                    continue;
                }
                "loot_table" | "loot_tables" => {
                    loot_table_entries.push((ns, stem, rel));
                    continue;
                }
                "advancement" | "advancements" => {
                    advancement_entries.push((ns, stem, content));
                    continue;
                }
                "predicate" => {
                    predicate_map.insert((ns, stem), content);
                }
                _ => {}
            }
        }
        remaining_prefetched.insert(data_dir.join(rel), content.to_owned());
    }
    PREFETCHED_JSON.with(|slot| *slot.borrow_mut() = Some(remaining_prefetched));

    if !recipe_entries.is_empty() {
        let parsed: Vec<DynamicRecipe> = recipe_entries
            .par_iter()
            .filter_map(|&(ns, stem, content)| recipe_loader::parse_recipe(ns, stem, content))
            .collect();
        counts.recipes += parsed.len();
        // A directory/world pack is not a registered archive owner, even
        // when it defines the same canonical resource key or pack name.
        acc.recipes
            .extend(parsed.into_iter().map(|recipe| TrackedRecipe {
                recipe,
                owner: None,
            }));
    }

    if !loot_table_entries.is_empty() {
        let shared_predicates: Option<loot_modifier_loader::SharedPredicates> =
            (!predicate_map.is_empty()).then(|| {
                Arc::new(
                    predicate_map
                        .iter()
                        .map(|(&(p_ns, p_path), &json)| {
                            ((p_ns.to_owned(), p_path.to_owned()), json.to_owned())
                        })
                        .collect(),
                )
            });
        let before = acc.loot_tables.len();
        acc.loot_tables.reserve(loot_table_entries.len());
        for (ns, stem, rel) in loot_table_entries {
            acc.loot_tables.insert(
                format!("{ns}:{stem}"),
                loot_modifier_loader::LootTableEntry::lazy(
                    data_dir.join(rel),
                    shared_predicates.clone(),
                ),
            );
        }
        counts.loot_tables += acc.loot_tables.len() - before;
    }

    if !advancement_entries.is_empty() {
        let parsed: Vec<(String, advancement_loader::DynamicAdvancementDefinition)> =
            advancement_entries
                .par_iter()
                .filter_map(|&(ns, stem, content)| {
                    let adv_id = format!("{ns}:{stem}");
                    let def =
                        advancement_loader::parse_advancement_definition(adv_id.clone(), content);
                    if def.is_none() {
                        warn!("Failed to parse advancement JSON at {ns}/advancement/{stem}.json");
                    }
                    def.map(|d| (adv_id, d))
                })
                .collect();
        let before = acc.advancements.len();
        for (id, def) in parsed {
            acc.advancements.insert(id, def);
        }
        counts.advancements += acc.advancements.len() - before;
    }

    if data_dir.is_dir()
        && let Ok(ns_entries) = fs::read_dir(&data_dir)
    {
        for ns_entry in ns_entries.flatten() {
            let ns_path = ns_entry.path();
            if !entry_is_dir(&ns_entry) {
                continue;
            }
            let namespace = ns_entry.file_name().to_string_lossy().to_string();
            // One listing answers every subfolder probe below; a stat per probe dominated pack loading.
            let subdirs = child_dirs(&ns_path);

            // Load functions
            for fn_sub in ["function", "functions"] {
                let fn_dir = ns_path.join(fn_sub);
                if subdirs.contains(fn_sub) {
                    let before = acc.functions.len();
                    function_loader::load_functions_from_dir(&namespace, &fn_dir, acc.functions);
                    counts.functions += acc.functions.len() - before;
                }
            }

            // Load tags
            let tags_dir = ns_path.join("tags");
            if subdirs.contains("tags") {
                function_loader::load_function_tags_from_dir(
                    &namespace,
                    &tags_dir,
                    acc.function_tags,
                );
                counts.tags += tag_loader::load_tags_from_dir(&namespace, &tags_dir, acc.tags);
            }
            // Load game test instances
            #[cfg(feature = "gametest")]
            {
                let test_instance_dir = ns_path.join("test_instance");
                if subdirs.contains("test_instance") {
                    counts.test_instances += load_test_instances_from_dir(
                        &namespace,
                        &test_instance_dir,
                        acc.test_instances,
                    );
                }
            }

            // Load damage types
            for dt_sub in ["damage_type", "damage_types"] {
                let dt_dir = ns_path.join(dt_sub);
                if subdirs.contains(dt_sub) {
                    counts.damage_types += damage_type_loader::load_damage_types_from_dir(
                        &namespace,
                        &dt_dir,
                        acc.damage_types,
                    );
                }
            }

            // Load context int providers
            for int_sub in ["context_int_provider", "context_int_providers"] {
                let provider_dir = ns_path.join(int_sub);
                if subdirs.contains(int_sub) {
                    counts.int_providers +=
                        context_provider_loader::load_context_providers_from_dir(
                            &namespace,
                            &provider_dir,
                            acc.context_int_providers,
                        );
                }
            }

            // Load context float providers
            for float_sub in ["context_float_provider", "context_float_providers"] {
                let provider_dir = ns_path.join(float_sub);
                if subdirs.contains(float_sub) {
                    counts.float_providers +=
                        context_provider_loader::load_context_providers_from_dir(
                            &namespace,
                            &provider_dir,
                            acc.context_float_providers,
                        );
                }
            }

            // Load predicates
            for pred_sub in ["predicate", "predicates"] {
                let pred_dir = ns_path.join(pred_sub);
                if subdirs.contains(pred_sub) {
                    counts.predicates += predicate_loader::load_predicates_from_dir(
                        &namespace,
                        &pred_dir,
                        acc.predicates,
                    );
                }
            }

            // Load item modifiers
            for im_sub in ["item_modifier", "item_modifiers"] {
                let im_dir = ns_path.join(im_sub);
                if subdirs.contains(im_sub) {
                    counts.item_modifiers += item_modifier_loader::load_item_modifiers_from_dir(
                        &namespace,
                        &im_dir,
                        acc.item_modifiers,
                    );
                }
            }

            // Load slot sources
            for ss_sub in ["slot_source", "slot_sources"] {
                let ss_dir = ns_path.join(ss_sub);
                if subdirs.contains(ss_sub) {
                    counts.slot_sources += slot_source_loader::load_slot_sources_from_dir(
                        &namespace,
                        &ss_dir,
                        acc.slot_sources,
                    );
                }
            }

            // Load structure templates
            for st_sub in ["structure", "structures"] {
                let st_dir = ns_path.join(st_sub);
                if subdirs.contains(st_sub) {
                    if let Some((structures, _, _)) = deferred_structures.as_mut() {
                        structures.push((namespace.clone(), st_dir));
                    } else {
                        counts.structures +=
                            structure_loader::load_structures_from_dir(&namespace, &st_dir);
                    }
                }
            }

            // Load worldgen template pools and processor lists
            let worldgen_dir = ns_path.join("worldgen");
            if subdirs.contains("worldgen") {
                let pool_dir = worldgen_dir.join("template_pool");
                if pool_dir.is_dir() {
                    if let Some((_, pools, _)) = deferred_structures.as_mut() {
                        pools.push((namespace.clone(), pool_dir));
                    } else {
                        counts.template_pools +=
                            structure_loader::load_template_pools_from_dir(&namespace, &pool_dir);
                    }
                }
                let proc_dir = worldgen_dir.join("processor_list");
                if proc_dir.is_dir() {
                    if let Some((_, _, procs)) = deferred_structures.as_mut() {
                        procs.push((namespace.clone(), proc_dir));
                    } else {
                        counts.processor_lists +=
                            structure_loader::load_processor_lists_from_dir(&namespace, &proc_dir);
                    }
                }
            }

            // Load dynamic registry entries (wolf_variant, cat_variant, frog_variant, instrument,
            // trim_material, trim_pattern, banner_pattern, decorated_pot_pattern, chat_type, etc.)
            counts.dynamic_registries += dynamic_registry_loader::load_dynamic_registries_from_ns(
                &namespace,
                &ns_path,
                acc.dynamic_registries,
                acc.dimension_definitions.as_deref_mut(),
            );

            // Load trade sets
            for ts_sub in ["trade_set", "trade_sets"] {
                let ts_dir = ns_path.join(ts_sub);
                if subdirs.contains(ts_sub) {
                    counts.trade_sets += trade_loader::load_trade_sets_from_dir(
                        &namespace,
                        &ts_dir,
                        &mut acc.trade_registry.trade_sets,
                    );
                }
            }

            // Load villager trades
            for vt_sub in ["villager_trade", "villager_trades"] {
                let vt_dir = ns_path.join(vt_sub);
                if subdirs.contains(vt_sub) {
                    counts.trades += trade_loader::load_trades_from_dir(
                        &namespace,
                        &vt_dir,
                        &mut acc.trade_registry.trades,
                    );
                }
            }

            // Load villager trade tags
            let tags_dir = ns_path.join("tags");
            if subdirs.contains("tags") {
                for vt_tag_sub in ["villager_trade", "villager_trades"] {
                    let vt_tag_dir = tags_dir.join(vt_tag_sub);
                    if vt_tag_dir.is_dir() {
                        counts.trade_tags += trade_loader::load_trade_tags_from_dir(
                            &namespace,
                            &vt_tag_dir,
                            &mut acc.trade_registry.trade_tags,
                        );
                    }
                }
            }
        }
    }
    // Files no loader asked for stay unread; drop them with the pack.
    PREFETCHED_JSON.with(|slot| *slot.borrow_mut() = None);

    counts
}

/// Whether a listed entry is a directory, following symlinks like `Path::is_dir`. The listing
/// already carries the type, so this avoids opening every entry on Windows.
fn entry_is_dir(entry: &fs::DirEntry) -> bool {
    match entry.file_type() {
        Ok(kind) if !kind.is_symlink() => kind.is_dir(),
        _ => entry.path().is_dir(),
    }
}

/// The names of the directories directly inside `dir`.
fn child_dirs(dir: &Path) -> HashSet<String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(entry_is_dir)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

#[must_use]
pub fn clone_registry_entry(entry: &RegistryEntryData) -> RegistryEntryData {
    RegistryEntryData {
        entry_id: entry.entry_id.clone(),
        data: entry.data.clone(),
    }
}

#[must_use]
pub fn merge_damage_type_entries<S: std::hash::BuildHasher>(
    vanilla_entries: &[RegistryEntryData],
    custom_entries: &HashMap<String, DamageTypeEntry, S>,
) -> Vec<RegistryEntryData> {
    if custom_entries.is_empty() {
        return vanilla_entries.iter().map(clone_registry_entry).collect();
    }

    let mut merged = Vec::with_capacity(vanilla_entries.len() + custom_entries.len());
    let mut overridden = std::collections::HashSet::new();

    for entry in vanilla_entries {
        let full_id = if entry.entry_id.contains(':') {
            entry.entry_id.clone()
        } else {
            format!("minecraft:{}", entry.entry_id)
        };

        if let Some(custom) = custom_entries
            .get(&full_id)
            .or_else(|| custom_entries.get(&entry.entry_id))
        {
            let mut reg_entry = custom.to_registry_entry();
            reg_entry.entry_id.clone_from(&entry.entry_id);
            merged.push(reg_entry);
            overridden.insert(full_id);
            overridden.insert(entry.entry_id.clone());
        } else {
            merged.push(clone_registry_entry(entry));
        }
    }

    let mut sorted_custom: Vec<&DamageTypeEntry> = custom_entries
        .values()
        .filter(|e| !overridden.contains(&e.id))
        .collect();
    sorted_custom.sort_by_key(|e| e.numeric_id);

    for custom in sorted_custom {
        merged.push(custom.to_registry_entry());
    }

    merged
}

// The JSON files of the pack being loaded on this thread, read ahead from the bundle.
thread_local! {
    static PREFETCHED_JSON: std::cell::RefCell<Option<HashMap<PathBuf, String>>> =
        const { std::cell::RefCell::new(None) };
}

fn read_json_file(path: impl AsRef<Path>) -> std::io::Result<String> {
    let path = path.as_ref();
    let prefetched = PREFETCHED_JSON.with(|slot| {
        slot.borrow_mut()
            .as_mut()
            .and_then(|files| files.remove(path))
    });
    let mut json = match prefetched {
        Some(json) => json,
        None => fs::read_to_string(path)?,
    };
    strip_json_bom(&mut json);
    Ok(json)
}

const JSON_BUNDLE_MAGIC: &[u8; 8] = b"MMDPBN02";
const JSON_BUNDLE_FILE: &str = ".datapack-json-bundle-v2";

fn is_loot_table_rel(rel: &str) -> bool {
    let mut parts = rel.splitn(3, '/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(_), Some("loot_table" | "loot_tables"), Some(_))
    )
}

struct BundleEntry {
    rel_start: usize,
    rel_end: usize,
    content_start: usize,
    content_end: usize,
}

struct PackJsonBundle {
    raw: Vec<u8>,
    entries: Vec<BundleEntry>,
}

impl PackJsonBundle {
    const fn empty() -> Self {
        Self {
            raw: Vec::new(),
            entries: Vec::new(),
        }
    }

    fn entry_strs(&self, entry: &BundleEntry) -> (&str, &str) {
        // Every slice was validated as UTF-8 when the bundle was parsed or built.
        let rel = std::str::from_utf8(&self.raw[entry.rel_start..entry.rel_end]).unwrap_or("");
        let content =
            std::str::from_utf8(&self.raw[entry.content_start..entry.content_end]).unwrap_or("");
        (rel, content)
    }

    fn decode(raw: Vec<u8>) -> Option<Self> {
        if raw.len() < 12 || &raw[..8] != JSON_BUNDLE_MAGIC {
            return None;
        }
        let count = u32::from_le_bytes(raw[8..12].try_into().ok()?) as usize;
        let mut entries = Vec::with_capacity(count);
        let mut cursor = 12usize;
        for _ in 0..count {
            let rel_len =
                u32::from_le_bytes(raw.get(cursor..cursor + 4)?.try_into().ok()?) as usize;
            cursor += 4;
            let rel_start = cursor;
            let rel_end = cursor.checked_add(rel_len)?;
            std::str::from_utf8(raw.get(rel_start..rel_end)?).ok()?;
            cursor = rel_end;

            let content_len =
                u32::from_le_bytes(raw.get(cursor..cursor + 4)?.try_into().ok()?) as usize;
            cursor += 4;
            let content_start = cursor;
            let content_end = cursor.checked_add(content_len)?;
            std::str::from_utf8(raw.get(content_start..content_end)?).ok()?;
            cursor = content_end;

            entries.push(BundleEntry {
                rel_start,
                rel_end,
                content_start,
                content_end,
            });
        }
        if cursor != raw.len() {
            return None;
        }
        Some(Self { raw, entries })
    }

    fn build_from_pairs(pairs: &[(String, String)]) -> Self {
        let total_bytes: usize = 12
            + pairs
                .iter()
                .map(|(rel, content)| 8 + rel.len() + content.len())
                .sum::<usize>();
        let mut raw = Vec::with_capacity(total_bytes);
        raw.extend_from_slice(JSON_BUNDLE_MAGIC);
        raw.extend_from_slice(&(pairs.len() as u32).to_le_bytes());
        let mut entries = Vec::with_capacity(pairs.len());
        for (rel, content) in pairs {
            raw.extend_from_slice(&(rel.len() as u32).to_le_bytes());
            let rel_start = raw.len();
            raw.extend_from_slice(rel.as_bytes());
            let rel_end = raw.len();
            raw.extend_from_slice(&(content.len() as u32).to_le_bytes());
            let content_start = raw.len();
            raw.extend_from_slice(content.as_bytes());
            let content_end = raw.len();
            entries.push(BundleEntry {
                rel_start,
                rel_end,
                content_start,
                content_end,
            });
        }
        Self { raw, entries }
    }
}

fn strip_json_ext(path: &str) -> &str {
    if path.len() >= 5 && path[path.len() - 5..].eq_ignore_ascii_case(".json") {
        &path[..path.len() - 5]
    } else {
        path
    }
}

fn is_content_addressed_pack(pack_path: &Path) -> bool {
    pack_path
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == ".cache")
}

/// Reads every JSON file below `data_dir` into a contiguous [`PackJsonBundle`].
/// Content-addressed mod cache directories (`mods/.cache/<id>-<hash>`) persist a single binary
/// bundle next to `data/` so warm boots read one file instead of thousands of small JSON files.
fn load_pack_json_bundle(pack_path: &Path, data_dir: &Path) -> PackJsonBundle {
    fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => collect(&path, files),
                Ok(kind)
                    if kind.is_file()
                        && path
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("json")) =>
                {
                    files.push(path);
                }
                _ => {}
            }
        }
    }

    let addressed = is_content_addressed_pack(pack_path);
    let bundle_path = pack_path.join(JSON_BUNDLE_FILE);
    if addressed
        && let Ok(raw) = fs::read(&bundle_path)
        && let Some(bundle) = PackJsonBundle::decode(raw)
    {
        return bundle;
    }
    if !data_dir.is_dir() {
        return PackJsonBundle::empty();
    }

    let mut files = Vec::new();
    collect(data_dir, &mut files);
    let mut pairs: Vec<(String, String)> = files
        .into_par_iter()
        .filter_map(|path| {
            let rel = path
                .strip_prefix(data_dir)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            let json = if is_loot_table_rel(&rel) {
                // Loot tables are parsed lazily on first lookup directly from disk.
                String::new()
            } else {
                let mut json = fs::read_to_string(&path).ok()?;
                strip_json_bom(&mut json);
                json
            };
            Some((rel, json))
        })
        .collect();
    pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let bundle = PackJsonBundle::build_from_pairs(&pairs);
    if addressed {
        let tmp_path = pack_path.join(format!("{JSON_BUNDLE_FILE}.tmp.{}", std::process::id()));
        if fs::write(&tmp_path, &bundle.raw).is_ok() {
            let _ = fs::rename(&tmp_path, &bundle_path);
        }
    }
    bundle
}

// Gson's `JsonReader` skips one leading byte order mark.
fn strip_json_bom(json: &mut String) {
    if json.starts_with('\u{feff}') {
        json.remove(0);
    }
}

/// Vanilla `PackSource` of the packs a world can select.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PackSource {
    BuiltIn,
    Feature,
    World,
}

impl PackSource {
    const fn should_add_automatically(self) -> bool {
        !matches!(self, Self::Feature)
    }
}

/// A vanilla `Pack` in `PackRepository.available`.
struct AvailablePack {
    id: String,
    source: PackSource,
    requested_features: Vec<&'static str>,
    /// Where the pack's files are, `None` for the built-in `vanilla` pack.
    path: Option<PathBuf>,
}

/// The flags of `requested` that `allowed` lacks, vanilla `FeatureFlags.printMissingFlags`.
fn missing_flags<S: AsRef<str>>(requested: &[&'static str], allowed: &[S]) -> Vec<&'static str> {
    requested
        .iter()
        .filter(|feature| !allowed.iter().any(|allowed| allowed.as_ref() == **feature))
        .copied()
        .collect()
}

/// Vanilla zip packs are `file/<name>.zip`. Pumpkin keeps them in `level.dat` but doesn't load
/// them.
// TODO: read and load zip data packs like vanilla `FilePackResources`.
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "vanilla `PackDetector` matches `.zip` case-sensitively"
)]
fn is_archive_pack(id: &str) -> bool {
    id.strip_prefix("file/")
        .is_some_and(|name| name.ends_with(".zip"))
}

fn is_world_archive_pack(world_path: &Path, id: &str) -> bool {
    is_archive_pack(id)
        && id
            .strip_prefix("file/")
            .is_some_and(|name| world_path.join("datapacks").join(name).is_file())
}

/// Vanilla `MinecraftServer.getSelectedPacks` with `disableInactive`: every available pack that
/// isn't selected, plus the zip packs `previous` disabled.
fn disabled_packs(
    world_path: &Path,
    available: &[AvailablePack],
    selected: &[String],
    previous: &[String],
) -> Vec<String> {
    let mut disabled: Vec<String> = available
        .iter()
        .map(|pack| &pack.id)
        .filter(|id| !selected.contains(id))
        .cloned()
        .collect();
    for id in previous {
        if !disabled.contains(id) && !selected.contains(id) && is_world_archive_pack(world_path, id)
        {
            disabled.push(id.clone());
        }
    }
    disabled
}

/// Older Pumpkin took flags from these pack names without saving `enabled_features`, so a
/// feature pack id, or its `file/` or `minecraft:` alias, in `DataPacks.Enabled` keeps its flags.
fn enable_legacy_pack_features(level: &mut LevelData, available: &[AvailablePack]) {
    for id in &level.data_packs.enabled {
        let name = legacy_pack_name(id);
        // Without the bundled pack, the name maps to its flag like it did in those versions, so
        // the saved flag brings the pack back once it's installed.
        let flags: Vec<&'static str> = legacy_feature_pack(id, available).map_or_else(
            || {
                feature_flags::ALL
                    .iter()
                    .copied()
                    .filter(|flag| flag.strip_prefix("minecraft:") == Some(name))
                    .collect()
            },
            |pack| pack.requested_features.clone(),
        );
        for flag in missing_flags(&flags, &level.enabled_features) {
            info!("Keeping feature {flag} that data pack {id} enabled in an older Pumpkin version");
            level.enabled_features.push(flag.to_owned());
        }
    }
}

/// The feature pack name in an older Pumpkin pack id.
fn legacy_pack_name(id: &str) -> &str {
    id.strip_prefix("file/")
        .or_else(|| id.strip_prefix("minecraft:"))
        .unwrap_or(id)
}

/// The feature pack an older Pumpkin pack id stood for.
fn legacy_feature_pack<'a>(id: &str, available: &'a [AvailablePack]) -> Option<&'a AvailablePack> {
    let name = legacy_pack_name(id);
    available
        .iter()
        .find(|pack| pack.source == PackSource::Feature && pack.id == name)
}

/// Vanilla `MinecraftServer.enableForcedFeaturePacks`: a saved flag no selected pack provides
/// selects the feature pack for it.
fn enable_forced_feature_packs(
    selected: &mut Vec<String>,
    forced: &[&'static str],
    available: &[AvailablePack],
) {
    let provided: Vec<&'static str> = available
        .iter()
        .filter(|pack| selected.contains(&pack.id))
        .flat_map(|pack| pack.requested_features.iter().copied())
        .collect();
    let mut missing = missing_flags(forced, &provided);
    for pack in available
        .iter()
        .filter(|pack| pack.source == PackSource::Feature)
    {
        if missing.is_empty() {
            break;
        }
        let flags = &pack.requested_features;
        if !flags.is_empty()
            && flags.iter().any(|flag| missing.contains(flag))
            && missing_flags(flags, forced).is_empty()
            && !selected.contains(&pack.id)
        {
            info!(
                "Found feature pack ('{}') for requested feature, forcing to enabled",
                pack.id
            );
            selected.push(pack.id.clone());
            missing.retain(|feature| !flags.contains(feature));
        }
    }
}

/// Vanilla `ServerPacksSource` feature packs: the bundled `data/minecraft/datapacks/*`. None
/// when the bundled assets are missing.
fn feature_packs() -> Vec<AvailablePack> {
    // The first copy of each pack wins, so an incomplete copy doesn't hide a later one.
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for dir in bundled_datapacks_dirs() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if path.join("pack.mcmeta").is_file() && !found.iter().any(|(known, _)| *known == id) {
                found.push((id, path));
            }
        }
    }
    let mut packs: Vec<AvailablePack> = found
        .into_iter()
        .filter_map(|(id, path)| {
            let requested_features = read_pack_features(&id, &path)?;
            Some(AvailablePack {
                id,
                source: PackSource::Feature,
                requested_features,
                path: Some(path),
            })
        })
        .collect();
    packs.sort_by(|a, b| a.id.cmp(&b.id));
    packs
}

/// Every pack a world can select, vanilla `PackRepository.available`, sorted by id like its
/// `TreeMap`. Unreadable ones are left out, with a warning when `warn_unreadable`.
fn available_packs(world_path: &Path, warn_unreadable: bool) -> Vec<AvailablePack> {
    let mut packs = vec![AvailablePack {
        id: DEFAULT_ENABLED_DATA_PACK.to_owned(),
        source: PackSource::BuiltIn,
        requested_features: Vec::new(),
        path: None,
    }];
    packs.extend(feature_packs());
    if let Ok(entries) = fs::read_dir(world_path.join("datapacks")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            // `PackDetector`: a folder is a pack only with a `pack.mcmeta`.
            if name.starts_with('.') || !path.join("pack.mcmeta").is_file() {
                continue;
            }
            let id = format!("file/{name}");
            let requested_features = if warn_unreadable {
                read_pack_features(&id, &path)
            } else {
                mcmeta_features(&path).ok()
            };
            if let Some(requested_features) = requested_features {
                packs.push(AvailablePack {
                    id,
                    source: PackSource::World,
                    requested_features,
                    path: Some(path),
                });
            }
        }
    }
    packs.sort_by(|a, b| a.id.cmp(&b.id));
    packs
}

/// Vanilla `commands.datapack.enable.no_flags`, which it uses for disabling as well.
fn no_flags_error(pack: &str, missing: &[&str]) -> String {
    format!(
        "Pack '{pack}' cannot be enabled, since required flags are not enabled in this world: {}!",
        missing.join(", ")
    )
}

/// Why vanilla `Pack.readPackMetadata` refuses a pack.
enum PackMetaError {
    /// No `pack.mcmeta` or no `pack` section in it.
    Missing,
    /// Unreadable or malformed metadata.
    Invalid(String),
    UnknownFeatures(Vec<String>),
}

/// Vanilla `FeatureFlagsMetadataSection` of a `pack.mcmeta`, `None` when vanilla can't load the
/// pack.
fn read_pack_features(pack_id: &str, pack_path: &Path) -> Option<Vec<&'static str>> {
    match mcmeta_features(pack_path) {
        Ok(features) => Some(features),
        Err(PackMetaError::Missing) => {
            warn!("Missing metadata in pack {pack_id}");
            None
        }
        Err(PackMetaError::Invalid(error)) => {
            warn!("Failed to read pack {pack_id} metadata: {error}");
            None
        }
        Err(PackMetaError::UnknownFeatures(unknown)) => {
            warn!("Failed to read pack {pack_id} metadata: unknown feature ids {unknown:?}");
            None
        }
    }
}

/// Bounds reading a `pack.mcmeta`, far above any real one.
const MAX_PACK_MCMETA_BYTES: u64 = 1024 * 1024;

/// The flags a `pack.mcmeta` requests; no `features` section requests none.
fn mcmeta_features(pack_path: &Path) -> Result<Vec<&'static str>, PackMetaError> {
    let file = match fs::File::open(pack_path.join("pack.mcmeta")) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(PackMetaError::Missing);
        }
        Err(error) => return Err(PackMetaError::Invalid(error.to_string())),
    };
    let mut content = String::new();
    file.take(MAX_PACK_MCMETA_BYTES + 1)
        .read_to_string(&mut content)
        .map_err(|error| PackMetaError::Invalid(error.to_string()))?;
    if content.len() as u64 > MAX_PACK_MCMETA_BYTES {
        return Err(PackMetaError::Invalid(format!(
            "pack.mcmeta is larger than {MAX_PACK_MCMETA_BYTES} bytes"
        )));
    }
    strip_json_bom(&mut content);
    let meta: serde_json::Value = serde_json::from_str(&content)
        .map_err(|error| PackMetaError::Invalid(error.to_string()))?;
    let meta = meta
        .as_object()
        .ok_or_else(|| PackMetaError::Invalid("pack.mcmeta is not a JSON object".to_owned()))?;
    let Some(pack) = meta.get("pack") else {
        return Err(PackMetaError::Missing);
    };
    // Vanilla `PackMetadataSection.FALLBACK_CODEC` needs only a `description` component, so a
    // bad format range alone doesn't reject the pack.
    // TODO: check the whole component, not just that it is a string, list or object.
    let has_description = pack
        .get("description")
        .is_some_and(|description| match description {
            serde_json::Value::String(_) | serde_json::Value::Object(_) => true,
            serde_json::Value::Array(parts) => !parts.is_empty(),
            _ => false,
        });
    if !has_description {
        return Err(PackMetaError::Invalid(
            "pack.description is missing or not a text component".to_owned(),
        ));
    }
    let Some(section) = meta.get("features") else {
        return Ok(Vec::new());
    };
    let requested = section
        .get("enabled")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| PackMetaError::Invalid("features.enabled is not a list".to_owned()))?;
    let mut features = Vec::new();
    let mut unknown = Vec::new();
    for id in requested {
        let id = id
            .as_str()
            .ok_or_else(|| PackMetaError::Invalid("feature id is not a string".to_owned()))?;
        let full = if id.contains(':') {
            id.to_owned()
        } else {
            format!("minecraft:{id}")
        };
        match feature_flags::ALL.iter().find(|flag| **flag == full) {
            Some(flag) => features.push(*flag),
            None => unknown.push(id.to_owned()),
        }
    }
    if unknown.is_empty() {
        Ok(features)
    } else {
        Err(PackMetaError::UnknownFeatures(unknown))
    }
}

struct ResourceFilter {
    namespace: Option<regex::Regex>,
    path: Option<regex::Regex>,
}

impl ResourceFilter {
    fn matches(&self, namespace: &str, path: &str) -> bool {
        self.namespace
            .as_ref()
            .is_none_or(|pattern| pattern.is_match(namespace))
            && self
                .path
                .as_ref()
                .is_none_or(|pattern| pattern.is_match(path))
    }

    fn matches_recipe(&self, id: &str) -> bool {
        let (namespace, name) = id.split_once(':').unwrap_or(("minecraft", id));
        self.matches(namespace, &format!("recipe/{name}.json"))
    }
}

fn read_resource_filters(pack_path: &Path) -> Vec<ResourceFilter> {
    let Ok(content) = read_json_file(pack_path.join("pack.mcmeta")) else {
        return Vec::new();
    };
    parse_resource_filters(&content, &pack_path.display().to_string())
}

fn parse_resource_filters(content: &str, label: &str) -> Vec<ResourceFilter> {
    #[derive(serde::Deserialize)]
    struct Pattern {
        namespace: Option<String>,
        path: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Filter {
        block: Vec<Pattern>,
    }
    #[derive(serde::Deserialize)]
    struct Metadata {
        filter: Option<Filter>,
    }

    let filters = (|| {
        let metadata: Metadata = serde_json::from_str(content).map_err(|err| err.to_string())?;
        metadata
            .filter
            .into_iter()
            .flat_map(|filter| filter.block)
            .map(|pattern| {
                let compile = |value: Option<String>| {
                    value
                        .map(|value| regex::Regex::new(&value))
                        .transpose()
                        .map_err(|err| err.to_string())
                };
                Ok(ResourceFilter {
                    namespace: compile(pattern.namespace)?,
                    path: compile(pattern.path)?,
                })
            })
            .collect::<Result<Vec<_>, String>>()
    })();
    match filters {
        Ok(filters) => filters,
        Err(error) => {
            warn!("Invalid resource filter in '{label}': {error}");
            Vec::new()
        }
    }
}

fn blocked_generated_recipes(filters: &[ResourceFilter]) -> HashSet<&'static str> {
    use pumpkin_data::recipes::{
        CRAFTING_RECIPE_IDS, CookingRecipeType, RECIPES_COOKING, RECIPES_STONECUTTING,
    };
    if filters.is_empty() {
        return HashSet::new();
    }
    CRAFTING_RECIPE_IDS
        .iter()
        .copied()
        .chain(RECIPES_COOKING.iter().map(|recipe| match recipe {
            CookingRecipeType::Blasting(recipe)
            | CookingRecipeType::Smelting(recipe)
            | CookingRecipeType::Smoking(recipe)
            | CookingRecipeType::CampfireCooking(recipe) => recipe.recipe_id,
        }))
        .chain(RECIPES_STONECUTTING.iter().map(|recipe| recipe.recipe_id))
        .filter(|id| filters.iter().any(|filter| filter.matches_recipe(id)))
        .collect()
}

fn read_pack_mcmeta(pack_path: &Path) -> (String, u32, Vec<KnownPackData>) {
    let mcmeta_path = pack_path.join("pack.mcmeta");
    let Ok(content) = read_json_file(mcmeta_path) else {
        return (String::new(), 61, Vec::new());
    };
    parse_pack_mcmeta(&content)
}

fn parse_pack_mcmeta(content: &str) -> (String, u32, Vec<KnownPackData>) {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(content) {
        let pack = val.get("pack");
        let description = pack
            .and_then(|p| p.get("description"))
            .map(|d| {
                d.as_str()
                    .map_or_else(|| d.to_string(), ToString::to_string)
            })
            .unwrap_or_default();
        let pack_format = pack
            .and_then(|p| {
                p.get("pack_format")
                    .or_else(|| p.get("max_format"))
                    .or_else(|| p.get("min_format"))
            })
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(pumpkin_data::game_version::DATA_PACK_FORMAT_MAJOR as u64)
            as u32;

        let mut known_packs = Vec::new();
        let parse_item = |item: &serde_json::Value| -> Option<KnownPackData> {
            let ns = item.get("namespace").and_then(serde_json::Value::as_str)?;
            let id = item.get("id").and_then(serde_json::Value::as_str)?;
            let ver = item.get("version").and_then(serde_json::Value::as_str)?;
            Some(KnownPackData {
                namespace: ns.to_string(),
                id: id.to_string(),
                version: ver.to_string(),
            })
        };

        if let Some(packs_array) = val.get("known_packs").and_then(serde_json::Value::as_array) {
            for item in packs_array {
                if let Some(kp) = parse_item(item) {
                    known_packs.push(kp);
                }
            }
        } else if let Some(item) = val.get("known_pack") {
            if let Some(kp) = parse_item(item) {
                known_packs.push(kp);
            }
        } else if let Some(pack_obj) = pack {
            if let Some(packs_array) = pack_obj
                .get("known_packs")
                .and_then(serde_json::Value::as_array)
            {
                for item in packs_array {
                    if let Some(kp) = parse_item(item) {
                        known_packs.push(kp);
                    }
                }
            } else if let Some(item) = pack_obj.get("known_pack")
                && let Some(kp) = parse_item(item)
            {
                known_packs.push(kp);
            }
        }

        return (description, pack_format, known_packs);
    }
    (String::new(), 61, Vec::new())
}

/// Keep the last definition of each datapack recipe id (highest pack priority).
/// Unnamed recipes remain independent.
fn resolve_recipe_overrides(
    recipes: Vec<TrackedRecipe>,
) -> (Vec<DynamicRecipe>, HashMap<String, RecipeOwner>) {
    let mut seen = HashSet::new();
    let mut owners = HashMap::new();
    let mut resolved = Vec::new();
    for entry in recipes.into_iter().rev() {
        if let Some(id) = entry.recipe_id() {
            if !seen.insert(id.to_owned()) {
                continue;
            }
            if let Some(owner) = entry.owner.as_ref() {
                owners.insert(id.to_owned(), owner.clone());
            }
        }
        resolved.push(entry.recipe);
    }
    resolved.reverse();
    (resolved, owners)
}

#[cfg(test)]
mod bundle_tests {
    use super::*;

    #[test]
    fn client_effect_tags_project_registered_vanilla_holders_and_keep_empty_names() {
        use pumpkin_data::effect::StatusEffect;
        let manager = DatapackManager::default();
        assert!(manager.network_mob_effect_tags().is_empty());
        {
            let mut all = manager
                .tags
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let category = all.entry("mob_effect".into()).or_default();
            for (name, json) in [
                (
                    "camp:base",
                    r#"{"values":["minecraft:poison","slowness",{"id":"camp:missing","required":false}]}"#,
                ),
                (
                    "camp:parent",
                    r##"{"values":["#camp:base","minecraft:weakness"],"remove":["minecraft:weakness"]}"##,
                ),
                (
                    "camp:empty",
                    r#"{"values":[{"id":"camp:none","required":false}]}"#,
                ),
            ] {
                tag_loader::insert_tag_json(name.into(), json, category);
            }
        }
        let sets = manager.network_mob_effect_tags();
        let mut held = vec![
            u16::from(StatusEffect::POISON.id),
            u16::from(StatusEffect::SLOWNESS.id),
        ];
        held.sort_unstable();
        assert_eq!(sets["camp:parent"], held);
        assert_eq!(sets["camp:base"], held);
        assert!(sets["camp:empty"].is_empty());
        assert!(!sets.contains_key("camp:unknown"));
    }

    #[test]
    fn pack_json_bundle_round_trip_and_corrupt_rejection() {
        let pairs = vec![
            (
                "create/recipe/shaft.json".to_string(),
                r#"{"type":"minecraft:crafting_shaped"}"#.to_string(),
            ),
            (
                "create/loot_table/blocks/shaft.json".to_string(),
                r#"{"pools":[]}"#.to_string(),
            ),
        ];
        let bundle = PackJsonBundle::build_from_pairs(&pairs);
        let decoded = PackJsonBundle::decode(bundle.raw.clone()).expect("valid bundle decodes");
        assert_eq!(decoded.entries.len(), 2);
        assert_eq!(
            decoded.entry_strs(&decoded.entries[0]),
            (pairs[0].0.as_str(), pairs[0].1.as_str())
        );
        assert_eq!(
            decoded.entry_strs(&decoded.entries[1]),
            (pairs[1].0.as_str(), pairs[1].1.as_str())
        );

        let mut bad_magic = bundle.raw.clone();
        bad_magic[0] ^= 0xff;
        assert!(PackJsonBundle::decode(bad_magic).is_none());

        let truncated = bundle.raw[..bundle.raw.len() - 3].to_vec();
        assert!(PackJsonBundle::decode(truncated).is_none());
    }

    #[test]
    fn encoded_known_packs_packets_match_fresh_and_invalidate_on_mutation() {
        let manager = DatapackManager::new();
        let mut custom = HashMap::new();
        custom.insert(
            "minecraft:painting_variant".to_string(),
            HashMap::from([(
                "test:cached_painting".to_string(),
                RegistryEntryData {
                    entry_id: "test:cached_painting".to_string(),
                    data: None,
                },
            )]),
        );
        let revision = manager.dynamic_registry_manager.revision();
        manager
            .dynamic_registry_manager
            .apply_custom_registries(custom, |_, _| {})
            .unwrap();
        assert_ne!(manager.dynamic_registry_manager.revision(), revision);
        let first = manager.encoded_known_packs_packets(false, true);
        let second = manager.encoded_known_packs_packets(false, true);
        assert!(Arc::ptr_eq(&first, &second));

        let version = pumpkin_data::packet::CURRENT_MC_VERSION;
        let synced = manager.get_all_synced_registries_for_known_packs(false);
        assert_eq!(first.len(), synced.len() + 1);
        for (idx, reg) in synced.iter().enumerate() {
            let expected = crate::net::java::JavaClient::serialize_packet_for_version(
                &pumpkin_protocol::java::client::config::CRegistryData::new(
                    &reg.registry_id,
                    &reg.registry_entries,
                ),
                version,
            )
            .expect("serialize CRegistryData");
            let prefix_len = expected.len().min(reg.registry_id.len() + 2);
            assert_eq!(first[idx].len(), expected.len());
            assert_eq!(&first[idx][..prefix_len], &expected[..prefix_len]);
        }

        let compact = manager.encoded_known_packs_packets(true, false);
        assert!(!Arc::ptr_eq(&first, &compact));
        assert!(compact[0].len() < first[0].len());

        let mut published = false;
        manager
            .dynamic_registry_manager
            .apply_custom_registries(HashMap::new(), |_, _| published = true)
            .unwrap();
        assert!(!published);
        let frozen = manager.encoded_known_packs_packets(false, true);
        assert!(Arc::ptr_eq(&first, &frozen));

        // A reload can still change tags. Re-encode the frozen registry IDs with
        // the new tag generation instead of accepting new IDs after login.
        let world = tempfile::tempdir().unwrap();
        manager.load_all(world.path(), &[], &RecipeManager::new());
        let after_mutation = manager.encoded_known_packs_packets(false, true);
        assert!(!Arc::ptr_eq(&first, &after_mutation));
        let marker = b"test:cached_painting";
        let has_marker = after_mutation
            .iter()
            .any(|pkt| pkt.windows(marker.len()).any(|w| w == marker));
        assert!(has_marker);
    }
}

#[cfg(test)]
mod registry_tests {
    #[test]
    fn reload_keeps_plugin_biome_raw_ids() {
        let world = tempfile::tempdir().unwrap();
        let pack = world.path().join("datapacks/biomes");
        std::fs::create_dir_all(pack.join("data/test/worldgen/biome")).unwrap();
        std::fs::write(pack.join("pack.mcmeta"), r#"{"pack":{"description":""}}"#).unwrap();
        std::fs::write(
            pack.join("data/test/worldgen/biome/added.json"),
            r#"{"temperature":0.5,"downfall":0.5,"has_precipitation":true,"effects":{"water_color":0},"carvers":[],"features":[]}"#,
        )
        .unwrap();

        let manager = super::DatapackManager::new();
        let recipes = super::RecipeManager::new();
        manager.load_all(world.path(), &[], &recipes);
        let registry = "minecraft:worldgen/biome";
        let plugin_id = manager
            .register_dynamic_registry_entry(registry, "plugin:kept".into(), Box::new([]), 255)
            .unwrap();

        manager.load_all(world.path(), &["file/biomes".to_owned()], &recipes);

        assert_eq!(
            manager.get_dynamic_registry_raw_id(registry, "plugin:kept"),
            Some(plugin_id)
        );
        assert_eq!(
            manager.get_dynamic_registry_raw_id(registry, "test:added"),
            None
        );
        assert!(
            manager
                .get_custom_registry_entry(registry, "test:added")
                .is_none()
        );
    }
}
