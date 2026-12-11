use std::fmt;
use std::marker::PhantomData;

use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;

pub mod codec;
pub mod global_pos;
pub mod nearest_visible;
pub mod position_tracker;
pub mod types;
pub mod value;
pub mod walk_target;

pub use codec::MemoryCodec;
pub use global_pos::GlobalPos;
pub use nearest_visible::NearestVisibleLivingEntities;
pub use position_tracker::{BlockPosTracker, EntityTracker, PositionTracker};
pub use value::{DamageSourceMemory, MemoryValue, SpearStatus};
pub use walk_target::WalkTarget;

pub const NEVER_EXPIRE: i64 = i64::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct MemoryModuleId(u8);

impl MemoryModuleId {
    #[must_use]
    pub const fn new(raw: u8) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        types::name_of(self)
    }
}

pub struct MemoryModuleType<T: MemoryValue> {
    id: MemoryModuleId,
    value: PhantomData<fn() -> T>,
}

impl<T: MemoryValue> MemoryModuleType<T> {
    #[must_use]
    pub const fn new(raw: u8) -> Self {
        Self {
            id: MemoryModuleId::new(raw),
            value: PhantomData,
        }
    }

    #[must_use]
    pub const fn id(self) -> MemoryModuleId {
        self.id
    }

    #[must_use]
    pub fn can_serialize(self) -> bool {
        types::codec_of(self.id).is_some()
    }
}

impl<T: MemoryValue> Clone for MemoryModuleType<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: MemoryValue> Copy for MemoryModuleType<T> {}

impl<T: MemoryValue> fmt::Debug for MemoryModuleType<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id.name())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemoryStatus {
    ValuePresent,
    ValueAbsent,
    Registered,
}

pub struct MemorySlot {
    value: Option<Box<dyn MemoryValue>>,
    ttl: i64,
}

impl MemorySlot {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            value: None,
            ttl: NEVER_EXPIRE,
        }
    }

    #[must_use]
    pub const fn has_value(&self) -> bool {
        self.value.is_some()
    }

    #[must_use]
    pub const fn can_expire(&self) -> bool {
        self.ttl != NEVER_EXPIRE
    }

    #[must_use]
    pub const fn time_to_live(&self) -> i64 {
        self.ttl
    }

    pub fn clear(&mut self) {
        self.value = None;
        self.ttl = NEVER_EXPIRE;
    }

    fn tick(&mut self) {
        if self.has_value() && self.can_expire() {
            if self.ttl <= 0 {
                self.clear();
            } else {
                self.ttl -= 1;
            }
        }
    }
}

impl MemorySlot {
    // Vanilla's dump prints the game time where the ttl belongs; the real ttl is what a reader wants.
    fn describe(&self) -> String {
        match &self.value {
            None => "-".to_owned(),
            Some(value) if self.can_expire() => {
                format!("{} (ttl: {})", value.describe(), self.ttl)
            }
            Some(value) => value.describe(),
        }
    }
}

impl fmt::Debug for MemorySlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

// `StringUtil.truncateStringIfNecessary(text, 255, true)`, applied per line by the vanilla dump.
fn truncate_description(text: String) -> String {
    const MAX_CHARS: usize = 255;
    if text.chars().count() <= MAX_CHARS {
        return text;
    }
    let mut kept: String = text.chars().take(MAX_CHARS - 3).collect();
    kept.push_str("...");
    kept
}

const _: () = assert!(types::MEMORY_TYPE_COUNT <= 128);

#[derive(Default)]
pub struct MemoryStore {
    slots: Vec<Option<MemorySlot>>,
    expiring_mask: u128,
}

impl MemoryStore {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn register(&mut self, id: MemoryModuleId) {
        if self.slots.is_empty() {
            self.slots.resize_with(types::MEMORY_TYPE_COUNT, || None);
        }
        if let Some(slot) = self.slots.get_mut(id.index())
            && slot.is_none()
        {
            *slot = Some(MemorySlot::empty());
        }
    }

    #[must_use]
    pub fn check(&self, id: MemoryModuleId, status: MemoryStatus) -> bool {
        let Some(Some(slot)) = self.slots.get(id.index()) else {
            return false;
        };
        match status {
            MemoryStatus::Registered => true,
            MemoryStatus::ValuePresent => slot.has_value(),
            MemoryStatus::ValueAbsent => !slot.has_value(),
        }
    }

    #[must_use]
    pub fn has_value(&self, id: MemoryModuleId) -> bool {
        self.check(id, MemoryStatus::ValuePresent)
    }

    #[must_use]
    pub fn get<T: MemoryValue>(&self, key: MemoryModuleType<T>) -> Option<&T> {
        self.slots
            .get(key.id.index())?
            .as_ref()?
            .value
            .as_ref()?
            .as_any()
            .downcast_ref::<T>()
    }

    #[must_use]
    pub fn time_until_expiry(&self, id: MemoryModuleId) -> Option<i64> {
        self.slots
            .get(id.index())?
            .as_ref()
            .map(MemorySlot::time_to_live)
    }

    pub fn set<T: MemoryValue>(&mut self, key: MemoryModuleType<T>, value: T) {
        self.set_with_expiry(key, value, NEVER_EXPIRE);
    }

    pub fn set_optional<T: MemoryValue>(&mut self, key: MemoryModuleType<T>, value: Option<T>) {
        match value {
            Some(value) => self.set(key, value),
            None => self.erase(key.id),
        }
    }

