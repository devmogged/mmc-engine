use std::sync::{Mutex, MutexGuard, OnceLock};

use pumpkin_nbt::compound::NbtCompound;

/// Lazily boxed deferred loot-table key and seed shared by container block entities.
///
/// Keeps player-placed and already-unpacked containers free of an inline
/// `Mutex<Option<String>>` + `i64` (~72-104 B -> 16 B), and makes `has_loot_table()`
/// and `write_nbt()` lock-free when no loot table is present.
type LootTableEntry = (String, i64);
type LootTableInner = Mutex<Option<LootTableEntry>>;

#[derive(Default)]
pub struct LootTableSlot(OnceLock<Box<LootTableInner>>);

impl LootTableSlot {
    #[must_use]
    pub const fn new() -> Self {
        Self(OnceLock::new())
    }

    #[must_use]
    pub fn from_nbt(nbt: &NbtCompound) -> Self {
        let Some(key) = nbt.get_string("LootTable").map(str::to_owned) else {
            return Self::new();
        };
        let seed = nbt.get_long("LootTableSeed").unwrap_or(0);
        let lock = OnceLock::new();
        let _ = lock.set(Box::new(Mutex::new(Some((key, seed)))));
        Self(lock)
    }

    #[must_use]
    pub fn has_loot_table(&self) -> bool {
        let Some(lock) = self.0.get() else {
            return false;
        };
        lock.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    #[must_use]
    pub fn try_has_loot_table(&self) -> bool {
        let Some(lock) = self.0.get() else {
            return false;
        };
        let Ok(guard) = lock.try_lock() else {
            return true;
        };
        guard.is_some()
    }

    #[must_use]
    pub fn key(&self) -> Option<String> {
        let lock = self.0.get()?;
        lock.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|(key, _)| key.clone())
    }

    pub fn take(&self) -> Option<(String, i64)> {
        let lock = self.0.get()?;
        lock.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    pub fn set(&self, key: String, seed: i64) {
        let mut guard = self
            .0
            .get_or_init(|| Box::new(Mutex::new(None)))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some((key, seed));
    }

    /// Writes `LootTable` (and non-zero `LootTableSeed`) to `nbt` if a deferred loot table is
    /// pending, returning `true` when written and `false` when no loot table is pending.
    pub fn write_nbt(&self, nbt: &mut NbtCompound) -> bool {
        let Some(lock) = self.0.get() else {
            return false;
        };
        let guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((key, seed)) = guard.as_ref() else {
            return false;
        };
        nbt.put_string("LootTable", key.clone());
        if *seed != 0 {
            nbt.put_long("LootTableSeed", *seed);
        }
        true
    }

    /// Locks the underlying slot if initialized, for atomic check-and-clear during live
    /// container conversion.
    pub(crate) fn lock_if_initialized(&self) -> Option<MutexGuard<'_, Option<(String, i64)>>> {
        self.0.get().map(|lock| {
            lock.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
    }
}
