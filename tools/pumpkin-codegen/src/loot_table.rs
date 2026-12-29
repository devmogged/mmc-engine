use std::{fs, io::Write, path::Path};

use flate2::{Compression, write::GzEncoder};
use proc_macro2::TokenStream;
use pumpkin_util::loot_table::{
    DynamicLootCondition, LootEntityTarget, LootNumberProvider,
    parser::parse_loot_table_with_predicates,
};
use quote::quote;
use serde::Deserialize;
use serde_json::Value;

pub fn one_or_many<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany<T> {
        Many(Vec<T>),
        One(T),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::Many(values) => values,
        OneOrMany::One(value) => vec![value],
    })
}

#[derive(Default)]
pub(crate) struct Generator;

fn number_tokens(provider: LootNumberProvider) -> TokenStream {
    match provider {
        LootNumberProvider::Constant(value) => quote! { LootNumberProvider::Constant(#value) },
        LootNumberProvider::Uniform { min, max } => {
            quote! {LootNumberProvider::Uniform {min: #min, max: #max}}
        }
        LootNumberProvider::Binomial { n, probability } => {
            quote! {LootNumberProvider::Binomial {n: #n, probability: #probability}}
        }
    }
}

impl Generator {
    fn predicate(&mut self, predicate: &Value) -> TokenStream {
        let json = serde_json::to_string(predicate).unwrap();
        quote! { StaticLootPredicate(#json) }
    }

    pub(crate) fn condition(&mut self, condition: &DynamicLootCondition) -> TokenStream {
        match condition {
            DynamicLootCondition::None => quote! { LootCondition::None },
            DynamicLootCondition::Never => quote! { LootCondition::Never },
            DynamicLootCondition::SilkTouch => quote! { LootCondition::SilkTouch },
            DynamicLootCondition::NoSilkTouch => quote! { LootCondition::NoSilkTouch },
            DynamicLootCondition::Shears => quote! { LootCondition::Shears },
            DynamicLootCondition::SilkTouchOrShears => quote! { LootCondition::SilkTouchOrShears },
            DynamicLootCondition::NoSilkTouchOrShears => {
                quote! { LootCondition::NoSilkTouchOrShears }
            }
            DynamicLootCondition::SurvivesExplosion => quote! { LootCondition::SurvivesExplosion },
            DynamicLootCondition::KilledByPlayer => quote! { LootCondition::KilledByPlayer },
            DynamicLootCondition::RandomChance { chance } => {
                quote! { LootCondition::RandomChance { chance: #chance } }
            }
            DynamicLootCondition::RandomChanceWithEnchantmentLevel {
                base,
                per_level_above_first,
            } => {
                quote! { LootCondition::RandomChanceWithEnchantmentLevel { base: #base, per_level_above_first: #per_level_above_first } }
            }
            DynamicLootCondition::RandomChanceWithEnchantedBonus {
                enchantment,
                unenchanted_chance,
                enchanted_chance_base,
                enchanted_chance_per_level_above_first,
            } => {
                quote! { LootCondition::RandomChanceWithEnchantedBonus(&LootEnchantedBonus { enchantment: #enchantment, unenchanted_chance: #unenchanted_chance, enchanted_chance_base: #enchanted_chance_base, enchanted_chance_per_level_above_first: #enchanted_chance_per_level_above_first }) }
            }
            DynamicLootCondition::RandomChanceWithLooting {
                chance,
                looting_multiplier,
            } => {
                quote! { LootCondition::RandomChanceWithLooting { chance: #chance, looting_multiplier: #looting_multiplier } }
            }
            DynamicLootCondition::TableBonus {
                enchantment,
                chances,
            } => {
                quote! { LootCondition::TableBonus(&LootTableBonus { enchantment: #enchantment, chances: &[#(#chances),*] }) }
            }
            DynamicLootCondition::AllOf(conditions) => {
                let conditions: Vec<_> = conditions
                    .iter()
                    .map(|condition| self.condition(condition))
                    .collect();
                quote! { LootCondition::AllOf(&[#(#conditions),*]) }
            }
            DynamicLootCondition::AnyOf(conditions) => {
                let conditions: Vec<_> = conditions
                    .iter()
                    .map(|condition| self.condition(condition))
                    .collect();
                quote! { LootCondition::AnyOf(&[#(#conditions),*]) }
            }
            DynamicLootCondition::Inverted(condition) => {
                let condition = self.condition(condition);
                quote! { LootCondition::Inverted(&#condition) }
            }
            DynamicLootCondition::EntityOnFire => quote! { LootCondition::EntityOnFire },
            DynamicLootCondition::DirectAttackerWeaponEnchantment(tag) => {
                quote! { LootCondition::DirectAttackerWeaponEnchantment(#tag) }
            }
            DynamicLootCondition::EntityProperties { target, predicate } => {
                let target = match target {
                    LootEntityTarget::This => quote! { LootEntityTarget::This },
                    LootEntityTarget::Attacker => quote! { LootEntityTarget::Attacker },
                    LootEntityTarget::DirectAttacker => quote! { LootEntityTarget::DirectAttacker },
                };
                let predicate = self.predicate(predicate);
                quote! { LootCondition::EntityProperties { target: #target, predicate: #predicate } }
            }
            DynamicLootCondition::LocationCheck { offset, predicate } => {
                let predicate = self.predicate(predicate);
                quote! {LootCondition::LocationCheck(&LootLocationCheck {offset: [#(#offset),*], predicate: #predicate})}
            }
            DynamicLootCondition::MatchBlock(predicate) => {
                let predicate = self.predicate(predicate);
                quote! {LootCondition::MatchBlock(#predicate)}
            }
            DynamicLootCondition::MatchTool(predicate) => {
                let predicate = self.predicate(predicate);
                quote! {LootCondition::MatchTool(#predicate)}
            }
            DynamicLootCondition::WeatherCheck {
                raining,
                thundering,
            } => {
                let option = |value: &Option<bool>| {
                    value.map_or_else(|| quote! {None}, |value| quote! {Some(#value)})
                };
                let raining = option(raining);
                let thundering = option(thundering);
                quote! {LootCondition::WeatherCheck {raining: #raining, thundering: #thundering}}
            }
            DynamicLootCondition::EnchantmentActiveCheck { active } => {
                quote! { LootCondition::EnchantmentActiveCheck { active: #active } }
            }
            DynamicLootCondition::DamageSourceTag { tag, expected } => {
                quote! { LootCondition::DamageSourceTag(&LootDamageSourceTag { tag: #tag, expected: #expected }) }
            }
            DynamicLootCondition::DamageSourceProperties(predicate) => {
                let predicate = self.predicate(predicate);
                quote! { LootCondition::DamageSourceProperties(#predicate) }
            }
            DynamicLootCondition::TimeCheck { value, period } => {
                let v = self.predicate(value);
                let period = period.map_or_else(|| quote! {None}, |p| quote! {Some(#p)});
                quote! { LootCondition::TimeCheck(&LootTimeCheck { value: #v, period: #period }) }
            }
            DynamicLootCondition::ValueCheck { value, range } => {
                let val = number_tokens(*value);
                let r = self.predicate(range);
                quote! { LootCondition::ValueCheck(&LootValueCheck { value: #val, range: #r }) }
            }
            DynamicLootCondition::Reference(name) => {
                quote! { LootCondition::Reference(#name) }
            }
        }
    }
}

fn collect_json_files(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_json_files(&path, files);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            files.push(path);
        }
    }
}

fn collect_tables(base: &Path, dir: &Path, tables: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", dir.display()))
        .flatten()
    {
        let path = entry.path();
        if path.is_dir() {
            collect_tables(base, &path, tables);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let key = path
                .strip_prefix(base)
                .unwrap()
                .with_extension("")
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let raw = fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
            // Validate against the runtime parser so malformed vanilla tables fail at codegen time.
            parse_loot_table_with_predicates(&raw, &|name| {
                let name = name.strip_prefix("minecraft:").unwrap_or(name);
                let file = Path::new("../../assets/datapack/data/minecraft/predicate")
                    .join(format!("{name}.json"));
                serde_json::from_str(&fs::read_to_string(file).ok()?).ok()
            })
            .unwrap_or_else(|| panic!("invalid loot table {}", path.display()));
            let value: Value = serde_json::from_str(&raw)
                .unwrap_or_else(|error| panic!("invalid JSON {}: {error}", path.display()));
            let minified = serde_json::to_string(&value).unwrap();
            tables.push((key, minified));
        }
    }
}

pub fn build() -> TokenStream {
    let base = Path::new("../../assets/datapack/data/minecraft/loot_table");
    let mut tables = Vec::new();
    collect_tables(base, base, &mut tables);
    tables.sort_by(|a, b| a.0.cmp(&b.0));

    // Pack all vanilla loot tables into a single gzip-compressed binary archive:
    //   [u32 LE count]
    //   repeat count:
    //     [u16 LE key_len][u32 LE json_len][key bytes][json bytes]
    let mut raw_bundle = Vec::with_capacity(650_000);
    let count = u32::try_from(tables.len()).expect("loot table count fits u32");
    raw_bundle.extend_from_slice(&count.to_le_bytes());
    for (key, json) in &tables {
        let key_len = u16::try_from(key.len()).expect("loot table key fits u16");
        let json_len = u32::try_from(json.len()).expect("loot table json fits u32");
        raw_bundle.extend_from_slice(&key_len.to_le_bytes());
        raw_bundle.extend_from_slice(&json_len.to_le_bytes());
        raw_bundle.extend_from_slice(key.as_bytes());
        raw_bundle.extend_from_slice(json.as_bytes());
    }

    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&raw_bundle).unwrap();
    let compressed = encoder.finish().unwrap();
    let bundle_path = Path::new("../../crates/pumpkin-data/src/generated/loot_table_bundle.bin.gz");
    fs::write(bundle_path, &compressed).unwrap_or_else(|error| {
        panic!("failed to write {}: {error}", bundle_path.display());
    });

    let predicate_base = Path::new("../../assets/datapack/data/minecraft/predicate");
    let mut predicate_rows = Vec::new();
    let mut predicate_files = Vec::new();
    collect_json_files(predicate_base, &mut predicate_files);
    predicate_files.sort();
    for path in &predicate_files {
        let key = path
            .strip_prefix(predicate_base)
            .unwrap()
            .with_extension("")
            .to_string_lossy()
            .replace('\\', "/");
        let key = format!("minecraft:{key}");
        let value: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let json = serde_json::to_string(&value).unwrap();
        predicate_rows.push(quote! { #key => Some(StaticLootPredicate(#json).get()), });
    }

    quote! {
        pub use pumpkin_util::loot_table::*;
        use std::collections::HashMap;
        use std::io::Read;
        use std::sync::{Arc, OnceLock, RwLock};

        static LOOT_TABLE_BUNDLE_GZ: &[u8] = include_bytes!("loot_table_bundle.bin.gz");

        struct LootTableArchive {
            data: Box<[u8]>,
            /// Sorted by key: `(key_start, key_end, json_start, json_end)`.
            entries: Box<[(u32, u32, u32, u32)]>,
        }

        impl LootTableArchive {
            #[allow(clippy::cast_possible_truncation)]
            fn load() -> Self {
                let mut decoder = flate2::read::GzDecoder::new(LOOT_TABLE_BUNDLE_GZ);
                let mut data = Vec::new();
                decoder
                    .read_to_end(&mut data)
                    .expect("bundled vanilla loot table archive is valid gzip");
                let count = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
                let mut entries = Vec::with_capacity(count);
                let mut cursor = 4usize;
                for _ in 0..count {
                    let key_len = u16::from_le_bytes(data[cursor..cursor + 2].try_into().unwrap()) as usize;
                    let json_len = u32::from_le_bytes(data[cursor + 2..cursor + 6].try_into().unwrap()) as usize;
                    cursor += 6;
                    let key_start = cursor as u32;
                    let key_end = (cursor + key_len) as u32;
                    cursor += key_len;
                    let json_start = cursor as u32;
                    let json_end = (cursor + json_len) as u32;
                    cursor += json_len;
                    entries.push((key_start, key_end, json_start, json_end));
                }
                Self {
                    data: data.into_boxed_slice(),
                    entries: entries.into_boxed_slice(),
                }
            }

            #[inline]
            fn json_at(&self, index: usize) -> &str {
                let (_, _, start, end) = self.entries[index];
                std::str::from_utf8(&self.data[start as usize..end as usize])
                    .expect("bundled loot table json is valid UTF-8")
            }
        }

        static ARCHIVE: OnceLock<LootTableArchive> = OnceLock::new();
        static CACHE: OnceLock<RwLock<HashMap<usize, Arc<DynamicLootTable>>>> = OnceLock::new();

        #[must_use]
        #[allow(clippy::missing_panics_doc)]
        pub fn get_loot_table(key: &str) -> Option<Arc<DynamicLootTable>> {
            let key = key.strip_prefix("minecraft:").unwrap_or(key);
            let archive = ARCHIVE.get_or_init(LootTableArchive::load);
            let index = archive
                .entries
                .binary_search_by(|&(start, end, _, _)| {
                    let entry_key = std::str::from_utf8(&archive.data[start as usize..end as usize])
                        .expect("bundled loot table key is valid UTF-8");
                    entry_key.cmp(key)
                })
                .ok()?;
            let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
            if let Some(table) = cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&index)
            {
                return Some(Arc::clone(table));
            }
            let parsed = Arc::new(
                pumpkin_util::loot_table::parser::parse_loot_table_with_predicates(
                    archive.json_at(index),
                    &|name| get_loot_predicate(name).cloned(),
                )
                .expect("bundled vanilla loot table parses cleanly"),
            );
            let mut guard = cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Some(Arc::clone(guard.entry(index).or_insert(parsed)))
        }

        #[must_use]
        pub fn get_loot_predicate(key: &str) -> Option<&'static LootPredicateValue> {
            match key { #(#predicate_rows)* _ => None }
        }

        #[must_use]
        pub fn get_chest_loot_table(key: &str) -> Option<Arc<DynamicLootTable>> {
            get_loot_table(key)
        }
    }
}
