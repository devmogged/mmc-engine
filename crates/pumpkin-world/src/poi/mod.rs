use rustc_hash::{FxHashMap, FxHashSet};
use std::io::{BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use pumpkin_data::poi_type::PoiType;
use pumpkin_data::tag::{PointOfInterestType, Taggable};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

mod record;
mod section_pos;

pub use record::{Occupancy, PoiRecord};
pub use section_pos::SectionPos;

/// POI type identifier for nether portals
pub const POI_TYPE_NETHER_PORTAL: &str = "minecraft:nether_portal";

/// MCA format constants
const SECTOR_SIZE: usize = 4096;
const REGION_SIZE: usize = 32;
const CHUNK_COUNT: usize = REGION_SIZE * REGION_SIZE;
const HEADER_SIZE: usize = SECTOR_SIZE * 2; // Location table + timestamp table

/// Compression type for MCA format
const COMPRESSION_ZLIB: u8 = 2;

const DATA_VERSION: i32 = pumpkin_data::game_version::WORLD_VERSION;

/// A single Point of Interest entry (serializable)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoiEntry {
    pub x: i32,
    pub y: i32,
    pub z: i32,
    #[serde(rename = "type")]
    pub poi_type: String,
    pub free_tickets: i32,
    #[serde(skip)]
    parsed_type: Option<PoiType>,
}

impl PoiEntry {
    #[must_use]
    pub fn new_portal(pos: BlockPos) -> Self {
        Self {
            x: pos.0.x,
            y: pos.0.y,
            z: pos.0.z,
            poi_type: POI_TYPE_NETHER_PORTAL.to_string(),
            free_tickets: 0,
            parsed_type: PoiType::from_name(POI_TYPE_NETHER_PORTAL),
        }
    }

    #[must_use]
    pub const fn pos(&self) -> BlockPos {
        BlockPos(Vector3::new(self.x, self.y, self.z))
    }

    #[inline]
    fn resolved_type(&self) -> Option<PoiType> {
        self.parsed_type
            .or_else(|| PoiType::from_name(&self.poi_type))
    }
}

/// POI section data (serializable) - vanilla format
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PoiSectionData {
    #[serde(default)]
    pub valid: i8,
    #[serde(default)]
    pub records: Vec<PoiEntry>,
}

/// POI chunk data (serializable) - vanilla format
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PoiChunkData {
    pub data_version: i32,
    /// Sections keyed by Y section coordinate (e.g., "-1", "0", "1", "4")
    pub sections: FxHashMap<String, PoiSectionData>,
}

/// POI data for a single region (32x32 chunks) using MCA format
#[derive(Debug, Default)]
pub struct PoiRegion {
    /// Entries indexed by section, then by block position
    sections: FxHashMap<SectionPos, FxHashMap<(i32, i32, i32), PoiEntry>>,
    /// Non-empty section positions indexed by chunk `(chunk_x, chunk_z)` for O(local) radius scans.
    chunk_sections: FxHashMap<(i32, i32), Vec<SectionPos>>,
    /// Per-type entry counts across this region for O(1) absent-type query skips.
    type_counts: FxHashMap<String, usize>,
    /// Total POI entries across all sections in this region.
    entry_count: usize,
    /// Cached Zlib-compressed chunk payloads and MCA timestamps keyed by chunk index (0..1024),
    /// so `save` only re-serializes and re-compresses chunks modified since the last load/save.
    cached_chunks: FxHashMap<usize, (Vec<u8>, u32)>,
    /// Track which chunks are dirty
    dirty_chunks: rustc_hash::FxHashSet<(i32, i32)>,
    dirty: bool,
}

impl PoiRegion {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    const fn pos_key(pos: &BlockPos) -> (i32, i32, i32) {
        (pos.0.x, pos.0.y, pos.0.z)
    }

    /// Get chunk index in MCA file (0-1023)
    const fn chunk_index(chunk_x: i32, chunk_z: i32) -> usize {
        let local_x = chunk_x & 31;
        let local_z = chunk_z & 31;
        ((local_z << 5) | local_x) as usize
    }

    fn mark_dirty(&mut self, chunk_x: i32, chunk_z: i32) {
        self.dirty_chunks.insert((chunk_x, chunk_z));
        self.dirty = true;
    }

    fn section_entries(
        &self,
        section: SectionPos,
    ) -> Option<&FxHashMap<(i32, i32, i32), PoiEntry>> {
        self.sections.get(&section)
    }

    fn entry_at(&self, pos: &BlockPos) -> Option<&PoiEntry> {
        self.section_entries(SectionPos::of(pos))?
            .get(&Self::pos_key(pos))
    }

    fn entry_at_mut(&mut self, pos: &BlockPos) -> Option<&mut PoiEntry> {
        let section = SectionPos::of(pos);
        let key = Self::pos_key(pos);
        if !self.sections.get(&section)?.contains_key(&key) {
            return None;
        }
        self.mark_dirty(pos.0.x >> 4, pos.0.z >> 4);
        self.sections.get_mut(&section)?.get_mut(&key)
    }

    fn increment_type_count(&mut self, poi_type: &str) {
        if let Some(count) = self.type_counts.get_mut(poi_type) {
            *count += 1;
        } else {
            self.type_counts.insert(poi_type.to_string(), 1);
        }
        self.entry_count += 1;
    }

    fn decrement_type_count(&mut self, poi_type: &str) {
        if let Some(count) = self.type_counts.get_mut(poi_type) {
            if *count <= 1 {
                self.type_counts.remove(poi_type);
            } else {
                *count -= 1;
            }
        }
        self.entry_count = self.entry_count.saturating_sub(1);
    }

    fn insert_loaded(&mut self, entry: PoiEntry) {
        let section = SectionPos::of(&entry.pos());
        let key = (entry.x, entry.y, entry.z);
        let poi_type = entry.poi_type.clone();
        let entries = self.sections.entry(section).or_insert_with(|| {
            self.chunk_sections
                .entry((section.x, section.z))
                .or_default()
                .push(section);
            FxHashMap::default()
        });
        let prev = entries.insert(key, entry);
        if let Some(old) = prev {
            self.decrement_type_count(&old.poi_type);
        }
        self.increment_type_count(&poi_type);
    }

    pub fn add(&mut self, entry: PoiEntry) -> Option<PoiEntry> {
        self.mark_dirty(entry.x >> 4, entry.z >> 4);
        let section = SectionPos::of(&entry.pos());
        let key = (entry.x, entry.y, entry.z);
        let poi_type = entry.poi_type.clone();
        let entries = self.sections.entry(section).or_insert_with(|| {
            self.chunk_sections
                .entry((section.x, section.z))
                .or_default()
                .push(section);
            FxHashMap::default()
        });
        let prev = entries.insert(key, entry);
        if let Some(old) = &prev {
            self.decrement_type_count(&old.poi_type);
        }
        self.increment_type_count(&poi_type);
        prev
    }

