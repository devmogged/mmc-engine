//! Ordered additive loot tables from NeoForge-compatible datapacks.
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use pumpkin_util::{identifier::Identifier, loot_table::DynamicLootTable};
use serde::Deserialize;

use super::LoadedDatapack;
use crate::world::loot::LootTableHandle;

#[derive(Deserialize)]
struct ModifierList {
    #[serde(default)]
    replace: bool,
    entries: Vec<String>,
}

#[derive(Deserialize)]
struct Modifier {
    #[serde(rename = "type")]
    kind: String,
    conditions: Vec<Condition>,
    table: String,
}

#[derive(Deserialize)]
struct Condition {
    condition: String,
    loot_table_id: String,
}

/// The supported modifier subset is deliberately strict: a single loot table
/// identity condition and an additive table. Unsupported conditions must never
/// be treated as unconditional drops.
pub(super) fn load(packs: &[LoadedDatapack]) -> HashMap<String, Vec<String>> {
    let mut entries = Vec::new();
    for pack in packs {
        let path = pack
            .root_path
            .join("data/neoforge/loot_modifiers/global_loot_modifiers.json");
        let Ok(json) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(list) = serde_json::from_str::<ModifierList>(&json) else {
            tracing::warn!("Invalid loot modifier list {}", path.display());
            continue;
        };
        if list.replace {
            entries.clear();
        }
        for entry in list.entries {
            if let Some(entry) = normalized(&entry) {
                entries.retain(|old| old != &entry);
                entries.push(entry);
            } else {
                tracing::warn!("Invalid loot modifier id {entry}");
            }
        }
    }

    let mut additions = HashMap::<String, Vec<String>>::new();
    for entry in entries {
        let Some((namespace, path)) = safe_id(&entry) else {
            tracing::warn!("Invalid loot modifier id {entry}");
            continue;
        };
        // Later enabled packs override the modifier definition itself.
        let file = packs.iter().rev().find_map(|pack| {
            let file = pack
                .root_path
                .join("data")
                .join(namespace)
                .join("loot_modifiers")
                .join(format!("{path}.json"));
            file.is_file().then_some(file)
        });
        let modifier = file
            .and_then(|file| fs::read_to_string(file).ok())
            .and_then(|json| serde_json::from_str::<Modifier>(&json).ok());
        let Some(modifier) = modifier else {
            tracing::warn!("Missing or unsupported loot modifier {entry}");
            continue;
        };
        let [condition] = modifier.conditions.as_slice() else {
            tracing::warn!("Unsupported loot modifier conditions for {entry}");
            continue;
        };
        if modifier.kind != "neoforge:add_table" || condition.condition != "neoforge:loot_table_id"
        {
            tracing::warn!("Unsupported loot modifier {entry}");
            continue;
        }
        let (Some(target), Some(table)) = (
            normalized(&condition.loot_table_id),
            normalized(&modifier.table),
        ) else {
            tracing::warn!("Invalid loot table reference in modifier {entry}");
            continue;
        };
        additions.entry(target).or_default().push(table);
    }
    additions
}

fn safe_id(value: &str) -> Option<(&str, &str)> {
    let id = Identifier::parse(value).ok()?;
    // Identifier owns its strings, so validate the original slices too.
    let (namespace, path) = value.split_once(':').unwrap_or(("minecraft", value));
    if id.namespace() != namespace
        || id.path() != path
        || !Path::new(namespace)
            .components()
            .chain(Path::new(path).components())
            .all(|part| matches!(part, std::path::Component::Normal(_)))
        || namespace.is_empty()
        || path.is_empty()
    {
        return None;
    }
    Some((namespace, path))
}

fn normalized(value: &str) -> Option<String> {
    let (namespace, path) = safe_id(value)?;
    Some(format!("{namespace}:{path}"))
}

pub(super) type SharedPredicates = Arc<HashMap<(String, String), String>>;

pub(super) enum LootTableEntry {
    Parsed(Arc<DynamicLootTable>),
    Lazy {
        path: PathBuf,
        predicates: Option<SharedPredicates>,
        parsed: OnceLock<Option<Arc<DynamicLootTable>>>,
    },
}

impl LootTableEntry {
    pub(super) const fn parsed(table: Arc<DynamicLootTable>) -> Self {
        Self::Parsed(table)
    }

    pub(super) const fn lazy(path: PathBuf, predicates: Option<SharedPredicates>) -> Self {
        Self::Lazy {
            path,
            predicates,
            parsed: OnceLock::new(),
        }
    }

    fn resolve(&self) -> Option<Arc<DynamicLootTable>> {
        match self {
            Self::Parsed(table) => Some(Arc::clone(table)),
            Self::Lazy {
                path,
                predicates,
                parsed,
            } => parsed
                .get_or_init(|| {
                    let content = super::read_json_file(path).ok()?;
                    let table = pumpkin_util::loot_table::parser::parse_loot_table_with_predicates(
                        &content,
                        &|name| {
                            let id = Identifier::parse(name).ok()?;
                            let (p_ns, p_path) = (id.namespace(), id.path());
                            if !Path::new(p_ns)
                                .components()
                                .chain(Path::new(p_path).components())
                                .all(|part| matches!(part, std::path::Component::Normal(_)))
                            {
                                return None;
                            }
                            predicates
                                .as_ref()
                                .and_then(|map| map.get(&(p_ns.to_owned(), p_path.to_owned())))
                                .and_then(|json| serde_json::from_str(json).ok())
                                .or_else(|| {
                                    pumpkin_data::loot_table::get_loot_predicate(&format!(
                                        "{p_ns}:{p_path}"
                                    ))
                                    .cloned()
                                })
                        },
                    )?;
                    Some(Arc::new(table))
                })
                .clone(),
        }
    }
}

#[derive(Default)]
pub(super) struct LootRegistry {
    pub tables: HashMap<String, LootTableEntry>,
    pub additions: HashMap<String, Vec<String>>,
}

impl LootRegistry {
    fn raw(&self, key: &str) -> Option<LootTableHandle> {
        self.tables
            .get(key)
            .and_then(LootTableEntry::resolve)
            .map(LootTableHandle::Dynamic)
            .or_else(|| pumpkin_data::loot_table::get_loot_table(key).map(LootTableHandle::Dynamic))
    }

    pub fn get(&self, key: &str) -> Option<LootTableHandle> {
        let full_key = if key.contains(':') {
            key.to_owned()
        } else {
            format!("minecraft:{key}")
        };
        let base = self
            .raw(&full_key)
            .or_else(|| self.raw(key))?
            .named(full_key.clone());
        let additions = self
            .additions
            .get(&full_key)
            .into_iter()
            .flatten()
            .filter_map(|table| self.raw(table).map(|handle| handle.named(table.clone())))
            .collect::<Vec<_>>();
        Some(base.with_additions(additions))
    }
}
