use std::{
    any::Any,
    sync::atomic::{AtomicU64, Ordering},
    sync::{Mutex, PoisonError},
};

use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::{position::BlockPos, vector2::Vector2};

use super::BlockEntity;
use crate::world::World;
use pumpkin_data::BlockStateId;
use std::sync::OnceLock;

#[derive(Clone, Copy)]
pub enum Change {
    State(BlockStateId, BlockStateId),
    /// Replaced by a `BlockFlags::MOVED` write, such as a contraption picking the block up.
    Moved(BlockStateId, BlockStateId),
    Loaded(BlockStateId),
    /// An external NBT load replaced the live content record. The new incarnation
    /// lets observers discard notifications superseded by another replacement.
    ExternalNbtEdited(BlockStateId, u64),
    Unloaded,
}

type Observer = fn(&World, BlockPos, Change);
static OBSERVER: OnceLock<Observer> = OnceLock::new();
type ChunkObserver = fn(&World, Vector2<i32>, bool);
static CHUNK_OBSERVER: OnceLock<ChunkObserver> = OnceLock::new();

pub fn observe(observer: Observer) -> bool {
    OBSERVER.set(observer).is_ok()
}

/// Observe a chunk becoming available or leaving the loaded chunk set.
pub fn observe_chunks(observer: ChunkObserver) -> bool {
    CHUNK_OBSERVER.set(observer).is_ok()
}

pub(crate) fn observes_chunks() -> bool {
    CHUNK_OBSERVER.get().is_some()
}

pub(crate) fn notify_chunk(world: &World, position: Vector2<i32>, loaded: bool) {
    if let Some(observer) = CHUNK_OBSERVER.get() {
        observer(world, position, loaded);
    }
}

pub(crate) fn state_changed(
    world: &World,
    pos: BlockPos,
    old: BlockStateId,
    new: BlockStateId,
    moved: bool,
) {
    if old != new && (!old.is_vanilla() || !new.is_vanilla()) {
        let change = if moved {
            Change::Moved(old, new)
        } else {
            Change::State(old, new)
        };
        notify(world, pos, change);
    }
}

pub(crate) fn notify(world: &World, position: BlockPos, change: Change) {
    if let Some(observer) = OBSERVER.get() {
        observer(world, position, change);
    }
}

pub struct ContentBlockEntity {
    id: &'static str,
    position: BlockPos,
    /// Process-local identity; never persisted or reused for a replacement.
    incarnation: u64,
    data: Mutex<NbtCompound>,
}

static NEXT_INCARNATION: AtomicU64 = AtomicU64::new(1);

impl ContentBlockEntity {
    #[must_use]
    pub fn new(id: &'static str, position: BlockPos) -> Self {
        Self {
            id,
            position,
            incarnation: NEXT_INCARNATION.fetch_add(1, Ordering::Relaxed),
            data: Mutex::new(NbtCompound::new()),
        }
    }

    #[must_use]
    pub const fn incarnation(&self) -> u64 {
        self.incarnation
    }

    #[must_use]
    pub fn from_saved(id: &'static str, data: &NbtCompound, position: BlockPos) -> Self {
        let entity = Self::new(id, position);
        entity.set_data(data.clone());
        entity
    }

    pub fn set_data(&self, mut data: NbtCompound) {
        // The world owns the persisted plugin metadata, not the content mod.
        // In particular, a reload must not copy it into the opaque content
        // fields and resurrect a subsequently deleted metadata key.
        for key in ["id", "x", "y", "z", "PumpkinCustomData", "BukkitValues"] {
            data.child_tags.remove(key);
        }
        *self.data.lock().unwrap_or_else(PoisonError::into_inner) = data;
    }

    /// Compare the full saved snapshot, then replace only the custom fields.
    /// The comparison and mutation share the entity data lock.
    pub fn compare_data(
        &self,
        expected: &NbtCompound,
        replacement: &NbtCompound,
    ) -> Option<NbtCompound> {
        self.compare_data_with(expected, replacement, || Some(()))
            .map(|(saved, ())| saved)
    }

    /// As `compare_data`, with a nonblocking preparation of another participant.
    /// The returned guard must keep that participant locked until the caller
    /// publishes its already-validated changes. The callback must not call
    /// world operations, invoke plugins, or mutate the other participant.
    pub fn compare_data_with<T>(
        &self,
        expected: &NbtCompound,
        replacement: &NbtCompound,
        prepare: impl FnOnce() -> Option<T>,
    ) -> Option<(NbtCompound, T)> {
        let metadata_matches = |nbt: &NbtCompound| {
            nbt.get_string("id") == Some(self.id)
                && nbt.get_int("x") == Some(self.position.0.x)
                && nbt.get_int("y") == Some(self.position.0.y)
                && nbt.get_int("z") == Some(self.position.0.z)
        };
        if !metadata_matches(expected) || !metadata_matches(replacement) {
            return None;
        }
        if [expected, replacement]
            .iter()
            .any(|nbt| nbt.get("PumpkinCustomData").is_some() || nbt.get("BukkitValues").is_some())
        {
            return None;
        }
        let mut expected_fields = expected.clone();
        let mut replacement_fields = replacement.clone();
        for key in ["id", "x", "y", "z"] {
            expected_fields.child_tags.remove(key);
            replacement_fields.child_tags.remove(key);
        }
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        if *data != expected_fields {
            return None;
        }
        let prepared = prepare()?;
        *data = replacement_fields;
        Some((replacement.clone(), prepared))
    }

