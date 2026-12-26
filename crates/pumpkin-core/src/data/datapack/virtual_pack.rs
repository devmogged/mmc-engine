//! Virtual (in-memory or archive-backed) datapack loading without extracting loose files to disk.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use crate::server::recipe::RecipeOwner;
use pumpkin_data::registry::RegistryEntryData;
use pumpkin_protocol::codec::recipe::DynamicRecipe;
use pumpkin_util::loot_table::DynamicLootTable;
use rayon::prelude::*;
use serde_json::Value;
use tracing::warn;

#[cfg(feature = "gametest")]
use super::test_loader;
use super::{
    PackContentAccumulators, PackContentCounts, TrackedRecipe, advancement_loader,
    context_provider_loader, damage_type_loader, dynamic_registry_loader, function_loader,
    loot_modifier_loader, parse_resource_filters, recipe_loader, strip_json_ext, structure_loader,
    tag_loader, trade_loader,
};

/// Namespaced inputs captured once for one built-in datapack load.
/// The engine does not resolve or read these provider inputs itself.
#[derive(Default)]
pub struct DatapackLoadMemo(HashMap<String, Option<Arc<[u8]>>>);

impl DatapackLoadMemo {
    /// Capture the first immutable bytes (or miss) for this provider-agreed key.
    pub fn capture_bytes(
        &mut self,
        key: &str,
        read: impl FnOnce() -> Option<Arc<[u8]>>,
    ) -> Option<Arc<[u8]>> {
        self.0.entry(key.to_owned()).or_insert_with(read).clone()
    }
}

/// An immutable pack-relative resource view.
///
/// This avoids extracting files such as `pack.mcmeta` and `data/<ns>/...`.
/// A registered source may supply a fresh immutable view for each load.
pub trait DatapackArchive: Send + Sync {
    /// Pin the immutable archive to parse and retain for this load and subsequent reads.
    /// Return None for static sources. A refreshing source must not mutate previously
    /// returned snapshots; on refresh failure it can return the last valid snapshot.
    fn snapshot_for_load(&self, _: &mut DatapackLoadMemo) -> Option<Arc<dyn DatapackArchive>> {
        None
    }

    /// Returns all pack-relative file paths using `/` separators (e.g. `data/mod/recipe/foo.json`).
    fn paths(&self) -> Vec<String>;

    /// Reads the raw bytes of one pack-relative file if present.
    fn read(&self, rel_path: &str) -> Option<Vec<u8>>;

    /// Bulk-reads all entries for parallel pack loading. Implementations backed by a single ZIP
    /// archive can override this to open the archive once and inflate entries in parallel.
    fn read_all(&self) -> Vec<(String, Vec<u8>)> {
        self.paths()
            .into_iter()
            .filter_map(|path| self.read(&path).map(|bytes| (path, bytes)))
            .collect()
    }
}

/// Global worldgen assets collected in parallel and registered in deterministic pack priority order.
#[derive(Default)]
pub(super) struct DeferredVirtualStructures {
    pub structures: Vec<(String, Vec<u8>)>,
    pub template_pools: Vec<(String, String)>,
    pub processor_lists: Vec<(String, String)>,
}

impl DeferredVirtualStructures {
    pub(super) fn register_all(self, counts: &mut PackContentCounts) {
        for (resource_id, bytes) in self.structures {
            structure_loader::register_structure_bytes(&resource_id, bytes);
            counts.structures += 1;
        }
        for (resource_id, json) in self.template_pools {
            if structure_loader::register_template_pool_json(&resource_id, &json) {
                counts.template_pools += 1;
            }
        }
        for (resource_id, json) in self.processor_lists {
            if structure_loader::register_processor_list_json(&resource_id, &json) {
                counts.processor_lists += 1;
            }
        }
    }
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn has_ext_ignore_case(path: &str, ext: &str) -> bool {
    path.len() > ext.len()
        && path.as_bytes()[path.len() - ext.len() - 1] == b'.'
        && path[path.len() - ext.len()..].eq_ignore_ascii_case(ext)
}

fn strip_ext_ignore_case<'a>(path: &'a str, ext: &str) -> &'a str {
    if has_ext_ignore_case(path, ext) {
        &path[..path.len() - ext.len() - 1]
    } else {
        path
    }
}

