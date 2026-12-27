use std::{
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::{Buf, BufMut, Bytes};
use pumpkin_util::math::vector2::Vector2;
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use tempfile::NamedTempFile;
use tracing::warn;
use xxhash_rust::xxh64::xxh64;

use crate::chunk::{
    ChunkReadingError, ChunkSerializingError, ChunkWritingError,
    format::{
        anvil::{CHUNK_COUNT, SectorBitmap, SingleChunkDataSerializer},
        pump_v2::{
            self, GROUP_ENTRY_BYTES_V3, HEADER_BYTES_V2, HEADER_BYTES_V3, PRESENCE_BYTES_V3,
            SIGNATURE_V2, SIGNATURE_V3, V2Chunk, V3_GROUP_SHIFT, V3GroupEntry, V3RegionIndex,
            v3_group_count, v3_group_id,
        },
        zstd,
    },
    io::{RegionFile, read_exact_at, write_all_at},
};

/// Magic signature and format version (`"PUMP"` + version 1).
const SIGNATURE: [u8; 8] = *b"PUMP\x00\x00\x00\x01";

/// Magic prefix for a native `.pump` binary chunk payload.
pub const PUMP_CHUNK_MAGIC: [u8; 4] = *b"PCHK";

/// In-memory passthrough prefix returned by `PumpFile::read_chunk` for v2 regions
/// so `decode_chunk` returns the already-verified payload without re-compressing.
/// Starts with `0xFF` so it can never collide with a valid v1 `uncompressed_len` (<= 64 MiB).
const V2_PASSTHROUGH_MAGIC: [u8; 4] = [0xFF, b'P', b'V', b'2'];

/// Per-chunk frame header: `u32` uncompressed byte length + `u64` `XXH64` checksum.
const CHUNK_FRAME_HEADER_BYTES: usize = 12;

// A trailing Zstandard skippable frame keeps the region and chunk formats readable
// by existing servers while committing the timestamp alongside the compressed chunk.
const TIMESTAMP_FRAME_HEADER: [u8; 16] = *b"\x5d\x2a\x4d\x18\x10\0\0\0PUMPTIME";
const TIMESTAMP_FRAME_BYTES: usize = TIMESTAMP_FRAME_HEADER.len() + size_of::<u64>();

/// Upper bound on a single decompressed chunk payload (64 MiB) to guard against corrupt headers.
const MAX_DECOMPRESSED_CHUNK_BYTES: usize = 64 * 1024 * 1024;

/// Sector alignment in bytes. 256-byte sectors keep 32-bit sector offsets able to address up to
/// 1 TiB per region file while wasting 16x less tail padding than Anvil's 4 KiB sectors.
const SECTOR_BYTES: usize = 256;

/// Sector 0 holds the 256-byte superblock; sectors 1..33 hold 1024 `(offset: u32, length: u32)`
/// entries (8192 bytes).
const HEADER_SECTORS: u32 = 33;
const HEADER_BYTES: usize = HEADER_SECTORS as usize * SECTOR_BYTES;

const fn sector_count(byte_len: u32) -> u32 {
    byte_len.div_ceil(SECTOR_BYTES as u32)
}

/// A `.pump` region file.
///
/// Only the 8 KiB offset/length table and sector bitmap live in memory. Staged chunks are
/// zstd-compressed in parallel on Rayon and written into free 256-byte sectors before the header
/// is updated at offset 0, so a crash at any point leaves every chunk readable in either its old
/// or its new version.
const V3_CACHE_MAX_GROUPS: usize = 1;
const V3_CACHE_MAX_BYTES: usize = 512 * 1024;

#[derive(Default)]
struct V3GroupCache {
    tick: u64,
    total_bytes: usize,
    entries: FxHashMap<usize, V3CachedGroup>,
}

struct V3CachedGroup {
    last_used: u64,
    bytes: usize,
    chunks: FxHashMap<usize, (u64, Bytes)>,
}

// The current encoding worker count is separate from the amount of decoded data
// waiting for those workers. One large group is still valid, just as in serial flush.
const V3_ENCODE_BATCH_GROUPS: usize = 2;
const V3_ENCODE_BATCH_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct V3EncodeBatch {
    groups: Vec<(usize, Vec<V2Chunk>)>,
    raw_bytes: usize,
}

impl V3EncodeBatch {
    fn push(
        &mut self,
        gid: usize,
        chunks: Vec<V2Chunk>,
        entries: &mut [V3GroupEntry],
        bodies: &mut [Vec<u8>],
    ) -> std::io::Result<()> {
        for chunk in &chunks {
            self.raw_bytes = self.raw_bytes.saturating_add(chunk.payload.len());
        }
        self.groups.push((gid, chunks));
        if self.groups.len() >= V3_ENCODE_BATCH_GROUPS || self.raw_bytes >= V3_ENCODE_BATCH_BYTES {
            self.finish(entries, bodies)?;
        }
        Ok(())
    }

    fn finish(
        &mut self,
        entries: &mut [V3GroupEntry],
        bodies: &mut [Vec<u8>],
    ) -> std::io::Result<()> {
        self.raw_bytes = 0;
        for (gid, entry, body) in encode_v3_groups(std::mem::take(&mut self.groups))? {
            entries[gid] = entry;
            bodies[gid] = body;
        }
        Ok(())
    }
}

fn encode_v3_groups(
    groups: Vec<(usize, Vec<V2Chunk>)>,
) -> std::io::Result<Vec<(usize, V3GroupEntry, Vec<u8>)>> {
    let encode_one = |(gid, mut ch): (usize, Vec<V2Chunk>)| {
        ch.sort_unstable_by_key(|c| c.index);
        let (codec, csum, body) = pump_v2::encode_v3_group(&ch)?;
        let entry = V3GroupEntry {
            offset: 0,
            compressed_len: body.len() as u32,
            chunk_count: ch.len() as u16,
            codec,
            checksum: csum,
        };
        Ok((gid, entry, body))
    };
    if groups.len() > 1 {
        // Preserve the first error in group order instead of racing an error reduction.
        let encoded: Vec<_> = groups.into_par_iter().map(encode_one).collect();
        encoded.into_iter().collect()
    } else {
        groups.into_iter().map(encode_one).collect()
    }
}

impl V3GroupCache {
    fn get_chunk(&mut self, gid: usize, slot: usize) -> Option<(u64, Bytes)> {
        let e = self.entries.get_mut(&gid)?;
        self.tick = self.tick.wrapping_add(1);
        e.last_used = self.tick;
        e.chunks.get(&slot).cloned()
    }
    fn get_group_cloned(&mut self, gid: usize) -> Option<FxHashMap<usize, (u64, Bytes)>> {
        let e = self.entries.get_mut(&gid)?;
        self.tick = self.tick.wrapping_add(1);
        e.last_used = self.tick;
        Some(e.chunks.clone())
    }
    fn insert(&mut self, gid: usize, chunks: FxHashMap<usize, (u64, Bytes)>) {
        if let Some(prev) = self.entries.remove(&gid) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
        }
        let bytes: usize = chunks.values().map(|(_, b)| b.len()).sum();
        if bytes > V3_CACHE_MAX_BYTES {
            self.clear();
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= V3_CACHE_MAX_GROUPS
                || self.total_bytes.saturating_add(bytes) > V3_CACHE_MAX_BYTES)
        {
            if let Some((&ev, _)) = self.entries.iter().min_by_key(|(_, e)| e.last_used) {
                if let Some(rm) = self.entries.remove(&ev) {
                    self.total_bytes = self.total_bytes.saturating_sub(rm.bytes);
                }
            } else {
                break;
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            gid,
            V3CachedGroup {
                last_used: self.tick,
                bytes,
                chunks,
            },
        );
    }
    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

pub struct PumpFile {
    path: PathBuf,
    region: Vector2<i32>,
    file: Option<File>,
    file_len: u64,
    offsets: Box<[u32]>,
    lengths: Box<[u32]>,
    used_sectors: SectorBitmap,
    staged: FxHashMap<usize, Bytes>,
    inexact_header: bool,
    unsynced: bool,
    v2_solid: bool,
    v3_index: Option<V3RegionIndex>,
    v3_cache: Mutex<V3GroupCache>,
    v2_chunks: OnceLock<FxHashMap<usize, (u64, Bytes)>>,
    v2_deleted: FxHashSet<usize>,
}

impl PumpFile {
    /// Open or create a region file configured to flush in Pump v2 solid columnar format.
    pub fn open_v2(path: &Path, region: Vector2<i32>) -> Result<Self, ChunkReadingError> {
        let mut this = Self::open(path, region)?;
        this.v2_solid = true;
        Ok(this)
    }

    /// Switch this region handle to flush in Pump v2 solid columnar format.
    pub const fn set_v2_solid(&mut self, enabled: bool) {
        self.v2_solid = enabled;
    }

    fn load_v2_map(&self) -> Result<&FxHashMap<usize, (u64, Bytes)>, ChunkReadingError> {
        if let Some(map) = self.v2_chunks.get() {
            return Ok(map);
        }
        let map = if self.v3_index.is_none()
            && self.file.is_some()
            && self.file_len >= HEADER_BYTES_V2 as u64
        {
            let raw = std::fs::read(&self.path).map_err(ChunkReadingError::IoError)?;
            let decoded = pump_v2::decode_region(&raw)?;
            let mut m = FxHashMap::with_capacity_and_hasher(decoded.chunks.len(), FxBuildHasher);
            for c in decoded.chunks {
                m.insert(usize::from(c.index), (c.timestamp, c.payload));
            }
            m
        } else {
            FxHashMap::default()
        };
        Ok(self.v2_chunks.get_or_init(|| map))
    }

    fn read_v3_group(
        &self,
        idx: &V3RegionIndex,
        gid: usize,
    ) -> Result<FxHashMap<usize, (u64, Bytes)>, ChunkReadingError> {
        let entry = idx
            .groups
            .get(gid)
            .ok_or(ChunkReadingError::InvalidHeader)?;
        if entry.chunk_count == 0 {
            return Ok(FxHashMap::default());
        }
        let file = self.file.as_ref().ok_or_else(|| {
            ChunkReadingError::IoError(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "missing file",
            ))
        })?;
        let mut raw = vec![0u8; entry.compressed_len as usize];
        read_exact_at(file, &mut raw, entry.offset).map_err(ChunkReadingError::IoError)?;
        let decoded = pump_v2::decode_v3_group(entry, &raw)?;
        let mut m = FxHashMap::with_capacity_and_hasher(decoded.len(), FxBuildHasher);
        for c in decoded {
            m.insert(usize::from(c.index), (c.timestamp, c.payload));
        }
        Ok(m)
    }

    fn read_v3_slot(&self, slot: usize) -> Result<Option<(u64, Bytes)>, ChunkReadingError> {
        let Some(idx) = &self.v3_index else {
            return Ok(None);
        };
        if !idx.has_slot(slot) {
            return Ok(None);
        }
        let gid = v3_group_id(slot, idx.group_shift);
        let cached = self
            .v3_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_chunk(gid, slot);
        if let Some(hit) = cached {
            return Ok(Some(hit));
        }
        let map = self.read_v3_group(idx, gid)?;
        let res = map.get(&slot).cloned();
        self.v3_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(gid, map);
        Ok(res)
    }

    fn visit_decoded_v3(
        &self,
        idx: &V3RegionIndex,
        indices: &[usize],
        mut read_group: impl FnMut(usize) -> Result<FxHashMap<usize, (u64, Bytes)>, ChunkReadingError>,
        mut visit: impl FnMut(usize, Option<Bytes>),
    ) {
        let mut requested = Vec::new();
        for &index in indices {
            if self.staged.contains_key(&index) {
                self.visit_decoded_chunk_exact(index, &mut visit);
            } else if self.v2_deleted.contains(&index) || !idx.has_slot(index) {
                visit(index, None);
            } else {
                requested.push((v3_group_id(index, idx.group_shift), index));
            }
        }
        requested.sort_unstable();
        for group in requested.chunk_by(|a, b| a.0 == b.0) {
            // Retain one decoded group only for this snapshot. A failed group stays
            // unknown; it is not retried for each slot. Leave the random-access cache alone.
            if let Ok(entries) = read_group(group[0].0) {
                for &(_, index) in group {
                    // Match read_v3_slot after a successful decode. A failed
                    // decode still never calls visit and remains unknown.
                    visit(index, entries.get(&index).map(|(_, bytes)| bytes.clone()));
                }
            }
        }
    }

    #[expect(clippy::too_many_lines)]
    fn flush_v2(
        &mut self,
        sync: bool,
        sync_file: impl Fn(&File) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if self.staged.is_empty() && self.v2_deleted.is_empty() {
            if sync
                && self.unsynced
                && let Some(file) = &self.file
            {
                sync_file(file)?;
                self.unsynced = false;
            }
            return Ok(());
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let gshift = V3_GROUP_SHIFT;
        let gcount = v3_group_count(gshift);
        let mut entries = vec![V3GroupEntry::default(); gcount];
        let mut bodies: Vec<Vec<u8>> = vec![Vec::new(); gcount];
        let mut presence = [0u8; PRESENCE_BYTES_V3];

        if let Some(old) = self.v3_index.clone()
            && old.group_shift == gshift
            && let Some(old_f) = &self.file
        {
            presence = old.presence;
            let mut dirty = vec![false; gcount];
            for &s in self.staged.keys().chain(self.v2_deleted.iter()) {
                if s < CHUNK_COUNT {
                    dirty[v3_group_id(s, gshift)] = true;
                }
            }
            let mut to_encode = V3EncodeBatch::default();
            for gid in 0..gcount {
                if !dirty[gid] {
                    let e = old.groups[gid];
                    if e.chunk_count > 0 {
                        let mut raw = vec![0u8; e.compressed_len as usize];
                        read_exact_at(old_f, &mut raw, e.offset)?;
                        entries[gid] = e;
                        bodies[gid] = raw;
                    }
                    continue;
                }
                let mut m = if old.groups[gid].chunk_count > 0 {
                    let cached = self
                        .v3_cache
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get_group_cloned(gid);
                    match cached {
                        Some(c) => c,
                        None => self
                            .read_v3_group(&old, gid)
                            .map_err(|e| std::io::Error::other(format!("{e:?}")))?,
                    }
                } else {
                    FxHashMap::default()
                };
                for &s in &self.v2_deleted {
                    if s < CHUNK_COUNT && v3_group_id(s, gshift) == gid {
                        m.remove(&s);
                        presence[s >> 3] &= !(1u8 << (s & 7));
                    }
                }
                for (&s, enc) in &self.staged {
                    if s < CHUNK_COUNT && v3_group_id(s, gshift) == gid {
                        let p = Self::decode_chunk(enc.clone())
                            .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
                        m.insert(s, (ts, p));
                        presence[s >> 3] |= 1u8 << (s & 7);
                    }
                }
                if !m.is_empty() {
                    let ch: Vec<V2Chunk> = m
                        .into_iter()
                        .map(|(s, (t, p))| V2Chunk {
                            index: s as u16,
                            timestamp: t,
                            payload: p,
                        })
                        .collect();
                    to_encode.push(gid, ch, &mut entries, &mut bodies)?;
                }
            }
            to_encode.finish(&mut entries, &mut bodies)?;
        } else if self.v3_index.is_none() && self.file.is_none() && self.v2_chunks.get().is_none() {
            let mut group_slots: Vec<Vec<usize>> = vec![Vec::new(); gcount];
            for &s in self.staged.keys() {
                if s < CHUNK_COUNT && !self.v2_deleted.contains(&s) {
                    group_slots[v3_group_id(s, gshift)].push(s);
                }
            }
            let mut to_encode = V3EncodeBatch::default();
            for (gid, slots) in group_slots.into_iter().enumerate() {
                if slots.is_empty() {
                    continue;
                }
                let mut ch = Vec::with_capacity(slots.len());
                for s in slots {
                    if let Some(enc) = self.staged.get(&s) {
                        let p = Self::decode_chunk(enc.clone())
                            .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
                        presence[s >> 3] |= 1u8 << (s & 7);
                        ch.push(V2Chunk {
                            index: s as u16,
                            timestamp: ts,
                            payload: p,
                        });
                    }
                }
                if !ch.is_empty() {
                    to_encode.push(gid, ch, &mut entries, &mut bodies)?;
                }
            }
            to_encode.finish(&mut entries, &mut bodies)?;
        } else {
            let mut m: FxHashMap<usize, (u64, Bytes)> = if let Some(old) = self.v3_index.clone() {
                let mut all = FxHashMap::default();
                for gid in 0..old.groups.len() {
                    if old.groups[gid].chunk_count > 0 {
                        all.extend(
                            self.read_v3_group(&old, gid)
                                .map_err(|e| std::io::Error::other(format!("{e:?}")))?,
                        );
                    }
                }
                all
            } else if self.v2_chunks.get().is_some()
                || (self.file.is_some() && self.offsets.iter().all(|&o| o == 0))
            {
                self.load_v2_map()
                    .map_err(|e| std::io::Error::other(format!("{e:?}")))?
                    .clone()
            } else {
                let mut all = FxHashMap::default();
                for i in 0..CHUNK_COUNT {
                    if self.offsets[i] != 0
                        && self.lengths[i] != 0
                        && !self.v2_deleted.contains(&i)
                        && !self.staged.contains_key(&i)
                    {
                        let t = self.saved_v1_timestamp(i).unwrap_or(0);
                        if let Ok(Some(r)) = self.read_v1_chunk(i)
                            && let Ok(p) = Self::decode_chunk(r)
                        {
                            all.insert(i, (t, p));
                        }
                    }
                }
                all
            };
            for &i in &self.v2_deleted {
                m.remove(&i);
            }
            for (&i, enc) in &self.staged {
                let p = Self::decode_chunk(enc.clone())
                    .map_err(|e| std::io::Error::other(format!("{e:?}")))?;
                m.insert(i, (ts, p));
            }
            let mut buckets: Vec<Vec<V2Chunk>> = vec![Vec::new(); gcount];
            for (s, (t, p)) in m {
                if s < CHUNK_COUNT {
                    presence[s >> 3] |= 1u8 << (s & 7);
                    buckets[v3_group_id(s, gshift)].push(V2Chunk {
                        index: s as u16,
                        timestamp: t,
                        payload: p,
                    });
                }
            }
            let mut to_encode = V3EncodeBatch::default();
            for (gid, ch) in buckets.into_iter().enumerate() {
                if !ch.is_empty() {
                    to_encode.push(gid, ch, &mut entries, &mut bodies)?;
                }
            }
            to_encode.finish(&mut entries, &mut bodies)?;
        }

        let mut cursor =
            (HEADER_BYTES_V3 + PRESENCE_BYTES_V3 + gcount * GROUP_ENTRY_BYTES_V3) as u64;
        for entry in &mut entries {
            if entry.chunk_count > 0 {
                entry.offset = cursor;
                cursor += u64::from(entry.compressed_len);
            }
        }
        let new_idx = V3RegionIndex {
            region_x: self.region.x,
            region_z: self.region.y,
            group_shift: gshift,
            presence,
            groups: entries,
        };
        let hdr = pump_v2::encode_v3_header_and_index(&new_idx);
        let parent = self.path.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent")
        })?;
        std::fs::create_dir_all(parent)?;
        self.file = None;
        let mut temp = NamedTempFile::new_in(parent)?;
        {
            let f = temp.as_file_mut();
            std::io::Write::write_all(f, &hdr)?;
            for b in &bodies {
                if !b.is_empty() {
                    std::io::Write::write_all(f, b)?;
                }
            }
        }
        if sync {
            sync_file(temp.as_file())?;
        }
        let persisted = temp.persist(&self.path).map_err(|e| e.error)?;
        #[cfg(unix)]
        if sync {
            File::open(parent)?.sync_all()?;
        }
        self.file = Some(persisted);
        self.file_len = cursor;
        self.offsets.fill(0);
        self.lengths.fill(0);
        self.v3_index = Some(new_idx);
        self.v3_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.v2_chunks = OnceLock::new();
        self.staged.clear();
        self.staged.shrink_to_fit();
        self.v2_deleted.clear();
        self.v2_deleted.shrink_to_fit();
        self.unsynced = !sync;
        Ok(())
    }

    fn read_v1_chunk(&self, index: usize) -> Result<Option<Bytes>, ChunkReadingError> {
        let offset = self.offsets[index];
        let len = self.lengths[index];
        let Some(file) = &self.file else {
            return Ok(None);
        };
        if offset == 0 || len == 0 {
            return Ok(None);
        }
        let start = u64::from(offset) * SECTOR_BYTES as u64;
        let mut buf = vec![0; len as usize];
        read_exact_at(file, &mut buf, start).map_err(ChunkReadingError::IoError)?;
        Ok(Some(buf.into()))
    }

    fn saved_v1_timestamp(&self, index: usize) -> Option<u64> {
        let offset = self.offsets[index];
        if self.inexact_header || self.staged.contains_key(&index) || offset == 0 {
            return None;
        }
        let frame_offset = (self.lengths[index] as usize).checked_sub(TIMESTAMP_FRAME_BYTES)?;
        if frame_offset <= CHUNK_FRAME_HEADER_BYTES {
            return None;
        }
        let start = u64::from(offset) * SECTOR_BYTES as u64 + frame_offset as u64;
        let mut frame = [0; TIMESTAMP_FRAME_BYTES];
        read_exact_at(self.file.as_ref()?, &mut frame, start).ok()?;
        let (header, mut timestamp) = frame.split_at(TIMESTAMP_FRAME_HEADER.len());
        if header != TIMESTAMP_FRAME_HEADER {
            return None;
        }
        let timestamp = timestamp.get_u64();
        (timestamp != 0).then_some(timestamp)
    }

    fn flush_with_sync(
        &mut self,
        sync: bool,
        sync_file: impl Fn(&File) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if self.v2_solid {
            return self.flush_v2(sync, sync_file);
        }
        if self.staged.is_empty() {
            if sync
                && self.unsynced
                && let Some(file) = &self.file
            {
                sync_file(file)?;
                self.unsynced = false;
            }
            return Ok(());
        }

        let mut used_sectors = self.used_sectors.clone();
        let mut free_runs = self.used_sectors.free_runs();
        let mut offsets = self.offsets.clone();
        let mut lengths = self.lengths.clone();
        let mut freed = Vec::new();
        let mut writes = Vec::with_capacity(self.staged.len());
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());

        let mut staged: Vec<_> = self.staged.iter().collect();
        staged.sort_unstable_by_key(|(index, _)| **index);
        for (&index, chunk) in staged {
            if chunk.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "encoded chunk cannot be empty",
                ));
            }
            let len = u32::try_from(chunk.len())
                .ok()
                .and_then(|len| len.checked_add(TIMESTAMP_FRAME_BYTES as u32))
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "chunk too large")
                })?;
            let count = sector_count(len);
            let padded_len = count as usize * SECTOR_BYTES;
            let mut record = Vec::with_capacity(padded_len);
            record.extend_from_slice(chunk);
            record.extend_from_slice(&TIMESTAMP_FRAME_HEADER);
            record.put_u64(timestamp);
            record.resize(padded_len, 0);

            let offset = free_runs.allocate(count);
            used_sectors.set(offset, count, true);
            if offsets[index] != 0 {
                freed.push((offsets[index], sector_count(lengths[index])));
            }
            offsets[index] = offset;
            lengths[index] = len;
            writes.push((offset, record));
        }

        writes.sort_unstable_by_key(|(offset, _)| *offset);
        let file = self.file()?;
        let mut file_end = 0;
        let mut run_start = 0;
        let mut run: Vec<u8> = Vec::new();
        for (offset, record) in writes {
            let position = u64::from(offset) * SECTOR_BYTES as u64;
            if !run.is_empty() && run_start + run.len() as u64 != position {
                write_all_at(file, &run, run_start)?;
                run.clear();
            }
            if run.is_empty() {
                run_start = position;
            }
            run.extend_from_slice(&record);
            file_end = position + record.len() as u64;
        }
        if !run.is_empty() {
            write_all_at(file, &run, run_start)?;
        }

        let old_offsets = std::mem::replace(&mut self.offsets, offsets);
        let old_lengths = std::mem::replace(&mut self.lengths, lengths);
        let header = self.header_bytes();
        let file = self.file()?;
        if let Err(err) = write_all_at(file, &header, 0) {
            self.offsets = old_offsets;
            self.lengths = old_lengths;
            return Err(err);
        }
        for (offset, count) in freed {
            used_sectors.set(offset, count, false);
        }
        self.file_len = self.file_len.max(file_end).max(HEADER_BYTES as u64);
        self.used_sectors = used_sectors;
        self.unsynced = true;
        if sync && let Some(file) = &self.file {
            sync_file(file)?;
            self.unsynced = false;
        }
        self.truncate_unused_tail();
        self.staged.clear();
        Ok(())
    }

    fn truncate_unused_tail(&mut self) {
        let used_len = u64::from(self.used_sectors.end()) * SECTOR_BYTES as u64;
        if used_len >= self.file_len {
            return;
        }
        let Some(file) = &self.file else {
            return;
        };
        match file.set_len(used_len) {
            Ok(()) => self.file_len = used_len,
            Err(err) => warn!("Failed to shrink {}: {err}", self.path.display()),
        }
    }

    fn header_bytes(&self) -> Vec<u8> {
        let mut header = Vec::with_capacity(HEADER_BYTES);
        header.put_slice(&SIGNATURE);
        header.put_i32(self.region.x);
        header.put_i32(self.region.y);
        header.resize(SECTOR_BYTES, 0);
        for index in 0..CHUNK_COUNT {
            header.put_u32(self.offsets[index]);
            header.put_u32(self.lengths[index]);
        }
        header
    }

    fn file(&mut self) -> std::io::Result<&File> {
        if self.file.is_none() {
            if let Some(parent) = self.path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&self.path)?;
            self.file_len = file.metadata()?.len();
            self.file = Some(file);
        }
        self.file
            .as_ref()
            .ok_or_else(|| std::io::Error::other("region file is not open"))
    }
}

