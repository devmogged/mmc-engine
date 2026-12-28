use std::collections::HashMap;
use std::fs;
use std::path::Path;

use pumpkin_data::item::Item;
use pumpkin_data::tag::{
    RegistryKey, get_block_tag_definition, get_item_tag_definition, get_latest_map, get_tag_ids,
    get_tag_references,
};
use pumpkin_data::{Block, BlockId};
use serde::Deserialize;

pub(crate) fn advancement_item_tag_contains(name: &str, id: u16) -> bool {
    let full_name;
    let name = if name.contains(':') {
        name
    } else {
        full_name = format!("minecraft:{name}");
        &full_name
    };
    pumpkin_data::tag_overlay::item_tag_contains(name, id)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DynamicTagEntry {
    pub id: String,
    pub values: Vec<String>,
    /// Removal entries at their position in the merged additions.
    pub removals: Vec<(usize, String)>,
    /// A pack set `replace`, so lower packs and the generated vanilla entries don't count.
    pub replace: bool,
}

impl DynamicTagEntry {
    /// Packs contribute additions followed by removals, in pack priority order.
    pub fn operations(&self) -> impl Iterator<Item = (&str, bool)> {
        let mut values = self.values.iter().enumerate().peekable();
        let mut removals = self.removals.iter().peekable();
        std::iter::from_fn(move || {
            if removals.peek().is_some_and(|(position, _)| {
                values.peek().is_none_or(|(index, _)| position <= index)
            }) {
                removals.next().map(|(_, value)| (value.as_str(), true))
            } else {
                values.next().map(|(_, value)| (value.as_str(), false))
            }
        })
    }
}

#[derive(Deserialize, Debug)]
struct RawTagFile {
    #[serde(default)]
    replace: bool,
    #[serde(default)]
    values: Vec<RawTagValue>,
    #[serde(default)]
    remove: Vec<RawTagValue>,
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum RawTagValue {
    String(String),
    Object { id: String },
}

pub fn load_tags_from_dir<S1: std::hash::BuildHasher + Default, S2: std::hash::BuildHasher>(
    namespace: &str,
    tags_dir: &Path,
    tags: &mut HashMap<String, HashMap<String, DynamicTagEntry, S1>, S2>,
) -> usize {
    let mut total_loaded = 0;
    let Ok(entries) = fs::read_dir(tags_dir) else {
        return 0;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !super::entry_is_dir(&entry) {
            continue;
        }

        let cat_name = entry.file_name().to_string_lossy().to_string();
        // Packs older than 1.21 use plural folder names.
        let cat_name = match cat_name.as_str() {
            "blocks" => "block".to_owned(),
            "items" => "item".to_owned(),
            "fluids" => "fluid".to_owned(),
            "entity_types" => "entity_type".to_owned(),
            "game_events" => "game_event".to_owned(),
            "functions" => "function".to_owned(),
            _ => cat_name,
        };
        if cat_name == "worldgen" {
            // Worldgen tags are nested, e.g. tags/worldgen/biome
            if let Ok(wg_entries) = fs::read_dir(&path) {
                for wg_entry in wg_entries.flatten() {
                    let wg_path = wg_entry.path();
                    if super::entry_is_dir(&wg_entry) {
                        let sub_cat =
                            format!("worldgen/{}", wg_entry.file_name().to_string_lossy());
                        let category_map = tags.entry(sub_cat).or_default();
                        let before = category_map.len();
                        load_tag_category_recursive(namespace, &wg_path, &wg_path, category_map);
                        total_loaded += category_map.len() - before;
                    }
                }
            }
        } else {
            let category_map = tags.entry(cat_name).or_default();
            let before = category_map.len();
            load_tag_category_recursive(namespace, &path, &path, category_map);
            total_loaded += category_map.len() - before;
        }
    }

    total_loaded
}

/// Hands loaded gameplay tag memberships to [`pumpkin_data::tag_overlay`].
///
/// Only memberships beyond the generated vanilla tags go there.
pub fn publish_overlay<S1: std::hash::BuildHasher + Default, S2: std::hash::BuildHasher>(
    tags: &HashMap<String, HashMap<String, DynamicTagEntry, S1>, S2>,
    damage_type_id: impl Fn(&str) -> Option<u16> + Copy,
) {
    let registries = [
        ("block", RegistryKey::Block),
        ("item", RegistryKey::Item),
        ("enchantment", RegistryKey::Enchantment),
        ("damage_type", RegistryKey::DamageType),
    ];
    let mut memberships: HashMap<(RegistryKey, u16), Vec<String>> = HashMap::new();
    let mut removed: HashMap<(RegistryKey, u16), Vec<String>> = HashMap::new();
    let mut item_tags = None;
    let mut block_tags = HashMap::new();
    let empty = HashMap::with_hasher(S1::default());
    for (category, key) in registries {
        let lookup = |name: &str| match key {
            RegistryKey::Block => Block::from_registry_key(name).map(|b| b.id.as_u16()),
            RegistryKey::Item => Item::from_registry_key(name).map(|i| i.id),
            RegistryKey::Enchantment => {
                pumpkin_data::Enchantment::from_name(name).map(|enchantment| enchantment.id)
            }
            RegistryKey::DamageType => damage_type_id(name),
            _ => None,
        };
        let category_tags = match tags.get(category) {
            Some(tags) => tags,
            None if key == RegistryKey::Block => &empty,
            None => continue,
        };
        if key == RegistryKey::Item {
            item_tags = Some(HashMap::new());
        }
        for name in tag_names(category_tags, key) {
            let mut ids = Vec::new();
            resolve_tag(category_tags, key, lookup, name, 0, &mut ids);
            if key == RegistryKey::Item
                && let Some(item_tags) = &mut item_tags
            {
                ids.sort_unstable();
                ids.dedup();
                item_tags.insert(name.to_owned(), ids.clone());
            } else if key == RegistryKey::Block {
                ids.sort_unstable();
                ids.dedup();
                block_tags.insert(name.to_owned(), ids.clone());
            }
            let generated = get_tag_ids(key, name).unwrap_or_default();
            for &id in generated {
                if !ids.contains(&id) {
                    removed.entry((key, id)).or_default().push(name.to_owned());
                }
            }
            for id in ids {
                if generated.contains(&id) {
                    continue;
                }
                let joined = memberships.entry((key, id)).or_default();
                if !joined.iter().any(|joined| joined == name) {
                    joined.push(name.to_owned());
                }
            }
        }
    }
    pumpkin_data::tag_overlay::set_with_removals(memberships, block_tags, removed);
    pumpkin_data::tag_overlay::set_item_tags(item_tags);
}

/// Every tag a registry has once packs load: the loaded ones and the generated vanilla ones,
/// which can gain members through a nested tag a pack extends.
pub(super) fn tag_names<S: std::hash::BuildHasher>(
    tags: &HashMap<String, DynamicTagEntry, S>,
    key: RegistryKey,
) -> impl Iterator<Item = &str> {
    tags.keys().map(String::as_str).chain(
        get_latest_map(key)
            .keys()
            .copied()
            .filter(|name| !tags.contains_key(*name)),
    )
}

/// Vanilla rejects deeper or cyclic references; this only has to stop.
const MAX_TAG_DEPTH: u8 = 32;

impl super::DatapackManager {
    /// Named entities can share a vanilla carrier, so compare the logical type by name.
    pub(crate) fn entity_type_tag_contains(&self, tag: &str, kind: &str) -> bool {
        let tags = self
            .tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        entity_type_member(tags.get("entity_type"), tag, kind, 0, &mut HashMap::new())
    }
}

fn entity_type_member(
    tags: Option<&HashMap<String, DynamicTagEntry>>,
    name: &str,
    kind: &str,
    depth: u8,
    visited: &mut HashMap<String, bool>,
) -> bool {
    if depth > MAX_TAG_DEPTH {
        return false;
    }
    let qualified = (!name.contains(':')).then(|| format!("minecraft:{name}"));
    let name = qualified.as_deref().unwrap_or(name);
    if let Some(found) = visited.get(name) {
        return *found;
    }
    let entry = tags.and_then(|tags| tags.get(name));
    let generated = pumpkin_data::tag::get_tag_values(RegistryKey::EntityType, name);
    let mut present = generated.is_some_and(|names| names.contains(kind));
    if tags.is_none() {
        return present;
    }
    visited.insert(name.to_owned(), false);
    let mut nested =
        |reference: &str| entity_type_member(tags, reference, kind, depth + 1, visited);
    if entry.is_some_and(|entry| entry.replace) {
        present = false;
    } else if !present {
        present = get_tag_references(RegistryKey::EntityType, name).any(&mut nested);
    }
    for (value, remove) in entry.into_iter().flat_map(DynamicTagEntry::operations) {
        let matches = value.strip_prefix('#').map_or_else(
            || value.strip_prefix("minecraft:").unwrap_or(value) == kind,
            &mut nested,
        );
        if matches {
            present = !remove;
        }
    }
    if let Some(result) = visited.get_mut(name) {
        *result = present;
    }
    present
}

pub(super) fn resolve_tag<S: std::hash::BuildHasher>(
    tags: &HashMap<String, DynamicTagEntry, S>,
    key: RegistryKey,
    lookup: impl Fn(&str) -> Option<u16> + Copy,
    name: &str,
    depth: u8,
    out: &mut Vec<u16>,
) {
    if depth > MAX_TAG_DEPTH {
        return;
    }
    let entry = tags.get(name);
    let start = out.len();
    if key == RegistryKey::Block && is_mining_tag(name) {
        resolve_mining_tag(
            tags,
            lookup,
            name,
            depth,
            out,
            pumpkin_data::content::mining_materials(),
        );
        return;
    }
    if matches!(key, RegistryKey::Item | RegistryKey::Block) {
        if !entry.is_some_and(|entry| entry.replace) {
            let definitions = if key == RegistryKey::Item {
                get_item_tag_definition(name)
            } else {
                get_block_tag_definition(name)
            };
            for value in definitions {
                resolve_tag_value(tags, key, lookup, value, depth, out);
            }
        }
        if let Some(entry) = entry {
            apply_operations(entry, tags, key, lookup, depth, start, out);
        }
        return;
    }
    if !entry.is_some_and(|entry| entry.replace)
        && let Some(ids) = get_tag_ids(key, name)
    {
        out.extend_from_slice(ids);
        // The generated members are flattened; follow the vanilla references so a pack that
        // extends a nested tag reaches this one too.
        for nested in get_tag_references(key, name) {
            resolve_tag(tags, key, lookup, nested, depth + 1, out);
        }
    }
    let Some(entry) = entry else {
        return;
    };
    apply_operations(entry, tags, key, lookup, depth, start, out);
}

fn apply_operations<S: std::hash::BuildHasher>(
    entry: &DynamicTagEntry,
    tags: &HashMap<String, DynamicTagEntry, S>,
    key: RegistryKey,
    lookup: impl Fn(&str) -> Option<u16> + Copy,
    depth: u8,
    start: usize,
    out: &mut Vec<u16>,
) {
    let resolve = |value: &str, members: &mut Vec<u16>| {
        resolve_tag_value(tags, key, lookup, value, depth, members);
    };
    for (value, remove) in entry.operations() {
        if remove {
            let mut removed = Vec::new();
            resolve(value, &mut removed);
            let mut index = 0;
            out.retain(|id| {
                let keep = index < start || !removed.contains(id);
                index += 1;
                keep
            });
        } else {
            resolve(value, out);
        }
    }
}

/// Tool membership is independent of a native block's structural tags.
fn is_mining_tag(name: &str) -> bool {
    let Some(name) = name.strip_prefix("minecraft:") else {
        return false;
    };
    name.starts_with("mineable/")
        || name.starts_with("needs_") && name.ends_with("_tool")
        || name.starts_with("incorrect_for_") && name.ends_with("_tool")
        || name.starts_with("shears_") && name.ends_with("_breaking_speed")
        || matches!(name, "sword_efficient" | "sword_instantly_mines")
}

fn resolve_mining_tag<S: std::hash::BuildHasher>(
    tags: &HashMap<String, DynamicTagEntry, S>,
    lookup: impl Fn(&str) -> Option<u16> + Copy,
    name: &str,
    depth: u8,
    out: &mut Vec<u16>,
    materials: impl Iterator<Item = (u16, u16)>,
) {
    let entry = tags.get(name);
    let start = out.len();
    if !entry.is_some_and(|entry| entry.replace) {
        let mut inherited = Vec::new();
        for value in get_block_tag_definition(name) {
            if let Some(nested) = value.strip_prefix('#') {
                let mut members = Vec::new();
                resolve_tag_value(tags, RegistryKey::Block, lookup, value, depth, &mut members);
                let full;
                let nested = if nested.contains(':') {
                    nested
                } else {
                    full = format!("minecraft:{nested}");
                    &full
                };
                inherited.extend(
                    members
                        .into_iter()
                        .filter(|id| is_mining_tag(nested) || *id < BlockId::COUNT),
                );
            } else if let Some(id) = lookup(value) {
                inherited.push(id);
            }
        }
        out.extend(
            materials.filter_map(|(id, material)| inherited.contains(&material).then_some(id)),
        );
        out.extend(inherited);
    }
    // A pack that explicitly extends a mining tag may opt native blocks into it.
    if let Some(entry) = entry {
        apply_operations(entry, tags, RegistryKey::Block, lookup, depth, start, out);
    }
}

fn resolve_tag_value<S: std::hash::BuildHasher>(
    tags: &HashMap<String, DynamicTagEntry, S>,
    key: RegistryKey,
    lookup: impl Fn(&str) -> Option<u16> + Copy,
    value: &str,
    depth: u8,
    out: &mut Vec<u16>,
) {
    if let Some(nested) = value.strip_prefix('#') {
        if nested.contains(':') {
            resolve_tag(tags, key, lookup, nested, depth + 1, out);
        } else {
            resolve_tag(
                tags,
                key,
                lookup,
                &format!("minecraft:{nested}"),
                depth + 1,
                out,
            );
        }
    } else if let Some(id) = lookup(value) {
        out.push(id);
    }
}

pub(super) fn insert_tag_json<S: std::hash::BuildHasher>(
    tag_id: String,
    content: &str,
    category_map: &mut HashMap<String, DynamicTagEntry, S>,
) {
    if let Ok(raw) = serde_json::from_str::<RawTagFile>(content) {
        let entry = category_map
            .entry(tag_id.clone())
            .or_insert_with(|| DynamicTagEntry {
                id: tag_id,
                ..DynamicTagEntry::default()
            });
        if raw.replace {
            entry.values.clear();
            entry.removals.clear();
            entry.replace = true;
        }
        for value in raw.values {
            let (RawTagValue::String(value) | RawTagValue::Object { id: value }) = value;
            if !entry.removals.is_empty() || !entry.values.contains(&value) {
                entry.values.push(value);
            }
        }
        for value in raw.remove {
            let (RawTagValue::String(value) | RawTagValue::Object { id: value }) = value;
            entry.removals.push((entry.values.len(), value));
        }
    }
}

fn load_tag_category_recursive<S: std::hash::BuildHasher>(
    namespace: &str,
    base_dir: &Path,
    current_dir: &Path,
    category_map: &mut HashMap<String, DynamicTagEntry, S>,
) {
    let Ok(entries) = fs::read_dir(current_dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if super::entry_is_dir(&entry) {
            load_tag_category_recursive(namespace, base_dir, &path, category_map);
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            && let Ok(rel_path) = path.strip_prefix(base_dir)
        {
            let mut stem_path = rel_path.to_string_lossy().to_string();
            if let Some(stem) = stem_path.strip_suffix(".json") {
                stem_path = stem.to_string();
            }
            let stem_path = stem_path.replace('\\', "/");
            let tag_id = format!("{namespace}:{stem_path}");

            if let Ok(content) = super::read_json_file(&path) {
                insert_tag_json(tag_id, &content, category_map);
            }
        }
    }
}

#[cfg(test)]
mod fall_damage_entity_tag_tests {
    use super::*;

    #[test]
    fn fall_damage_tag_loads_named_entities_and_keeps_generated_vanilla_members()
    -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        // Both actual supported resource layouts contribute to the same
        // current registry tag. Use names that are not vanilla wire carriers.
        for (category, member) in [
            ("entity_type", "fixture:fall_safe"),
            ("entity_types", "fixture:other_fall_safe"),
        ] {
            let directory = temp.path().join(category);
            fs::create_dir_all(&directory)?;
            fs::write(
                directory.join("fall_damage_immune.json"),
                serde_json::json!({"replace": false, "values": [member]}).to_string(),
            )?;
        }
        let mut tags: HashMap<String, HashMap<String, DynamicTagEntry>> = HashMap::new();
        load_tags_from_dir("minecraft", temp.path(), &mut tags);
        let name = "minecraft:fall_damage_immune";
        let member = |kind: &str| {
            entity_type_member(tags.get("entity_type"), name, kind, 0, &mut HashMap::new())
        };
        assert!(member("fixture:fall_safe"));
        assert!(member("fixture:other_fall_safe"));
        assert!(!member("fixture:untagged"));
        let vanilla = pumpkin_data::tag::get_tag_values(RegistryKey::EntityType, name)
            .ok_or_else(|| std::io::Error::other("missing generated fall-damage tag"))?;
        assert!(!vanilla.is_empty());
        assert!(vanilla.iter().all(|kind| member(kind)));
        Ok(())
    }
}
