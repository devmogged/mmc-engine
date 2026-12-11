use rand::RngExt;
use rustc_hash::FxHashMap;
use uuid::Uuid;

use super::data::GossipType;

const DISCARD_THRESHOLD: i32 = 2;

const ALL_GOSSIP_TYPES: [GossipType; 5] = [
    GossipType::MajorNegative,
    GossipType::MinorNegative,
    GossipType::MinorPositive,
    GossipType::MajorPositive,
    GossipType::Trading,
];

#[derive(Default, Clone, Copy)]
struct TargetGossips {
    values: [i32; 5],
    present: u8,
}

impl TargetGossips {
    #[inline]
    const fn index(gossip_type: GossipType) -> usize {
        match gossip_type {
            GossipType::MajorNegative => 0,
            GossipType::MinorNegative => 1,
            GossipType::MinorPositive => 2,
            GossipType::MajorPositive => 3,
            GossipType::Trading => 4,
        }
    }

    #[inline]
    const fn bit(gossip_type: GossipType) -> u8 {
        match gossip_type {
            GossipType::MajorNegative => 1 << 0,
            GossipType::MinorNegative => 1 << 1,
            GossipType::MinorPositive => 1 << 2,
            GossipType::MajorPositive => 1 << 3,
            GossipType::Trading => 1 << 4,
        }
    }

    #[inline]
    const fn is_empty(self) -> bool {
        self.present == 0
    }

    #[inline]
    const fn get(self, gossip_type: GossipType) -> Option<i32> {
        if self.present & Self::bit(gossip_type) != 0 {
            Some(self.values[Self::index(gossip_type)])
        } else {
            None
        }
    }

    #[inline]
    const fn set(&mut self, gossip_type: GossipType, value: i32) {
        self.values[Self::index(gossip_type)] = value;
        self.present |= Self::bit(gossip_type);
    }

    #[inline]
    const fn remove(&mut self, gossip_type: GossipType) {
        self.present &= !Self::bit(gossip_type);
    }

    fn iter(self) -> impl Iterator<Item = (GossipType, i32)> {
        ALL_GOSSIP_TYPES
            .into_iter()
            .filter_map(move |gossip_type| self.get(gossip_type).map(|value| (gossip_type, value)))
    }
}

#[derive(Default, Clone)]
pub struct GossipContainer {
    gossips: Option<Box<FxHashMap<Uuid, TargetGossips>>>,
}

#[derive(Clone, Copy)]
struct GossipEntry {
    target: Uuid,
    gossip_type: GossipType,
    value: i32,
}

impl GossipEntry {
    const fn weighted_value(self) -> i32 {
        self.value.wrapping_mul(self.gossip_type.weight())
    }
}