impl RegionFile for PumpFile {
    type Config = ();
    type Encoded = Bytes;
    type Raw = Bytes;

    // Batch adjacent chunk unloads into one Pump v3 group rewrite without holding
    // hundreds of unloaded chunks in staged memory for half a minute.
    const FLUSH_DELAY: Duration = Duration::from_secs(12);
    const CACHE_CAPACITY: usize = 16;

    fn file_name(region: Vector2<i32>) -> String {
        format!("r.{}.{}.pump", region.x, region.y)
    }

    fn open(path: &Path, region: Vector2<i32>) -> Result<Self, ChunkReadingError> {
        let mut this = Self {
            path: path.to_path_buf(),
            region,
            file: None,
            file_len: 0,
            offsets: vec![0; CHUNK_COUNT].into_boxed_slice(),
            lengths: vec![0; CHUNK_COUNT].into_boxed_slice(),
            used_sectors: SectorBitmap::default(),
            staged: FxHashMap::default(),
            inexact_header: false,
            unsynced: false,
            v2_solid: true,
            v3_index: None,
            v3_cache: Mutex::new(V3GroupCache::default()),
            v2_chunks: OnceLock::new(),
            v2_deleted: FxHashSet::default(),
        };
        this.used_sectors.set(0, HEADER_SECTORS, true);

        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(this),
            Err(err) => return Err(ChunkReadingError::IoError(err)),
        };
        let file_len = file.metadata().map_err(ChunkReadingError::IoError)?.len();
        if file_len == 0 {
            this.file = Some(file);
            return Ok(this);
        }

