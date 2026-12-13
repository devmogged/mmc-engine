/* This file is generated. Do not edit manually. */
pub use pumpkin_util::loot_table::*;
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, OnceLock, RwLock};
static LOOT_TABLE_BUNDLE_GZ: &[u8] = include_bytes!("loot_table_bundle.bin.gz");
struct LootTableArchive {
    data: Box<[u8]>,
    #[doc = r" Sorted by key: `(key_start, key_end, json_start, json_end)`."]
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
            let json_len =
                u32::from_le_bytes(data[cursor + 2..cursor + 6].try_into().unwrap()) as usize;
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
    match key { "minecraft:block/fast_cooking" => Some (StaticLootPredicate ("{\"type\":\"minecraft:match_block\",\"blocks\":[\"minecraft:smoker\",\"minecraft:blast_furnace\"]}") . get ()) , "minecraft:tool/can_shear" => Some (StaticLootPredicate ("{\"type\":\"minecraft:match_tool\",\"predicate\":{\"items\":\"minecraft:shears\"}}") . get ()) , "minecraft:tool/can_silk_touch" => Some (StaticLootPredicate ("{\"type\":\"minecraft:match_tool\",\"predicate\":{\"predicates\":{\"minecraft:enchantments\":[{\"enchantments\":\"minecraft:silk_touch\",\"levels\":{\"min\":1}}]}}}") . get ()) , _ => None }
}
#[must_use]
pub fn get_chest_loot_table(key: &str) -> Option<Arc<DynamicLootTable>> {
    get_loot_table(key)
}
