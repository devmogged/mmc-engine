//! Index of dormant entity identities, reconstructed from the saved entity regions.
//!
//! The live list owns active identities; the ledger owns dormant identities and
//! reserves identities during the asynchronous live-to-dormant handoff.
use std::{path::Path, sync::Mutex};

use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::math::vector2::Vector2;
use rustc_hash::{FxHashMap, FxHashSet};
use uuid::Uuid;

use crate::chunk::{
    ChunkEntityData, ChunkReadingError,
    format::{
        anvil::{AnvilRegion, CHUNK_COUNT, REGION_SIZE, SingleChunkDataSerializer},
        linear::LinearV2File,
        pump::PumpFile,
    },
    io::{
        RegionFile,
        converter::{RegionFormat, parse_region_file_name},
    },
};

pub type EntityUuids = FxHashMap<Uuid, usize>;

pub fn record_uuids(records: &[NbtCompound]) -> EntityUuids {
    let mut ids = EntityUuids::default();
    let mut pending: Vec<_> = records.iter().collect();
    while let Some(record) = pending.pop() {
        if let Some(id) = record.get_uuid("UUID") {
            *ids.entry(id).or_default() += 1;
        }
        if let Some(passengers) = record.get_list("Passengers") {
            pending.extend(passengers.iter().filter_map(NbtTag::extract_compound));
        }
    }
    ids
}

#[derive(Clone, Default)]
struct Ledger {
    chunks: FxHashMap<Vector2<i32>, EntityUuids>,
    dormant: FxHashMap<Uuid, Vec<Vector2<i32>>>,
    unloading: FxHashMap<Uuid, usize>,
    complete: bool,
}

impl Ledger {
    fn clear_chunk(&mut self, pos: Vector2<i32>) {
        if let Some(ids) = self.chunks.remove(&pos) {
            for id in ids.into_keys() {
                if let Some(locations) = self.dormant.get_mut(&id) {
                    locations.retain(|chunk| *chunk != pos);
                    if locations.is_empty() {
                        self.dormant.remove(&id);
                    }
                }
            }
        }
    }

    fn add_chunk(&mut self, pos: Vector2<i32>, ids: EntityUuids) {
        if !ids.is_empty() {
            let chunk = self.chunks.entry(pos).or_default();
            for (id, count) in ids {
                *chunk.entry(id).or_default() += count;
                self.dormant
                    .entry(id)
                    .or_default()
                    .extend(std::iter::repeat_n(pos, count));
            }
        }
    }

    fn scan(folder: &Path) -> Result<Self, ChunkReadingError> {
        let mut ledger = Self::default();
        for entry in std::fs::read_dir(folder).map_err(ChunkReadingError::IoError)? {
            let entry = entry.map_err(ChunkReadingError::IoError)?;
            let file_name = entry.file_name();
            let Some((region, format)) = file_name.to_str().and_then(parse_region_file_name) else {
                continue;
            };
            match format {
                RegionFormat::Anvil => ledger.scan_region::<AnvilRegion>(&entry.path(), region)?,
                RegionFormat::Linear => {
                    ledger.scan_region::<LinearV2File>(&entry.path(), region)?;
                }
                RegionFormat::Pump => ledger.scan_region::<PumpFile>(&entry.path(), region)?,
            }
        }
        ledger.complete = true;
        Ok(ledger)
    }

    fn scan_region<R: RegionFile>(
        &mut self,
        path: &Path,
        region: Vector2<i32>,
    ) -> Result<(), ChunkReadingError> {
        let file = R::open(path, region)?;
        for index in 0..CHUNK_COUNT {
            let Some(raw) = file.read_chunk_exact(index)? else {
                continue;
            };
            let coordinate = |region: i32, offset: usize| {
                region
                    .checked_mul(REGION_SIZE as i32)
                    .and_then(|base| base.checked_add(offset as i32))
                    .ok_or(ChunkReadingError::RegionIsInvalid)
            };
            let pos = Vector2::new(
                coordinate(region.x, index % REGION_SIZE)?,
                coordinate(region.y, index / REGION_SIZE)?,
            );
            let chunk = ChunkEntityData::from_bytes(&R::decode_chunk(raw)?, pos)?;
            let records = chunk
                .data
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.add_chunk(pos, record_uuids(&records));
        }
        Ok(())
    }
}

fn decrement(counts: &mut FxHashMap<Uuid, usize>, id: Uuid) {
    if let Some(count) = counts.get_mut(&id) {
        *count -= 1;
        if *count == 0 {
            counts.remove(&id);
        }
    }
}

/// The saved index's proof of a UUID's location.
#[derive(Debug, PartialEq, Eq)]
pub enum SavedEntityUuidLocation {
    /// The index is incomplete or the UUID appears in multiple chunks.
    Unproven,
    /// The complete index has no record of the UUID.
    Absent,
    /// The complete index has records in exactly one chunk.
    Unique(Vector2<i32>),
}