        // Check magic first so v2 files (which can be smaller than HEADER_BYTES) open cleanly.
        if file_len >= 8 {
            let mut sig = [0u8; 8];
            read_exact_at(&file, &mut sig, 0).map_err(ChunkReadingError::IoError)?;
            if sig == SIGNATURE_V3 {
                if file_len < (HEADER_BYTES_V3 + PRESENCE_BYTES_V3) as u64 {
                    return Err(ChunkReadingError::InvalidHeader);
                }
                let mut raw_h = [0u8; HEADER_BYTES_V3];
                read_exact_at(&file, &mut raw_h, 0).map_err(ChunkReadingError::IoError)?;
                let gshift = raw_h[16];
                if !(2..=5).contains(&gshift) {
                    return Err(ChunkReadingError::InvalidHeader);
                }
                let tlen = PRESENCE_BYTES_V3 + v3_group_count(gshift) * GROUP_ENTRY_BYTES_V3;
                if file_len < (HEADER_BYTES_V3 + tlen) as u64 {
                    return Err(ChunkReadingError::InvalidHeader);
                }
                let mut raw_t = vec![0u8; tlen];
                read_exact_at(&file, &mut raw_t, HEADER_BYTES_V3 as u64)
                    .map_err(ChunkReadingError::IoError)?;
                let idx = pump_v2::parse_v3_header_and_index(&raw_h, &raw_t, file_len)?;
                this.v2_solid = true;
                this.v3_index = Some(idx);
                this.file = Some(file);
                this.file_len = file_len;
                return Ok(this);
            }
            if sig == SIGNATURE_V2 {
                if file_len < HEADER_BYTES_V2 as u64 {
                    return Err(ChunkReadingError::InvalidHeader);
                }
                this.v2_solid = true;
                this.file = Some(file);
                this.file_len = file_len;
                // Eagerly validate header + checksum and populate chunk map.
                let _ = this.load_v2_map()?;
                return Ok(this);
            }
        }

