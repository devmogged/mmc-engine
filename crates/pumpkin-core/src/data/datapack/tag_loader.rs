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

            if let Ok(content) = super::read_json_file(&path)
                && let Ok(raw) = serde_json::from_str::<RawTagFile>(&content)
            {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mining_tags_follow_material_and_explicit_membership() {
        let slab = BlockId::COUNT;
        let stairs = slab + 1;
        let wall = slab + 2;
        let tags = HashMap::from([
            (
                "minecraft:slabs".to_owned(),
                DynamicTagEntry {
                    values: vec!["test:slab".to_owned()],
                    ..DynamicTagEntry::default()
                },
            ),
            (
                "minecraft:stairs".to_owned(),
                DynamicTagEntry {
                    values: vec!["test:stairs".to_owned()],
                    ..DynamicTagEntry::default()
                },
            ),
            (
                "minecraft:walls".to_owned(),
                DynamicTagEntry {
                    values: vec!["test:wall".to_owned()],
                    ..DynamicTagEntry::default()
                },
            ),
            (
                "minecraft:mineable/shovel".to_owned(),
                DynamicTagEntry {
                    values: vec!["test:wall".to_owned()],
                    ..DynamicTagEntry::default()
                },
            ),
        ]);
        let lookup = |name: &str| match name {
            "test:slab" => Some(slab),
            "test:stairs" => Some(stairs),
            "test:wall" => Some(wall),
            _ => Block::from_registry_key(name).map(|block| block.id.as_u16()),
        };
        let materials = [slab, stairs, wall].map(|id| (id, Block::DIRT.id.as_u16()));
        let mut pickaxe = Vec::new();
        resolve_mining_tag(
            &tags,
            lookup,
            "minecraft:mineable/pickaxe",
            0,
            &mut pickaxe,
            materials.into_iter(),
        );
        assert!(pickaxe.contains(&Block::COBBLESTONE_WALL.id.as_u16()));
        assert!([slab, stairs, wall].iter().all(|id| !pickaxe.contains(id)));
        let mut shovel = Vec::new();
        resolve_mining_tag(
            &tags,
            lookup,
            "minecraft:mineable/shovel",
            0,
            &mut shovel,
            materials.into_iter(),
        );
        assert!([slab, stairs, wall].iter().all(|id| shovel.contains(id)));
        assert!(!shovel.contains(&Block::COBBLESTONE_WALL.id.as_u16()));
        let mut tags = tags;
        tags.insert(
            "minecraft:mineable/pickaxe".to_owned(),
            DynamicTagEntry {
                values: vec!["test:wall".to_owned()],
                ..DynamicTagEntry::default()
            },
        );
        pickaxe.clear();
        resolve_mining_tag(
            &tags,
            lookup,
            "minecraft:mineable/pickaxe",
            0,
            &mut pickaxe,
            materials.into_iter(),
        );
        assert!(pickaxe.contains(&wall));
        assert!(!pickaxe.contains(&slab));
    }

    #[test]
    fn effective_item_tags_follow_nested_replacements() {
        let mut tags = HashMap::from([
            (
                "minecraft:oak_logs".to_owned(),
                DynamicTagEntry {
                    id: "minecraft:oak_logs".to_owned(),
                    values: vec!["minecraft:diamond".to_owned()],
                    replace: true,
                    ..DynamicTagEntry::default()
                },
            ),
            (
                "custom:acquisition".to_owned(),
                DynamicTagEntry {
                    id: "custom:acquisition".to_owned(),
                    values: vec!["#logs".to_owned()],
                    replace: false,
                    ..DynamicTagEntry::default()
                },
            ),
        ]);
        let lookup = |name: &str| Item::from_registry_key(name).map(|item| item.id);
        let mut ids = Vec::new();
        resolve_tag(
            &tags,
            RegistryKey::Item,
            lookup,
            "custom:acquisition",
            0,
            &mut ids,
        );
        assert!(ids.contains(&Item::DIAMOND.id));
        assert!(ids.contains(&Item::BIRCH_LOG.id));
        assert!(!ids.contains(&Item::OAK_LOG.id));

        // Reload without the replacement restores vanilla membership.
        tags.remove("minecraft:oak_logs");
        ids.clear();
        resolve_tag(
            &tags,
            RegistryKey::Item,
            lookup,
            "custom:acquisition",
            0,
            &mut ids,
        );
        assert!(!ids.contains(&Item::DIAMOND.id));
        assert!(ids.contains(&Item::OAK_LOG.id));
    }

    #[test]
    fn parse_and_load_tags() {
        let temp = tempfile::tempdir().expect("tempdir");
        let tags_dir = temp.path().join("tags");
        let block_tags = tags_dir.join("block");
        fs::create_dir_all(&block_tags).expect("create dir");
        fs::write(
            block_tags.join("custom_tag.json"),
            r#"{"replace": false, "values": ["minecraft:stone", {"id": "minecraft:dirt"}]}"#,
        )
        .expect("write");

        let mut map: HashMap<String, HashMap<String, DynamicTagEntry>> = HashMap::new();
        let loaded = load_tags_from_dir("custom", &tags_dir, &mut map);
        assert_eq!(loaded, 1);
        let block_map = map.get("block").expect("block tags");
        let entry = block_map.get("custom:custom_tag").expect("custom_tag");
        assert_eq!(entry.values, ["minecraft:stone", "minecraft:dirt"]);
    }

    #[test]
    fn neoforge_tag_removals_follow_pack_order_and_nested_membership() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut tags: HashMap<String, HashMap<String, DynamicTagEntry>> = HashMap::new();
        for (pack, file) in [
            (
                "low",
                r##"{"values":["minecraft:diamond","#minecraft:birch_logs"],"remove":["#minecraft:oak_logs",{"id":"minecraft:diamond","required":false}]}"##,
            ),
            (
                "high",
                r#"{"values":["minecraft:diamond"],"remove":["minecraft:birch_log"]}"#,
            ),
        ] {
            let dir = temp.path().join(pack);
            fs::create_dir_all(dir.join("item")).unwrap();
            fs::write(dir.join("item/logs.json"), file).unwrap();
            load_tags_from_dir("minecraft", &dir, &mut tags);
        }
        let mut ids = Vec::new();
        resolve_tag(
            &tags["item"],
            RegistryKey::Item,
            |name| Item::from_registry_key(name).map(|item| item.id),
            "minecraft:logs",
            0,
            &mut ids,
        );
        assert!(ids.contains(&Item::DIAMOND.id));
        assert!(ids.contains(&Item::SPRUCE_LOG.id));
        assert!(!ids.contains(&Item::OAK_LOG.id));
        assert!(!ids.contains(&Item::BIRCH_LOG.id));
    }

    #[test]
    fn generated_block_parent_follows_child_subtraction() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("block");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("oak_logs.json"),
            r#"{"values":[],"remove":["minecraft:oak_log"]}"#,
        )
        .unwrap();
        let mut tags: HashMap<String, HashMap<String, DynamicTagEntry>> = HashMap::new();
        load_tags_from_dir("minecraft", temp.path(), &mut tags);
        let lookup = |name: &str| Block::from_registry_key(name).map(|block| block.id.as_u16());
        for name in ["minecraft:oak_logs", "minecraft:logs"] {
            let mut ids = Vec::new();
            resolve_tag(
                &tags["block"],
                RegistryKey::Block,
                lookup,
                name,
                0,
                &mut ids,
            );
            assert!(!ids.contains(&Block::OAK_LOG.id.as_u16()), "{name}");
            assert!(ids.contains(&Block::OAK_WOOD.id.as_u16()), "{name}");
        }
    }

    #[test]
    fn loaded_tags_reach_gameplay_tag_checks() {
        use pumpkin_data::damage::DamageType;
        use pumpkin_data::tag::Taggable;

        let temp = tempfile::tempdir().expect("tempdir");
        let tags_dir = temp.path().join("tags");
        // A pre-1.21 folder name, nesting a generated tag and a loaded one.
        let block_tags = tags_dir.join("blocks");
        fs::create_dir_all(&block_tags).expect("create dir");
        fs::write(
            block_tags.join("things.json"),
            r##"{"values": ["#minecraft:planks", "#custom:more"]}"##,
        )
        .expect("write");
        fs::write(
            block_tags.join("more.json"),
            r#"{"values": ["minecraft:dirt"]}"#,
        )
        .expect("write");
        fs::write(block_tags.join("empty.json"), r#"{"values": []}"#).expect("write");

        let mut map: HashMap<String, HashMap<String, DynamicTagEntry>> = HashMap::new();
        load_tags_from_dir("custom", &tags_dir, &mut map);
        let damage_tags = tags_dir.join("damage_type");
        fs::create_dir_all(&damage_tags).expect("create damage dir");
        fs::write(
            damage_tags.join("bypasses_armor.json"),
            r#"{"values": ["custom:impale"]}"#,
        )
        .expect("write damage tag");
        load_tags_from_dir("minecraft", &tags_dir, &mut map);
        let impale = DamageType {
            id: 100,
            ..DamageType::GENERIC
        };
        publish_overlay(&map, |name| {
            (name == "custom:impale").then_some(u16::from(impale.id))
        });

        assert_eq!(
            Block::OAK_PLANKS.is_tagged_with("#custom:things"),
            Some(true)
        );
        assert_eq!(Block::DIRT.is_tagged_with("custom:things"), Some(true));
        assert_eq!(Block::STONE.is_tagged_with("custom:things"), None);
        assert_eq!(Block::DIRT.is_tagged_with("minecraft:planks"), Some(false));
        let ids = pumpkin_data::tag_overlay::block_tag_ids("custom:things").expect("known tag");
        assert!(ids.contains(&Block::OAK_PLANKS.id.as_u16()));
        assert!(ids.contains(&Block::DIRT.id.as_u16()));
        assert!(!ids.contains(&Block::STONE.id.as_u16()));
        assert_eq!(
            pumpkin_data::tag_overlay::block_tag_ids("custom:empty"),
            Some(vec![])
        );
        assert_eq!(
            pumpkin_data::tag_overlay::block_tag_ids("custom:unknown"),
            None
        );
        assert!(impale.has_tag(&pumpkin_data::tag::DamageType::MINECRAFT_BYPASSES_ARMOR));
        assert!(impale.has_tag(&pumpkin_data::tag::DamageType::MINECRAFT_BYPASSES_SHIELD));
        assert!(
            !DamageType::CACTUS.has_tag(&pumpkin_data::tag::DamageType::MINECRAFT_BYPASSES_ARMOR)
        );
    }
}
