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
    #[inline]
    pub const fn bit(self) -> u128 {
        let idx = self.0 as usize;
        if idx < types::MEMORY_TYPE_COUNT {
            1u128 << idx
        } else {
            0
        }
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

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct MemoryConditionMask {
    pub registered: u128,
    pub present: u128,
    pub absent: u128,
}

impl MemoryConditionMask {
    pub const EMPTY: Self = Self {
        registered: 0,
        present: 0,
        absent: 0,
    };

    #[must_use]
    pub const fn from_conditions(conditions: &[(MemoryModuleId, MemoryStatus)]) -> Self {
        let mut registered = 0u128;
        let mut present = 0u128;
        let mut absent = 0u128;
        let mut i = 0;
        while i < conditions.len() {
            let (id, status) = conditions[i];
            let bit = id.bit();
            registered |= bit;
            match status {
                MemoryStatus::Registered => {}
                MemoryStatus::ValuePresent => present |= bit,
                MemoryStatus::ValueAbsent => absent |= bit,
            }
            i += 1;
        }
        Self {
            registered,
            present,
            absent,
        }
    }

    #[must_use]
    #[inline]
    pub const fn required_mask(self) -> u128 {
        self.registered
    }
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
    registered_mask: u128,
    present_mask: u128,
    expiring_mask: u128,
    entries: Vec<(MemoryModuleId, MemorySlot)>,
    pub(super) attack_target_revision: u64,
}

impl MemoryStore {
    #[must_use]
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.registered_mask == 0
    }

    #[inline]
    pub const fn register(&mut self, id: MemoryModuleId) {
        self.registered_mask |= id.bit();
    }

    #[inline]
    pub const fn register_mask(&mut self, mask: u128) {
        self.registered_mask |= mask;
    }

    #[must_use]
    #[inline]
    pub const fn check(&self, id: MemoryModuleId, status: MemoryStatus) -> bool {
        let bit = id.bit();
        if (self.registered_mask & bit) == 0 {
            return false;
        }
        match status {
            MemoryStatus::Registered => true,
            MemoryStatus::ValuePresent => (self.present_mask & bit) != 0,
            MemoryStatus::ValueAbsent => (self.present_mask & bit) == 0,
        }
    }

    #[must_use]
    #[inline]
    pub const fn check_mask(&self, mask: MemoryConditionMask) -> bool {
        (self.registered_mask & mask.registered) == mask.registered
            && (self.present_mask & mask.present) == mask.present
            && (self.present_mask & mask.absent) == 0
    }

    #[must_use]
    #[inline]
    pub const fn has_value(&self, id: MemoryModuleId) -> bool {
        let bit = id.bit();
        (self.registered_mask & bit) != 0 && (self.present_mask & bit) != 0
    }

    #[must_use]
    pub fn get<T: MemoryValue>(&self, key: MemoryModuleType<T>) -> Option<&T> {
        let bit = key.id.bit();
        if (self.present_mask & bit) == 0 {
            return None;
        }
        self.entries
            .iter()
            .find(|(id, _)| *id == key.id)?
            .1
            .value
            .as_ref()?
            .as_any()
            .downcast_ref::<T>()
    }

    #[must_use]
    pub fn time_until_expiry(&self, id: MemoryModuleId) -> Option<i64> {
        let bit = id.bit();
        if (self.registered_mask & bit) == 0 {
            return None;
        }
        if (self.present_mask & bit) == 0 {
            return Some(NEVER_EXPIRE);
        }
        self.entries
            .iter()
            .find(|(entry_id, _)| *entry_id == id)
            .map(|(_, slot)| slot.time_to_live())
    }

    /// A listener can clear an empty target or restore the same target during the event.
    fn note_write(&mut self, id: MemoryModuleId) {
        if id == types::ATTACK_TARGET.id() {
            self.attack_target_revision = self.attack_target_revision.wrapping_add(1);
        }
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
        let bit = key.id.bit();
        if (self.registered_mask & bit) == 0 {
            return;
        }
        self.note_write(key.id);
        if value.is_empty_collection() {
            self.erase(key.id);
            return;
        }
        if (self.present_mask & bit) != 0
            && let Some((_, slot)) = self.entries.iter_mut().find(|(id, _)| *id == key.id)
        {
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
        } else {
            self.entries.push((
                key.id,
                MemorySlot {
                    value: Some(Box::new(value)),
                    ttl,
                },
            ));
            self.present_mask |= bit;
        }
        if ttl == NEVER_EXPIRE {
            self.expiring_mask &= !bit;
        } else {
            self.expiring_mask |= bit;
        }
    }

    pub fn erase(&mut self, id: MemoryModuleId) {
        let bit = id.bit();
        if (self.registered_mask & bit) != 0 {
            self.note_write(id);
        }
        if (self.present_mask & bit) != 0 {
            if let Some(pos) = self
                .entries
                .iter()
                .position(|(entry_id, _)| *entry_id == id)
            {
                self.entries.swap_remove(pos);
            }
            self.present_mask &= !bit;
            self.expiring_mask &= !bit;
        }
    }

    pub fn clear_all(&mut self) {
        self.attack_target_revision = self.attack_target_revision.wrapping_add(1);
        self.entries.clear();
        self.present_mask = 0;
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
        if self.expiring_mask == 0 {
            return;
        }
        let mut i = 0;
        while i < self.entries.len() {
            let bit = self.entries[i].0.bit();
            if (self.expiring_mask & bit) == 0 {
                i += 1;
                continue;
            }
            self.entries[i].1.tick();
            if self.entries[i].1.has_value() {
                if !self.entries[i].1.can_expire() {
                    self.expiring_mask &= !bit;
                }
                i += 1;
            } else {
                self.present_mask &= !bit;
                self.expiring_mask &= !bit;
                self.entries.swap_remove(i);
            }
        }
    }

    #[must_use]
    pub fn pack(&self) -> PackedMemories {
        let mut packed = Vec::new();
        for (id, slot) in &self.entries {
            let Some(value) = slot.value.as_ref() else {
                continue;
            };
            let Some(codec) = types::codec_of(*id) else {
                continue;
            };
            let Some(tag) = (codec.encode)(value.as_ref()) else {
                continue;
            };
            let ttl = slot.can_expire().then_some(slot.ttl);
            packed.push((*id, tag, ttl));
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
            let bit = id.bit();
            if (self.registered_mask & bit) == 0 {
                continue;
            }
            if value.is_empty_collection() {
                self.erase(*id);
            } else {
                let ttl_val = ttl.unwrap_or(NEVER_EXPIRE);
                if (self.present_mask & bit) != 0
                    && let Some((_, slot)) = self.entries.iter_mut().find(|(eid, _)| eid == id)
                {
                    slot.value = Some(value);
                    slot.ttl = ttl_val;
                } else {
                    self.entries.push((
                        *id,
                        MemorySlot {
                            value: Some(value),
                            ttl: ttl_val,
                        },
                    ));
                    self.present_mask |= bit;
                }
                if ttl_val == NEVER_EXPIRE {
                    self.expiring_mask &= !bit;
                } else {
                    self.expiring_mask |= bit;
                }
            }
        }
    }

    #[must_use]
    pub fn debug_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut mask = self.registered_mask;
        while mask != 0 {
            let index = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let id = MemoryModuleId::new(index as u8);
            let name = id.name();
            let path = name.strip_prefix("minecraft:").unwrap_or(name);
            let desc = if (self.present_mask & (1u128 << index)) != 0 {
                self.entries
                    .iter()
                    .find(|(eid, _)| *eid == id)
                    .map_or_else(|| "-".to_owned(), |(_, slot)| slot.describe())
            } else {
                "-".to_owned()
            };
            lines.push(truncate_description(format!("{path}: {desc}")));
        }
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
