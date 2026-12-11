pub use pumpkin_data::statistic::{CustomStatistic, StatisticCategory};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use rustc_hash::FxHashMap;

/// The Java wire registry only knows vanilla item IDs. Keep embedder item counters
/// in the player's saved statistics without sending invalid registry references.
pub(super) fn visible_to_java(category: i32, stat: i32) -> bool {
    match StatisticCategory::from_i32(category) {
        Some(
            StatisticCategory::Crafted
            | StatisticCategory::Used
            | StatisticCategory::Broken
            | StatisticCategory::PickedUp
            | StatisticCategory::Dropped,
        ) => (0..i32::from(pumpkin_data::item::Item::VANILLA_COUNT)).contains(&stat),
        _ => true,
    }
}

#[derive(Default)]
pub struct Statistics {
    /// (Category ID, Statistic ID) -> Value
    pub stats: FxHashMap<(i32, i32), i32>,
    /// Embedder-defined statistics are keyed by resource ID, not load order.
    /// The vanilla Java custom-stat wire registry cannot represent these IDs.
    custom: FxHashMap<String, i32>,
}

impl Statistics {
    pub fn increment(&mut self, category: StatisticCategory, stat: i32, amount: i32) {
        let entry = self.stats.entry((category as i32, stat)).or_insert(0);
        *entry = entry.saturating_add(amount);
    }

    pub fn increment_custom(&mut self, stat: CustomStatistic, amount: i32) {
        self.increment(StatisticCategory::Custom, stat as i32, amount);
    }

    pub fn set(&mut self, category: StatisticCategory, stat: i32, value: i32) {
        self.stats.insert((category as i32, stat), value);
    }

    #[must_use]
    pub fn get(&self, category: StatisticCategory, stat: i32) -> i32 {
        *self.stats.get(&(category as i32, stat)).unwrap_or(&0)
    }

    #[must_use]
    pub fn get_named_custom(&self, id: &str) -> i32 {
        self.custom.get(id).copied().unwrap_or(0)
    }

    pub fn increment_named_custom(&mut self, id: &str, amount: i32) -> Option<i32> {
        if amount <= 0 {
            return None;
        }
        let value = self.custom.entry(id.to_owned()).or_default();
        *value = value.saturating_add(amount).max(0);
        Some(*value)
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound) {
        let mut stats_compound = NbtCompound::new();
        for ((category, stat), value) in &self.stats {
            stats_compound.put_int(&format!("{category}:{stat}"), *value);
        }
        nbt.put_compound("Statistics", stats_compound);
        let mut custom = NbtCompound::new();
        for (id, value) in &self.custom {
            custom.put_int(id, *value);
        }
        nbt.put_compound("CustomStatistics", custom);
    }

    pub fn read_nbt(&mut self, nbt: &NbtCompound) {
        if let Some(custom) = nbt.get_compound("CustomStatistics") {
            for (id, tag) in &custom.child_tags {
                if let NbtTag::Int(value) = tag {
                    self.custom.insert(id.to_string(), (*value).max(0));
                }
            }
        }
        if let Some(stats_compound) = nbt.get_compound("Statistics") {
            for (key, tag) in &stats_compound.child_tags {
                let parts: Vec<&str> = key.split(':').collect();
                if let (NbtTag::Int(value), [cat_str, stat_str]) = (tag, parts.as_slice())
                    && let (Ok(category), Ok(stat)) =
                        (cat_str.parse::<i32>(), stat_str.parse::<i32>())
                {
                    self.stats.insert((category, stat), *value);
                }
            }
        }
    }
}