impl GossipContainer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.gossips.as_deref().is_none_or(FxHashMap::is_empty)
    }

    pub fn decay(&mut self) {
        let Some(map) = self.gossips.as_deref_mut() else {
            return;
        };
        for gossips in map.values_mut() {
            for gossip_type in ALL_GOSSIP_TYPES {
                if let Some(value) = gossips.get(gossip_type) {
                    let decayed = value.wrapping_sub(gossip_type.daily_decay());
                    if decayed >= DISCARD_THRESHOLD {
                        gossips.set(gossip_type, decayed);
                    } else {
                        gossips.remove(gossip_type);
                    }
                }
            }
        }
        map.retain(|_, gossips| !gossips.is_empty());
        if map.is_empty() {
            self.gossips = None;
        }
    }

    #[must_use]
    pub fn get_reputation(&self, target: Uuid, filter: impl Fn(GossipType) -> bool) -> i32 {
        self.gossips
            .as_deref()
            .and_then(|map| map.get(&target))
            .map_or(0, |gossips| {
                gossips
                    .iter()
                    .filter(|(gossip_type, _)| filter(*gossip_type))
                    .map(|(gossip_type, value)| value.wrapping_mul(gossip_type.weight()))
                    .sum()
            })
    }

    pub fn add(&mut self, target: Uuid, gossip_type: GossipType, value: i32) {
        let map = self.gossips.get_or_insert_with(Box::default);
        let empty = {
            let gossips = map.entry(target).or_default();
            let merged = match gossips.get(gossip_type) {
                Some(old_value) => merge_values_for_addition(gossip_type, old_value, value),
                None => value,
            };
            let clamped = merged.min(gossip_type.max_value());
            if clamped < DISCARD_THRESHOLD {
                gossips.remove(gossip_type);
            } else {
                gossips.set(gossip_type, clamped);
            }
            gossips.is_empty()
        };
        if empty {
            map.remove(&target);
            if map.is_empty() {
                self.gossips = None;
            }
        }
    }

    pub fn remove(&mut self, target: Uuid, gossip_type: GossipType, value: i32) {
        self.add(target, gossip_type, value.wrapping_neg());
    }

    pub fn remove_gossip(&mut self, gossip_type: GossipType) {
        let Some(map) = self.gossips.as_deref_mut() else {
            return;
        };
        for gossips in map.values_mut() {
            gossips.remove(gossip_type);
        }
        map.retain(|_, gossips| !gossips.is_empty());
        if map.is_empty() {
            self.gossips = None;
        }
    }

    pub fn transfer_from(
        &mut self,
        source: &Self,
        random: &mut impl rand::Rng,
        max_gossips_to_transfer: i32,
    ) -> i32 {
        let new_gossips = source.select_gossips_for_transfer(random, max_gossips_to_transfer);
        for new_gossip in &new_gossips {
            let decayed_value = new_gossip
                .value
                .wrapping_sub(new_gossip.gossip_type.decay_per_transfer());
            if decayed_value >= DISCARD_THRESHOLD {
                let map = self.gossips.get_or_insert_with(Box::default);
                let gossips = map.entry(new_gossip.target).or_default();
                let merged = match gossips.get(new_gossip.gossip_type) {
                    Some(old_value) => old_value.max(decayed_value),
                    None => decayed_value,
                };
                gossips.set(new_gossip.gossip_type, merged);
            }
        }
        new_gossips.len() as i32
    }

    pub fn put_all(&mut self, other: &Self) {
        let Some(other_map) = other.gossips.as_deref() else {
            return;
        };
        if other_map.is_empty() {
            return;
        }
        let map = self.gossips.get_or_insert_with(Box::default);
        for (target, gossips) in other_map {
            let dst = map.entry(*target).or_default();
            for (gossip_type, value) in gossips.iter() {
                dst.set(gossip_type, value);
            }
        }
    }

    #[must_use]
    pub fn entries(&self) -> Vec<(Uuid, GossipType, i32)> {
        self.unpack()
            .map(|entry| (entry.target, entry.gossip_type, entry.value))
            .collect()
    }

    #[must_use]
    pub fn from_entries(entries: impl IntoIterator<Item = (Uuid, GossipType, i32)>) -> Self {
        let mut container = Self::new();
        for (target, gossip_type, value) in entries {
            let map = container.gossips.get_or_insert_with(Box::default);
            map.entry(target).or_default().set(gossip_type, value);
        }
        container
    }

    fn unpack(&self) -> impl Iterator<Item = GossipEntry> + '_ {
        self.gossips
            .as_deref()
            .into_iter()
            .flat_map(|map| map.iter())
            .flat_map(|(target, gossips)| {
                let target = *target;
                gossips.iter().map(move |(gossip_type, value)| GossipEntry {
                    target,
                    gossip_type,
                    value,
                })
            })
    }

    fn select_gossips_for_transfer(
        &self,
        random: &mut impl rand::Rng,
        max_count: i32,
    ) -> Vec<GossipEntry> {
        let entries: Vec<GossipEntry> = self.unpack().collect();
        if entries.is_empty() {
            return Vec::new();
        }

        let mut ranges = vec![0; entries.len()];
        let mut ranges_end: i32 = 0;
        for (index, gossip) in entries.iter().enumerate() {
            ranges_end = ranges_end.wrapping_add(gossip.weighted_value().wrapping_abs());
            ranges[index] = ranges_end.wrapping_sub(1);
        }

        let mut results = Vec::new();
        for _ in 0..max_count {
            let choice = random.random_range(0..ranges_end);
            let selected_index = ranges.partition_point(|range| *range < choice);
            let entry = entries[selected_index];
            if !results.iter().any(|result: &GossipEntry| {
                result.target == entry.target && result.gossip_type == entry.gossip_type
            }) {
                results.push(entry);
            }
        }
        results
    }
}

fn merge_values_for_addition(gossip_type: GossipType, old_value: i32, new_value: i32) -> i32 {
    let sum = old_value.wrapping_add(new_value);
    if sum > gossip_type.max_value() {
        gossip_type.max_value().max(old_value)
    } else {
        sum
    }
}
