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

#[derive(Default)]
struct Ledger {
    chunks: FxHashMap<Vector2<i32>, FxHashSet<Uuid>>,
    dormant: FxHashMap<Uuid, Vec<Vector2<i32>>>,
    unloading: FxHashMap<Uuid, usize>,
    complete: bool,
}

impl Ledger {
    fn clear_chunk(&mut self, pos: Vector2<i32>) {
        if let Some(ids) = self.chunks.remove(&pos) {
            for id in ids {
                if let Some(locations) = self.dormant.get_mut(&id) {
                    locations.retain(|chunk| *chunk != pos);
                    if locations.is_empty() {
                        self.dormant.remove(&id);
                    }
                }
            }
        }
    }

    fn add_chunk(&mut self, pos: Vector2<i32>, records: &[NbtCompound]) {
        let ids = self.chunks.entry(pos).or_default();
        let mut pending: Vec<_> = records.iter().collect();
        while let Some(record) = pending.pop() {
            if let Some(id) = record.get_uuid("UUID") {
                ids.insert(id);
                self.dormant.entry(id).or_default().push(pos);
            }
            if let Some(passengers) = record.get_list("Passengers") {
                pending.extend(passengers.iter().filter_map(|tag| match tag {
                    NbtTag::Compound(record) => Some(record),
                    _ => None,
                }));
            }
        }
        if ids.is_empty() {
            self.chunks.remove(&pos);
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
            let Some(raw) = file.read_chunk(index)? else {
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
            self.add_chunk(pos, &records);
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

pub struct EntityUuidLedger(Mutex<Ledger>);

impl EntityUuidLedger {
    pub(crate) fn open(folder: &Path) -> Self {
        let ledger = Ledger::scan(folder).unwrap_or_else(|error| {
            tracing::error!("Could not index entity UUIDs in {}: {error}; identity-preserving restores disabled", folder.display());
            Ledger::default()
        });
        Self(Mutex::new(ledger))
    }

    pub(crate) fn replace_chunk(&self, pos: Vector2<i32>, records: &[NbtCompound]) {
        let mut ledger = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ledger.clear_chunk(pos);
        ledger.add_chunk(pos, records);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: Uuid) -> NbtCompound {
        let mut record = NbtCompound::new();
        record.put_uuid("UUID", id);
        record
    }

    #[test]
    fn dormant_passengers_and_duplicate_records_are_indexed() {
        let id = Uuid::new_v4();
        let rider = Uuid::new_v4();
        let mut root = record(id);
        root.put(
            "Passengers",
            NbtTag::List(vec![NbtTag::Compound(record(rider))]),
        );
        let first = Vector2::new(-3, 2);
        let second = Vector2::new(4, -1);
        let ledger = EntityUuidLedger(Mutex::new(Ledger {
            complete: true,
            ..Ledger::default()
        }));
        ledger.replace_chunk(first, &[root]);
        ledger.replace_chunk(second, &[record(id)]);
        assert!(ledger.contains_or_unknown(rider, || false));
        assert_eq!(ledger.dormant_locations(id), Some(vec![first, second]));
        assert_eq!(ledger.dormant_locations(rider), Some(vec![first]));
        ledger.replace_chunk(first, &[]);
        assert!(!ledger.contains_or_unknown(rider, || false));
        assert!(ledger.contains_or_unknown(id, || false));
        assert_eq!(ledger.dormant_locations(id), Some(vec![second]));
        ledger.replace_chunk(second, &[]);
        assert!(!ledger.contains_or_unknown(id, || false));
        assert_eq!(ledger.dormant_locations(id), Some(vec![]));
    }

    #[test]
    fn duplicate_uuid_in_one_chunk_stays_ambiguous_until_replaced() {
        let ledger = EntityUuidLedger(Mutex::new(Ledger {
            complete: true,
            ..Ledger::default()
        }));
        let id = Uuid::new_v4();
        let pos = Vector2::new(-4, 8);
        let mut root = record(id);
        root.put(
            "Passengers",
            NbtTag::List(vec![NbtTag::Compound(record(id))]),
        );
        ledger.replace_chunk(pos, &[root]);
        assert_eq!(ledger.dormant_locations(id), Some(vec![pos, pos]));
        ledger.replace_chunk(pos, &[record(id)]);
        assert_eq!(ledger.dormant_locations(id), Some(vec![pos]));
    }

    #[test]
    fn handoff_reservation_survives_retries_until_dormant_publication() {
        let ledger = EntityUuidLedger(Mutex::new(Ledger {
            complete: true,
            ..Ledger::default()
        }));
        let id = Uuid::new_v4();
        let pos = Vector2::new(0, 0);
        let mut unload = ledger.unload();
        unload.reserve(id);
        unload.reserve(id);
        assert!(ledger.contains_or_unknown(id, || false));
        assert_eq!(ledger.dormant_locations(id), None);
        ledger.replace_chunk(pos, &[record(id)]);
        drop(unload);
        assert!(ledger.contains_or_unknown(id, || false));
        assert_eq!(ledger.dormant_locations(id), Some(vec![pos]));
        ledger.replace_chunk(pos, &[]);
        assert!(ledger.contains_or_unknown(id, || true));
        assert!(!ledger.contains_or_unknown(id, || false));
    }

    #[test]
    fn incomplete_index_fails_closed() {
        let ledger = EntityUuidLedger(Mutex::new(Ledger::default()));
        assert!(ledger.contains_or_unknown(Uuid::new_v4(), || false));
        assert_eq!(ledger.dormant_locations(Uuid::new_v4()), None);
    }

    #[test]
    fn rebuild_from_each_region_format_without_activating_chunks() {
        use crate::chunk::io::region_chunk_index;
        use pumpkin_config::chunk::AnvilChunkConfig;
        use std::sync::atomic::AtomicBool;

        fn write<R: RegionFile>(folder: &Path, pos: Vector2<i32>, id: Uuid, config: &R::Config) {
            let region = crate::chunk::io::region_of(pos);
            let mut file = R::open(&folder.join(R::file_name(region)), region).unwrap();
            let chunk = ChunkEntityData {
                x: pos.x,
                z: pos.y,
                data: Mutex::new(vec![record(id)]),
                live: AtomicBool::new(false),
                dirty: AtomicBool::new(true),
            };
            let encoded = R::encode_chunk(chunk.to_bytes().unwrap(), config).unwrap();
            file.stage_chunk(region_chunk_index(pos), encoded);
            file.flush(true).unwrap();
        }

        let dir = tempfile::TempDir::new().unwrap();
        let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let positions = [
            Vector2::new(-33, 2),
            Vector2::new(34, -65),
            Vector2::new(12, 3),
        ];
        write::<AnvilRegion>(
            dir.path(),
            positions[0],
            ids[0],
            &AnvilChunkConfig::default(),
        );
        write::<LinearV2File>(dir.path(), positions[1], ids[1], &());
        write::<PumpFile>(dir.path(), positions[2], ids[2], &());
        let ledger = EntityUuidLedger::open(dir.path());
        for (pos, id) in positions.into_iter().zip(ids) {
            assert!(ledger.contains_or_unknown(id, || false));
            ledger.replace_chunk(pos, &[]);
            assert!(!ledger.contains_or_unknown(id, || false));
        }
        assert!(!ledger.contains_or_unknown(Uuid::new_v4(), || false));
    }
}