    pub fn set_with_expiry<T: MemoryValue>(
        &mut self,
        key: MemoryModuleType<T>,
        value: T,
        ttl: i64,
    ) {
        let idx = key.id.index();
        let Some(Some(slot)) = self.slots.get_mut(idx) else {
            return;
        };
        if value.is_empty_collection() {
            slot.clear();
            self.expiring_mask &= !(1u128 << idx);
            return;
        }
        let reused = slot
            .value
            .as_mut()
            .and_then(|boxed| boxed.as_any_mut().downcast_mut::<T>());
        if let Some(existing) = reused {
            *existing = value;
        } else {
            slot.value = Some(Box::new(value));
        }
        slot.ttl = ttl;
        if slot.can_expire() {
            self.expiring_mask |= 1u128 << idx;
        } else {
            self.expiring_mask &= !(1u128 << idx);
        }
    }

    pub fn erase(&mut self, id: MemoryModuleId) {
        let idx = id.index();
        if let Some(Some(slot)) = self.slots.get_mut(idx) {
            slot.clear();
            self.expiring_mask &= !(1u128 << idx);
        }
    }

    pub fn clear_all(&mut self) {
        for slot in self.slots.iter_mut().flatten() {
            slot.clear();
        }
        self.expiring_mask = 0;
    }

    #[must_use]
    pub fn is_value<T: MemoryValue + PartialEq>(
        &self,
        key: MemoryModuleType<T>,
        value: &T,
    ) -> bool {
        self.get(key) == Some(value)
    }

    pub fn tick(&mut self) {
        let mut mask = self.expiring_mask;
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some(Some(slot)) = self.slots.get_mut(idx) {
                slot.tick();
                if !slot.can_expire() {
                    self.expiring_mask &= !(1u128 << idx);
                }
            }
        }
    }

    #[must_use]
    pub fn pack(&self) -> PackedMemories {
        let mut packed = Vec::new();
        for (index, slot) in self.slots.iter().enumerate() {
            let Some(slot) = slot.as_ref() else {
                continue;
            };
            let Some(value) = slot.value.as_ref() else {
                continue;
            };
            let id = MemoryModuleId::new(index as u8);
            let Some(codec) = types::codec_of(id) else {
                continue;
            };
            let Some(tag) = (codec.encode)(value.as_ref()) else {
                continue;
            };
            let ttl = slot.can_expire().then_some(slot.ttl);
            packed.push((id, tag, ttl));
        }
        PackedMemories(packed)
    }

    pub fn load_packed(&mut self, packed: &PackedMemories) {
        for (id, tag, ttl) in &packed.0 {
            let Some(codec) = types::codec_of(*id) else {
                continue;
            };
            let Some(value) = (codec.decode)(tag) else {
                tracing::debug!("Dropping undecodable brain memory {}", id.name());
                continue;
            };
            let idx = id.index();
            let Some(Some(slot)) = self.slots.get_mut(idx) else {
                continue;
            };
            if value.is_empty_collection() {
                slot.clear();
                self.expiring_mask &= !(1u128 << idx);
            } else {
                slot.value = Some(value);
                slot.ttl = ttl.unwrap_or(NEVER_EXPIRE);
                if slot.can_expire() {
                    self.expiring_mask |= 1u128 << idx;
                } else {
                    self.expiring_mask &= !(1u128 << idx);
                }
            }
        }
    }

    #[must_use]
    pub fn debug_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.as_ref().map(|slot| (index, slot)))
            .map(|(index, slot)| {
                let name = MemoryModuleId::new(index as u8).name();
                let path = name.strip_prefix("minecraft:").unwrap_or(name);
                truncate_description(format!("{path}: {}", slot.describe()))
            })
            .collect();
        lines.sort();
        lines
    }
}

pub struct PackedMemories(Vec<(MemoryModuleId, NbtTag, Option<i64>)>);

impl PackedMemories {
    #[must_use]
    pub const fn empty() -> Self {
        Self(Vec::new())
    }

    #[must_use]
    pub fn into_nbt(self) -> NbtCompound {
        let mut memories = NbtCompound::new();
        for (id, tag, ttl) in self.0 {
            let mut entry = NbtCompound::new();
            entry.put("value", tag);
            if let Some(ttl) = ttl {
                entry.put_long("ttl", ttl);
            }
            memories.put_compound(id.name(), entry);
        }
        let mut brain = NbtCompound::new();
        brain.put_compound("memories", memories);
        brain
    }

    #[must_use]
    pub fn from_nbt(brain: &NbtCompound) -> Self {
        let Some(memories) = brain.get_compound("memories") else {
            return Self::empty();
        };
        let mut packed = Vec::with_capacity(memories.child_tags.len());
        for (name, tag) in &memories.child_tags {
            let Some(id) = types::from_name(name) else {
                tracing::debug!("Skipping unknown brain memory {name}");
                continue;
            };
            if types::codec_of(id).is_none() {
                tracing::debug!("Skipping non-persistent brain memory {name}");
                continue;
            }
            let NbtTag::Compound(entry) = tag else {
                continue;
            };
            let Some(value) = entry.get("value") else {
                tracing::debug!("Skipping valueless brain memory {name}");
                continue;
            };
            packed.push((id, value.clone(), entry.get_long("ttl")));
        }
        Self(packed)
    }
}