    pub fn remove(&mut self, pos: &BlockPos) -> Option<PoiEntry> {
        let section = SectionPos::of(pos);
        let key = Self::pos_key(pos);
        let removed = self
            .sections
            .get_mut(&section)
            .and_then(|entries| entries.remove(&key));
        if let Some(old) = &removed {
            self.decrement_type_count(&old.poi_type);
            self.mark_dirty(pos.0.x >> 4, pos.0.z >> 4);
            if self.sections.get(&section).is_some_and(FxHashMap::is_empty) {
                self.sections.remove(&section);
                if let Some(list) = self.chunk_sections.get_mut(&(section.x, section.z)) {
                    list.retain(|&s| s != section);
                    if list.is_empty() {
                        self.chunk_sections.remove(&(section.x, section.z));
                    }
                }
            }
        }
        removed
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.entry_count
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entry_count == 0
    }

    #[must_use]
    pub fn has_type(&self, poi_type: &str) -> bool {
        self.type_counts.contains_key(poi_type)
    }

    #[must_use]
    pub fn has_chunk_entries(&self, chunk_x: i32, chunk_z: i32) -> bool {
        self.chunk_sections.contains_key(&(chunk_x, chunk_z))
    }

    fn chunk_section_positions(&self, chunk_x: i32, chunk_z: i32) -> Option<&[SectionPos]> {
        self.chunk_sections
            .get(&(chunk_x, chunk_z))
            .map(Vec::as_slice)
    }