pub(super) fn load_virtual_pack_contents(
    pack_id: &str,
    files: &[(String, Vec<u8>)],
    acc: &mut PackContentAccumulators<'_>,
    deferred: &mut DeferredVirtualStructures,
    recipe_owner: Option<&RecipeOwner>,
) -> PackContentCounts {
    let mut counts = PackContentCounts::default();

    if let Some((_, raw)) = files.iter().find(|(path, _)| path == "pack.mcmeta")
        && let Ok(text) = std::str::from_utf8(raw)
    {
        let filters = parse_resource_filters(strip_bom(text), pack_id);
        if !filters.is_empty() {
            acc.recipes.retain(|recipe| {
                recipe
                    .recipe_id()
                    .is_none_or(|id| !filters.iter().any(|filter| filter.matches_recipe(id)))
            });
            acc.filters.extend(filters);
        }
    }

    let mut recipe_entries: Vec<(&str, &str, &str)> = Vec::new();
    let mut loot_table_entries: Vec<(&str, &str, &str)> = Vec::new();
    let mut advancement_entries: Vec<(&str, &str, &str)> = Vec::new();
    let mut predicate_map: HashMap<(&str, &str), &str> = HashMap::new();
    let mut other_entries: Vec<(&str, &str, &str, &[u8])> = Vec::new();

    for (path, bytes) in files {
        let Some(after_data) = path.strip_prefix("data/") else {
            continue;
        };
        let mut parts = after_data.splitn(3, '/');
        let (Some(ns), Some(cat), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if has_ext_ignore_case(rest, "json")
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            let content = strip_bom(text);
            let stem = strip_json_ext(rest);
            match cat {
                "recipe" | "recipes" => {
                    recipe_entries.push((ns, stem, content));
                    continue;
                }
                "loot_table" | "loot_tables" => {
                    loot_table_entries.push((ns, stem, content));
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
        other_entries.push((ns, cat, rest, bytes));
    }

    load_parallel_batches(
        &recipe_entries,
        &loot_table_entries,
        &advancement_entries,
        &predicate_map,
        acc,
        &mut counts,
        recipe_owner,
    );

    for (ns, cat, rest, bytes) in other_entries {
        route_other_entry(ns, cat, rest, bytes, acc, deferred, &mut counts);
    }

    counts
}

fn load_parallel_batches(
    recipe_entries: &[(&str, &str, &str)],
    loot_table_entries: &[(&str, &str, &str)],
    advancement_entries: &[(&str, &str, &str)],
    predicate_map: &HashMap<(&str, &str), &str>,
    acc: &mut PackContentAccumulators<'_>,
    counts: &mut PackContentCounts,
    recipe_owner: Option<&RecipeOwner>,
) {
    if !recipe_entries.is_empty() {
        let parsed: Vec<DynamicRecipe> = recipe_entries
            .par_iter()
            .filter_map(|&(ns, stem, content)| recipe_loader::parse_recipe(ns, stem, content))
            .collect();
        counts.recipes += parsed.len();
        acc.recipes
            .extend(parsed.into_iter().map(|recipe| TrackedRecipe {
                recipe,
                owner: recipe_owner.cloned(),
            }));
    }

    if !loot_table_entries.is_empty() {
        let parsed: Vec<(String, Arc<DynamicLootTable>)> = loot_table_entries
            .par_iter()
            .filter_map(|&(ns, stem, content)| {
                let table = pumpkin_util::loot_table::parser::parse_loot_table_with_predicates(
                    content,
                    &|name| {
                        let id = pumpkin_util::identifier::Identifier::parse(name).ok()?;
                        let (p_ns, p_path) = (id.namespace(), id.path());
                        if !Path::new(p_ns)
                            .components()
                            .chain(Path::new(p_path).components())
                            .all(|part| matches!(part, std::path::Component::Normal(_)))
                        {
                            return None;
                        }
                        predicate_map
                            .get(&(p_ns, p_path))
                            .and_then(|json| serde_json::from_str(json).ok())
                            .or_else(|| {
                                pumpkin_data::loot_table::get_loot_predicate(&format!(
                                    "{p_ns}:{p_path}"
                                ))
                                .cloned()
                            })
                    },
                )?;
                Some((format!("{ns}:{stem}"), Arc::new(table)))
            })
            .collect();
        let before = acc.loot_tables.len();
        for (id, table) in parsed {
            acc.loot_tables
                .insert(id, loot_modifier_loader::LootTableEntry::parsed(table));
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
}

fn route_other_entry(
    ns: &str,
    cat: &str,
    rest: &str,
    bytes: &[u8],
    acc: &mut PackContentAccumulators<'_>,
    deferred: &mut DeferredVirtualStructures,
    counts: &mut PackContentCounts,
) {
    if matches!(cat, "structure" | "structures") && has_ext_ignore_case(rest, "nbt") {
        let stem = strip_ext_ignore_case(rest, "nbt");
        deferred
            .structures
            .push((format!("{ns}:{stem}"), bytes.to_vec()));
        return;
    }

    if matches!(cat, "function" | "functions") && has_ext_ignore_case(rest, "mcfunction") {
        if let Ok(content) = std::str::from_utf8(bytes) {
            let stem = strip_ext_ignore_case(rest, "mcfunction");
            let before = acc.functions.len();
            acc.functions.insert(
                format!("{ns}:{stem}"),
                function_loader::parse_function_content(content),
            );
            counts.functions += acc.functions.len() - before;
        }
        return;
    }

    if !has_ext_ignore_case(rest, "json") {
        return;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return;
    };
    let content = strip_bom(text);
    let stem = strip_json_ext(rest);

    if cat == "tags" {
        route_tag_entry(ns, stem, content, acc, counts);
        return;
    }

    route_category_json(ns, cat, stem, content, acc, deferred, counts);
    route_dynamic_registry_json(ns, cat, stem, content, acc, counts);
}

fn route_tag_entry(
    ns: &str,
    stem: &str,
    content: &str,
    acc: &mut PackContentAccumulators<'_>,
    counts: &mut PackContentCounts,
) {
    let Some((raw_cat, tag_rest)) = stem.split_once('/') else {
        return;
    };
    if matches!(raw_cat, "function" | "functions")
        && let Ok(val) = serde_json::from_str::<Value>(content)
        && let Some(values_arr) = val.get("values").and_then(Value::as_array)
    {
        let list: Vec<String> = values_arr
            .iter()
            .filter_map(|v| v.as_str().map(ToString::to_string))
            .collect();
        acc.function_tags
            .entry(format!("{ns}:{tag_rest}"))
            .or_default()
            .extend(list);
    }

    if matches!(raw_cat, "villager_trade" | "villager_trades") {
        let before = acc.trade_registry.trade_tags.len();
        trade_loader::insert_trade_tag_json(
            ns,
            tag_rest.to_owned(),
            content,
            &mut acc.trade_registry.trade_tags,
        );
        counts.trade_tags += acc.trade_registry.trade_tags.len() - before;
    }

    let normalized = match raw_cat {
        "blocks" => "block",
        "items" => "item",
        "fluids" => "fluid",
        "entity_types" => "entity_type",
        "game_events" => "game_event",
        "functions" => "function",
        other => other,
    };

    let (category, tag_stem) = if normalized == "worldgen" {
        let Some((sub_cat, sub_rest)) = tag_rest.split_once('/') else {
            return;
        };
        (format!("worldgen/{sub_cat}"), sub_rest)
    } else {
        (normalized.to_owned(), tag_rest)
    };

    let category_map = acc.tags.entry(category).or_default();
    let before = category_map.len();
    tag_loader::insert_tag_json(format!("{ns}:{tag_stem}"), content, category_map);
    counts.tags += category_map.len() - before;
}

fn route_category_json(
    ns: &str,
    cat: &str,
    stem: &str,
    content: &str,
    acc: &mut PackContentAccumulators<'_>,
    deferred: &mut DeferredVirtualStructures,
    counts: &mut PackContentCounts,
) {
    match cat {
        #[cfg(feature = "gametest")]
        "test_instance" => match serde_json::from_str::<test_loader::TestInstance>(content) {
            Ok(instance) if instance.is_valid() => {
                let before = acc.test_instances.len();
                acc.test_instances.insert(format!("{ns}:{stem}"), instance);
                counts.test_instances += acc.test_instances.len() - before;
            }
            Ok(_) => warn!("Test instance '{ns}:{stem}' failed validation"),
            Err(error) => warn!("Failed to parse test instance '{ns}:{stem}': {error}"),
        },
        "damage_type" | "damage_types" => {
            if let Ok(def) =
                serde_json::from_str::<damage_type_loader::DamageTypeDefinition>(content)
            {
                let before = acc.damage_types.len();
                acc.damage_types.insert(format!("{ns}:{stem}"), def);
                counts.damage_types += acc.damage_types.len() - before;
            }
        }
        "context_int_provider" | "context_int_providers" => {
            if let Ok(val) = serde_json::from_str::<Value>(content) {
                let before = acc.context_int_providers.len();
                acc.context_int_providers.insert(
                    format!("{ns}:{stem}"),
                    context_provider_loader::json_value_to_nbt(&val),
                );
                counts.int_providers += acc.context_int_providers.len() - before;
            }
        }
        "context_float_provider" | "context_float_providers" => {
            if let Ok(val) = serde_json::from_str::<Value>(content) {
                let before = acc.context_float_providers.len();
                acc.context_float_providers.insert(
                    format!("{ns}:{stem}"),
                    context_provider_loader::json_value_to_nbt(&val),
                );
                counts.float_providers += acc.context_float_providers.len() - before;
            }
        }
        "predicate" | "predicates" => {
            if let Ok(val) = serde_json::from_str::<Value>(content) {
                acc.predicates.insert(format!("{ns}:{stem}"), val);
                counts.predicates += 1;
            }
        }
        "item_modifier" | "item_modifiers" => {
            if let Ok(val) = serde_json::from_str::<Value>(content) {
                acc.item_modifiers.insert(format!("{ns}:{stem}"), val);
                counts.item_modifiers += 1;
            }
        }
        "slot_source" | "slot_sources" => {
            if let Ok(val) = serde_json::from_str::<Value>(content) {
                acc.slot_sources.insert(format!("{ns}:{stem}"), val);
                counts.slot_sources += 1;
            }
        }
        "worldgen" => {
            if let Some(pool_stem) = stem.strip_prefix("template_pool/") {
                deferred
                    .template_pools
                    .push((format!("{ns}:{pool_stem}"), content.to_owned()));
            } else if let Some(proc_stem) = stem.strip_prefix("processor_list/") {
                deferred
                    .processor_lists
                    .push((format!("{ns}:{proc_stem}"), content.to_owned()));
            }
        }
        "trade_set" | "trade_sets" => {
            let before = acc.trade_registry.trade_sets.len();
            trade_loader::insert_trade_set_json(
                ns,
                stem.to_owned(),
                content,
                &mut acc.trade_registry.trade_sets,
            );
            counts.trade_sets += acc.trade_registry.trade_sets.len() - before;
        }
        "villager_trade" | "villager_trades" => {
            let before = acc.trade_registry.trades.len();
            trade_loader::insert_trade_json(
                ns,
                stem.to_owned(),
                content,
                &mut acc.trade_registry.trades,
            );
            counts.trades += acc.trade_registry.trades.len() - before;
        }
        _ => {}
    }
}

fn route_dynamic_registry_json(
    ns: &str,
    cat: &str,
    stem: &str,
    content: &str,
    acc: &mut PackContentAccumulators<'_>,
    counts: &mut PackContentCounts,
) {
    let mut parsed_value: Option<Option<Value>> = None;

    let mut matched_known = false;
    for &(registry_id, dir_names) in dynamic_registry_loader::DYNAMIC_REGISTRIES {
        for &dir_name in dir_names {
            let entry_stem = if let Some(("worldgen", sub)) = dir_name.split_once('/') {
                if cat == "worldgen" {
                    stem.strip_prefix(sub)
                        .and_then(|rest| rest.strip_prefix('/'))
                } else {
                    None
                }
            } else if cat == dir_name {
                Some(stem)
            } else {
                None
            };
            let Some(entry_stem) = entry_stem else {
                continue;
            };
            matched_known = true;
            let Some(val) = parsed_value
                .get_or_insert_with(|| serde_json::from_str::<Value>(content).ok())
                .as_ref()
            else {
                return;
            };
            let entry_id = format!("{ns}:{entry_stem}");
            let data = dynamic_registry_loader::json_to_registry_nbt_bytes(val);
            if registry_id == "minecraft:dimension"
                && let Some(defs) = acc.dimension_definitions.as_deref_mut()
            {
                defs.insert(entry_id.clone(), val.clone());
            }
            let registry_map = acc
                .dynamic_registries
                .entry(registry_id.to_owned())
                .or_default();
            let before = registry_map.len();
            registry_map.insert(
                entry_id.clone(),
                RegistryEntryData {
                    entry_id,
                    data: Some(data),
                },
            );
            counts.dynamic_registries += registry_map.len() - before;
        }
    }

    if matched_known || dynamic_registry_loader::EXCLUDED_REGISTRY_DIRS.contains(&cat) {
        return;
    }

    let (reg_id, entry_stem) = if cat == "worldgen" {
        let Some((sub_name, sub_stem)) = stem.split_once('/') else {
            return;
        };
        (format!("{ns}:worldgen/{sub_name}"), sub_stem)
    } else {
        (format!("{ns}:{cat}"), stem)
    };
    let Some(val) = parsed_value
        .get_or_insert_with(|| serde_json::from_str::<Value>(content).ok())
        .as_ref()
    else {
        return;
    };
    let entry_id = format!("{ns}:{entry_stem}");
    let data = dynamic_registry_loader::json_to_registry_nbt_bytes(val);
    let registry_map = acc.dynamic_registries.entry(reg_id).or_default();
    let before = registry_map.len();
    registry_map.insert(
        entry_id.clone(),
        RegistryEntryData {
            entry_id,
            data: Some(data),
        },
    );
    counts.dynamic_registries += registry_map.len() - before;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::datapack::{DatapackManager, LoadedDatapack};
    use std::collections::BTreeMap;

    struct MemoryArchive(BTreeMap<String, Vec<u8>>);

    impl DatapackArchive for MemoryArchive {
        fn paths(&self) -> Vec<String> {
            self.0.keys().cloned().collect()
        }

        fn read(&self, rel_path: &str) -> Option<Vec<u8>> {
            self.0.get(rel_path).cloned()
        }
    }

    fn sample_archive() -> Arc<MemoryArchive> {
        let mut files = BTreeMap::new();
        files.insert(
            "pack.mcmeta".to_owned(),
            br#"{"pack":{"pack_format":61,"description":"Virtual Test"}}"#.to_vec(),
        );
        files.insert(
            "data/vtest/recipe/ingot.json".to_owned(),
            br#"{"type":"minecraft:crafting_shapeless","ingredients":["minecraft:stick"],"result":{"id":"minecraft:iron_ingot","count":1}}"#.to_vec(),
        );
        files.insert(
            "data/vtest/tags/item/custom.json".to_owned(),
            br#"{"replace":false,"values":["minecraft:iron_ingot"]}"#.to_vec(),
        );
        files.insert(
            "data/vtest/tags/worldgen/biome/special.json".to_owned(),
            br#"{"values":["minecraft:plains"]}"#.to_vec(),
        );
        files.insert(
            "data/vtest/function/hello.mcfunction".to_owned(),
            b"# comment\n/say hi\n".to_vec(),
        );
        files.insert(
            "data/vtest/tags/function/load.json".to_owned(),
            br#"{"values":["vtest:hello"]}"#.to_vec(),
        );
        files.insert(
            "data/vtest/predicate/always.json".to_owned(),
            br#"{"condition":"minecraft:weather_check","raining":false}"#.to_vec(),
        );
        files.insert(
            "data/vtest/loot_table/chest.json".to_owned(),
            br#"{"pools":[{"rolls":1,"entries":[{"type":"minecraft:item","name":"minecraft:diamond"}]}]}"#.to_vec(),
        );
        files.insert(
            "data/vtest/jukebox_song/tune.json".to_owned(),
            br#"{"comparator_output":1,"description":"tune","length_in_seconds":10.0,"sound_event":"minecraft:music_disc.13"}"#.to_vec(),
        );
        Arc::new(MemoryArchive(files))
    }

    #[test]
    fn virtual_pack_matches_directory_pack_loading() {
        let archive = sample_archive();
        let loaded = LoadedDatapack {
            id: "mod/vtest".to_owned(),
            name: "mod/vtest".to_owned(),
            description: "Virtual Test".to_owned(),
            pack_format: 61,
            root_path: std::path::PathBuf::new(),
            archive: Some(archive.clone()),
            recipe_count: 1,
            function_count: 1,
            known_packs: Vec::new(),
        };
        assert_eq!(
            loaded.read_to_string("data/vtest/function/hello.mcfunction"),
            Some("# comment\n/say hi\n".to_owned())
        );
        assert!(
            loaded
                .list_under("data/vtest/recipe/")
                .contains(&"data/vtest/recipe/ingot.json".to_owned())
        );

        let mut recipes = Vec::new();
        let mut functions = HashMap::new();
        let mut function_tags = HashMap::new();
        #[cfg(feature = "gametest")]
        let mut test_instances = test_loader::TestInstanceRegistry::new();
        let mut damage_types = HashMap::new();
        let mut context_int_providers = context_provider_loader::ContextProviderRegistry::new();
        let mut context_float_providers = context_provider_loader::ContextProviderRegistry::new();
        let mut loot_tables = HashMap::new();
        let mut dynamic_registries = HashMap::new();
        let mut trade_registry = trade_loader::TradeRegistry::default();
        let mut advancements = HashMap::new();
        let mut predicates = HashMap::new();
        let mut item_modifiers = HashMap::new();
        let mut slot_sources = HashMap::new();
        let mut tags = HashMap::new();

        let mut acc = PackContentAccumulators {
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
            dimension_definitions: None,
            trade_registry: &mut trade_registry,
            advancements: &mut advancements,
            predicates: &mut predicates,
            item_modifiers: &mut item_modifiers,
            slot_sources: &mut slot_sources,
            tags: &mut tags,
        };
        let mut deferred = DeferredVirtualStructures::default();
        let all = archive.read_all();
        let counts = load_virtual_pack_contents("mod/vtest", &all, &mut acc, &mut deferred, None);
        assert_eq!(counts.recipes, 1);
        assert_eq!(counts.loot_tables, 1);
        assert_eq!(counts.functions, 1);
        assert_eq!(counts.predicates, 1);
        assert_eq!(counts.tags, 3);
        assert_eq!(
            functions.get("vtest:hello"),
            Some(&vec!["say hi".to_owned()])
        );
        assert_eq!(
            function_tags.get("vtest:load"),
            Some(&vec!["vtest:hello".to_owned()])
        );
        assert!(
            tags.get("item")
                .and_then(|m| m.get("vtest:custom"))
                .is_some()
        );
        assert!(
            tags.get("worldgen/biome")
                .and_then(|m| m.get("vtest:special"))
                .is_some()
        );
        assert!(
            dynamic_registries
                .get("minecraft:jukebox_song")
                .and_then(|m| m.get("vtest:tune"))
                .is_some()
        );
        let _ = DatapackManager::new();
    }
    fn with_recipe_acc<T>(check: impl FnOnce(&mut PackContentAccumulators<'_>) -> T) -> T {
        let mut recipes = Vec::new();
        let mut functions = HashMap::new();
        let mut function_tags = HashMap::new();
        #[cfg(feature = "gametest")]
        let mut test_instances = test_loader::TestInstanceRegistry::new();
        let mut damage_types = HashMap::new();
        let mut context_int_providers = context_provider_loader::ContextProviderRegistry::new();
        let mut context_float_providers = context_provider_loader::ContextProviderRegistry::new();
        let mut loot_tables = HashMap::new();
        let mut dynamic_registries = HashMap::new();
        let mut trade_registry = trade_loader::TradeRegistry::default();
        let mut advancements = HashMap::new();
        let mut predicates = HashMap::new();
        let mut item_modifiers = HashMap::new();
        let mut slot_sources = HashMap::new();
        let mut tags = HashMap::new();

        let mut acc = PackContentAccumulators {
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
            dimension_definitions: None,
            trade_registry: &mut trade_registry,
            advancements: &mut advancements,
            predicates: &mut predicates,
            item_modifiers: &mut item_modifiers,
            slot_sources: &mut slot_sources,
            tags: &mut tags,
        };
        check(&mut acc)
    }

    fn owned_archive(
        recipes: &[(&str, &str)],
        owner: &RecipeOwner,
    ) -> (String, crate::data::datapack::BuiltinPackSource) {
        let files = recipes
            .iter()
            .map(|(name, json)| {
                (
                    format!("data/vtest/recipe/{name}.json"),
                    json.as_bytes().to_vec(),
                )
            })
            .collect();
        // Reusing the display id deliberately cannot confer another token's ownership.
        (
            "mod/same_name".to_owned(),
            crate::data::datapack::BuiltinPackSource::Archive {
                archive: Arc::new(MemoryArchive(files)),
                recipe_owner: Some(owner.clone()),
            },
        )
    }

    fn install_catalog(
        manager: &crate::server::recipe::RecipeManager,
        acc: &PackContentAccumulators<'_>,
    ) {
        let (recipes, owners) =
            crate::data::datapack::resolve_recipe_overrides(acc.recipes.clone());
        let blocked = crate::data::datapack::blocked_generated_recipes(&acc.filters);
        manager.set_datapack_recipes_with_owners(recipes, blocked, owners);
    }

    fn result_id<'a>(
        snapshot: &'a crate::server::recipe::RecipeOriginSnapshot,
        key: &str,
    ) -> Option<&'a str> {
        snapshot.recipes().iter().find_map(|recipe| {
            use pumpkin_protocol::codec::recipe::OwnedCraftingRecipe;
            match recipe {
                DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
                    recipe_id: Some(id),
                    result,
                    ..
                }) if id.as_ref() == key => Some(result.item_id.as_ref()),
                _ => None,
            }
        })
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn winning_recipe_ownership_follows_actual_archive_priority_and_world_filters()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::data::datapack::{load_builtin_datapacks_from, load_pack_contents};
        use crate::server::recipe::RecipeManager;

        const IRON: &str = r#"{"type":"minecraft:crafting_shapeless","ingredients":["minecraft:stick"],"result":{"id":"minecraft:iron_ingot","count":1}}"#;
        const GOLD: &str = r#"{"type":"minecraft:crafting_shapeless","ingredients":["minecraft:stick"],"result":{"id":"minecraft:gold_ingot","count":1}}"#;
        const DIAMOND: &str = r#"{"type":"minecraft:crafting_shapeless","ingredients":["minecraft:stick"],"result":{"id":"minecraft:diamond","count":1}}"#;

        let first = RecipeOwner::new();
        let second = RecipeOwner::new();
        assert!(!first.same(&second));

        // Exercise the actual single built-in fast path.
        with_recipe_acc(|acc| {
            let manager = RecipeManager::new();
            let mut loaded = Vec::new();
            load_builtin_datapacks_from(
                vec![owned_archive(&[("ingot", IRON)], &first)],
                acc,
                &mut loaded,
            );
            assert_eq!(loaded.len(), 1);
            install_catalog(&manager, acc);
            let snapshot = manager.recipe_origin_snapshot();
            assert_eq!(
                result_id(&snapshot, "vtest:ingot"),
                Some("minecraft:iron_ingot")
            );
            assert!(snapshot.owned_by("vtest:ingot", &first));
            assert!(!snapshot.owned_by("vtest:ingot", &second));
        });

        // Exercise the real parallel built-in parse + ordered merge and then
        // a real higher-priority world directory. No global registration state.
        with_recipe_acc(|acc| {
            let manager = RecipeManager::new();
            let mut loaded = Vec::new();
            load_builtin_datapacks_from(
                vec![
                    owned_archive(
                        &[("ingot", IRON), ("retained", IRON), ("filterable", IRON)],
                        &first,
                    ),
                    owned_archive(&[("ingot", GOLD), ("retained", "not-json")], &second),
                ],
                acc,
                &mut loaded,
            );
            assert_eq!(loaded.len(), 2);
            install_catalog(&manager, acc);
            let old = manager.recipe_origin_snapshot();
            assert_eq!(result_id(&old, "vtest:ingot"), Some("minecraft:gold_ingot"));
            assert!(old.owned_by("vtest:ingot", &second));
            assert!(!old.owned_by("vtest:ingot", &first));
            assert!(old.owned_by("vtest:retained", &first));
            assert!(old.owned_by("vtest:filterable", &first));

            let world_pack = tempfile::tempdir()?;
            let recipe_dir = world_pack.path().join("data/vtest/recipe");
            std::fs::create_dir_all(&recipe_dir)?;
            std::fs::write(recipe_dir.join("ingot.json"), DIAMOND)?;
            std::fs::write(
                world_pack.path().join("pack.mcmeta"),
                r#"{"pack":{"pack_format":61,"description":"world override"},"filter":{"block":[{"namespace":"vtest","path":"recipe/filterable.json"},{"namespace":"minecraft","path":"recipe/.*"}]}}"#,
            )?;
            assert_eq!(load_pack_contents(world_pack.path(), acc).recipes, 1);
            install_catalog(&manager, acc);
            let world = manager.recipe_origin_snapshot();
            assert!(world.revision() > old.revision());
            assert!(old.blocked_vanilla().is_none());
            assert!(world.blocked_vanilla().is_some_and(|keys| !keys.is_empty()));
            assert_eq!(result_id(&world, "vtest:ingot"), Some("minecraft:diamond"));
            assert!(!world.owned_by("vtest:ingot", &first));
            assert!(!world.owned_by("vtest:ingot", &second));
            assert!(world.owned_by("vtest:retained", &first));
            assert!(result_id(&world, "vtest:filterable").is_none());
            assert!(!world.owned_by("vtest:filterable", &first));
            // The old receipt is immutable and not a fresh ownership query.
            assert!(old.owned_by("vtest:ingot", &second));
            assert_eq!(result_id(&old, "vtest:ingot"), Some("minecraft:gold_ingot"));

            let external = recipe_loader::parse_recipe("vtest", "retained", GOLD)
                .ok_or("missing valid direct external recipe")?;
            manager.add_recipes([external]);
            let after_add = manager.recipe_origin_snapshot();
            assert!(after_add.revision() > world.revision());
            assert!(!after_add.owned_by("vtest:retained", &first));
            assert!(world.owned_by("vtest:retained", &first));
            assert_eq!(after_add.blocked_vanilla(), world.blocked_vanilla());

            install_catalog(&manager, acc);
            assert!(
                manager
                    .recipe_origin_snapshot()
                    .owned_by("vtest:retained", &first)
            );
            manager.clear();
            let empty = manager.recipe_origin_snapshot();
            assert!(empty.recipes().is_empty());
            assert!(!empty.owned_by("vtest:retained", &first));
            assert!(empty.blocked_vanilla().is_none());
            Ok(())
        })
    }

    #[test]
    fn direct_recipe_additions_revoke_only_the_existing_wire_key_aliases()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::server::recipe::RecipeManager;
        use pumpkin_protocol::codec::recipe::OwnedCraftingRecipe;

        const JSON: &str = r#"{"type":"minecraft:crafting_shapeless","ingredients":["minecraft:stick"],"result":{"id":"minecraft:iron_ingot","count":1}}"#;
        let owner = RecipeOwner::new();
        let manager = RecipeManager::new();
        let vanilla = recipe_loader::parse_recipe("minecraft", "owned", JSON)
            .ok_or("missing vanilla recipe")?;
        let managed = recipe_loader::parse_recipe("vtest", "retained", JSON)
            .ok_or("missing managed recipe")?;
        let other = recipe_loader::parse_recipe("vtest", "other", JSON)
            .ok_or("missing unrelated recipe")?;
        manager.set_datapack_recipes_with_owners(
            vec![vanilla.clone(), managed, other],
            std::collections::HashSet::new(),
            ["minecraft:owned", "vtest:retained", "vtest:other"]
                .into_iter()
                .map(|key| (key.to_owned(), owner.clone()))
                .collect(),
        );
        let before = manager.recipe_origin_snapshot();
        assert!(before.owned_by("minecraft:owned", &owner));
        assert!(before.owned_by("vtest:retained", &owner));

        // Direct plugin APIs need not pass through the canonical loader.
        let mut unqualified = vanilla;
        let DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless { recipe_id, .. }) =
            &mut unqualified
        else {
            return Err("expected a shapeless recipe".into());
        };
        *recipe_id = Some("owned".into());
        manager.add_recipe(unqualified);
        assert!(
            !manager
                .recipe_origin_snapshot()
                .owned_by("minecraft:owned", &owner)
        );
        assert!(before.owned_by("minecraft:owned", &owner));

        let malformed = recipe_loader::parse_recipe("minecraft", "vtest:retained", JSON)
            .ok_or("missing synthetic malformed alias")?;
        manager.add_recipe(malformed);
        let after = manager.recipe_origin_snapshot();
        assert!(!after.owned_by("vtest:retained", &owner));
        assert!(after.owned_by("vtest:other", &owner));
        assert!(before.owned_by("vtest:retained", &owner));
        Ok(())
    }
}