pub struct EntityUuidLedger(Mutex<Ledger>);

impl EntityUuidLedger {
    pub(crate) fn open(folder: &Path) -> Self {
        let ledger = Ledger::scan(folder).unwrap_or_else(|error| {
            tracing::error!("Could not index entity UUIDs in {}: {error}; identity-preserving restores disabled", folder.display());
            Ledger::default()
        });
        Self(Mutex::new(ledger))
    }

    pub(crate) fn copy(&self) -> Self {
        Self(Mutex::new(
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        ))
    }

    pub(crate) fn invalidate(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .complete = false;
    }

    pub(crate) fn empty() -> Self {
        Self(Mutex::new(Ledger {
            complete: true,
            ..Ledger::default()
        }))
    }

    pub(crate) fn replace_chunk(&self, pos: Vector2<i32>, records: &[NbtCompound]) {
        self.acknowledge(pos, record_uuids(records));
    }

    pub(crate) fn acknowledge(&self, pos: Vector2<i32>, ids: EntityUuids) {
        let mut ledger = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ledger.clear_chunk(pos);
        ledger.add_chunk(pos, ids);
    }

    // A failed or unsynced write can still have published either set of UUIDs.
    pub(crate) fn stage(&self, pos: Vector2<i32>, ids: &EntityUuids) -> bool {
        let mut ledger = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = ledger
            .chunks
            .get(&pos)
            .map_or(!ids.is_empty(), |old| old != ids);
        if changed {
            // Images are alternatives. A repeated UUID within one image is
            // ambiguous, but seeing that UUID again in a retry is not.
            let previous = ledger.chunks.get(&pos);
            let additions = ids
                .iter()
                .filter_map(|(&id, &count)| {
                    let old = previous.and_then(|ids| ids.get(&id)).copied().unwrap_or(0);
                    count
                        .checked_sub(old)
                        .filter(|count| *count != 0)
                        .map(|count| (id, count))
                })
                .collect();
            ledger.add_chunk(pos, additions);
        }
        changed
    }

    pub(crate) fn contains_or_unknown(&self, id: Uuid, live: impl FnOnce() -> bool) -> bool {
        // Test the live list under the same lock used to reserve unloads. Activation
        // publishes the live entity before removing the dormant identity.
        let ledger = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !ledger.complete
            || ledger.dormant.contains_key(&id)
            || ledger.unloading.contains_key(&id)
            || live()
    }

    /// None means absence cannot be established while indexing or unloading.
    /// Multiple locations are returned intact so callers reject ambiguous identity.
    pub(crate) fn dormant_locations(&self, id: Uuid) -> Option<Vec<Vector2<i32>>> {
        self.locations(id, || ()).map(|((), dormant)| dormant)
    }

    pub(crate) fn locations<T>(
        &self,
        id: Uuid,
        live: impl FnOnce() -> T,
    ) -> Option<(T, Vec<Vector2<i32>>)> {
        let ledger = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !ledger.complete || ledger.unloading.contains_key(&id) {
            return None;
        }
        let dormant = ledger.dormant.get(&id).map_or_else(Vec::new, |locations| {
            let mut locations = locations.clone();
            locations.sort_unstable_by_key(|pos| (pos.x, pos.y));
            locations
        });
        Some((live(), dormant))
    }

    pub(crate) fn unique_location(&self, id: Uuid) -> SavedEntityUuidLocation {
        let ledger = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !ledger.complete {
            return SavedEntityUuidLocation::Unproven;
        }
        match ledger.dormant.get(&id) {
            None => SavedEntityUuidLocation::Absent,
            Some(locations) if locations.len() == 1 => locations.iter().next().copied().map_or(
                SavedEntityUuidLocation::Absent,
                SavedEntityUuidLocation::Unique,
            ),
            Some(_) => SavedEntityUuidLocation::Unproven,
        }
    }

    pub(crate) fn unload(&self) -> UnloadingUuids<'_> {
        UnloadingUuids {
            ledger: self,
            ids: FxHashSet::default(),
        }
    }
}

/// Reserves UUIDs until their replacement dormant records have been published.
/// An RCU retry can reserve the same identity more than once without leaking it.
pub struct UnloadingUuids<'a> {
    ledger: &'a EntityUuidLedger,
    ids: FxHashSet<Uuid>,
}

impl UnloadingUuids<'_> {
    pub fn reserve(&mut self, id: Uuid) {
        if self.ids.insert(id) {
            let mut ledger = self
                .ledger
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *ledger.unloading.entry(id).or_default() += 1;
        }
    }
}

impl Drop for UnloadingUuids<'_> {
    fn drop(&mut self) {
        let mut ledger = self
            .ledger
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in self.ids.drain() {
            decrement(&mut ledger.unloading, id);
        }
    }
}