    /// Visits every entry whose chunk lies inside `[min_chunk_x..=max_chunk_x]` and
    /// `[min_chunk_z..=max_chunk_z]` within this region, choosing between direct chunk lookup
    /// and populated-chunk iteration in `O(min(query_chunks, populated_chunks))`.
    fn for_each_entry_in_chunk_bounds(
        &self,
        region_coords: (i32, i32),
        chunk_bounds: (i32, i32, i32, i32),
        mut visitor: impl FnMut(&PoiEntry),
    ) {
        if self.chunk_sections.is_empty() {
            return;
        }
        let (rx, rz) = region_coords;
        let (min_chunk_x, max_chunk_x, min_chunk_z, max_chunk_z) = chunk_bounds;
        let region_min_cx = rx << 5;
        let region_max_cx = region_min_cx + 31;
        let region_min_cz = rz << 5;
        let region_max_cz = region_min_cz + 31;

        let start_cx = min_chunk_x.max(region_min_cx);
        let end_cx = max_chunk_x.min(region_max_cx);
        let start_cz = min_chunk_z.max(region_min_cz);
        let end_cz = max_chunk_z.min(region_max_cz);
        if start_cx > end_cx || start_cz > end_cz {
            return;
        }

        let query_chunks = usize::try_from(end_cx - start_cx + 1).unwrap_or(0)
            * usize::try_from(end_cz - start_cz + 1).unwrap_or(0);

        if self.chunk_sections.len() <= query_chunks {
            for (&(cx, cz), section_list) in &self.chunk_sections {
                if cx < start_cx || cx > end_cx || cz < start_cz || cz > end_cz {
                    continue;
                }
                for &section_pos in section_list {
                    if let Some(entries) = self.sections.get(&section_pos) {
                        for entry in entries.values() {
                            visitor(entry);
                        }
                    }
                }
            }
        } else {
            for cx in start_cx..=end_cx {
                for cz in start_cz..=end_cz {
                    if let Some(section_list) = self.chunk_sections.get(&(cx, cz)) {
                        for &section_pos in section_list {
                            if let Some(entries) = self.sections.get(&section_pos) {
                                for entry in entries.values() {
                                    visitor(entry);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[must_use]
    pub fn get_all(&self) -> Vec<&PoiEntry> {
        self.sections
            .values()
            .flat_map(|entries| entries.values())
            .collect()
    }

    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_clean(&mut self) {
        self.dirty = false;
        self.dirty_chunks.clear();
    }

    /// Group entries by chunk, then create chunk NBT data
    fn get_chunk_data(&self, chunk_x: i32, chunk_z: i32) -> Option<PoiChunkData> {
        let section_list = self.chunk_sections.get(&(chunk_x, chunk_z))?;
        let mut sections: FxHashMap<String, PoiSectionData> =
            FxHashMap::with_capacity_and_hasher(section_list.len(), rustc_hash::FxBuildHasher);

        for &section_pos in section_list {
            let Some(entries) = self.sections.get(&section_pos) else {
                continue;
            };
            if entries.is_empty() {
                continue;
            }
            let section_key = section_pos.y.to_string();
            let section = sections
                .entry(section_key)
                .or_insert_with(|| PoiSectionData {
                    valid: 1,
                    records: Vec::with_capacity(entries.len()),
                });
            section.records.extend(entries.values().cloned());
        }

        if sections.is_empty() {
            None
        } else {
            Some(PoiChunkData {
                data_version: DATA_VERSION,
                sections,
            })
        }
    }

    /// Compress chunk data to bytes
    fn compress_chunk_data(chunk_data: &PoiChunkData) -> std::io::Result<Vec<u8>> {
        let mut root = pumpkin_nbt::compound::NbtCompound::new();
        root.put_int("DataVersion", chunk_data.data_version);

        let mut sections_comp = pumpkin_nbt::compound::NbtCompound::new();
        for (sec_key, sec_data) in &chunk_data.sections {
            let mut sec_comp = pumpkin_nbt::compound::NbtCompound::new();
            sec_comp.put_byte("Valid", sec_data.valid);
            let mut rec_list = Vec::new();
            for rec in &sec_data.records {
                let mut rec_comp = pumpkin_nbt::compound::NbtCompound::new();
                rec_comp.put_int("x", rec.x);
                rec_comp.put_int("y", rec.y);
                rec_comp.put_int("z", rec.z);
                rec_comp.put_string("type", rec.poi_type.clone());
                rec_comp.put_int("free_tickets", rec.free_tickets);
                rec_list.push(pumpkin_nbt::tag::NbtTag::Compound(rec_comp));
            }
            sec_comp.put_list("Records", rec_list);
            sections_comp.put_compound(sec_key, sec_comp);
        }
        root.put_compound("Sections", sections_comp);

        let uncompressed = pumpkin_nbt::Nbt::from(root).write();
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&uncompressed)?;
        encoder.finish()
    }

    /// Decompress chunk data from bytes
    fn decompress_chunk_data(compressed: &[u8]) -> std::io::Result<PoiChunkData> {
        let mut decoder = ZlibDecoder::new(compressed);
        let mut uncompressed = Vec::new();
        decoder.read_to_end(&mut uncompressed)?;

        let mut cursor = Cursor::new(uncompressed);
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(
            pumpkin_nbt::deserializer::NbtStreamReader(&mut cursor),
        );
        let nbt = pumpkin_nbt::Nbt::read(&mut reader)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;

        let data_version = nbt.get_int("DataVersion").unwrap_or(DATA_VERSION);
        let mut sections = FxHashMap::default();

        if let Some(sec_tag) = nbt.get_compound("Sections") {
            for (sec_key, tag) in &sec_tag.child_tags {
                if let pumpkin_nbt::tag::NbtTag::Compound(sec_comp) = tag {
                    let valid = sec_comp.get_byte("Valid").unwrap_or(1);
                    let mut records = Vec::new();
                    if let Some(pumpkin_nbt::tag::NbtTag::List(rec_list)) = sec_comp.get("Records")
                    {
                        for rec_t in rec_list {
                            if let pumpkin_nbt::tag::NbtTag::Compound(rc) = rec_t {
                                let poi_type = rc
                                    .get_string("type")
                                    .unwrap_or(POI_TYPE_NETHER_PORTAL)
                                    .to_string();
                                let parsed_type = PoiType::from_name(&poi_type);
                                records.push(PoiEntry {
                                    x: rc.get_int("x").unwrap_or(0),
                                    y: rc.get_int("y").unwrap_or(0),
                                    z: rc.get_int("z").unwrap_or(0),
                                    poi_type,
                                    free_tickets: rc.get_int("free_tickets").unwrap_or(0),
                                    parsed_type,
                                });
                            }
                        }
                    }
                    sections.insert(sec_key.to_string(), PoiSectionData { valid, records });
                }
            }
        }

        Ok(PoiChunkData {
            data_version,
            sections,
        })
    }

    pub fn save(&mut self, path: &Path) -> std::io::Result<()> {
        if !self.dirty {
            return Ok(());
        }

        if self.entry_count == 0 {
            // Don't save empty regions, delete the file if it exists
            if path.exists() {
                std::fs::remove_file(path)?;
            }
            self.cached_chunks.clear();
            self.dirty = false;
            self.dirty_chunks.clear();
            return Ok(());
        }

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as u32);

        // Re-serialize and compress only chunks dirtied since the last load/save.
        let mut chunks_to_encode: FxHashSet<(i32, i32)> = std::mem::take(&mut self.dirty_chunks);
        // Safety guard: if a caller invoked `mark_clean` before saving, ensure every populated
        // chunk has a cached compressed payload.
        for &(chunk_x, chunk_z) in self.chunk_sections.keys() {
            let index = Self::chunk_index(chunk_x, chunk_z);
            if !self.cached_chunks.contains_key(&index) {
                chunks_to_encode.insert((chunk_x, chunk_z));
            }
        }

        for (chunk_x, chunk_z) in chunks_to_encode {
            let index = Self::chunk_index(chunk_x, chunk_z);
            if let Some(chunk_data) = self.get_chunk_data(chunk_x, chunk_z) {
                let compressed = Self::compress_chunk_data(&chunk_data)?;
                self.cached_chunks.insert(index, (compressed, timestamp));
            } else {
                self.cached_chunks.remove(&index);
            }
        }

        // Build MCA header in a single 8 KiB buffer and stream padded chunks via BufWriter.
        let mut header = [0u8; HEADER_SIZE];
        let mut ordered_indices: Vec<usize> = self.cached_chunks.keys().copied().collect();
        ordered_indices.sort_unstable();

        // Start after header (2 sectors)
        let mut current_sector: u32 = 2;
        for &index in &ordered_indices {
            let (compressed, chunk_ts) = &self.cached_chunks[&index];
            let data_len = compressed.len() + 5; // 4 bytes length + 1 byte compression + data
            let sector_count = data_len.div_ceil(SECTOR_SIZE) as u32;
            let loc = (current_sector << 8) | sector_count;
            let loc_offset = index * 4;
            header[loc_offset..loc_offset + 4].copy_from_slice(&loc.to_be_bytes());
            let ts_offset = SECTOR_SIZE + loc_offset;
            header[ts_offset..ts_offset + 4].copy_from_slice(&chunk_ts.to_be_bytes());
            current_sector += sector_count;
        }

        // Write file through a single buffered writer instead of 3,000+ unbuffered syscalls.
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let file = std::fs::File::create(path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        writer.write_all(&header)?;

        let zero_pad = [0u8; SECTOR_SIZE];
        for index in ordered_indices {
            let (compressed, _) = &self.cached_chunks[&index];
            let data_len = compressed.len() + 5;
            let sector_count = data_len.div_ceil(SECTOR_SIZE);
            let padded_len = sector_count * SECTOR_SIZE;
            let length = (compressed.len() + 1) as u32; // +1 for compression byte
            writer.write_all(&length.to_be_bytes())?;
            writer.write_all(&[COMPRESSION_ZLIB])?;
            writer.write_all(compressed)?;
            let pad_len = padded_len - data_len;
            if pad_len > 0 {
                writer.write_all(&zero_pad[..pad_len])?;
            }
        }
        writer.flush()?;

        self.dirty = false;
        Ok(())
    }

    pub fn load(path: &Path) -> std::io::Result<Self> {
        if !path.exists() {
            return Ok(Self::new());
        }

        let file_data = std::fs::read(path)?;
        if file_data.len() < HEADER_SIZE {
            return Ok(Self::new());
        }

        let mut region = Self::new();

        // Parse location table
        for index in 0..CHUNK_COUNT {
            let offset = index * 4;
            let location = u32::from_be_bytes([
                file_data[offset],
                file_data[offset + 1],
                file_data[offset + 2],
                file_data[offset + 3],
            ]);

            let sector_offset = (location >> 8) as usize;
            let sector_count = (location & 0xFF) as usize;

            if sector_offset == 0 || sector_count == 0 {
                continue;
            }

            let byte_offset = sector_offset * SECTOR_SIZE;
            let byte_end = byte_offset + sector_count * SECTOR_SIZE;

            if byte_end > file_data.len() {
                continue;
            }

            // Read chunk data
            let chunk_bytes = &file_data[byte_offset..byte_end];
            if chunk_bytes.len() < 5 {
                continue;
            }

            let length = u32::from_be_bytes([
                chunk_bytes[0],
                chunk_bytes[1],
                chunk_bytes[2],
                chunk_bytes[3],
            ]) as usize;
            let compression = chunk_bytes[4];

            if compression != COMPRESSION_ZLIB || length < 1 || length > chunk_bytes.len() - 4 {
                continue;
            }

            let compressed = &chunk_bytes[5..5 + length - 1];
            let ts_offset = SECTOR_SIZE + offset;
            let timestamp = u32::from_be_bytes([
                file_data[ts_offset],
                file_data[ts_offset + 1],
                file_data[ts_offset + 2],
                file_data[ts_offset + 3],
            ]);

            match Self::decompress_chunk_data(compressed) {
                Ok(chunk_data) => {
                    let mut had_entries = false;
                    for (_section_key, section) in chunk_data.sections {
                        for entry in section.records {
                            had_entries = true;
                            region.insert_loaded(entry);
                        }
                    }
                    if had_entries {
                        region
                            .cached_chunks
                            .insert(index, (compressed.to_vec(), timestamp));
                    }
                }
                Err(e) => {
                    warn!("Failed to parse POI chunk at index {index}: {e}");
                }
            }
        }

        region.dirty = false;
        Ok(region)
    }
}

fn poi_type_string(poi_type: PoiType) -> String {
    format!("minecraft:{}", poi_type.name())
}

fn typed_record(entry: &PoiEntry) -> Option<PoiRecord> {
    Some(PoiRecord {
        pos: entry.pos(),
        poi_type: entry.resolved_type()?,
        free_tickets: entry.free_tickets,
    })
}

fn section_is_village_center(entries: &FxHashMap<(i32, i32, i32), PoiEntry>) -> bool {
    entries.values().any(|entry| {
        typed_record(entry).is_some_and(|record| {
            record
                .poi_type
                .has_tag(&PointOfInterestType::MINECRAFT_VILLAGE)
                && record.is_occupied()
        })
    })
}

fn distance_sq(center: BlockPos, pos: BlockPos) -> i64 {
    let dx = i64::from(pos.0.x) - i64::from(center.0.x);
    let dy = i64::from(pos.0.y) - i64::from(center.0.y);
    let dz = i64::from(pos.0.z) - i64::from(center.0.z);
    dx * dx + dy * dy + dz * dz
}

fn sort_records(records: &mut [PoiRecord], center: BlockPos) {
    records.sort_unstable_by_key(|record| {
        (
            distance_sq(center, record.pos),
            record.pos.0.x,
            record.pos.0.y,
            record.pos.0.z,
        )
    });
}

const POI_TYPE_SLOTS: usize = 32;

/// Region-based POI storage using MCA format
pub struct PoiStorage {
    /// Path to the poi folder
    folder: PathBuf,
    /// Loaded regions, keyed by (`region_x`, `region_z`)
    regions: FxHashMap<(i32, i32), PoiRegion>,
    /// Loaded sections currently containing at least one occupied village POI.
    village_centers: FxHashSet<SectionPos>,
    /// Cached Manhattan distance from a section to the nearest occupied village center.
    village_distance_cache: FxHashMap<SectionPos, i32>,
    /// Cached per-type counts across loaded regions, maintained incrementally in O(1).
    total_by_type: [usize; POI_TYPE_SLOTS],
    has_space_by_type: [usize; POI_TYPE_SLOTS],
    occupied_by_type: [usize; POI_TYPE_SLOTS],
}

impl PoiStorage {
    #[must_use]
    pub fn new(poi_folder: PathBuf) -> Self {
        Self {
            folder: poi_folder,
            regions: FxHashMap::default(),
            village_centers: FxHashSet::default(),
            village_distance_cache: FxHashMap::default(),
            total_by_type: [0; POI_TYPE_SLOTS],
            has_space_by_type: [0; POI_TYPE_SLOTS],
            occupied_by_type: [0; POI_TYPE_SLOTS],
        }
    }

    fn count_entry_add(&mut self, entry: &PoiEntry) {
        if let Some(record) = typed_record(entry) {
            let idx = usize::from(record.poi_type.id());
            if idx < POI_TYPE_SLOTS {
                self.total_by_type[idx] += 1;
                if record.has_space() {
                    self.has_space_by_type[idx] += 1;
                }
                if record.is_occupied() {
                    self.occupied_by_type[idx] += 1;
                }
            }
        }
    }

    fn count_entry_remove(&mut self, entry: &PoiEntry) {
        if let Some(record) = typed_record(entry) {
            let idx = usize::from(record.poi_type.id());
            if idx < POI_TYPE_SLOTS {
                self.total_by_type[idx] = self.total_by_type[idx].saturating_sub(1);
                if record.has_space() {
                    self.has_space_by_type[idx] = self.has_space_by_type[idx].saturating_sub(1);
                }
                if record.is_occupied() {
                    self.occupied_by_type[idx] = self.occupied_by_type[idx].saturating_sub(1);
                }
            }
        }
    }

    fn has_matching_type(&self, predicate: &dyn Fn(PoiType) -> bool, occupancy: Occupancy) -> bool {
        let counts = match occupancy {
            Occupancy::Any => &self.total_by_type,
            Occupancy::HasSpace => &self.has_space_by_type,
            Occupancy::IsOccupied => &self.occupied_by_type,
        };
        PoiType::ALL.iter().any(|&poi_type| {
            let idx = usize::from(poi_type.id());
            idx < POI_TYPE_SLOTS && counts[idx] > 0 && predicate(poi_type)
        })
    }

    const fn region_coords(pos: &BlockPos) -> (i32, i32) {
        let chunk_x = pos.0.x >> 4;
        let chunk_z = pos.0.z >> 4;
        (chunk_x >> 5, chunk_z >> 5)
    }

    fn region_path(&self, rx: i32, rz: i32) -> PathBuf {
        self.folder.join(format!("r.{rx}.{rz}.mca"))
    }

    fn ensure_region_loaded(&mut self, rx: i32, rz: i32) {
        if self.regions.contains_key(&(rx, rz)) {
            return;
        }
        let path = self.region_path(rx, rz);
        let region = PoiRegion::load(&path).unwrap_or_else(|e| {
            if path.exists() {
                warn!("Failed to load POI region {}: {}", path.display(), e);
            }
            PoiRegion::new()
        });
        let mut added_center = false;
        for (&section, entries) in &region.sections {
            if section_is_village_center(entries) && self.village_centers.insert(section) {
                added_center = true;
            }
            for entry in entries.values() {
                self.count_entry_add(entry);
            }
        }
        if added_center {
            self.village_distance_cache.clear();
        }
        self.regions.insert((rx, rz), region);
    }

    fn get_or_load_region(&mut self, rx: i32, rz: i32) -> &mut PoiRegion {
        self.ensure_region_loaded(rx, rz);
        self.regions.entry((rx, rz)).or_default()
    }

    fn update_village_center(&mut self, section: SectionPos) {
        let is_center = self
            .regions
            .get(&(section.x >> 5, section.z >> 5))
            .and_then(|region| region.section_entries(section))
            .is_some_and(section_is_village_center);
        let changed = if is_center {
            self.village_centers.insert(section)
        } else {
            self.village_centers.remove(&section)
        };
        if changed {
            self.village_distance_cache.clear();
        }
    }

    fn records_in_square_loaded(
        &self,
        predicate: &dyn Fn(PoiType) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Option<Vec<PoiRecord>> {
        let min_x = center.0.x - radius;
        let max_x = center.0.x + radius;
        let min_z = center.0.z - radius;
        let max_z = center.0.z + radius;
        let min_section_x = min_x >> 4;
        let max_section_x = max_x >> 4;
        let min_section_z = min_z >> 4;
        let max_section_z = max_z >> 4;

        let min_rx = min_section_x >> 5;
        let max_rx = max_section_x >> 5;
        let min_rz = min_section_z >> 5;
        let max_rz = max_section_z >> 5;
        for rx in min_rx..=max_rx {
            for rz in min_rz..=max_rz {
                if !self.regions.contains_key(&(rx, rz)) {
                    return None;
                }
            }
        }
        if !self.has_matching_type(predicate, occupancy) {
            return Some(Vec::new());
        }

        let mut records = Vec::new();
        let mut collect_entries = |entries: &FxHashMap<(i32, i32, i32), PoiEntry>| {
            for entry in entries.values() {
                if entry.x < min_x || entry.x > max_x || entry.z < min_z || entry.z > max_z {
                    continue;
                }
                let Some(record) = typed_record(entry) else {
                    continue;
                };
                if predicate(record.poi_type) && occupancy.test(&record) {
                    records.push(record);
                }
            }
        };
        for rx in min_rx..=max_rx {
            for rz in min_rz..=max_rz {
                let Some(region) = self.regions.get(&(rx, rz)) else {
                    continue;
                };
                if region.sections.is_empty() {
                    continue;
                }
                let cx0 = min_section_x.max(rx << 5);
                let cx1 = max_section_x.min((rx << 5) + 31);
                let cz0 = min_section_z.max(rz << 5);
                let cz1 = max_section_z.min((rz << 5) + 31);
                let chunk_area = usize::try_from((cx1 - cx0 + 1).max(0)).unwrap_or(0)
                    * usize::try_from((cz1 - cz0 + 1).max(0)).unwrap_or(0);
                if chunk_area <= region.chunk_sections.len() {
                    for cx in cx0..=cx1 {
                        for cz in cz0..=cz1 {
                            if let Some(secs) = region.chunk_sections.get(&(cx, cz)) {
                                for &sec in secs {
                                    if let Some(entries) = region.sections.get(&sec) {
                                        collect_entries(entries);
                                    }
                                }
                            }
                        }
                    }
                } else {
                    for (section, entries) in &region.sections {
                        if section.x < min_section_x
                            || section.x > max_section_x
                            || section.z < min_section_z
                            || section.z > max_section_z
                        {
                            continue;
                        }
                        collect_entries(entries);
                    }
                }
            }
        }
        Some(records)
    }

    fn records_in_square(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Vec<PoiRecord> {
        if let Some(records) = self.records_in_square_loaded(predicate, center, radius, occupancy) {
            return records;
        }
        let min_rx = ((center.0.x - radius) >> 4) >> 5;
        let max_rx = ((center.0.x + radius) >> 4) >> 5;
        let min_rz = ((center.0.z - radius) >> 4) >> 5;
        let max_rz = ((center.0.z + radius) >> 4) >> 5;
        for rx in min_rx..=max_rx {
            for rz in min_rz..=max_rz {
                self.ensure_region_loaded(rx, rz);
            }
        }
        self.records_in_square_loaded(predicate, center, radius, occupancy)
            .unwrap_or_default()
    }

    pub fn add(&mut self, pos: BlockPos, poi_type: &str) {
        self.add_with_free_tickets(pos, poi_type, 0);
    }

    pub fn add_with_free_tickets(&mut self, pos: BlockPos, poi_type: &str, free_tickets: i32) {
        let (rx, rz) = Self::region_coords(&pos);
        let parsed_type = PoiType::from_name(poi_type);
        let entry = PoiEntry {
            x: pos.0.x,
            y: pos.0.y,
            z: pos.0.z,
            poi_type: poi_type.to_string(),
            free_tickets,
            parsed_type,
        };
        let prev = {
            let region = self.get_or_load_region(rx, rz);
            region.add(entry)
        };
        if let Some(old) = prev {
            self.count_entry_remove(&old);
        }
        if let Some(new_entry) = self
            .regions
            .get(&(rx, rz))
            .and_then(|r| r.entry_at(&pos))
            .cloned()
        {
            self.count_entry_add(&new_entry);
        }
        self.update_village_center(SectionPos::of(&pos));
    }

    pub fn add_portal(&mut self, pos: BlockPos) {
        self.add(pos, POI_TYPE_NETHER_PORTAL);
    }

    pub fn remove(&mut self, pos: &BlockPos) -> bool {
        let (rx, rz) = Self::region_coords(pos);
        let removed = {
            let region = self.get_or_load_region(rx, rz);
            region.remove(pos)
        };
        removed.is_some_and(|old| {
            self.count_entry_remove(&old);
            self.update_village_center(SectionPos::of(pos));
            true
        })
    }

    pub fn add_poi(&mut self, pos: BlockPos, poi_type: PoiType) -> bool {
        let (rx, rz) = Self::region_coords(&pos);
        let prev = {
            let region = self.get_or_load_region(rx, rz);
            if region
                .entry_at(&pos)
                .is_some_and(|entry| entry.resolved_type() == Some(poi_type))
            {
                return false;
            }
            region.add(PoiEntry {
                x: pos.0.x,
                y: pos.0.y,
                z: pos.0.z,
                poi_type: poi_type_string(poi_type),
                free_tickets: poi_type.max_tickets(),
                parsed_type: Some(poi_type),
            })
        };
        if let Some(old) = prev {
            self.count_entry_remove(&old);
        }
        let idx = usize::from(poi_type.id());
        if idx < POI_TYPE_SLOTS {
            self.total_by_type[idx] += 1;
            if poi_type.max_tickets() > 0 {
                self.has_space_by_type[idx] += 1;
            }
        }
        self.update_village_center(SectionPos::of(&pos));
        true
    }

    /// Shared-read version of [`Self::get_type`]; returns `None` only if the region is not loaded.
    #[must_use]
    pub fn try_get_type(&self, pos: &BlockPos) -> Option<Option<PoiType>> {
        let (rx, rz) = Self::region_coords(pos);
        let region = self.regions.get(&(rx, rz))?;
        Some(region.entry_at(pos).and_then(PoiEntry::resolved_type))
    }

    /// Shared-read version of [`Self::exists`]; returns `None` only if the region is not loaded.
    #[must_use]
    pub fn try_exists(&self, pos: &BlockPos, predicate: &dyn Fn(PoiType) -> bool) -> Option<bool> {
        Some(self.try_get_type(pos)?.is_some_and(predicate))
    }

    /// Shared-read version of [`Self::get_records_in_range`]; returns `None` only if a region is not loaded.
    #[must_use]
    pub fn try_get_records_in_range(
        &self,
        predicate: &dyn Fn(PoiType) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Option<Vec<PoiRecord>> {
        let radius_sqr = i64::from(radius) * i64::from(radius);
        let mut records = self.records_in_square_loaded(predicate, center, radius, occupancy)?;
        records.retain(|record| distance_sq(center, record.pos) <= radius_sqr);
        sort_records(&mut records, center);
        Some(records)
    }

    /// Shared-read version of [`Self::find_all_closest_first_with_type`].
    #[must_use]
    pub fn try_find_all_closest_first_with_type(
        &self,
        predicate: &dyn Fn(PoiType) -> bool,
        filter: &dyn Fn(BlockPos) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Option<Vec<(PoiType, BlockPos)>> {
        Some(
            self.try_get_records_in_range(predicate, center, radius, occupancy)?
                .into_iter()
                .filter(|record| filter(record.pos))
                .map(|record| (record.poi_type, record.pos))
                .collect(),
        )
    }

    /// Shared-read version of [`Self::sections_to_village`]; returns `None` on unloaded region or cache miss.
    #[must_use]
    pub fn try_sections_to_village(&self, section: SectionPos) -> Option<i32> {
        let min_rx = (section.x - Self::MAX_VILLAGE_DISTANCE) >> 5;
        let max_rx = (section.x + Self::MAX_VILLAGE_DISTANCE) >> 5;
        let min_rz = (section.z - Self::MAX_VILLAGE_DISTANCE) >> 5;
        let max_rz = (section.z + Self::MAX_VILLAGE_DISTANCE) >> 5;
        for rx in min_rx..=max_rx {
            for rz in min_rz..=max_rz {
                if !self.regions.contains_key(&(rx, rz)) {
                    return None;
                }
            }
        }
        if self.village_centers.is_empty() {
            return Some(Self::MAX_VILLAGE_DISTANCE + 1);
        }
        self.village_distance_cache.get(&section).copied()
    }

    pub fn get_type(&mut self, pos: &BlockPos) -> Option<PoiType> {
        let (rx, rz) = Self::region_coords(pos);
        let region = self.get_or_load_region(rx, rz);
        let entry = region.entry_at(pos)?;
        entry.resolved_type()
    }

    pub fn exists(&mut self, pos: &BlockPos, predicate: &dyn Fn(PoiType) -> bool) -> bool {
        self.get_type(pos).is_some_and(predicate)
    }

    pub fn get_records_in_square(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Vec<PoiRecord> {
        let mut records = self.records_in_square(predicate, center, radius, occupancy);
        sort_records(&mut records, center);
        records
    }

    pub fn get_records_in_range(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Vec<PoiRecord> {
        let radius_sqr = i64::from(radius) * i64::from(radius);
        let mut records = self.records_in_square(predicate, center, radius, occupancy);
        records.retain(|record| distance_sq(center, record.pos) <= radius_sqr);
        sort_records(&mut records, center);
        records
    }

    pub fn find_closest(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        filter: &dyn Fn(BlockPos) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Option<BlockPos> {
        self.get_records_in_range(predicate, center, radius, occupancy)
            .into_iter()
            .find(|record| filter(record.pos))
            .map(|record| record.pos)
    }

    pub fn find_closest_with_type(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Option<(PoiType, BlockPos)> {
        self.get_records_in_range(predicate, center, radius, occupancy)
            .into_iter()
            .next()
            .map(|record| (record.poi_type, record.pos))
    }

    pub fn find_all_closest_first_with_type(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        filter: &dyn Fn(BlockPos) -> bool,
        center: BlockPos,
        radius: i32,
        occupancy: Occupancy,
    ) -> Vec<(PoiType, BlockPos)> {
        self.get_records_in_range(predicate, center, radius, occupancy)
            .into_iter()
            .filter(|record| filter(record.pos))
            .map(|record| (record.poi_type, record.pos))
            .collect()
    }

    pub fn take(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        filter: &dyn Fn(PoiType, BlockPos) -> bool,
        center: BlockPos,
        radius: i32,
    ) -> Option<BlockPos> {
        let record = self
            .get_records_in_range(predicate, center, radius, Occupancy::HasSpace)
            .into_iter()
            .find(|record| filter(record.poi_type, record.pos))?;
        self.acquire_ticket(&record.pos).then_some(record.pos)
    }

    pub fn get_random<R: rand::Rng + ?Sized>(
        &mut self,
        predicate: &dyn Fn(PoiType) -> bool,
        filter: &dyn Fn(BlockPos) -> bool,
        occupancy: Occupancy,
        center: BlockPos,
        radius: i32,
        rng: &mut R,
    ) -> Option<BlockPos> {
        let mut records = self.get_records_in_range(predicate, center, radius, occupancy);
        records.shuffle(rng);
        records
            .into_iter()
            .find(|record| filter(record.pos))
            .map(|record| record.pos)
    }

    pub fn release(&mut self, pos: &BlockPos) -> bool {
        let (rx, rz) = Self::region_coords(pos);
        let transition = {
            let region = self.get_or_load_region(rx, rz);
            let Some(entry) = region.entry_at(pos) else {
                return false;
            };
            let Some(poi_type) = entry.resolved_type() else {
                return false;
            };
            let max_tickets = poi_type.max_tickets();
            if entry.free_tickets >= max_tickets {
                return false;
            }
            let Some(entry) = region.entry_at_mut(pos) else {
                return false;
            };
            let old_free = entry.free_tickets;
            entry.free_tickets += 1;
            (poi_type, old_free, entry.free_tickets, max_tickets)
        };
        let (poi_type, old_free, new_free, max_tickets) = transition;
        let idx = usize::from(poi_type.id());
        if idx < POI_TYPE_SLOTS {
            if old_free <= 0 && new_free > 0 {
                self.has_space_by_type[idx] += 1;
            }
            if old_free < max_tickets && new_free >= max_tickets {
                self.occupied_by_type[idx] = self.occupied_by_type[idx].saturating_sub(1);
            }
        }
        self.update_village_center(SectionPos::of(pos));
        true
    }

    pub fn acquire_ticket(&mut self, pos: &BlockPos) -> bool {
        let (rx, rz) = Self::region_coords(pos);
        let transition = {
            let region = self.get_or_load_region(rx, rz);
            let Some(entry) = region.entry_at(pos) else {
                return false;
            };
            let Some(poi_type) = entry.resolved_type() else {
                return false;
            };
            if entry.free_tickets <= 0 {
                return false;
            }
            let max_tickets = poi_type.max_tickets();
            let Some(entry) = region.entry_at_mut(pos) else {
                return false;
            };
            let old_free = entry.free_tickets;
            entry.free_tickets -= 1;
            (poi_type, old_free, entry.free_tickets, max_tickets)
        };
        let (poi_type, old_free, new_free, max_tickets) = transition;
        let idx = usize::from(poi_type.id());
        if idx < POI_TYPE_SLOTS {
            if old_free > 0 && new_free <= 0 {
                self.has_space_by_type[idx] = self.has_space_by_type[idx].saturating_sub(1);
            }
            if old_free >= max_tickets && new_free < max_tickets {
                self.occupied_by_type[idx] += 1;
            }
        }
        self.update_village_center(SectionPos::of(pos));
        true
    }

    pub const MAX_VILLAGE_DISTANCE: i32 = 6;

    pub fn sections_to_village(&mut self, section: SectionPos) -> i32 {
        let min_rx = (section.x - Self::MAX_VILLAGE_DISTANCE) >> 5;
        let max_rx = (section.x + Self::MAX_VILLAGE_DISTANCE) >> 5;
        let min_rz = (section.z - Self::MAX_VILLAGE_DISTANCE) >> 5;
        let max_rz = (section.z + Self::MAX_VILLAGE_DISTANCE) >> 5;
        for rx in min_rx..=max_rx {
            for rz in min_rz..=max_rz {
                self.ensure_region_loaded(rx, rz);
            }
        }
        if self.village_centers.is_empty() {
            return Self::MAX_VILLAGE_DISTANCE + 1;
        }
        if let Some(&cached) = self.village_distance_cache.get(&section) {
            return cached;
        }
        let mut best = Self::MAX_VILLAGE_DISTANCE + 1;
        if self.village_centers.len() <= 256 {
            for center in &self.village_centers {
                let d = (center.x - section.x).abs()
                    + (center.y - section.y).abs()
                    + (center.z - section.z).abs();
                if d < best {
                    best = d;
                    if best == 0 {
                        break;
                    }
                }
            }
        } else {
            'outer: for distance in 0..=Self::MAX_VILLAGE_DISTANCE {
                for dx in -distance..=distance {
                    let dx_abs = dx.abs();
                    for dy in -(distance - dx_abs)..=(distance - dx_abs) {
                        let rem = distance - dx_abs - dy.abs();
                        if self.village_centers.contains(&SectionPos::new(
                            section.x + dx,
                            section.y + dy,
                            section.z + rem,
                        )) || (rem != 0
                            && self.village_centers.contains(&SectionPos::new(
                                section.x + dx,
                                section.y + dy,
                                section.z - rem,
                            )))
                        {
                            best = distance;
                            break 'outer;
                        }
                    }
                }
            }
        }
        self.village_distance_cache.insert(section, best);
        best
    }

    pub fn refresh_section(&mut self, section: SectionPos, found: &[(BlockPos, PoiType)]) {
        if found.is_empty() {
            let region = self.get_or_load_region(section.x >> 5, section.z >> 5);
            if region.section_entries(section).is_none() {
                return;
            }
        }
        let (removed_entries, added_entries) = {
            let region = self.get_or_load_region(section.x >> 5, section.z >> 5);

            let found_positions: FxHashMap<(i32, i32, i32), PoiType> = found
                .iter()
                .map(|(pos, poi_type)| ((pos.0.x, pos.0.y, pos.0.z), *poi_type))
                .collect();

            let stale: Vec<(i32, i32, i32)> = region
                .section_entries(section)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|(key, entry)| {
                            if PoiType::from_name(&entry.poi_type).is_none()
                                || found_positions.contains_key(key)
                            {
                                None
                            } else {
                                Some(*key)
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();

            let mut removed_entries = Vec::with_capacity(stale.len());
            for key in stale {
                if let Some(old) = region.remove(&BlockPos(Vector3::new(key.0, key.1, key.2))) {
                    removed_entries.push(old);
                }
            }

            let mut added_entries = Vec::new();
            for (pos, poi_type) in found {
                let unchanged = region
                    .entry_at(pos)
                    .is_some_and(|entry| entry.resolved_type() == Some(*poi_type));
                if unchanged {
                    continue;
                }
                let entry = PoiEntry {
                    x: pos.0.x,
                    y: pos.0.y,
                    z: pos.0.z,
                    poi_type: poi_type_string(*poi_type),
                    free_tickets: poi_type.max_tickets(),
                    parsed_type: Some(*poi_type),
                };
                if let Some(old) = region.add(entry.clone()) {
                    removed_entries.push(old);
                }
                added_entries.push(entry);
            }
            (removed_entries, added_entries)
        };
        for old in &removed_entries {
            self.count_entry_remove(old);
        }
        for new_entry in &added_entries {
            self.count_entry_add(new_entry);
        }
        self.update_village_center(section);
    }

    /// Refreshes all POI sections in a chunk from the non-empty sections found during a chunk
    /// scan, skipping empty chunks when no existing POI records exist in the chunk.
    pub fn refresh_chunk_sections(
        &mut self,
        chunk_x: i32,
        chunk_z: i32,
        non_empty_sections: &[(i32, Vec<(BlockPos, PoiType)>)],
    ) {
        let rx = chunk_x >> 5;
        let rz = chunk_z >> 5;
        self.ensure_region_loaded(rx, rz);

        let existing_sections: Vec<SectionPos> = self
            .regions
            .get(&(rx, rz))
            .and_then(|region| region.chunk_section_positions(chunk_x, chunk_z))
            .map(|sections| {
                sections
                    .iter()
                    .copied()
                    .filter(|section| {
                        !non_empty_sections
                            .iter()
                            .any(|(section_y, _)| *section_y == section.y)
                    })
                    .collect()
            })
            .unwrap_or_default();

        for section in existing_sections {
            self.refresh_section(section, &[]);
        }
        for (section_y, found) in non_empty_sections {
            self.refresh_section(SectionPos::new(chunk_x, *section_y, chunk_z), found);
        }
    }

    /// Get all POI positions within a square radius (for portal search)
    #[expect(clippy::similar_names)]
    pub fn get_in_square(
        &mut self,
        center: BlockPos,
        radius: i32,
        poi_type: Option<&str>,
    ) -> Vec<BlockPos> {
        let min_x = center.0.x - radius;
        let max_x = center.0.x + radius;
        let min_z = center.0.z - radius;
        let max_z = center.0.z + radius;
        let min_cx = min_x >> 4;
        let max_cx = max_x >> 4;
        let min_cz = min_z >> 4;
        let max_cz = max_z >> 4;

        // Calculate which regions we need to check
        let min_rx = min_cx >> 5;
        let max_rx = max_cx >> 5;
        let min_rz = min_cz >> 5;
        let max_rz = max_cz >> 5;

        let mut results = Vec::new();

        for rx in min_rx..=max_rx {
            for rz in min_rz..=max_rz {
                let region = self.get_or_load_region(rx, rz);
                if region.is_empty() {
                    continue;
                }
                if let Some(filter_type) = poi_type
                    && !region.has_type(filter_type)
                {
                    continue;
                }
                region.for_each_entry_in_chunk_bounds(
                    (rx, rz),
                    (min_cx, max_cx, min_cz, max_cz),
                    |entry| {
                        if let Some(filter_type) = poi_type
                            && entry.poi_type != filter_type
                        {
                            return;
                        }
                        if entry.x >= min_x
                            && entry.x <= max_x
                            && entry.z >= min_z
                            && entry.z <= max_z
                        {
                            results.push(entry.pos());
                        }
                    },
                );
            }
        }

        results
    }

    /// Finds the closest POI whose type matches `matches`, considering
    /// entries within `radius` blocks of `center` on the x/z axes (like
    /// vanilla's `PoiManager.findClosestWithType`: a chebyshev square gather
    /// followed by picking the smallest 3D squared distance).
    ///
    /// Returns the entry's position together with its type.
    pub fn find_closest_matching(
        &mut self,
        center: BlockPos,
        radius: i32,
        matches: impl Fn(&str) -> bool,
    ) -> Option<(BlockPos, String)> {
        self.find_closest_where(center, radius, |poi_type, _| matches(poi_type))
    }

    pub fn find_closest_where(
        &mut self,
        center: BlockPos,
        radius: i32,
        matches: impl Fn(&str, BlockPos) -> bool,
    ) -> Option<(BlockPos, String)> {
        let min_x = center.0.x - radius;
        let max_x = center.0.x + radius;
        let min_z = center.0.z - radius;
        let max_z = center.0.z + radius;
        let min_cx = min_x >> 4;
        let max_cx = max_x >> 4;
        let min_cz = min_z >> 4;
        let max_cz = max_z >> 4;

        let min_rx = min_cx >> 5;
        let max_rx = max_cx >> 5;
        let min_rz = min_cz >> 5;
        let max_rz = max_cz >> 5;

        let mut best: Option<(BlockPos, String, i64)> = None;

        for rx in min_rx..=max_rx {
            for rz in min_rz..=max_rz {
                let region = self.get_or_load_region(rx, rz);
                if region.is_empty() {
                    continue;
                }
                region.for_each_entry_in_chunk_bounds(
                    (rx, rz),
                    (min_cx, max_cx, min_cz, max_cz),
                    |entry| {
                        if entry.x < min_x
                            || entry.x > max_x
                            || entry.z < min_z
                            || entry.z > max_z
                            || !matches(&entry.poi_type, entry.pos())
                        {
                            return;
                        }

                        let dx = i64::from(entry.x - center.0.x);
                        let dy = i64::from(entry.y - center.0.y);
                        let dz = i64::from(entry.z - center.0.z);
                        let distance_sq = dx * dx + dy * dy + dz * dz;

                        if best.as_ref().is_none_or(|(_, _, d)| distance_sq < *d) {
                            best = Some((entry.pos(), entry.poi_type.clone(), distance_sq));
                        }
                    },
                );
            }
        }

        best.map(|(pos, poi_type, _)| (pos, poi_type))
    }

    pub fn save_all(&mut self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.folder)?;

        let mut saved = 0;
        for ((rx, rz), region) in &mut self.regions {
            if region.is_dirty() {
                let path = self.folder.join(format!("r.{rx}.{rz}.mca"));
                region.save(&path)?;
                saved += 1;
            }
        }

        if saved > 0 {
            info!("Saved {saved} POI region(s)");
        }
        Ok(())
    }

    /// Get count of loaded regions
    #[must_use]
    pub fn loaded_region_count(&self) -> usize {
        self.regions.len()
    }

    /// Get total POI count across all loaded regions
    #[must_use]
    pub fn total_poi_count(&self) -> usize {
        self.regions.values().map(PoiRegion::len).sum()
    }
}

#[cfg(test)]
mod incremental_save_tests {
    use super::*;

    #[test]
    fn incremental_save_preserves_untouched_chunks_and_removes_emptied_chunks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("r.0.0.mca");

        let mut region = PoiRegion::new();
        for cx in 0..8 {
            for cz in 0..8 {
                let pos = BlockPos::new(cx * 16 + 3, 64, cz * 16 + 5);
                region.add(PoiEntry {
                    x: pos.0.x,
                    y: pos.0.y,
                    z: pos.0.z,
                    poi_type: "minecraft:home".to_string(),
                    free_tickets: 1,
                    parsed_type: PoiType::from_name("minecraft:home"),
                });
            }
        }
        assert_eq!(region.len(), 64);
        region.save(&path).expect("initial save");

        let mut reloaded = PoiRegion::load(&path).expect("reload");
        assert_eq!(reloaded.len(), 64);
        assert_eq!(reloaded.cached_chunks.len(), 64);

        let portal_pos = BlockPos::new(1, 72, 1);
        reloaded.add(PoiEntry::new_portal(portal_pos));
        let removed_pos = BlockPos::new(2 * 16 + 3, 64, 3 * 16 + 5);
        assert!(reloaded.remove(&removed_pos).is_some());
        assert_eq!(reloaded.len(), 64);

        reloaded.save(&path).expect("incremental save");
        let final_region = PoiRegion::load(&path).expect("final reload");
        assert_eq!(final_region.len(), 64);
        assert!(final_region.entry_at(&removed_pos).is_none());
        assert_eq!(
            final_region
                .entry_at(&portal_pos)
                .map(|e| e.poi_type.as_str()),
            Some(POI_TYPE_NETHER_PORTAL)
        );
        for cx in 0..8 {
            for cz in 0..8 {
                let pos = BlockPos::new(cx * 16 + 3, 64, cz * 16 + 5);
                if pos == removed_pos {
                    continue;
                }
                assert!(final_region.entry_at(&pos).is_some());
            }
        }
    }

    #[test]
    fn indexed_queries_match_across_negative_and_positive_region_boundaries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut storage = PoiStorage::new(dir.path().to_path_buf());
        let entries = [
            (BlockPos::new(-5, 64, -5), "minecraft:home"),
            (BlockPos::new(4, 64, 4), "minecraft:home"),
            (BlockPos::new(10, 70, -10), "minecraft:lightning_rod"),
            (BlockPos::new(600, 64, 600), "minecraft:home"),
        ];
        for (pos, ty) in entries {
            storage.add(pos, ty);
        }
        assert_eq!(storage.total_poi_count(), 4);

        let rods =
            storage.get_in_square(BlockPos::new(0, 64, 0), 32, Some("minecraft:lightning_rod"));
        assert_eq!(rods, vec![BlockPos::new(10, 70, -10)]);
        assert!(
            storage
                .get_in_square(BlockPos::new(0, 64, 0), 32, Some(POI_TYPE_NETHER_PORTAL))
                .is_empty()
        );

        let closest_home =
            storage.find_closest_matching(BlockPos::new(0, 64, 0), 32, |ty| ty == "minecraft:home");
        assert_eq!(
            closest_home,
            Some((BlockPos::new(4, 64, 4), "minecraft:home".to_string()))
        );
    }

    #[test]
    fn refresh_chunk_sections_updates_and_clears_stale_sections() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut storage = PoiStorage::new(dir.path().to_path_buf());
        let p1 = BlockPos::new(2, 65, 3);
        let p2 = BlockPos::new(5, 82, 6);

        // Refreshing an empty chunk with no existing POIs is a no-op.
        storage.refresh_chunk_sections(0, 0, &[]);
        assert_eq!(storage.total_poi_count(), 0);

        storage.refresh_chunk_sections(
            0,
            0,
            &[
                (4, vec![(p1, PoiType::Home)]),
                (5, vec![(p2, PoiType::NetherPortal)]),
            ],
        );
        assert_eq!(storage.total_poi_count(), 2);
        assert_eq!(storage.get_type(&p1), Some(PoiType::Home));
        assert_eq!(storage.get_type(&p2), Some(PoiType::NetherPortal));

        // Dropping section 5 from the scan clears its stale POI while keeping section 4.
        storage.refresh_chunk_sections(0, 0, &[(4, vec![(p1, PoiType::Home)])]);
        assert_eq!(storage.total_poi_count(), 1);
        assert_eq!(storage.get_type(&p1), Some(PoiType::Home));
        assert_eq!(storage.get_type(&p2), None);

        // Clearing the whole chunk removes all remaining POIs.
        storage.refresh_chunk_sections(0, 0, &[]);
        assert_eq!(storage.total_poi_count(), 0);
        assert_eq!(storage.get_type(&p1), None);
    }
}