    /// Compare a complete saved snapshot without changing this entity. Callers
    /// must additionally guard the live Arc and block state, as data equality
    /// alone cannot detect replacement at the same position (ABA).
    pub fn data_matches(&self, expected: &NbtCompound) -> bool {
        if expected.get_string("id") != Some(self.id)
            || expected.get_int("x") != Some(self.position.0.x)
            || expected.get_int("y") != Some(self.position.0.y)
            || expected.get_int("z") != Some(self.position.0.z)
        {
            return false;
        }
        let mut expected_fields = expected.clone();
        for key in ["id", "x", "y", "z"] {
            expected_fields.child_tags.remove(key);
        }
        *self.data.lock().unwrap_or_else(PoisonError::into_inner) == expected_fields
    }
}

impl BlockEntity for ContentBlockEntity {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.child_tags.extend(
            self.data
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .child_tags
                .clone(),
        );
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self {
        let id = nbt
            .get_string("id")
            .and_then(pumpkin_data::content::entity_name)
            .unwrap_or("pumpkin:content");
        Self::from_saved(id, nbt, position)
    }

    fn resource_location(&self) -> &'static str {
        self.id
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_util::math::vector3::Vector3;

    #[test]
    fn compare_data_rejects_stale_snapshot_and_changed_identity() {
        let entity = ContentBlockEntity::new("test:container", BlockPos(Vector3::new(1, 2, 3)));
        let replacement =
            ContentBlockEntity::new("test:container", BlockPos(Vector3::new(1, 2, 3)));
        assert_ne!(entity.incarnation(), replacement.incarnation());
        let mut original = NbtCompound::new();
        entity.write_internal(&mut original);
        let mut first = original.clone();
        first.put_string("LootrId", "first".to_owned());
        assert_eq!(entity.compare_data(&original, &first), Some(first.clone()));
        let mut second = first.clone();
        second.put_string("LootrId", "second".to_owned());
        assert!(entity.compare_data(&original, &second).is_none());
        let mut wrong_position = second.clone();
        wrong_position.put_int("x", 2);
        assert!(entity.compare_data(&first, &wrong_position).is_none());
        assert_eq!(entity.compare_data(&first, &second), Some(second.clone()));
        let mut saved = NbtCompound::new();
        entity.write_internal(&mut saved);
        assert_eq!(saved, second);
        assert!(entity.data_matches(&second));
        assert!(!entity.data_matches(&first));
        assert!(!entity.data_matches(&wrong_position));
    }

    #[test]
    fn saved_plugin_metadata_is_not_content_data() {
        let pos = BlockPos(Vector3::new(1, 2, 3));
        let mut saved = NbtCompound::new();
        ContentBlockEntity::new("test:container", pos).write_internal(&mut saved);
        saved.put_int("Count", 7);
        let mut metadata = NbtCompound::new();
        metadata.put_int("value", 42);
        saved.put_compound("PumpkinCustomData", metadata.clone());
        saved.put_compound("BukkitValues", metadata);
        let entity = ContentBlockEntity::from_saved("test:container", &saved, pos);
        let mut before = NbtCompound::new();
        entity.write_internal(&mut before);
        assert_eq!(before.get_int("Count"), Some(7));
        assert!(before.get("PumpkinCustomData").is_none());
        assert!(before.get("BukkitValues").is_none());
        assert!(entity.compare_data(&before, &saved).is_none());
        let mut after = before.clone();
        after.put_int("Count", 8);
        assert_eq!(entity.compare_data(&before, &after), Some(after));
    }

    #[test]
    fn prepared_participant_rejection_leaves_entity_unchanged() {
        let entity = ContentBlockEntity::new("test:container", BlockPos(Vector3::new(1, 2, 3)));
        let mut before = NbtCompound::new();
        entity.write_internal(&mut before);
        let mut after = before.clone();
        after.put_int("Payment", 10);
        assert!(
            entity
                .compare_data_with(&before, &after, || None::<()>)
                .is_none()
        );
        assert!(entity.data_matches(&before));
        let lock = Mutex::new(7);
        let (saved, mut guard) = entity
            .compare_data_with(&before, &after, || lock.try_lock().ok())
            .unwrap();
        assert_eq!(saved, after);
        assert!(lock.try_lock().is_err());
        *guard -= 3;
        drop(guard);
        assert_eq!(*lock.lock().unwrap(), 4);
        assert!(entity.data_matches(&after));
        assert!(
            entity
                .compare_data_with::<()>(&before, &after, || panic!(
                    "stale entity prepared a participant"
                ))
                .is_none()
        );
    }
}