        if file_len < HEADER_BYTES as u64 {
            return Err(ChunkReadingError::InvalidHeader);
        }

        let mut header = vec![0; HEADER_BYTES];
        read_exact_at(&file, &mut header, 0).map_err(ChunkReadingError::IoError)?;
        if header[..SIGNATURE.len()] != SIGNATURE {
            return Err(ChunkReadingError::InvalidHeader);
        }
        this.v2_solid = false;

        let mut table = &header[SECTOR_BYTES..];
        for index in 0..CHUNK_COUNT {
            let offset = table.get_u32();
            let len = table.get_u32();
            if offset == 0 && len == 0 {
                continue;
            }
            let count = sector_count(len);
            let end_byte = u64::from(offset) * SECTOR_BYTES as u64 + u64::from(len);
            if offset < HEADER_SECTORS || len == 0 || end_byte > file_len {
                this.inexact_header = true;
                warn!(
                    "Pump region {} has an invalid entry at index {index}: offset {offset}, len {len}",
                    path.display()
                );
                continue;
            }
            this.offsets[index] = offset;
            this.lengths[index] = len;
            this.used_sectors.set(offset, count, true);
        }

        this.file = Some(file);
        this.file_len = file_len;
        Ok(this)
    }

    fn has_chunk(&self, index: usize) -> bool {
        if self.staged.contains_key(&index) {
            return true;
        }
        if self.v2_deleted.contains(&index) {
            return false;
        }
        if let Some(v3) = &self.v3_index {
            return v3.has_slot(index);
        }
        if self.v2_solid {
            return self.load_v2_map().is_ok_and(|map| map.contains_key(&index));
        }
        self.offsets[index] != 0 && self.lengths[index] != 0
    }

    fn saved_timestamp(&self, index: usize) -> Option<u64> {
        if self.v2_solid {
            if self.staged.contains_key(&index) || self.v2_deleted.contains(&index) {
                return None;
            }
            let ts = if self.v3_index.is_some() {
                self.read_v3_slot(index).ok()??.0
            } else {
                self.load_v2_map().ok()?.get(&index)?.0
            };
            return (ts != 0).then_some(ts);
        }
        self.saved_v1_timestamp(index)
    }

    fn delete_chunk(&mut self, index: usize) -> std::io::Result<bool> {
        let was_staged = self.staged.remove(&index).is_some();
        if self.v2_solid {
            let existed = if let Some(v3) = &self.v3_index {
                v3.has_slot(index) && !self.v2_deleted.contains(&index)
            } else {
                self.load_v2_map().is_ok_and(|map| map.contains_key(&index))
                    && !self.v2_deleted.contains(&index)
            };
            if existed {
                self.v2_deleted.insert(index);
                self.flush_v2(false, File::sync_data)?;
                return Ok(true);
            }
            return Ok(was_staged);
        }
        let offset = self.offsets[index];
        let len = self.lengths[index];
        if offset == 0 || len == 0 {
            return Ok(was_staged);
        }

        self.offsets[index] = 0;
        self.lengths[index] = 0;

        if self.file.is_some() {
            let header = self.header_bytes();
            let file = self.file()?;
            if let Err(err) = write_all_at(file, &header, 0) {
                self.offsets[index] = offset;
                self.lengths[index] = len;
                return Err(err);
            }
            self.used_sectors.set(offset, sector_count(len), false);
            self.truncate_unused_tail();
            self.unsynced = true;
        } else {
            self.used_sectors.set(offset, sector_count(len), false);
        }

        Ok(true)
    }

    fn read_chunk(&self, index: usize) -> Result<Option<Bytes>, ChunkReadingError> {
        if let Some(staged) = self.staged.get(&index) {
            return Ok(Some(staged.clone()));
        }
        if self.v2_deleted.contains(&index) {
            return Ok(None);
        }
        if self.v2_solid {
            let payload = if self.v3_index.is_some() {
                let Some((_, p)) = self.read_v3_slot(index)? else {
                    return Ok(None);
                };
                p
            } else {
                let map = self.load_v2_map()?;
                let Some((_, p)) = map.get(&index) else {
                    return Ok(None);
                };
                p.clone()
            };
            let mut framed = Vec::with_capacity(4 + payload.len());
            framed.extend_from_slice(&V2_PASSTHROUGH_MAGIC);
            framed.extend_from_slice(&payload);
            return Ok(Some(framed.into()));
        }
        self.read_v1_chunk(index)
    }

    fn read_chunk_exact(&self, index: usize) -> Result<Option<Bytes>, ChunkReadingError> {
        if self.inexact_header && !self.staged.contains_key(&index) {
            return Err(ChunkReadingError::InvalidHeader);
        }
        self.read_chunk(index)
    }

    fn visit_decoded_chunks_exact(
        &self,
        indices: &[usize],
        mut visit: impl FnMut(usize, Option<Bytes>),
    ) {
        if self.v2_solid
            && !self.inexact_header
            && let Some(idx) = &self.v3_index
        {
            self.visit_decoded_v3(idx, indices, |group| self.read_v3_group(idx, group), visit);
        } else {
            for &index in indices {
                self.visit_decoded_chunk_exact(index, &mut visit);
            }
        }
    }

    fn decode_chunk(raw: Bytes) -> Result<Bytes, ChunkReadingError> {
        if raw.starts_with(&V2_PASSTHROUGH_MAGIC) {
            return Ok(raw.slice(V2_PASSTHROUGH_MAGIC.len()..));
        }
        if raw.len() < CHUNK_FRAME_HEADER_BYTES {
            return Err(ChunkReadingError::IoError(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            )));
        }
        let mut header = &raw[..CHUNK_FRAME_HEADER_BYTES];
        let uncompressed_len = header.get_u32() as usize;
        let expected_checksum = header.get_u64();
        if uncompressed_len > MAX_DECOMPRESSED_CHUNK_BYTES {
            return Err(ChunkReadingError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("pump chunk uncompressed length {uncompressed_len} exceeds limit"),
            )));
        }

        let decompressed =
            zrip::decompress_with_limit(&raw[CHUNK_FRAME_HEADER_BYTES..], uncompressed_len)
                .map_err(|e| ChunkReadingError::IoError(std::io::Error::other(e)))?;
        if decompressed.len() != uncompressed_len || xxh64(&decompressed, 0) != expected_checksum {
            return Err(ChunkReadingError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "pump chunk checksum or length mismatch",
            )));
        }
        Ok(decompressed.into())
    }

    fn encode_chunk(nbt: Bytes, config: &()) -> Result<Bytes, ChunkWritingError> {
        let checksum = xxh64(&nbt, 0);
        Self::encode_chunk_with_hash(nbt, checksum, config)
    }

    fn encode_chunk_with_hash(
        nbt: Bytes,
        checksum: u64,
        _config: &(),
    ) -> Result<Bytes, ChunkWritingError> {
        let uncompressed_len = u32::try_from(nbt.len()).map_err(|_| {
            ChunkWritingError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "chunk payload too large",
            ))
        })?;
        let mut out = Vec::with_capacity(CHUNK_FRAME_HEADER_BYTES);
        out.put_u32(uncompressed_len);
        out.put_u64(checksum);
        zstd::compress_append(&nbt, &mut out)
            .map_err(|e| ChunkWritingError::IoError(std::io::Error::other(e)))?;
        Ok(out.into())
    }

    fn serialize_chunk<D: SingleChunkDataSerializer>(
        chunk: &D,
    ) -> Result<Bytes, ChunkSerializingError> {
        chunk.to_pump_bytes()
    }

    fn stage_chunk(&mut self, index: usize, chunk: Bytes) {
        self.v2_deleted.remove(&index);
        self.staged.insert(index, chunk);
    }

    fn has_staged(&self) -> bool {
        !self.staged.is_empty() || !self.v2_deleted.is_empty()
    }

    fn has_pending_sync(&self) -> bool {
        self.unsynced
    }

    fn flush(&mut self, sync: bool) -> std::io::Result<()> {
        self.flush_with_sync(sync, File::sync_data)
    }
}

