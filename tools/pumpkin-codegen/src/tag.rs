use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
};

use crate::block::BlockAssets;
use crate::entity_type::EntityType;
use crate::fluid::Fluid;
use crate::item::Item;
use heck::ToPascalCase;
use proc_macro2::TokenStream;
use quote::{ToTokens, format_ident, quote};

// Builder that generates an enum with `from_string` and `identifier_string` methods.
pub struct EnumCreator {
    /// Name of the enum to generate (converted to PascalCase).
    pub name: String,
    /// Set of variant names (converted to PascalCase for the enum variants).
    pub values: BTreeSet<String>,
}

impl ToTokens for EnumCreator {
    /// Emits the enum definition and its `from_string`/`identifier_string` impl block.
    fn to_tokens(&self, tokens: &mut TokenStream) {
        let name = format_ident!("{}", self.name.to_pascal_case());

        let variants = self.values.iter().map(|v| {
            let variant_name = format_ident!("{}", v.to_pascal_case());
            quote! { #variant_name }
        });

        let all_variants = self.values.iter().map(|v| {
            let variant_name = format_ident!("{}", v.to_pascal_case());
            quote! { Self::#variant_name }
        });

        let is_network_synced_cat = |v: &str| -> bool {
            if v == "villager_trade" || v == "trade_set" {
                return false;
            }
            if v.starts_with("worldgen/") && v != "worldgen/biome" {
                return false;
            }
            true
        };

        let network_variants = self
            .values
            .iter()
            .filter(|v| is_network_synced_cat(v))
            .map(|v| {
                let variant_name = format_ident!("{}", v.to_pascal_case());
                quote! { Self::#variant_name }
            });

        let unsynced_arms = self
            .values
            .iter()
            .filter(|v| !is_network_synced_cat(v))
            .map(|v| {
                let variant_name = format_ident!("{}", v.to_pascal_case());
                quote! { Self::#variant_name => false }
            });

        let from_string_arms = self.values.iter().map(|v| {
            let variant_name = format_ident!("{}", v.to_pascal_case());
            quote! { #v => Some(Self::#variant_name) }
        });

        let to_string_arms = self.values.iter().map(|v| {
            let variant_name = format_ident!("{}", v.to_pascal_case());
            quote! { Self::#variant_name => #v }
        });

        tokens.extend(quote! {
            #[derive(Eq, PartialEq, Hash, Debug, Clone, Copy)]
            pub enum #name {
                #(#variants),*
            }

            impl #name {
                pub const ALL: &[Self] = &[
                    #(#all_variants),*
                ];

                pub const NETWORK_KEYS: &[Self] = &[
                    #(#network_variants),*
                ];

                #[must_use]
                pub const fn is_network_synced(&self) -> bool {
                    match self {
                        #(#unsynced_arms,)*
                        _ => true,
                    }
                }

                #[must_use]
                pub const fn is_valid_for_version(&self, _version: JavaMinecraftVersion) -> bool {
                    self.is_network_synced()
                }

                #[must_use]
                pub fn from_string(s: &str) -> Option<Self> {
                    match s {
                        #(#from_string_arms,)*
                        _ => None,
                    }
                }

                #[must_use]
                pub const fn identifier_string(&self) -> &str {
                    match self {
                        #(#to_string_arms),*
                    }
                }
            }
        });
    }
}

fn load_datapack_registry_ids(dir: &std::path::Path) -> BTreeMap<String, u16> {
    let mut id_map = BTreeMap::new();
    if dir.is_dir() {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            .collect();
        entries.sort_by_key(|e| e.path());
        for (i, entry) in entries.iter().enumerate() {
            let stem = entry
                .path()
                .file_stem()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            id_map.insert(format!("minecraft:{stem}"), i as u16);
            id_map.insert(stem, i as u16);
        }
    }
    id_map
}

/// Resolved members, direct `#` references, and raw tag definitions, by category.
type DatapackTags = (
    BTreeMap<String, BTreeMap<String, Vec<String>>>,
    BTreeMap<String, BTreeMap<String, Vec<String>>>,
    BTreeMap<String, BTreeMap<String, Vec<String>>>,
);

fn load_datapack_tags(data_dir: &std::path::Path) -> DatapackTags {
    let mut raw_categories: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();

    fn walk_namespace_tags(
        dir: &std::path::Path,
        tags_dir: &std::path::Path,
        namespace: &str,
        raw: &mut BTreeMap<String, BTreeMap<String, Vec<String>>>,
    ) {
        if let Ok(entries) = fs::read_dir(dir) {
            let mut entries: Vec<_> = entries.flatten().collect();
            entries.sort_by_key(|e| e.path());
            for entry in entries {
                let path = entry.path();
                if path.is_dir() {
                    walk_namespace_tags(&path, tags_dir, namespace, raw);
                } else if path.extension().is_some_and(|ext| ext == "json") {
                    if path.file_name().is_some_and(|n| n == "_list.json") {
                        continue;
                    }
                    let rel = path.strip_prefix(tags_dir).unwrap();
                    let components: Vec<_> = rel
                        .iter()
                        .map(|c| c.to_string_lossy().into_owned())
                        .collect();
                    if components.is_empty() {
                        continue;
                    }
                    let (category, tag_rel_path) =
                        if components[0] == "worldgen" && components.len() >= 2 {
                            let sub = match components[1].as_str() {
                                "biomes" => "biome",
                                "feature" => "configured_feature",
                                s => s,
                            };
                            let cat = format!("worldgen/{sub}");
                            let rest = components[2..].join("/");
                            let tag_stem = rest.trim_end_matches(".json").to_string();
                            (cat, tag_stem)
                        } else {
                            let cat_norm = match components[0].as_str() {
                                "blocks" => "block",
                                "items" => "item",
                                "fluids" => "fluid",
                                "entity_types" => "entity_type",
                                "game_events" => "game_event",
                                "biomes" => "biome",
                                s => s,
                            };
                            let rest = components[1..].join("/");
                            let tag_stem = rest.trim_end_matches(".json").to_string();
                            (cat_norm.to_string(), tag_stem)
                        };

                    let tag_name = format!("{namespace}:{tag_rel_path}");
                    if let Ok(content) = fs::read_to_string(&path) {
                        #[derive(serde::Deserialize)]
                        struct TagFile {
                            values: Vec<serde_json::Value>,
                        }
                        if let Ok(tag_file) = serde_json::from_str::<TagFile>(&content) {
                            let mut values = Vec::new();
                            for val in tag_file.values {
                                if let Some(s) = val.as_str() {
                                    values.push(s.to_string());
                                } else if let Some(id) = val.get("id").and_then(|i| i.as_str()) {
                                    values.push(id.to_string());
                                }
                            }
                            raw.entry(category).or_default().insert(tag_name, values);
                        }
                    }
                }
            }
        }
    }

    if let Ok(entries) = fs::read_dir(data_dir) {
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.path());
        for entry in entries {
            let namespace = entry.file_name().to_string_lossy().into_owned();
            let tags_dir = entry.path().join("tags");
            if tags_dir.is_dir() {
                walk_namespace_tags(&tags_dir, &tags_dir, &namespace, &mut raw_categories);
            }
        }
    }

    let references = raw_categories
        .iter()
        .map(|(cat, tag_map)| {
            let refs = tag_map
                .iter()
                .filter_map(|(tag_name, values)| {
                    let refs: Vec<String> = values
                        .iter()
                        .filter_map(|v| v.strip_prefix('#'))
                        .map(|sub| {
                            if sub.contains(':') {
                                sub.to_string()
                            } else {
                                format!("minecraft:{sub}")
                            }
                        })
                        .collect();
                    (!refs.is_empty()).then(|| (tag_name.clone(), refs))
                })
                .collect();
            (cat.clone(), refs)
        })
        .collect();

    // Recursively resolve references for each category
    let mut resolved_categories: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();

    for (cat, tag_map) in &raw_categories {
        let mut cat_resolved = BTreeMap::new();

        fn resolve_tag(
            tag_name: &str,
            tag_map: &BTreeMap<String, Vec<String>>,
            visited: &mut HashSet<String>,
        ) -> Vec<String> {
            if visited.contains(tag_name) {
                return Vec::new();
            }
            visited.insert(tag_name.to_string());
            let mut result = Vec::new();
            if let Some(raw_values) = tag_map.get(tag_name) {
                for v in raw_values {
                    if let Some(sub_tag) = v.strip_prefix('#') {
                        let full_sub = if sub_tag.contains(':') {
                            sub_tag.to_string()
                        } else {
                            format!("minecraft:{sub_tag}")
                        };
                        let mut sub_visited = visited.clone();
                        for child in resolve_tag(&full_sub, tag_map, &mut sub_visited) {
                            if !result.contains(&child) {
                                result.push(child);
                            }
                        }
                    } else {
                        let clean = v.strip_prefix("minecraft:").unwrap_or(v).to_string();
                        if !result.contains(&clean) {
                            result.push(clean);
                        }
                    }
                }
            }
            result
        }

        for tag_name in tag_map.keys() {
            let mut visited = HashSet::new();
            let resolved = resolve_tag(tag_name, tag_map, &mut visited);
            cat_resolved.insert(tag_name.clone(), resolved);
        }

        resolved_categories.insert(cat.clone(), cat_resolved);
    }

    (resolved_categories, references, raw_categories)
}

/// Generates the `TokenStream` for the `Tag` type, `RegistryKey` enum, tag
/// modules, and the `Taggable` trait with its lookup helpers.

fn build_packed_str_table<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a [String])>,
) -> (String, Vec<(u32, u32, u32, u32)>) {
    let mut data = String::new();
    let mut ranges = Vec::new();
    for (key, values) in entries {
        let ks = u32::try_from(data.len()).expect("packed tag string blob overflow");
        data.push_str(key);
        let ke = u32::try_from(data.len()).expect("packed tag string blob overflow");
        let vs = ke;
        for (i, v) in values.iter().enumerate() {
            if i > 0 {
                data.push('\0');
            }
            data.push_str(v);
        }
        let ve = u32::try_from(data.len()).expect("packed tag string blob overflow");
        ranges.push((ks, ke, vs, ve));
    }
    (data, ranges)
}

pub(crate) fn build() -> TokenStream {
    let versions = [("26_4", "V_26_4")];

    let version_mapping = [("V_26_4", "V_26_4")];

    // --- Load Global Assets ---
    let blocks_assets: BlockAssets =
        serde_json::from_str(&fs::read_to_string("../../assets/blocks.json").unwrap())
            .expect("Failed to parse blocks.json");
    let mut block_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for b in &blocks_assets.blocks {
        block_id_map.insert(b.name.clone(), b.id.0);
        block_id_map.insert(format!("minecraft:{}", b.name), b.id.0);
    }

    let items: BTreeMap<String, Item> =
        serde_json::from_str(&fs::read_to_string("../../assets/items.json").unwrap())
            .expect("Failed to parse items.json");
    let mut item_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for (name, item) in &items {
        item_id_map.insert(name.clone(), item.id);
        item_id_map.insert(format!("minecraft:{name}"), item.id);
    }

    let fluids: Vec<Fluid> =
        serde_json::from_str(&fs::read_to_string("../../assets/fluids.json").unwrap())
            .expect("Failed to parse fluids.json");
    let mut fluid_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for f in &fluids {
        fluid_id_map.insert(f.name.clone(), f.id);
        fluid_id_map.insert(format!("minecraft:{}", f.name), f.id);
    }

    let entities: BTreeMap<String, EntityType> =
        serde_json::from_str(&fs::read_to_string("../../assets/entities.json").unwrap())
            .expect("Failed to parse entities.json");
    let mut entity_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for (name, entity) in &entities {
        entity_id_map.insert(name.clone(), entity.id);
        entity_id_map.insert(format!("minecraft:{name}"), entity.id);
    }

    let game_events: Vec<crate::game_event::GameEvent> =
        serde_json::from_str(&fs::read_to_string("../../assets/game_event.json").unwrap())
            .expect("Failed to parse game_event.json");
    let mut game_event_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for (i, event) in game_events.iter().enumerate() {
        let name = &event.name;
        game_event_id_map.insert(name.clone(), i as u16);
        game_event_id_map.insert(format!("minecraft:{name}"), i as u16);
    }

    #[derive(serde::Deserialize)]
    struct PotionEntry {
        id: u8,
    }
    let potions: BTreeMap<String, PotionEntry> =
        serde_json::from_str(&fs::read_to_string("../../assets/potion.json").unwrap())
            .expect("Failed to parse potion.json");
    let mut potion_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for (name, potion) in &potions {
        potion_id_map.insert(name.clone(), u16::from(potion.id));
        potion_id_map.insert(format!("minecraft:{name}"), u16::from(potion.id));
    }

    let mut poi_id_map: BTreeMap<String, u16> = BTreeMap::new();
    for (name, definition) in crate::poi_type::read_poi_types() {
        poi_id_map.insert(name.clone(), u16::from(definition.id()));
        poi_id_map.insert(format!("minecraft:{name}"), u16::from(definition.id()));
    }

    let mut datapack_id_maps: BTreeMap<String, BTreeMap<String, u16>> = BTreeMap::new();
    let mut all_registry_keys = HashSet::new();

    let mut latest_tag_modules = Vec::new();
    let mut latest_match_arms = Vec::new();
    let mut reference_match_arms = Vec::new();
    let mut all_version_code = Vec::new();
    let mut version_fn_match_arms = Vec::new();

    for (ver_folder, ver_ident_str) in versions {
        let datapack_data_dir = std::path::Path::new("../../assets/datapack/data");
        let datapack_base = datapack_data_dir.join("minecraft");

        let (tags, references, raw_tags) = load_datapack_tags(&datapack_data_dir);
        let is_latest = ver_folder == "26_4";

        let mut ver_cat_match_arms = Vec::new();
        let fn_name = format_ident!("get_tags_{}", ver_ident_str);

        for (key, tag_map) in tags {
            all_registry_keys.insert(key.clone());
            let key_pascal = format_ident!("{}", key.to_pascal_case());
            let dict_name = if is_latest {
                format_ident!("{}_TAGS", key.to_pascal_case().to_uppercase())
            } else {
                format_ident!(
                    "TAGS_{}_{}",
                    ver_ident_str,
                    key.replace(['/', '.', '-'], "_").to_uppercase()
                )
            };

            let mut tag_entries = Vec::new();
            let mut tag_map_entries = Vec::new();

            if !datapack_id_maps.contains_key(&key) {
                let dir = std::path::Path::new("../../assets/datapack/data/minecraft").join(&key);
                if dir.is_dir() {
                    datapack_id_maps.insert(key.clone(), load_datapack_registry_ids(&dir));
                }
            }

            for (tag_name, values) in tag_map {
                let mut ids: Vec<u16> = values
                    .iter()
                    .filter_map(|v| match key.as_str() {
                        "block" => block_id_map.get(v).copied(),
                        "item" => item_id_map.get(v).copied(),
                        "fluid" => fluid_id_map.get(v).copied(),
                        "entity_type" => entity_id_map.get(v).copied(),
                        "game_event" => game_event_id_map.get(v).copied(),
                        "potion" => potion_id_map.get(v).copied(),
                        "point_of_interest_type" => poi_id_map.get(v).copied(),
                        _ => datapack_id_maps.get(&key).and_then(|m| m.get(v).copied()),
                    })
                    .collect();
                ids.sort_unstable();
                ids.dedup();

                let tag_const_name = format_ident!(
                    "{}",
                    tag_name.replace([':', '/', '.', '-'], "_").to_uppercase()
                );

                let packed_values = values.join("\0");
                if is_latest {
                    tag_entries.push(quote! {
                        pub const #tag_const_name: Tag = (PackedStrSlice(#packed_values), &[#(#ids),*], #tag_name);
                    });
                    tag_map_entries.push(quote! { (#tag_name, &#key_pascal::#tag_const_name) });
                } else {
                    tag_map_entries
                        .push(quote! { (#tag_name, &(PackedStrSlice(#packed_values), &[#(#ids),*], #tag_name)) });
                }
            }

            if is_latest {
                if matches!(key.as_str(), "item" | "block") {
                    let definitions = format_ident!("{}_TAG_DEFINITIONS", key.to_uppercase());
                    let (blob, ranges) = build_packed_str_table(
                        raw_tags
                            .get(&key)
                            .into_iter()
                            .flatten()
                            .map(|(name, values)| (name.as_str(), values.as_slice())),
                    );
                    let range_tokens = ranges.into_iter().map(|(ks, ke, vs, ve)| {
                        quote! { (#ks, #ke, #vs, #ve) }
                    });
                    latest_tag_modules.push(quote! {
                        static #definitions: PackedStrTable = PackedStrTable {
                            data: #blob,
                            entries: &[#(#range_tokens),*],
                        };
                    });
                }
                if let Some(key_refs) = references.get(&key)
                    && !key_refs.is_empty()
                {
                    let refs_name =
                        format_ident!("{}_TAG_REFERENCES", key.to_pascal_case().to_uppercase());
                    let (blob, ranges) = build_packed_str_table(
                        key_refs
                            .iter()
                            .map(|(tag_name, refs)| (tag_name.as_str(), refs.as_slice())),
                    );
                    let range_tokens = ranges.into_iter().map(|(ks, ke, vs, ve)| {
                        quote! { (#ks, #ke, #vs, #ve) }
                    });
                    latest_tag_modules.push(quote! {
                        static #refs_name: PackedStrTable = PackedStrTable {
                            data: #blob,
                            entries: &[#(#range_tokens),*],
                        };
                    });
                    reference_match_arms.push(quote! { RegistryKey::#key_pascal => &#refs_name });
                }
                latest_tag_modules.push(quote! {
                    #[allow(non_snake_case)]
                    pub mod #key_pascal {
                        use super::{PackedStrSlice, Tag};
                        #(#tag_entries)*
                    }
                    static #dict_name: TagMap<'static> = TagMap(&[
                        #(#tag_map_entries),*
                    ]);
                });
                latest_match_arms.push(quote! { RegistryKey::#key_pascal => &#dict_name });
            } else {
                all_version_code.push(quote! {
                    static #dict_name: TagMap<'static> = TagMap(&[
                        #(#tag_map_entries),*
                    ]);
                });
                ver_cat_match_arms.push(quote! { RegistryKey::#key_pascal => Some(&#dict_name) });
            }
        }

        if !is_latest {
            all_version_code.push(quote! {
                #[allow(non_snake_case, unreachable_patterns)]
                const fn #fn_name(key: RegistryKey) -> Option<&'static TagMap<'static>> {
                    match key {
                        #(#ver_cat_match_arms,)*
                        _ => None,
                    }
                }
            });
        }
    }

    for (ver_variant, ver_ident_str) in version_mapping {
        let ver_ident = format_ident!("{ver_variant}");
        if ver_ident_str == "V_26_4" {
            version_fn_match_arms.push(quote! {
                JavaMinecraftVersion::#ver_ident => get_latest_map(tag_category)
            });
        } else {
            let fn_name = format_ident!("get_tags_{}", ver_ident_str);
            version_fn_match_arms.push(quote! {
                JavaMinecraftVersion::#ver_ident => #fn_name(tag_category)
            });
        }
    }

    // --- Generate RegistryKey Enum ---
    let registry_key_enum = EnumCreator {
        name: "RegistryKey".to_string(),
        values: all_registry_keys.into_iter().collect(),
    }
    .to_token_stream();

    quote! {
        use pumpkin_util::version::JavaMinecraftVersion;

        /// NUL-delimited static string list stored in `.rodata` with zero pointer tables.
        #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
        pub struct PackedStrSlice(pub &'static str);

        impl PackedStrSlice {
            pub const EMPTY: Self = Self("");

            #[inline]
            #[must_use]
            pub const fn iter(self) -> TagStrIter {
                TagStrIter(self.0)
            }

            #[inline]
            #[must_use]
            pub const fn is_empty(self) -> bool {
                self.0.is_empty()
            }

            #[inline]
            #[must_use]
            pub fn contains(self, target: &str) -> bool {
                self.iter().any(|s| s == target)
            }
        }

        impl IntoIterator for PackedStrSlice {
            type Item = &'static str;
            type IntoIter = TagStrIter;

            #[inline]
            fn into_iter(self) -> Self::IntoIter {
                self.iter()
            }
        }

        /// Member names, member ids and the tag's own name (`namespace:path`).
        pub type Tag = (PackedStrSlice, &'static [u16], &'static str);

        #[derive(Copy, Clone, Debug)]
        pub struct TagMap<'a>(pub &'a [(&'a str, &'static Tag)]);

        impl<'a> TagMap<'a> {
            #[must_use]
            pub fn get(&self, key: &str) -> Option<&&'static Tag> {
                self.0
                    .binary_search_by_key(&key, |&(k, _)| k)
                    .ok()
                    .map(|i| &self.0[i].1)
            }

            #[must_use]
            pub fn entries(&self) -> TagEntries<'a> {
                TagEntries(self.0.iter())
            }

            #[must_use]
            pub fn keys(&self) -> TagKeys<'a> {
                TagKeys(self.0.iter())
            }

            #[must_use]
            pub const fn len(&self) -> usize {
                self.0.len()
            }

            #[must_use]
            pub const fn is_empty(&self) -> bool {
                self.0.is_empty()
            }
        }

        pub struct TagEntries<'a>(std::slice::Iter<'a, (&'a str, &'static Tag)>);

        impl<'a> Iterator for TagEntries<'a> {
            type Item = (&'a &'a str, &'a &'static Tag);

            fn next(&mut self) -> Option<Self::Item> {
                self.0.next().map(|(k, v)| (k, v))
            }

            fn size_hint(&self) -> (usize, Option<usize>) {
                self.0.size_hint()
            }
        }

        impl ExactSizeIterator for TagEntries<'_> {}

        pub struct TagKeys<'a>(std::slice::Iter<'a, (&'a str, &'static Tag)>);

        impl<'a> Iterator for TagKeys<'a> {
            type Item = &'a &'a str;

            fn next(&mut self) -> Option<Self::Item> {
                self.0.next().map(|(k, _)| k)
            }

            fn size_hint(&self) -> (usize, Option<usize>) {
                self.0.size_hint()
            }
        }

        impl ExactSizeIterator for TagKeys<'_> {}

        #registry_key_enum

        #(#latest_tag_modules)*

        #(#all_version_code)*

        #[must_use]
        pub const fn get_latest_map(key: RegistryKey) -> &'static TagMap<'static> {
            match key {
                #(#latest_match_arms,)*
            }
        }

        #[must_use]
        pub fn get_tag_values(tag_category: RegistryKey, tag: &str) -> Option<PackedStrSlice> {
            get_latest_map(tag_category).get(tag).map(|t| t.0)
        }

        #[must_use]
        pub fn get_tag_ids(tag_category: RegistryKey, tag: &str) -> Option<&'static [u16]> {
            get_latest_map(tag_category).get(tag).map(|t| t.1)
        }

        struct PackedStrTable {
            data: &'static str,
            entries: &'static [(u32, u32, u32, u32)],
        }

        /// Iterator over NUL-delimited static strings stored in `.rodata`.
        #[derive(Clone, Debug)]
        pub struct TagStrIter(&'static str);

        impl Iterator for TagStrIter {
            type Item = &'static str;

            fn next(&mut self) -> Option<Self::Item> {
                if self.0.is_empty() {
                    return None;
                }
                let (head, tail) = self.0.split_once('\0').unwrap_or((self.0, ""));
                self.0 = tail;
                Some(head)
            }
        }

        fn lookup_packed_strs(table: &PackedStrTable, key: &str) -> TagStrIter {
            let data = table.data;
            table
                .entries
                .binary_search_by_key(&key, |&(ks, ke, _, _)| &data[ks as usize..ke as usize])
                .map_or(TagStrIter(""), |i| {
                    let (_, _, vs, ve) = table.entries[i];
                    TagStrIter(&data[vs as usize..ve as usize])
                })
        }

        /// Direct vanilla item tag entries, including unexpanded nested references.
        #[must_use]
        pub fn get_item_tag_definition(tag: &str) -> TagStrIter {
            lookup_packed_strs(&ITEM_TAG_DEFINITIONS, tag)
        }

        /// Direct vanilla block tag entries, including unexpanded nested references.
        #[must_use]
        pub fn get_block_tag_definition(tag: &str) -> TagStrIter {
            lookup_packed_strs(&BLOCK_TAG_DEFINITIONS, tag)
        }

        /// The tags a generated tag names directly with `#`. Its members already include theirs;
        /// this lets datapacks that extend a nested tag reach the tags around it.
        #[must_use]
        pub fn get_tag_references(tag_category: RegistryKey, tag: &str) -> TagStrIter {
            let references: &PackedStrTable = match tag_category {
                #(#reference_match_arms,)*
                _ => return TagStrIter(""),
            };
            lookup_packed_strs(references, tag)
        }

        #[must_use]
        pub const fn get_registry_key_tags(version: JavaMinecraftVersion, tag_category: RegistryKey) -> Option<&'static TagMap<'static>> {
            if !tag_category.is_valid_for_version(version) {
                return None;
            }
            Some(get_latest_map(tag_category))
        }


        pub trait Taggable {
            fn tag_key() -> RegistryKey;
            fn registry_key(&self) -> &str;
            fn registry_id(&self) -> u16;

            #[must_use]
            fn is_tagged_with(&self, tag: &str) -> Option<bool> {
                let tag = tag.strip_prefix('#').unwrap_or(tag);
                let full: std::borrow::Cow<'_, str> = if tag.contains(':') {
                    tag.into()
                } else {
                    format!("minecraft:{tag}").into()
                };
                let id = self.registry_id();
                let added = crate::tag_overlay::contains(Self::tag_key(), id, &full);
                let ids = get_tag_ids(Self::tag_key(), &full).or_else(|| {
                    full.strip_prefix("minecraft:")
                        .and_then(|stripped| get_tag_ids(Self::tag_key(), stripped))
                });
                match ids {
                    Some(ids) => Some(added || (ids.binary_search(&id).is_ok() && !crate::tag_overlay::is_removed(Self::tag_key(), id, &full))),
                    None => added.then_some(true),
                }
            }

            #[must_use]
            fn has_tag(&self, tag: &'static Tag) -> bool {
                let id = self.registry_id();
                (tag.1.binary_search(&id).is_ok() && !crate::tag_overlay::is_removed(Self::tag_key(), id, tag.2))
                    || crate::tag_overlay::contains(Self::tag_key(), id, tag.2)
            }

            #[must_use]
            fn get_tag_values(tag: &str) -> Option<PackedStrSlice> {
                let tag = tag.strip_prefix('#').unwrap_or(tag);
                get_tag_values(Self::tag_key(), tag).or_else(|| {
                    if !tag.contains(':') {
                        let mut full = String::with_capacity(10 + tag.len());
                        full.push_str("minecraft:");
                        full.push_str(tag);
                        get_tag_values(Self::tag_key(), &full)
                    } else if let Some(stripped) = tag.strip_prefix("minecraft:") {
                        get_tag_values(Self::tag_key(), stripped)
                    } else {
                        None
                    }
                })
            }
        }
    }
}