#[cfg(test)]
mod v3_tests {
    use super::*;

    #[test]
    fn bounded_group_batches_match_serial_encoding_with_fixed_timestamps() {
        let mut batch = V3EncodeBatch::default();
        let mut entries = vec![V3GroupEntry::default(); 5];
        let mut bodies = vec![Vec::new(); 5];
        let payload = |index: usize| {
            let x = i32::try_from(index % 32).unwrap();
            let z = i32::try_from(index / 32).unwrap();
            let chunk = crate::chunk::ChunkData::empty_sync(x, z);
            PumpFile::serialize_chunk(&*chunk).unwrap()
        };
        for gid in 0..5 {
            let index = (gid % 4) * 8 + (gid / 4) * 8 * 32;
            let chunks = vec![
                V2Chunk {
                    index: u16::try_from(index + 1).unwrap(),
                    timestamp: 23,
                    payload: payload(index + 1),
                },
                V2Chunk {
                    index: u16::try_from(index).unwrap(),
                    timestamp: 17,
                    payload: payload(index),
                },
            ];
            batch.push(gid, chunks, &mut entries, &mut bodies).unwrap();
            assert!(batch.groups.len() < V3_ENCODE_BATCH_GROUPS);
            assert!(batch.raw_bytes < V3_ENCODE_BATCH_BYTES);
            if gid % V3_ENCODE_BATCH_GROUPS == 1 {
                assert!(batch.groups.is_empty());
            }
        }
        batch.finish(&mut entries, &mut bodies).unwrap();
        assert!(batch.groups.is_empty());
        assert_eq!(batch.raw_bytes, 0);
        for (gid, (entry, saved_body)) in entries.iter().zip(&bodies).enumerate() {
            let index = (gid % 4) * 8 + (gid / 4) * 8 * 32;
            let chunks = [
                V2Chunk {
                    index: u16::try_from(index).unwrap(),
                    timestamp: 17,
                    payload: payload(index),
                },
                V2Chunk {
                    index: u16::try_from(index + 1).unwrap(),
                    timestamp: 23,
                    payload: payload(index + 1),
                },
            ];
            let (codec, checksum, body) = pump_v2::encode_v3_group(&chunks).unwrap();
            assert_eq!(saved_body, &body);
            assert_eq!(
                *entry,
                V3GroupEntry {
                    offset: 0,
                    compressed_len: u32::try_from(body.len()).unwrap(),
                    chunk_count: 2,
                    codec,
                    checksum,
                }
            );
        }

        // A single large raw group must drain immediately without waiting for a second group.
        let large = Bytes::from(vec![0x5a; V3_ENCODE_BATCH_BYTES]);
        batch
            .push(
                0,
                vec![V2Chunk {
                    index: 0,
                    timestamp: 17,
                    payload: large.clone(),
                }],
                &mut entries,
                &mut bodies,
            )
            .unwrap();
        assert!(batch.groups.is_empty());
        assert_eq!(batch.raw_bytes, 0);
        let decoded = pump_v2::decode_v3_group(&entries[0], &bodies[0]).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].payload, large);
    }

    #[test]
    fn failed_dirty_group_keeps_previous_file_and_allows_retry_before_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.0.0.pump");
        let region = Vector2::new(0, 0);
        let mut file = PumpFile::open_v2(&path, region).unwrap();
        let slots = [0, 8, 16, 24, 256];
        let original = Bytes::from_static(b"original");
        let updated = Bytes::from_static(b"replacement");
        for slot in slots {
            file.stage_chunk(slot, PumpFile::encode_chunk(original.clone(), &()).unwrap());
        }
        file.flush(true).unwrap();
        let before = std::fs::read(&path).unwrap();
        for slot in slots {
            file.stage_chunk(slot, PumpFile::encode_chunk(updated.clone(), &()).unwrap());
        }
        // Fail decoding the last group after earlier batches have encoded, before any write.
        file.stage_chunk(256, Bytes::from_static(b"invalid"));
        assert!(file.flush(true).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let old = PumpFile::open(&path, region).unwrap();
        for slot in slots {
            assert_eq!(
                PumpFile::decode_chunk(old.read_chunk(slot).unwrap().unwrap()).unwrap(),
                original
            );
        }
        drop(old);
        file.stage_chunk(256, PumpFile::encode_chunk(updated.clone(), &()).unwrap());
        file.flush(true).unwrap();
        drop(file);
        let reopened = PumpFile::open(&path, region).unwrap();
        for slot in slots {
            assert_eq!(
                PumpFile::decode_chunk(reopened.read_chunk(slot).unwrap().unwrap()).unwrap(),
                updated
            );
        }
    }

    #[test]
    fn exact_batch_reads_each_requested_v3_group_once_and_keeps_other_slots_independent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.0.0.pump");
        let region = Vector2::new(0, 0);
        let payload = Bytes::from_static(b"saved");
        let staged = Bytes::from_static(b"staged");
        let mut file = PumpFile::open_v2(&path, region).unwrap();
        let step = 1usize << V3_GROUP_SHIFT;
        let g1_a = step;
        let g1_b = step + 1;
        let advertised = step + 2;
        let absent = step + 3;
        let deleted = step * 32;
        for slot in [0, 1, 2, g1_a, g1_b, deleted] {
            file.stage_chunk(slot, PumpFile::encode_chunk(payload.clone(), &()).unwrap());
        }
        file.flush(true).unwrap();
        let idx = file.v3_index.as_ref().unwrap();
        let group0 = v3_group_id(0, idx.group_shift);
        let group1 = v3_group_id(g1_a, idx.group_shift);
        assert_ne!(group0, group1);
        let group0_offset = idx.groups[group0].offset as usize;
        drop(file);

        let mut raw = std::fs::read(&path).unwrap();
        raw[group0_offset] ^= 0xff;
        std::fs::write(&path, raw).unwrap();
        let mut file = PumpFile::open(&path, region).unwrap();
        file.stage_chunk(2, PumpFile::encode_chunk(staged.clone(), &()).unwrap());
        assert!(file.v2_deleted.insert(deleted));
        // Simulate an index advertising one extra slot in an otherwise valid group.
        // The old exact reader reports this as empty after successful decode.
        file.v3_index.as_mut().unwrap().presence[advertised / 8] |= 1 << (advertised % 8);
        assert!(matches!(file.read_chunk_exact(advertised), Ok(None)));
        let requested = [g1_b, 0, deleted, advertised, g1_a, 2, 1, absent];
        let idx = file.v3_index.as_ref().unwrap();
        let mut groups = Vec::new();
        let mut results = FxHashMap::default();
        file.visit_decoded_v3(
            idx,
            &requested,
            |group| {
                groups.push(group);
                file.read_v3_group(idx, group)
            },
            |slot, bytes| {
                assert!(results.insert(slot, bytes).is_none());
            },
        );
        assert_eq!(groups, [group0, group1]);
        assert_eq!(results.get(&0), None); // Group checksum failed.
        assert_eq!(results.get(&1), None);
        assert_eq!(results.get(&2), Some(&Some(staged)));
        assert_eq!(results.get(&g1_a), Some(&Some(payload.clone())));
        assert_eq!(results.get(&g1_b), Some(&Some(payload)));
        assert_eq!(results.get(&advertised), Some(&None)); // Advertised but absent from a good group.
        assert_eq!(results.get(&absent), Some(&None)); // Not advertised.
        assert_eq!(results.get(&deleted), Some(&None)); // Staged deletion.

        let mut dispatched = FxHashMap::default();
        file.visit_decoded_chunks_exact(&requested, |slot, bytes| {
            dispatched.insert(slot, bytes);
        });
        assert_eq!(dispatched, results);
    }

    #[test]
    fn exact_batch_preserves_stored_full_partial_and_wrong_position() {
        use crate::chunk::ChunkData;
        use pumpkin_data::chunk::ChunkStatus;

        fn status_nbt(x: i32, z: i32, status: &str) -> Bytes {
            let mut nbt = vec![10, 0, 0]; // Named root compound, empty name.
            for (name, value) in [(b"xPos", x), (b"zPos", z)] {
                nbt.extend_from_slice(&[3, 0, 4]);
                nbt.extend_from_slice(name);
                nbt.put_i32(value);
            }
            nbt.extend_from_slice(&[8, 0, 6]);
            nbt.extend_from_slice(b"Status");
            nbt.put_u16(u16::try_from(status.len()).unwrap());
            nbt.extend_from_slice(status.as_bytes());
            nbt.put_u8(0);
            nbt.into()
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.0.0.pump");
        let region = Vector2::new(0, 0);
        let mut file = PumpFile::open_v2(&path, region).unwrap();
        for slot in 0..CHUNK_COUNT {
            let x = (slot % 32) as i32;
            let z = (slot / 32) as i32;
            let (x, status) = match slot % 4 {
                0 => (x, "full"),
                1 => (x, "spawn"),
                2 => (x + 1, "full"),
                _ => continue,
            };
            file.stage_chunk(
                slot,
                PumpFile::encode_chunk(status_nbt(x, z, status), &()).unwrap(),
            );
        }
        file.flush(true).unwrap();
        drop(file);

        let file = PumpFile::open(&path, region).unwrap();
        let idx = file.v3_index.as_ref().unwrap();
        let mut groups = Vec::new();
        let mut snapshot = [None; CHUNK_COUNT];
        let position = |slot: usize| Vector2::new((slot % 32) as i32, (slot / 32) as i32);
        file.visit_decoded_v3(
            idx,
            &(0..CHUNK_COUNT).collect::<Vec<_>>(),
            |group| {
                groups.push(group);
                file.read_v3_group(idx, group)
            },
            |slot, bytes| {
                snapshot[slot] = bytes.map_or(Some(None), |bytes| {
                    ChunkData::stored_status(&bytes, position(slot)).map(Some)
                });
            },
        );
        assert_eq!(
            groups,
            (0..v3_group_count(idx.group_shift)).collect::<Vec<_>>()
        );
        for (slot, got) in snapshot.into_iter().enumerate() {
            let exact = match file.read_chunk_exact(slot) {
                Ok(None) => Some(None),
                Ok(Some(bytes)) => PumpFile::decode_chunk(bytes)
                    .ok()
                    .and_then(|bytes| ChunkData::stored_status(&bytes, position(slot)))
                    .map(Some),
                Err(_) => None,
            };
            let expected = match slot % 4 {
                0 => Some(Some(ChunkStatus::Full)),
                1 => Some(Some(ChunkStatus::Spawn)),
                2 => None,
                _ => Some(None),
            };
            assert_eq!(got, exact, "slot {slot}");
            assert_eq!(got, expected, "slot {slot}");
        }
    }

    #[test]
    fn exact_batch_legacy_v1_preserves_staged_saved_and_absent_slots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.0.0.pump");
        let region = Vector2::new(0, 0);
        let saved = Bytes::from_static(b"legacy");
        let staged = Bytes::from_static(b"replacement");
        let mut file = PumpFile::open(&path, region).unwrap();
        file.set_v2_solid(false);
        for slot in [0, 1] {
            file.stage_chunk(slot, PumpFile::encode_chunk(saved.clone(), &()).unwrap());
        }
        file.flush(true).unwrap();
        drop(file);

        let mut file = PumpFile::open(&path, region).unwrap();
        assert!(file.v3_index.is_none());
        file.stage_chunk(1, PumpFile::encode_chunk(staged.clone(), &()).unwrap());
        let mut got = FxHashMap::default();
        file.visit_decoded_chunks_exact(&[0, 1, 2], |slot, bytes| {
            got.insert(slot, bytes);
        });
        assert_eq!(got.get(&0), Some(&Some(saved)));
        assert_eq!(got.get(&1), Some(&Some(staged)));
        assert_eq!(got.get(&2), Some(&None));
    }

    #[test]
    fn v3_indexed_groups_round_trip_incremental_flush_and_corruption_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.0.0.pump");
        let slot_a = 0usize;
        let step = 1usize << V3_GROUP_SHIFT;
        let slot_b = step + step * 32;
        let pa = Bytes::from_static(b"chunk-payload-group-0-initial");
        let pb = Bytes::from_static(b"chunk-payload-group-5-untouched");
        let mut r = PumpFile::open_v2(&path, Vector2::new(0, 0)).unwrap();
        r.stage_chunk(slot_a, PumpFile::encode_chunk(pa.clone(), &()).unwrap());
        r.stage_chunk(slot_b, PumpFile::encode_chunk(pb.clone(), &()).unwrap());
        r.flush(true).unwrap();
        drop(r);

        assert_eq!(&std::fs::read(&path).unwrap()[..8], &SIGNATURE_V3);

        let mut r = PumpFile::open(&path, Vector2::new(0, 0)).unwrap();
        assert!(r.has_chunk(slot_a) && r.has_chunk(slot_b) && !r.has_chunk(1));
        assert_eq!(
            PumpFile::decode_chunk(r.read_chunk(slot_a).unwrap().unwrap()).unwrap(),
            pa
        );
        assert_eq!(
            PumpFile::decode_chunk(r.read_chunk(slot_b).unwrap().unwrap()).unwrap(),
            pb
        );
        let pa2 = Bytes::from_static(b"chunk-payload-group-0-updated");
        r.stage_chunk(slot_a, PumpFile::encode_chunk(pa2.clone(), &()).unwrap());
        r.flush(true).unwrap();
        drop(r);

        let r2 = PumpFile::open(&path, Vector2::new(0, 0)).unwrap();
        assert_eq!(
            PumpFile::decode_chunk(r2.read_chunk(slot_a).unwrap().unwrap()).unwrap(),
            pa2
        );
        assert_eq!(
            PumpFile::decode_chunk(r2.read_chunk(slot_b).unwrap().unwrap()).unwrap(),
            pb
        );
        let g0 = r2.v3_index.as_ref().unwrap().groups[v3_group_id(slot_a, V3_GROUP_SHIFT)];
        drop(r2);

        let mut raw = std::fs::read(&path).unwrap();
        raw[g0.offset as usize] ^= 0xFF;
        std::fs::write(&path, &raw).unwrap();

        let r3 = PumpFile::open(&path, Vector2::new(0, 0)).unwrap();
        assert!(r3.read_chunk(slot_a).is_err());
        assert_eq!(
            PumpFile::decode_chunk(r3.read_chunk(slot_b).unwrap().unwrap()).unwrap(),
            pb
        );
    }
}
