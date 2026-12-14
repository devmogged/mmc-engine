//! Pump v2 solid columnar lossless region codec (`PUMP\0\0\0\2`).
//!
//! Stores up to 1,024 chunks per region in a single checksummed container using:
//! - 64-context multi-arity adaptive range coding + move-to-front literals for
//!   unpacked 4,096-entry `block_states.data` long arrays,
//! - 2D and cross-`WORLD_SURFACE` zigzag varint deltas for 9-bit `Heightmaps`,
//! - uniform-section collapsing and 3D neighbor nibble deltas for `SkyLight` and `BlockLight`,
//! - per-path columnar streams for all remaining NBT tags and compound layouts,
//! - best-of `{zstd, raw-deflate}` compression on the columnar stream bundle.
//!
//! Every Java NBT chunk round-trips bit-for-bit identically, including unknown tags,
//! key order, and palette order. Non-NBT payloads (such as native `PCHK` chunks) are
//! stored verbatim inside the solid compressed container.

use std::{
    collections::BTreeMap,
    io::{self, Read},
};

use bytes::{Buf, BufMut, Bytes};
use flate2::read::DeflateDecoder;
use rustc_hash::FxHashMap;
use xxhash_rust::xxh64::xxh64;

use crate::chunk::{ChunkReadingError, format::anvil::CHUNK_COUNT};

/// Magic signature and format version (`"PUMP"` + version 2).
pub const SIGNATURE_V2: [u8; 8] = *b"PUMP\x00\x00\x00\x02";

/// Fixed v2 file header size in bytes.
pub const HEADER_BYTES_V2: usize = 36;

/// Magic signature and format version (`"PUMP"` + version 3, indexed checksummed chunk groups).
pub const SIGNATURE_V3: [u8; 8] = *b"PUMP\x00\x00\x00\x03";

/// Fixed v3 file header size in bytes.
pub const HEADER_BYTES_V3: usize = 32;

/// Presence bitmap size in bytes (1 bit per chunk slot across 1,024 chunks).
pub const PRESENCE_BYTES_V3: usize = CHUNK_COUNT / 8;

/// Serialized size of one v3 group index entry in bytes.
pub const GROUP_ENTRY_BYTES_V3: usize = 24;

/// Default v3 group shift: `3` => 8x8 chunks per group (16 groups per 32x32 region).
pub const V3_GROUP_SHIFT: u8 = 3;

/// Number of groups in a v3 region for a given shift (`2` => 64 groups of 4x4, `3` => 16 groups of 8x8).
#[must_use]
pub const fn v3_group_count(group_shift: u8) -> usize {
    let side = 32usize >> group_shift;
    side * side
}

/// Map a chunk slot index (`x + z * 32`) to its v3 group index.
#[must_use]
pub const fn v3_group_id(slot: usize, group_shift: u8) -> usize {
    let x = slot & 31;
    let z = (slot >> 5) & 31;
    let side = 32usize >> group_shift;
    (x >> group_shift) + (z >> group_shift) * side
}

/// Metadata for a single independently checksummed chunk group inside a Pump v3 region file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct V3GroupEntry {
    pub offset: u64,
    pub compressed_len: u32,
    pub chunk_count: u16,
    pub codec: u8,
    pub checksum: u64,
}

/// Parsed header, presence bitmap, and group index table of a Pump v3 region file.
#[derive(Clone, Debug)]
pub struct V3RegionIndex {
    pub region_x: i32,
    pub region_z: i32,
    pub group_shift: u8,
    pub presence: [u8; PRESENCE_BYTES_V3],
    pub groups: Vec<V3GroupEntry>,
}

impl V3RegionIndex {
    /// Returns true if the presence bitmap records a saved chunk at `slot`.
    #[must_use]
    pub const fn has_slot(&self, slot: usize) -> bool {
        slot < CHUNK_COUNT && (self.presence[slot >> 3] & (1u8 << (slot & 7))) != 0
    }

    /// Sets or clears the presence bit for `slot`.
    pub const fn set_slot(&mut self, slot: usize, present: bool) {
        if slot < CHUNK_COUNT {
            let mask = 1u8 << (slot & 7);
            if present {
                self.presence[slot >> 3] |= mask;
            } else {
                self.presence[slot >> 3] &= !mask;
            }
        }
    }
}

/// Upper bound on uncompressed columnar region payload (128 MiB).
const MAX_REGION_UNCOMPRESSED_BYTES: usize = 128 * 1024 * 1024;

/// Maximum NBT nesting depth to guard against malformed inputs.
const MAX_NBT_DEPTH: usize = 64;

const CODEC_ZSTD: u8 = 1;
const CODEC_DEFLATE: u8 = 2;

const KIND_JAVA_NBT: u8 = 0;
const KIND_RAW: u8 = 1;
const KIND_PCHK: u8 = 2;

/// Decoded chunk entry in a Pump v2 region.
#[derive(Clone, Debug)]
pub struct V2Chunk {
    pub index: u16,
    pub timestamp: u64,
    pub payload: Bytes,
}

/// Decoded contents of a Pump v2 region file.
#[derive(Debug)]
pub struct V2Region {
    pub region_x: i32,
    pub region_z: i32,
    pub chunks: Vec<V2Chunk>,
}

// 64 contexts for 3D block-state neighbor prediction
// + 2 binary contexts for excluded-MTF literal ranks when avail == 2
// + 2 ternary contexts for excluded-MTF literal ranks when avail == 3
// + 2 16-ary contexts for excluded-MTF literal ranks when avail >= 4
// + 32 binary contexts for 3-neighbor light `delta == 0`
//   (sky << 4 | all_eq << 3 | extreme << 2 | run_bucket)
// + 4 15-ary contexts for non-zero light delta (sky << 1 | all_eq)
const NUM_CTX: usize = 106;
const CTX_LIT2_BASE: usize = 64;
const CTX_LIT3_BASE: usize = 66;
const CTX_LIT_BASE: usize = 68;
const CTX_LIGHT_ZERO_BASE: usize = 70;
const CTX_LIGHT_NZ_BASE: usize = 102;
const MAX_ARITY: usize = 16;

const fn ctx_arity(ctx: usize) -> usize {
    if ctx < 32 {
        2
    } else if ctx < 56 {
        3
    } else if ctx < 64 {
        4
    } else if ctx < 66 {
        2
    } else if ctx < 68 {
        3
    } else if ctx < 70 {
        16
    } else if ctx < 102 {
        2
    } else {
        15
    }
}

struct RangeModel {
    freqs: [[u16; MAX_ARITY]; NUM_CTX],
    totals: [u16; NUM_CTX],
}

impl RangeModel {
    fn new() -> Self {
        let mut freqs = [[0u16; MAX_ARITY]; NUM_CTX];
        let mut totals = [0u16; NUM_CTX];
        for ctx in 0..NUM_CTX {
            let a = ctx_arity(ctx);
            for slot in freqs[ctx].iter_mut().take(a) {
                *slot = 1;
            }
            totals[ctx] = a as u16;
        }
        Self { freqs, totals }
    }

    #[inline]
    fn update(&mut self, ctx: usize, sym: usize) {
        self.freqs[ctx][sym] += 16;
        self.totals[ctx] += 16;
        if self.totals[ctx] > 16_000 {
            let a = ctx_arity(ctx);
            let mut sum = 0u16;
            for slot in self.freqs[ctx].iter_mut().take(a) {
                *slot = (*slot + 1) >> 1;
                sum += *slot;
            }
            self.totals[ctx] = sum;
        }
    }
}

const RECIP_TABLE_LEN: usize = 16_032;

/// Precomputed 64-bit fixed-point reciprocals `ceil(2^64 / d)` for exact
/// `u32` division `range / d` via `((u128::from(range) * u128::from(recip)) >> 64) as u32`.
/// Exact for all `range <= u32::MAX` and `2 <= d < RECIP_TABLE_LEN` since
/// `range * (d - 1) < 2^46 << 2^64`.
static RECIP_U64: std::sync::LazyLock<Box<[u64; RECIP_TABLE_LEN]>> =
    std::sync::LazyLock::new(|| {
        let mut table = Box::new([0u64; RECIP_TABLE_LEN]);
        let mut d = 2u128;
        while d < RECIP_TABLE_LEN as u128 {
            table[d as usize] = ((1u128 << 64).div_ceil(d)) as u64;
            d += 1;
        }
        table
    });

#[inline]
fn div_by_total(range: u32, tot: u32) -> u32 {
    let idx = tot as usize;
    if (2..RECIP_TABLE_LEN).contains(&idx) {
        let q = ((u128::from(range) * u128::from(RECIP_U64[idx])) >> 64) as u32;
        debug_assert_eq!(q, range / tot);
        q
    } else {
        range / tot
    }
}

struct RangeEncoder {
    low: u64,
    range: u32,
    cache: u8,
    cache_size: u32,
    first: bool,
    out: Vec<u8>,
    model: RangeModel,
}

impl RangeEncoder {
    fn new() -> Self {
        Self {
            low: 0,
            range: u32::MAX,
            cache: 0,
            cache_size: 1,
            first: true,
            out: Vec::with_capacity(4096),
            model: RangeModel::new(),
        }
    }

    #[inline]
    fn shift_low(&mut self) {
        let high = (self.low >> 32) as u8;
        let low32 = self.low as u32;
        if high != 0 || low32 < 0xFF00_0000 {
            if self.first {
                self.first = false;
            } else {
                self.out.push(self.cache.wrapping_add(high));
                let fill = if high != 0 { 0x00 } else { 0xFF };
                for _ in 0..self.cache_size.saturating_sub(1) {
                    self.out.push(fill);
                }
            }
            self.cache = (low32 >> 24) as u8;
            self.cache_size = 1;
        } else {
            self.cache_size += 1;
        }
        self.low = u64::from(low32 << 8);
    }

    #[inline]
    fn encode(&mut self, ctx: usize, sym: usize) {
        let tot = u32::from(self.model.totals[ctx]);
        let step = div_by_total(self.range, tot);
        let freqs = &self.model.freqs[ctx];
        if sym != 0 {
            let cum = match sym {
                1 => u32::from(freqs[0]),
                2 => u32::from(freqs[0]) + u32::from(freqs[1]),
                _ => {
                    let mut c = 0u32;
                    for &freq in freqs.iter().take(sym) {
                        c += u32::from(freq);
                    }
                    c
                }
            };
            self.low += u64::from(cum) * u64::from(step);
        }
        self.range = u32::from(freqs[sym]) * step;
        while self.range < 0x0100_0000 {
            self.range <<= 8;
            self.shift_low();
        }
        self.model.update(ctx, sym);
    }

    fn finish(mut self) -> Vec<u8> {
        for _ in 0..5 {
            self.shift_low();
        }
        self.out
    }
}

struct RangeDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    code: u32,
    range: u32,
    model: RangeModel,
}

impl<'a> RangeDecoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        let mut dec = Self {
            data,
            pos: 0,
            code: 0,
            range: u32::MAX,
            model: RangeModel::new(),
        };
        for _ in 0..4 {
            dec.code = (dec.code << 8) | u32::from(dec.next_byte());
        }
        dec
    }

    #[inline]
    const fn next_byte(&mut self) -> u8 {
        if self.pos < self.data.len() {
            let b = self.data[self.pos];
            self.pos += 1;
            b
        } else {
            0
        }
    }

    #[inline]
    fn decode(&mut self, ctx: usize) -> usize {
        let tot = u32::from(self.model.totals[ctx]);
        let step = div_by_total(self.range, tot);
        let target = self.code.checked_div(step).map_or(0, |q| q.min(tot - 1));
        let a = ctx_arity(ctx);
        let mut cum = 0u32;
        let mut sym = a - 1;
        for (i, &freq) in self.model.freqs[ctx].iter().enumerate().take(a) {
            let f = u32::from(freq);
            if target < cum + f {
                sym = i;
                break;
            }
            cum += f;
        }
        self.code -= cum * step;
        self.range = u32::from(self.model.freqs[ctx][sym]) * step;
        while self.range < 0x0100_0000 {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(self.next_byte());
        }
        self.model.update(ctx, sym);
        sym
    }
}

fn unpack_longs(longs_bytes: &[u8], count: usize, bits: u8) -> Vec<u16> {
    let per_long = 64 / usize::from(bits);
    let mask = (1u64 << bits) - 1;
    let mut out = vec![0u16; count];
    let mut idx = 0usize;
    for chunk in longs_bytes.as_chunks::<8>().0 {
        let mut val = u64::from_be_bytes(*chunk);
        for _ in 0..per_long {
            if idx >= count {
                break;
            }
            out[idx] = (val & mask) as u16;
            val >>= bits;
            idx += 1;
        }
    }
    out
}

fn pack_longs(vals: &[u16], bits: u8, out: &mut Vec<u8>) {
    let per_long = 64 / usize::from(bits);
    let n_longs = vals.len().div_ceil(per_long);
    out.put_i32(n_longs as i32);
    pack_longs_raw(vals, bits, out);
}

fn pack_longs_raw(vals: &[u16], bits: u8, out: &mut Vec<u8>) {
    let per_long = 64 / usize::from(bits);
    let mask = (1u64 << bits) - 1;
    let n_longs = vals.len().div_ceil(per_long);
    let mut idx = 0usize;
    for _ in 0..n_longs {
        let mut v = 0u64;
        for slot in 0..per_long {
            if idx >= vals.len() {
                break;
            }
            v |= (u64::from(vals[idx]) & mask) << (slot * usize::from(bits));
            idx += 1;
        }
        out.put_u64(v);
    }
}

fn write_varint_u32(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v & 0x7F) as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn read_varint_u32(data: &[u8], pos: &mut usize) -> io::Result<u32> {
    let mut v = 0u32;
    let mut shift = 0u32;
    loop {
        if *pos >= data.len() || shift >= 35 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated or oversized varint",
            ));
        }
        let b = data[*pos];
        *pos += 1;
        v |= u32::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
    }
}

fn write_varint_zigzag(diff: i32, out: &mut Vec<u8>) {
    let mut zz = ((diff << 1) ^ (diff >> 31)) as u32;
    while zz >= 0x80 {
        out.push(((zz & 0x7F) as u8) | 0x80);
        zz >>= 7;
    }
    out.push(zz as u8);
}

fn read_varint_zigzag(data: &[u8], pos: &mut usize) -> io::Result<i32> {
    let mut zz = 0u32;
    let mut shift = 0u32;
    loop {
        if *pos >= data.len() || shift >= 35 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated zigzag varint",
            ));
        }
        let b = data[*pos];
        *pos += 1;
        zz |= u32::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    Ok(((zz >> 1) as i32) ^ -((zz & 1) as i32))
}

#[inline]
fn read_u16_be(data: &[u8], off: usize) -> Option<u16> {
    let slice = data.get(off..off + 2)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_i32_be(data: &[u8], off: usize) -> Option<i32> {
    let slice = data.get(off..off + 4)?;
    Some(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

const SCALAR_SIZES: [usize; 7] = [0, 1, 2, 4, 8, 4, 8];

/// Verify that `data` is a well-formed, complete Java NBT compound (tag 10).
fn validate_nbt_compound(data: &[u8]) -> bool {
    if data.len() < 4 || data[0] != 10 {
        return false;
    }
    let Some(name_len) = read_u16_be(data, 1) else {
        return false;
    };
    let root = 3 + usize::from(name_len);
    if root > data.len() {
        return false;
    }
    skip_nbt_tag(data, 10, root, 0) == Some(data.len())
}

fn skip_nbt_tag(data: &[u8], kind: u8, mut off: usize, depth: usize) -> Option<usize> {
    if depth > MAX_NBT_DEPTH {
        return None;
    }
    match kind {
        0..=6 => {
            let end = off.checked_add(SCALAR_SIZES[usize::from(kind)])?;
            (end <= data.len()).then_some(end)
        }
        7 => {
            let count = usize::try_from(read_i32_be(data, off)?).ok()?;
            let end = off.checked_add(4)?.checked_add(count)?;
            (end <= data.len()).then_some(end)
        }
        8 => {
            let len = usize::from(read_u16_be(data, off)?);
            let end = off.checked_add(2)?.checked_add(len)?;
            (end <= data.len()).then_some(end)
        }
        9 => {
            let child_kind = *data.get(off)?;
            let count = usize::try_from(read_i32_be(data, off + 1)?).ok()?;
            off += 5;
            if child_kind == 0 {
                return (count == 0).then_some(off);
            }
            for _ in 0..count {
                off = skip_nbt_tag(data, child_kind, off, depth + 1)?;
            }
            Some(off)
        }
        10 => loop {
            let child_kind = *data.get(off)?;
            off += 1;
            if child_kind == 0 {
                return Some(off);
            }
            let name_len = usize::from(read_u16_be(data, off)?);
            off = off.checked_add(2)?.checked_add(name_len)?;
            if off > data.len() {
                return None;
            }
            off = skip_nbt_tag(data, child_kind, off, depth + 1)?;
        },
        11 => {
            let count = usize::try_from(read_i32_be(data, off)?).ok()?;
            let end = off.checked_add(4)?.checked_add(count.checked_mul(4)?)?;
            (end <= data.len()).then_some(end)
        }
        12 => {
            let count = usize::try_from(read_i32_be(data, off)?).ok()?;
            let end = off.checked_add(4)?.checked_add(count.checked_mul(8)?)?;
            (end <= data.len()).then_some(end)
        }
        _ => None,
    }
}

fn push_path_segment(path: &mut Vec<u8>, seg: &[u8]) {
    path.push(0xFF);
    path.extend_from_slice(&(seg.len() as u16).to_be_bytes());
    path.extend_from_slice(seg);
}

#[derive(Default)]
struct ColumnEncoder {
    fields: BTreeMap<Vec<u8>, Vec<u8>>,
    string_map: FxHashMap<Vec<u8>, u32>,
    string_table: Vec<u8>,
    rc: Option<RangeEncoder>,
    literals_u8: Vec<u8>,
    literals_u16: Vec<u8>,
    block_meta: Vec<u8>,
    hm_meta: BTreeMap<Vec<u8>, Vec<u8>>,
    hm_deltas: BTreeMap<Vec<u8>, Vec<u8>>,
    light_flags: BTreeMap<Vec<u8>, Vec<u8>>,
    mtf_scratch: Vec<u16>,
}

impl ColumnEncoder {
    fn intern_string(&mut self, raw: &[u8]) -> u32 {
        if let Some(&id) = self.string_map.get(raw) {
            return id;
        }
        let id = self.string_map.len() as u32;
        self.string_map.insert(raw.to_vec(), id);
        self.string_table.extend_from_slice(raw);
        id
    }
    fn new() -> Self {
        Self {
            rc: Some(RangeEncoder::new()),
            ..Self::default()
        }
    }

    fn encode_chunk_nbt(&mut self, data: &[u8]) -> io::Result<()> {
        let name_len = usize::from(
            read_u16_be(data, 1)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "short NBT root"))?,
        );
        let root = 3 + name_len;
        self.fields
            .entry(b"<root>".to_vec())
            .or_default()
            .extend_from_slice(&data[..root]);
        let mut path = Vec::new();
        let end = self.scan_tag(data, 10, root, &mut path, None)?;
        if end != data.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trailing bytes after NBT root",
            ));
        }
        Ok(())
    }

    #[expect(clippy::too_many_lines)]
    fn scan_tag(
        &mut self,
        data: &[u8],
        kind: u8,
        mut off: usize,
        path: &mut Vec<u8>,
        palette_len_out: Option<&mut usize>,
    ) -> io::Result<usize> {
        match kind {
            0..=6 => Ok(off + SCALAR_SIZES[usize::from(kind)]),
            7 => Ok(off + 4 + read_i32_be(data, off).unwrap_or(0) as usize),
            8 => Ok(off + 2 + usize::from(read_u16_be(data, off).unwrap_or(0))),
            11 => Ok(off + 4 + (read_i32_be(data, off).unwrap_or(0) as usize) * 4),
            12 => Ok(off + 4 + (read_i32_be(data, off).unwrap_or(0) as usize) * 8),
            9 => {
                let child_kind = data[off];
                let count = read_i32_be(data, off + 1).unwrap_or(0) as usize;
                self.fields
                    .entry(path.clone())
                    .or_default()
                    .extend_from_slice(&data[off..off + 5]);
                off += 5;
                if let Some(slot) = palette_len_out {
                    *slot = count;
                }
                let saved = path.len();
                push_path_segment(path, b"[]");
                let composite = matches!(child_kind, 9 | 10);
                let mut prev_short: u16 = 0;
                for _ in 0..count {
                    let elem_start = off;
                    off = self.scan_tag(data, child_kind, off, path, None)?;
                    if !composite {
                        if child_kind == 8 {
                            let id = self.intern_string(&data[elem_start..off]);
                            write_varint_u32(id, self.fields.entry(path.clone()).or_default());
                        } else if child_kind == 2 {
                            let val = u16::from_be_bytes([data[elem_start], data[elem_start + 1]]);
                            let diff = val.wrapping_sub(prev_short) as i16;
                            prev_short = val;
                            write_varint_zigzag(
                                i32::from(diff),
                                self.fields.entry(path.clone()).or_default(),
                            );
                        } else {
                            self.fields
                                .entry(path.clone())
                                .or_default()
                                .extend_from_slice(&data[elem_start..off]);
                        }
                    }
                }
                path.truncate(saved);
                Ok(off)
            }
            10 => {
                let is_block_states = ends_with_segment(path, b"block_states");
                let is_heightmaps = ends_with_segment(path, b"Heightmaps");
                let mut palette_len: usize = 0;
                #[expect(clippy::type_complexity)]
                let mut children: Vec<(u8, Vec<u8>, Vec<u8>, usize, usize)> = Vec::new();
                let mut layout_key = path.clone();
                push_path_segment(&mut layout_key, b"<layout>");

                loop {
                    let ck = data[off];
                    if ck == 0 {
                        self.fields.entry(layout_key).or_default().push(0);
                        off += 1;
                        break;
                    }
                    let nl = usize::from(read_u16_be(data, off + 1).unwrap_or(0));
                    let cs = off + 3 + nl;
                    let cn = &data[off + 3..cs];
                    self.fields
                        .entry(layout_key.clone())
                        .or_default()
                        .extend_from_slice(&data[off..cs]);

                    let saved = path.len();
                    push_path_segment(path, cn);
                    let composite = matches!(ck, 9 | 10);
                    let ce = if composite {
                        let plen_slot =
                            (is_block_states && cn == b"palette").then_some(&mut palette_len);
                        self.scan_tag(data, ck, cs, path, plen_slot)?
                    } else {
                        let end = self.scan_tag(data, ck, cs, path, None)?;
                        children.push((ck, cn.to_vec(), path.clone(), cs, end));
                        end
                    };
                    path.truncate(saved);
                    off = ce;
                }

                if is_heightmaps {
                    self.encode_heightmaps(data, &children);
                    return Ok(off);
                }

                for (ck, cn, cp, cs, ce) in children {
                    if is_block_states && cn == b"data" && ck == 12 {
                        self.encode_block_states(data, &cp, cs, ce, palette_len);
                        continue;
                    }
                    if (cn == b"BlockLight" || cn == b"SkyLight") && ck == 7 {
                        self.encode_light(data, &cn, &cp, cs, ce);
                        continue;
                    }
                    if ck == 8 {
                        let id = self.intern_string(&data[cs..ce]);
                        write_varint_u32(id, self.fields.entry(cp).or_default());
                        continue;
                    }
                    self.fields
                        .entry(cp)
                        .or_default()
                        .extend_from_slice(&data[cs..ce]);
                }
                Ok(off)
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown NBT tag",
            )),
        }
    }

    #[expect(clippy::type_complexity)]
    fn encode_heightmaps(
        &mut self,
        data: &[u8],
        children: &[(u8, Vec<u8>, Vec<u8>, usize, usize)],
    ) {
        let mut unpacked: BTreeMap<&[u8], Vec<u16>> = BTreeMap::new();
        for (ck, cn, _, cs, ce) in children {
            if *ck == 12 && read_i32_be(data, *cs) == Some(37) {
                unpacked.insert(cn.as_slice(), unpack_longs(&data[*cs + 4..*ce], 256, 9));
            }
        }
        let base_name: Option<&[u8]> = if unpacked.contains_key(b"WORLD_SURFACE".as_slice()) {
            Some(b"WORLD_SURFACE".as_slice())
        } else {
            unpacked.keys().next().copied()
        };
        let base_vals = base_name.and_then(|name| unpacked.get(name));

        for (_, cn, cp, cs, ce) in children {
            if let Some(vals) = unpacked.get(cn.as_slice()) {
                let is_base = base_name == Some(cn.as_slice()) || base_vals.is_none();
                self.hm_meta
                    .entry(cn.clone())
                    .or_default()
                    .push(if is_base { 1 } else { 2 });
                let stream = self.hm_deltas.entry(cn.clone()).or_default();
                if is_base {
                    for i in 0..256 {
                        let x = i & 15;
                        let z = i >> 4;
                        let pred = if x > 0 {
                            i32::from(vals[i - 1])
                        } else if z > 0 {
                            i32::from(vals[i - 16])
                        } else {
                            0
                        };
                        let mut diff = (i32::from(vals[i]) - pred) & 0x1FF;
                        if diff >= 256 {
                            diff -= 512;
                        }
                        write_varint_zigzag(diff, stream);
                    }
                } else if let Some(base) = base_vals {
                    let mut prev_r = 0i32;
                    for i in 0..256 {
                        let r = i32::from(vals[i]) - i32::from(base[i]);
                        write_varint_zigzag(r - prev_r, stream);
                        prev_r = r;
                    }
                }
            } else {
                self.hm_meta.entry(cn.clone()).or_default().push(0);
                self.fields
                    .entry(cp.clone())
                    .or_default()
                    .extend_from_slice(&data[*cs..*ce]);
            }
        }
    }

    fn encode_block_states(
        &mut self,
        data: &[u8],
        cp: &[u8],
        cs: usize,
        ce: usize,
        palette_len: usize,
    ) {
        let n_longs = read_i32_be(data, cs).unwrap_or(-1);
        let bits = if palette_len > 1 {
            ((palette_len - 1).ilog2() as u8 + 1).max(4)
        } else {
            4
        };
        let expected_longs = 4096usize.div_ceil(64 / usize::from(bits)) as i32;
        if n_longs != expected_longs || palette_len <= 1 || palette_len > 4096 {
            self.block_meta.push(0);
            self.fields
                .entry(cp.to_vec())
                .or_default()
                .extend_from_slice(&data[cs..ce]);
            return;
        }
        let vals = unpack_longs(&data[cs + 4..ce], 4096, bits);
        if vals.iter().any(|&v| usize::from(v) >= palette_len) {
            self.block_meta.push(0);
            self.fields
                .entry(cp.to_vec())
                .or_default()
                .extend_from_slice(&data[cs..ce]);
            return;
        }

        self.block_meta.push(1);
        self.block_meta.push(bits);
        self.block_meta
            .extend_from_slice(&(palette_len as u16).to_le_bytes());
        self.encode_block_indices(&vals, palette_len);
    }

    #[expect(clippy::too_many_lines)]
    fn encode_block_indices(&mut self, vals: &[u16], palette_len: usize) {
        self.mtf_scratch.clear();
        self.mtf_scratch.extend(0..palette_len as u16);
        let mtf = &mut self.mtf_scratch;
        let mut is_lit = [0u8; 4096];
        let mut run = 0u32;
        let mut prev_rank_nz = 0usize;
        let Some(rc) = self.rc.as_mut() else {
            return;
        };

        for i in 0..4096 {
            let v = i32::from(vals[i]);
            let x = i & 15;
            let z = (i >> 4) & 15;
            let y = i >> 8;
            let l = if x > 0 { i32::from(vals[i - 1]) } else { -1 };
            let b = if z > 0 { i32::from(vals[i - 16]) } else { -1 };
            let d = if y > 0 { i32::from(vals[i - 256]) } else { -1 };
            let pl = if x > 0 { usize::from(is_lit[i - 1]) } else { 0 };
            let pz = if z > 0 {
                usize::from(is_lit[i - 16])
            } else {
                0
            };
            let py = if y > 0 {
                usize::from(is_lit[i - 256])
            } else {
                0
            };
            let sub = pl | (pz << 1) | (py << 2);

            let (ctx, sym) = if l == b && l == d {
                let rb = match run {
                    0 => 0,
                    1 => 1,
                    2..=7 => 2,
                    _ => 3,
                };
                let c = sub | (rb << 3);
                if v == l {
                    run += 1;
                    (c, 0)
                } else {
                    is_lit[i] = 1;
                    run = 0;
                    (c, 1)
                }
            } else if l == b {
                run = 0;
                let c = 32 + sub;
                if v == l {
                    (c, 0)
                } else if v == d {
                    (c, 1)
                } else {
                    is_lit[i] = 1;
                    (c, 2)
                }
            } else if l == d {
                run = 0;
                let c = 40 + sub;
                if v == l {
                    (c, 0)
                } else if v == b {
                    (c, 1)
                } else {
                    is_lit[i] = 1;
                    (c, 2)
                }
            } else if b == d {
                run = 0;
                let c = 48 + sub;
                if v == l {
                    (c, 0)
                } else if v == b {
                    (c, 1)
                } else {
                    is_lit[i] = 1;
                    (c, 2)
                }
            } else {
                run = 0;
                let c = 56 + sub;
                if v == l {
                    (c, 0)
                } else if v == b {
                    (c, 1)
                } else if v == d {
                    (c, 2)
                } else {
                    is_lit[i] = 1;
                    (c, 3)
                }
            };
            rc.encode(ctx, sym);
            if is_lit[i] != 0 {
                let target = vals[i];
                let excluded = usize::from(l >= 0)
                    + usize::from(b >= 0 && b != l)
                    + usize::from(d >= 0 && d != l && d != b);
                let avail = palette_len - excluded;
                let mut rank = 0usize;
                let mut adj_rank = 0usize;
                for (pos, &item) in mtf.iter().enumerate() {
                    if item == target {
                        rank = pos;
                        break;
                    }
                    let it = i32::from(item);
                    if it != l && it != b && it != d {
                        adj_rank += 1;
                    }
                }
                if rank > 0 {
                    mtf.copy_within(0..rank, 1);
                    mtf[0] = target;
                }
                if avail > 1 {
                    if palette_len <= 256 {
                        if avail == 2 {
                            rc.encode(CTX_LIT2_BASE + prev_rank_nz, adj_rank);
                        } else if avail == 3 {
                            rc.encode(CTX_LIT3_BASE + prev_rank_nz, adj_rank);
                        } else if adj_rank < 15 {
                            rc.encode(CTX_LIT_BASE + prev_rank_nz, adj_rank);
                        } else {
                            rc.encode(CTX_LIT_BASE + prev_rank_nz, 15);
                            self.literals_u8.push(adj_rank as u8);
                        }
                        prev_rank_nz = usize::from(adj_rank != 0);
                    } else {
                        self.literals_u16
                            .extend_from_slice(&(adj_rank as u16).to_le_bytes());
                    }
                }
            }
        }
    }

    fn encode_light(&mut self, data: &[u8], cn: &[u8], cp: &[u8], cs: usize, ce: usize) {
        let n_bytes = read_i32_be(data, cs).unwrap_or(-1);
        let arr = &data[cs + 4..ce];
        if n_bytes != 2048 || arr.len() != 2048 {
            self.light_flags.entry(cn.to_vec()).or_default().push(2);
            self.fields
                .entry(cp.to_vec())
                .or_default()
                .extend_from_slice(&data[cs..ce]);
            return;
        }
        self.encode_light_bytes(arr, cn);
    }

    fn encode_light_bytes(&mut self, arr: &[u8], cn: &[u8]) {
        let first = arr[0];
        if arr.iter().all(|&b| b == first) {
            let flags = self.light_flags.entry(cn.to_vec()).or_default();
            flags.push(1);
            flags.push(first);
            return;
        }
        self.light_flags.entry(cn.to_vec()).or_default().push(0);
        let mut nibs = [0u8; 4096];
        for (bi, &bv) in arr.iter().enumerate() {
            nibs[bi * 2] = bv & 0xF;
            nibs[bi * 2 + 1] = bv >> 4;
        }
        let sky = usize::from(cn == b"SkyLight");
        let Some(rc) = self.rc.as_mut() else {
            return;
        };
        let mut zero_run = 0u32;
        for step in 0..4096 {
            let y_scan = step >> 8;
            let y = if sky != 0 { 15 - y_scan } else { y_scan };
            let z = (step >> 4) & 15;
            let x = step & 15;
            let i = (y << 8) | (z << 4) | x;
            let l = if x > 0 {
                nibs[i - 1]
            } else if z > 0 {
                nibs[i - 16]
            } else if y_scan > 0 {
                nibs[if sky != 0 { i + 256 } else { i - 256 }]
            } else {
                0
            };
            let b = if z > 0 { nibs[i - 16] } else { l };
            let d = if y_scan > 0 {
                nibs[if sky != 0 { i + 256 } else { i - 256 }]
            } else {
                l
            };
            let all_eq = usize::from(l == b && l == d);
            let pred = if all_eq != 0 {
                l
            } else if sky != 0 {
                if d == l || d == b {
                    d
                } else if l == b {
                    l
                } else {
                    d
                }
            } else {
                l.max(b).max(d).saturating_sub(1)
            };
            let delta = usize::from(nibs[i].wrapping_sub(pred) & 0xF);
            let rb = match zero_run {
                0 => 0,
                1..=3 => 1,
                4..=15 => 2,
                _ => 3,
            };
            let extreme = usize::from(pred == 0 || pred == 15);
            let zctx = CTX_LIGHT_ZERO_BASE + (sky << 4) + (all_eq << 3) + (extreme << 2) + rb;
            if delta == 0 {
                rc.encode(zctx, 0);
                zero_run += 1;
            } else {
                rc.encode(zctx, 1);
                rc.encode(CTX_LIGHT_NZ_BASE + (sky << 1) + all_eq, delta - 1);
                zero_run = 0;
            }
        }
    }

    fn validate_pchk(data: &[u8]) -> bool {
        if data.len() < 33 || &data[..4] != b"PCHK" || !matches!(data[4], 1 | 2) {
            return false;
        }
        let flags = data[22];
        let hm_count = usize::from((flags & 2) != 0)
            + usize::from((flags & 4) != 0)
            + usize::from((flags & 8) != 0);
        let mut pos = 31 + hm_count * 296;
        if pos + 2 > data.len() {
            return false;
        }
        let sc = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
        pos += 2;
        if sc > 256 {
            return false;
        }
        for _ in 0..sc {
            if pos >= data.len() {
                return false;
            }
            let bmode = data[pos];
            pos += 1;
            let bw = if matches!(bmode, 3..=5) { 4 } else { 2 };
            match bmode {
                0 | 3 => pos += bw,
                1 | 4 => {
                    if pos + 2 > data.len() {
                        return false;
                    }
                    let plen = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
                    if !(1..=256).contains(&plen) {
                        return false;
                    }
                    pos += 2 + plen * (bw + 2) + 4096;
                }
                2 | 5 => pos += 4096 * bw,
                _ => return false,
            }
            if pos >= data.len() {
                return false;
            }
            let biomode = data[pos];
            pos += 1;
            match biomode {
                0 => pos += 1,
                1 => {
                    if pos >= data.len() {
                        return false;
                    }
                    pos += 1 + usize::from(data[pos]) * 3 + 64;
                }
                2 => {
                    if pos >= data.len() {
                        return false;
                    }
                    let plen = usize::from(data[pos]);
                    pos += 1;
                    for _ in 0..plen {
                        if pos + 4 > data.len() {
                            return false;
                        }
                        let slen = u32::from_be_bytes([
                            data[pos],
                            data[pos + 1],
                            data[pos + 2],
                            data[pos + 3],
                        ]) as usize;
                        pos = match pos.checked_add(4).and_then(|v| v.checked_add(slen)) {
                            Some(p) if p <= data.len() => p,
                            _ => return false,
                        };
                    }
                    if pos >= data.len() {
                        return false;
                    }
                    pos += 1 + usize::from(data[pos]) * 8;
                }
                _ => return false,
            }
            if pos >= data.len() {
                return false;
            }
            let lf = data[pos];
            pos += 1;
            if (lf & 1) != 0 {
                pos += 2048;
            }
            if (lf & 2) != 0 {
                pos += 2048;
            }
            if pos > data.len() {
                return false;
            }
        }
        true
    }

    #[expect(clippy::too_many_lines)]
    fn encode_chunk_pchk(&mut self, data: &[u8]) {
        self.fields
            .entry(b"pchk/hdr".to_vec())
            .or_default()
            .extend_from_slice(&data[4..31]);
        let flags = data[22];
        let mut pos = 31usize;
        let hm_specs: [(u8, &[u8]); 3] = [
            (2, b"WORLD_SURFACE"),
            (4, b"MOTION_BLOCKING"),
            (8, b"MOTION_BLOCKING_NO_LEAVES"),
        ];
        let mut ws_vals: Option<Vec<u16>> = None;
        for (bit, name) in hm_specs {
            if (flags & bit) == 0 {
                continue;
            }
            let vals = unpack_longs(&data[pos..pos + 296], 256, 9);
            pos += 296;
            let is_base = ws_vals.is_none();
            self.hm_meta
                .entry(name.to_vec())
                .or_default()
                .push(if is_base { 1 } else { 2 });
            let stream = self.hm_deltas.entry(name.to_vec()).or_default();
            if is_base {
                for i in 0..256 {
                    let (x, z) = (i & 15, i >> 4);
                    let pred = if x > 0 {
                        i32::from(vals[i - 1])
                    } else if z > 0 {
                        i32::from(vals[i - 16])
                    } else {
                        0
                    };
                    let mut diff = (i32::from(vals[i]) - pred) & 0x1FF;
                    if diff >= 256 {
                        diff -= 512;
                    }
                    write_varint_zigzag(diff, stream);
                }
                ws_vals = Some(vals);
            } else if let Some(base) = &ws_vals {
                let mut prev_r = 0i32;
                for i in 0..256 {
                    let r = i32::from(vals[i]) - i32::from(base[i]);
                    write_varint_zigzag(r - prev_r, stream);
                    prev_r = r;
                }
            }
        }
        let sc = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
        self.fields
            .entry(b"pchk/sc".to_vec())
            .or_default()
            .extend_from_slice(&data[pos..pos + 2]);
        pos += 2;
        let mut vals_u16 = [0u16; 4096];
        for _ in 0..sc {
            let bmode = data[pos];
            pos += 1;
            self.fields
                .entry(b"pchk/bmode".to_vec())
                .or_default()
                .push(bmode);
            let bw = if matches!(bmode, 3..=5) { 4 } else { 2 };
            match bmode {
                0 | 3 => {
                    self.fields
                        .entry(b"pchk/bhom".to_vec())
                        .or_default()
                        .extend_from_slice(&data[pos..pos + bw]);
                    pos += bw;
                }
                1 | 4 => {
                    let plen = usize::from(u16::from_be_bytes([data[pos], data[pos + 1]]));
                    self.fields
                        .entry(b"pchk/bplen".to_vec())
                        .or_default()
                        .extend_from_slice(&data[pos..pos + 2]);
                    pos += 2;
                    let pal_start = pos;
                    let pal_len_b = plen * (bw + 2);
                    pos += pal_len_b;
                    let indices = &data[pos..pos + 4096];
                    pos += 4096;
                    let mut hist = [0u16; 256];
                    let mut exact = true;
                    for (i, &idx) in indices.iter().enumerate() {
                        vals_u16[i] = u16::from(idx);
                        if usize::from(idx) < plen {
                            hist[usize::from(idx)] += 1;
                        } else {
                            exact = false;
                        }
                    }
                    if exact {
                        for (k, &expected) in hist.iter().enumerate().take(plen) {
                            let c_off = pal_start + k * (bw + 2) + bw;
                            if u16::from_be_bytes([data[c_off], data[c_off + 1]]) != expected {
                                exact = false;
                                break;
                            }
                        }
                    }
                    self.fields
                        .entry(b"pchk/bcexact".to_vec())
                        .or_default()
                        .push(u8::from(exact));
                    let ps = self.fields.entry(b"pchk/bpal".to_vec()).or_default();
                    if exact {
                        for k in 0..plen {
                            let o = pal_start + k * (bw + 2);
                            ps.extend_from_slice(&data[o..o + bw]);
                        }
                    } else {
                        ps.extend_from_slice(&data[pal_start..pal_start + pal_len_b]);
                    }
                    if plen > 1 {
                        self.block_meta.push(2);
                        self.encode_block_indices(&vals_u16, plen);
                    }
                }
                2 | 5 => {
                    self.fields
                        .entry(b"pchk/bdense".to_vec())
                        .or_default()
                        .extend_from_slice(&data[pos..pos + 4096 * bw]);
                    pos += 4096 * bw;
                }
                _ => unreachable!(),
            }
            let bio_start = pos;
            let biomode = data[pos];
            pos += 1;
            match biomode {
                0 => pos += 1,
                1 => {
                    pos += 1 + usize::from(data[pos]) * 3 + 64;
                }
                2 => {
                    let plen = usize::from(data[pos]);
                    pos += 1;
                    for _ in 0..plen {
                        let slen = u32::from_be_bytes([
                            data[pos],
                            data[pos + 1],
                            data[pos + 2],
                            data[pos + 3],
                        ]) as usize;
                        pos += 4 + slen;
                    }
                    pos += 1 + usize::from(data[pos]) * 8;
                }
                _ => unreachable!(),
            }
            self.fields
                .entry(b"pchk/bio".to_vec())
                .or_default()
                .extend_from_slice(&data[bio_start..pos]);
            let lf = data[pos];
            pos += 1;
            self.fields
                .entry(b"pchk/lflags".to_vec())
                .or_default()
                .push(lf);
            if (lf & 1) != 0 {
                self.encode_light_bytes(&data[pos..pos + 2048], b"BlockLight");
                pos += 2048;
            }
            if (lf & 2) != 0 {
                self.encode_light_bytes(&data[pos..pos + 2048], b"SkyLight");
                pos += 2048;
            }
        }
        let tail = &data[pos..];
        let ts = self.fields.entry(b"pchk/tail".to_vec()).or_default();
        write_varint_u32(tail.len() as u32, ts);
        ts.extend_from_slice(tail);
    }
}

fn ends_with_segment(path: &[u8], seg: &[u8]) -> bool {
    let suffix_len = 3 + seg.len();
    if path.len() < suffix_len {
        return false;
    }
    let start = path.len() - suffix_len;
    path[start] == 0xFF
        && path[start + 1..start + 3] == (seg.len() as u16).to_be_bytes()
        && &path[start + 3..] == seg
}

fn write_slice(out: &mut Vec<u8>, bytes: &[u8]) {
    out.put_u32(bytes.len() as u32);
    out.extend_from_slice(bytes);
}

fn read_slice<'a>(buf: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    if buf.remaining() < 4 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated slice length",
        ));
    }
    let len = buf.get_u32() as usize;
    if buf.remaining() < len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated slice body",
        ));
    }
    let slice = &buf[..len];
    buf.advance(len);
    Ok(slice)
}

/// Encode a set of chunks into a columnar bundle `(codec, body_bytes)`.
fn encode_chunk_bundle(chunks: &[V2Chunk]) -> io::Result<(u8, Vec<u8>)> {
    if chunks.len() > CHUNK_COUNT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "region exceeds 1024 chunks",
        ));
    }
    let mut enc = ColumnEncoder::new();
    let mut dir = Vec::with_capacity(chunks.len() * 11);
    let mut raw_payloads = Vec::new();

    for chunk in chunks {
        let is_nbt = validate_nbt_compound(&chunk.payload);
        let is_pchk = !is_nbt && ColumnEncoder::validate_pchk(&chunk.payload);
        dir.put_u16(chunk.index);
        dir.put_u8(if is_nbt {
            KIND_JAVA_NBT
        } else if is_pchk {
            KIND_PCHK
        } else {
            KIND_RAW
        });
        dir.put_u64(chunk.timestamp);
        if is_nbt {
            enc.encode_chunk_nbt(&chunk.payload)?;
        } else if is_pchk {
            enc.encode_chunk_pchk(&chunk.payload);
        } else {
            write_slice(&mut raw_payloads, &chunk.payload);
        }
    }

    let rc_bytes = if enc.block_meta.is_empty() && enc.light_flags.is_empty() {
        Vec::new()
    } else {
        enc.rc.take().map(RangeEncoder::finish).unwrap_or_default()
    };

    // Pack all columnar streams into one contiguous buffer for solid compression.
    let mut blob = Vec::new();
    write_slice(&mut blob, &dir);
    write_slice(&mut blob, &raw_payloads);
    write_slice(&mut blob, &enc.literals_u8);
    write_slice(&mut blob, &enc.literals_u16);
    write_slice(&mut blob, &enc.block_meta);
    write_slice(&mut blob, &enc.string_table);

    blob.put_u16(enc.hm_meta.len() as u16);
    for (name, meta) in &enc.hm_meta {
        blob.put_u16(name.len() as u16);
        blob.extend_from_slice(name);
        write_slice(&mut blob, meta);
        write_slice(
            &mut blob,
            enc.hm_deltas.get(name).map_or(&[], Vec::as_slice),
        );
    }

    blob.put_u8(enc.light_flags.len() as u8);
    for (name, flags) in &enc.light_flags {
        blob.put_u16(name.len() as u16);
        blob.extend_from_slice(name);
        write_slice(&mut blob, flags);
    }

    blob.put_u32(enc.fields.len() as u32);
    for (path, bytes) in &enc.fields {
        write_slice(&mut blob, path);
        write_slice(&mut blob, bytes);
    }

    if blob.len() > MAX_REGION_UNCOMPRESSED_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "columnar bundle uncompressed length {} exceeds {} byte limit",
                blob.len(),
                MAX_REGION_UNCOMPRESSED_BYTES
            ),
        ));
    }
    let uncompressed_len = u32::try_from(blob.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "region blob exceeds u32"))?;

    // Use fast Zstd alone on hot writes (avoiding a redundant level-9 deflate pass).
    let mut compressed_blob = Vec::new();
    crate::chunk::format::zstd::compress_append(&blob, &mut compressed_blob)
        .map_err(io::Error::other)?;

    let mut body = Vec::with_capacity(8 + rc_bytes.len() + compressed_blob.len());
    body.put_u32(rc_bytes.len() as u32);
    body.put_u32(uncompressed_len);
    body.extend_from_slice(&rc_bytes);
    body.extend_from_slice(&compressed_blob);
    Ok((CODEC_ZSTD, body))
}

/// Encode a complete set of region chunks into a legacy Pump v2 file byte buffer.
pub fn encode_region(region_x: i32, region_z: i32, chunks: &[V2Chunk]) -> io::Result<Vec<u8>> {
    let (codec, body) = encode_chunk_bundle(chunks)?;
    let checksum = xxh64(&body, 0);

    let mut out = Vec::with_capacity(28 + body.len());
    out.extend_from_slice(&SIGNATURE_V2);
    out.put_i32(region_x);
    out.put_i32(region_z);
    out.put_u16(chunks.len() as u16);
    out.put_u8(codec);
    out.put_u8(0);
    out.put_u64(checksum);
    out.extend_from_slice(&body);
    Ok(out)
}

/// Encode a single Pump v3 chunk group, returning `(codec, independent_xxh64_checksum, body_bytes)`.
pub fn encode_v3_group(chunks: &[V2Chunk]) -> io::Result<(u8, u64, Vec<u8>)> {
    let (codec, body) = encode_chunk_bundle(chunks)?;
    let checksum = xxh64(&body, 0);
    Ok((codec, checksum, body))
}

/// Serialize a Pump v3 header, presence bitmap, and group index table.
#[must_use]
pub fn encode_v3_header_and_index(index: &V3RegionIndex) -> Vec<u8> {
    let mut table =
        Vec::with_capacity(PRESENCE_BYTES_V3 + index.groups.len() * GROUP_ENTRY_BYTES_V3);
    table.extend_from_slice(&index.presence);
    for entry in &index.groups {
        table.put_u64(entry.offset);
        table.put_u32(entry.compressed_len);
        table.put_u16(entry.chunk_count);
        table.put_u8(entry.codec);
        table.put_u8(0);
        table.put_u64(entry.checksum);
    }
    let index_checksum = xxh64(&table, 0);

    let mut out = Vec::with_capacity(HEADER_BYTES_V3 + table.len());
    out.extend_from_slice(&SIGNATURE_V3);
    out.put_i32(index.region_x);
    out.put_i32(index.region_z);
    out.put_u8(index.group_shift);
    out.put_u8(0);
    out.put_u16(index.groups.len() as u16);
    out.put_u32(0);
    out.put_u64(index_checksum);
    out.extend_from_slice(&table);
    out
}

/// Parse and validate a Pump v3 header, presence bitmap, and group index table.
pub fn parse_v3_header_and_index(
    raw_header: &[u8; HEADER_BYTES_V3],
    raw_table: &[u8],
    file_len: u64,
) -> Result<V3RegionIndex, ChunkReadingError> {
    if raw_header[..8] != SIGNATURE_V3 {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let mut h = &raw_header[8..];
    let region_x = h.get_i32();
    let region_z = h.get_i32();
    let group_shift = h.get_u8();
    let _flags = h.get_u8();
    let group_count = usize::from(h.get_u16());
    let _reserved = h.get_u32();
    let expected_checksum = h.get_u64();

    if !(2..=5).contains(&group_shift) || group_count != v3_group_count(group_shift) {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let expected_table_len = PRESENCE_BYTES_V3 + group_count * GROUP_ENTRY_BYTES_V3;
    if raw_table.len() != expected_table_len {
        return Err(ChunkReadingError::InvalidHeader);
    }
    if xxh64(raw_table, 0) != expected_checksum {
        return Err(ChunkReadingError::IoError(io::Error::new(
            io::ErrorKind::InvalidData,
            "pump v3 index checksum mismatch",
        )));
    }
    let data_start = (HEADER_BYTES_V3 + expected_table_len) as u64;
    let mut presence = [0u8; PRESENCE_BYTES_V3];
    presence.copy_from_slice(&raw_table[..PRESENCE_BYTES_V3]);

    let mut cur = &raw_table[PRESENCE_BYTES_V3..];
    let mut groups = Vec::with_capacity(group_count);
    for _ in 0..group_count {
        let offset = cur.get_u64();
        let compressed_len = cur.get_u32();
        let chunk_count = cur.get_u16();
        let codec = cur.get_u8();
        let _pad = cur.get_u8();
        let checksum = cur.get_u64();
        if chunk_count == 0 {
            if offset != 0 || compressed_len != 0 {
                return Err(ChunkReadingError::InvalidHeader);
            }
        } else {
            let end = offset
                .checked_add(u64::from(compressed_len))
                .ok_or(ChunkReadingError::InvalidHeader)?;
            if offset < data_start
                || compressed_len < 8
                || end > file_len
                || usize::from(chunk_count) > CHUNK_COUNT
            {
                return Err(ChunkReadingError::InvalidHeader);
            }
        }
        groups.push(V3GroupEntry {
            offset,
            compressed_len,
            chunk_count,
            codec,
            checksum,
        });
    }

    Ok(V3RegionIndex {
        region_x,
        region_z,
        group_shift,
        presence,
        groups,
    })
}

struct StreamCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> StreamCursor<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "cursor overflow"))?;
        let slice = self.data.get(self.pos..end).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "truncated column stream")
        })?;
        self.pos = end;
        Ok(slice)
    }

    fn take_u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
}

struct ColumnDecoder<'a> {
    fields: BTreeMap<&'a [u8], StreamCursor<'a>>,
    strings: Vec<&'a [u8]>,
    rc: RangeDecoder<'a>,
    literals_u8: StreamCursor<'a>,
    literals_u16: StreamCursor<'a>,
    block_meta: StreamCursor<'a>,
    hm_meta: BTreeMap<&'a [u8], StreamCursor<'a>>,
    hm_deltas: BTreeMap<&'a [u8], StreamCursor<'a>>,
    light_flags: BTreeMap<&'a [u8], StreamCursor<'a>>,
}

impl<'a> ColumnDecoder<'a> {
    fn take_field(&mut self, key: &[u8], n: usize) -> io::Result<&'a [u8]> {
        self.fields
            .get_mut(key)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing NBT column"))?
            .take(n)
    }

    fn take_field_u8(&mut self, key: &[u8]) -> io::Result<u8> {
        Ok(self.take_field(key, 1)?[0])
    }

    fn decode_chunk_nbt(&mut self) -> io::Result<Bytes> {
        let mut out = Vec::with_capacity(4096);
        let root_head = self.take_field(b"<root>", 3)?;
        let name_len = usize::from(u16::from_be_bytes([root_head[1], root_head[2]]));
        out.extend_from_slice(root_head);
        let root_name = self.take_field(b"<root>", name_len)?;
        out.extend_from_slice(root_name);
        let mut path = Vec::new();
        self.decode_tag(10, &mut path, &mut out, None, 0)?;
        Ok(Bytes::from(out))
    }

    #[expect(clippy::too_many_lines)]
    fn decode_tag(
        &mut self,
        kind: u8,
        path: &mut Vec<u8>,
        out: &mut Vec<u8>,
        palette_len_out: Option<&mut usize>,
        depth: usize,
    ) -> io::Result<()> {
        if depth > MAX_NBT_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "NBT nesting depth exceeded",
            ));
        }
        match kind {
            0..=6 => {
                let bytes = self.take_field(path, SCALAR_SIZES[usize::from(kind)])?;
                out.extend_from_slice(bytes);
                Ok(())
            }
            7 => {
                let len_bytes = self.take_field(path, 4)?;
                let count = usize::try_from(i32::from_be_bytes([
                    len_bytes[0],
                    len_bytes[1],
                    len_bytes[2],
                    len_bytes[3],
                ]))
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative byte array"))?;
                out.extend_from_slice(len_bytes);
                out.extend_from_slice(self.take_field(path, count)?);
                Ok(())
            }
            8 => {
                let cursor = self.fields.get_mut(path.as_slice()).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "missing string column")
                })?;
                let id = read_varint_u32(cursor.data, &mut cursor.pos)? as usize;
                let s = self.strings.get(id).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "string id out of range")
                })?;
                out.extend_from_slice(s);
                Ok(())
            }
            11 => {
                let len_bytes = self.take_field(path, 4)?;
                let count = usize::try_from(i32::from_be_bytes([
                    len_bytes[0],
                    len_bytes[1],
                    len_bytes[2],
                    len_bytes[3],
                ]))
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative int array"))?;
                let byte_len = count.checked_mul(4).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "int array overflow")
                })?;
                out.extend_from_slice(len_bytes);
                out.extend_from_slice(self.take_field(path, byte_len)?);
                Ok(())
            }
            12 => {
                let len_bytes = self.take_field(path, 4)?;
                let count = usize::try_from(i32::from_be_bytes([
                    len_bytes[0],
                    len_bytes[1],
                    len_bytes[2],
                    len_bytes[3],
                ]))
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative long array"))?;
                let byte_len = count.checked_mul(8).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "long array overflow")
                })?;
                out.extend_from_slice(len_bytes);
                out.extend_from_slice(self.take_field(path, byte_len)?);
                Ok(())
            }
            9 => {
                let header = self.take_field(path, 5)?;
                let child_kind = header[0];
                let count = usize::try_from(i32::from_be_bytes([
                    header[1], header[2], header[3], header[4],
                ]))
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative list length"))?;
                out.extend_from_slice(header);
                if let Some(slot) = palette_len_out {
                    *slot = count;
                }
                let saved = path.len();
                push_path_segment(path, b"[]");
                if child_kind == 2 {
                    let mut prev_short: u16 = 0;
                    for _ in 0..count {
                        let cursor = self.fields.get_mut(path.as_slice()).ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidData, "missing short list column")
                        })?;
                        let diff = read_varint_zigzag(cursor.data, &mut cursor.pos)? as i16;
                        prev_short = prev_short.wrapping_add(diff as u16);
                        out.put_u16(prev_short);
                    }
                } else {
                    for _ in 0..count {
                        self.decode_tag(child_kind, path, out, None, depth + 1)?;
                    }
                }
                path.truncate(saved);
                Ok(())
            }
            10 => {
                let is_block_states = ends_with_segment(path, b"block_states");
                let is_heightmaps = ends_with_segment(path, b"Heightmaps");
                let mut layout_key = path.clone();
                push_path_segment(&mut layout_key, b"<layout>");

                // First read all layout headers for this compound so we know child order,
                // then reconstruct composite children in stream order and leaf children
                // (preserving exact original order in `out`).
                #[expect(clippy::type_complexity)]
                let mut entries: Vec<(u8, Vec<u8>, Vec<u8>, Option<Vec<u8>>)> = Vec::new();
                let mut palette_len: usize = 0;

                loop {
                    let ck = self.take_field_u8(&layout_key)?;
                    if ck == 0 {
                        break;
                    }
                    let nl_bytes = self.take_field(&layout_key, 2)?;
                    let nl = usize::from(u16::from_be_bytes([nl_bytes[0], nl_bytes[1]]));
                    let cn = self.take_field(&layout_key, nl)?.to_vec();
                    let saved = path.len();
                    push_path_segment(path, &cn);
                    let cp = path.clone();
                    let composite_bytes = if matches!(ck, 9 | 10) {
                        let mut sub = Vec::new();
                        let plen_slot =
                            (is_block_states && cn == b"palette").then_some(&mut palette_len);
                        self.decode_tag(ck, path, &mut sub, plen_slot, depth + 1)?;
                        Some(sub)
                    } else {
                        None
                    };
                    path.truncate(saved);
                    entries.push((ck, cn, cp, composite_bytes));
                }

                if is_heightmaps {
                    self.decode_heightmaps(&entries, out)?;
                    out.push(0);
                    return Ok(());
                }

                // Decode leaf payloads in the exact same order the encoder wrote them
                // (which is identical to `entries` order for non-composite children).
                let mut leaf_payloads: Vec<Vec<u8>> = Vec::with_capacity(entries.len());
                for (ck, cn, cp, composite) in &entries {
                    if composite.is_some() {
                        leaf_payloads.push(Vec::new());
                        continue;
                    }
                    let mut buf = Vec::new();
                    if is_block_states && cn == b"data" && *ck == 12 {
                        self.decode_block_states(cp, &mut buf)?;
                    } else if (cn == b"BlockLight" || cn == b"SkyLight") && *ck == 7 {
                        self.decode_light(cn, cp, &mut buf)?;
                    } else {
                        let mut child_path = cp.clone();
                        self.decode_tag(*ck, &mut child_path, &mut buf, None, depth + 1)?;
                    }
                    leaf_payloads.push(buf);
                }

                // Reassemble compound in exact original child order.
                for ((ck, cn, _, composite), leaf) in entries.into_iter().zip(leaf_payloads) {
                    out.push(ck);
                    out.put_u16(cn.len() as u16);
                    out.extend_from_slice(&cn);
                    if let Some(sub) = composite {
                        out.extend_from_slice(&sub);
                    } else {
                        out.extend_from_slice(&leaf);
                    }
                }
                out.push(0);
                let _ = palette_len;
                Ok(())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown NBT tag",
            )),
        }
    }

    #[expect(clippy::type_complexity)]
    fn decode_heightmaps(
        &mut self,
        entries: &[(u8, Vec<u8>, Vec<u8>, Option<Vec<u8>>)],
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        // Pass 1: read metadata and decode base heightmap (kind == 1) and raw fallbacks (kind == 0)
        // in encoder order! Note the encoder iterates `children` in order, writing meta & delta
        // for every non-composite child. For kind == 2, we decode the residuals now and add `base`
        // once `base` is known (since `WORLD_SURFACE` might appear after another heightmap in compound order).
        enum HmDecoded {
            Raw(Vec<u8>),
            Base(Vec<u16>),
            Delta(Vec<i32>),
        }
        let mut decoded = Vec::with_capacity(entries.len());
        let mut base_vals: Option<Vec<u16>> = None;

        for (ck, cn, cp, composite) in entries {
            if composite.is_some() {
                decoded.push(HmDecoded::Raw(Vec::new()));
                continue;
            }
            let mode = self
                .hm_meta
                .get_mut(cn.as_slice())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing hm meta"))?
                .take_u8()?;
            match mode {
                0 => {
                    let mut buf = Vec::new();
                    let mut p = cp.clone();
                    self.decode_tag(*ck, &mut p, &mut buf, None, 1)?;
                    decoded.push(HmDecoded::Raw(buf));
                }
                1 => {
                    let cursor = self.hm_deltas.get_mut(cn.as_slice()).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "missing hm deltas")
                    })?;
                    let mut vals = vec![0u16; 256];
                    for i in 0..256 {
                        let x = i & 15;
                        let z = i >> 4;
                        let pred = if x > 0 {
                            i32::from(vals[i - 1])
                        } else if z > 0 {
                            i32::from(vals[i - 16])
                        } else {
                            0
                        };
                        let diff = read_varint_zigzag(cursor.data, &mut cursor.pos)?;
                        vals[i] = ((pred + diff) & 0x1FF) as u16;
                    }
                    base_vals = Some(vals.clone());
                    decoded.push(HmDecoded::Base(vals));
                }
                2 => {
                    let cursor = self.hm_deltas.get_mut(cn.as_slice()).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "missing hm deltas")
                    })?;
                    let mut residuals = vec![0i32; 256];
                    let mut prev_r = 0i32;
                    for slot in &mut residuals {
                        let diff = read_varint_zigzag(cursor.data, &mut cursor.pos)?;
                        prev_r += diff;
                        *slot = prev_r;
                    }
                    decoded.push(HmDecoded::Delta(residuals));
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid heightmap mode",
                    ));
                }
            }
        }

        for ((ck, cn, _, composite), item) in entries.iter().zip(decoded) {
            out.push(*ck);
            out.put_u16(cn.len() as u16);
            out.extend_from_slice(cn);
            if let Some(sub) = composite {
                out.extend_from_slice(sub);
                continue;
            }
            match item {
                HmDecoded::Raw(buf) => out.extend_from_slice(&buf),
                HmDecoded::Base(vals) => pack_longs(&vals, 9, out),
                HmDecoded::Delta(residuals) => {
                    let base = base_vals.as_ref().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "missing base heightmap")
                    })?;
                    let mut vals = vec![0u16; 256];
                    for i in 0..256 {
                        vals[i] = ((i32::from(base[i]) + residuals[i]) & 0x1FF) as u16;
                    }
                    pack_longs(&vals, 9, out);
                }
            }
        }
        Ok(())
    }

    fn decode_block_states(&mut self, cp: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        let encoded = self.block_meta.take_u8()?;
        if encoded == 0 {
            let mut p = cp.to_vec();
            return self.decode_tag(12, &mut p, out, None, 1);
        }
        if encoded != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid block_meta mode",
            ));
        }
        let bits = self.block_meta.take_u8()?;
        let plen_bytes = self.block_meta.take(2)?;
        let palette_len = usize::from(u16::from_le_bytes([plen_bytes[0], plen_bytes[1]]));
        if palette_len <= 1 || palette_len > 4096 || !(4..=16).contains(&bits) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid block_states metadata",
            ));
        }

        let vals = self.decode_block_indices(palette_len)?;
        pack_longs(&vals, bits, out);
        Ok(())
    }

    #[expect(clippy::too_many_lines)]
    fn decode_block_indices(&mut self, palette_len: usize) -> io::Result<[u16; 4096]> {
        let mut mtf: Vec<u16> = (0..palette_len as u16).collect();
        let mut vals = [0u16; 4096];
        let mut is_lit = [0u8; 4096];
        let mut run = 0u32;
        let mut prev_rank_nz = 0usize;

        for i in 0..4096 {
            let x = i & 15;
            let z = (i >> 4) & 15;
            let y = i >> 8;
            let l = if x > 0 { i32::from(vals[i - 1]) } else { -1 };
            let b = if z > 0 { i32::from(vals[i - 16]) } else { -1 };
            let d = if y > 0 { i32::from(vals[i - 256]) } else { -1 };
            let pl = if x > 0 { usize::from(is_lit[i - 1]) } else { 0 };
            let pz = if z > 0 {
                usize::from(is_lit[i - 16])
            } else {
                0
            };
            let py = if y > 0 {
                usize::from(is_lit[i - 256])
            } else {
                0
            };
            let sub = pl | (pz << 1) | (py << 2);

            let v_opt: Option<i32> = if l == b && l == d {
                let rb = match run {
                    0 => 0,
                    1 => 1,
                    2..=7 => 2,
                    _ => 3,
                };
                let sym = self.rc.decode(sub | (rb << 3));
                if sym == 0 {
                    run += 1;
                    Some(l)
                } else {
                    is_lit[i] = 1;
                    run = 0;
                    None
                }
            } else if l == b {
                run = 0;
                match self.rc.decode(32 + sub) {
                    0 => Some(l),
                    1 => Some(d),
                    _ => {
                        is_lit[i] = 1;
                        None
                    }
                }
            } else if l == d {
                run = 0;
                match self.rc.decode(40 + sub) {
                    0 => Some(l),
                    1 => Some(b),
                    _ => {
                        is_lit[i] = 1;
                        None
                    }
                }
            } else if b == d {
                run = 0;
                match self.rc.decode(48 + sub) {
                    0 => Some(l),
                    1 => Some(b),
                    _ => {
                        is_lit[i] = 1;
                        None
                    }
                }
            } else {
                run = 0;
                match self.rc.decode(56 + sub) {
                    0 => Some(l),
                    1 => Some(b),
                    2 => Some(d),
                    _ => {
                        is_lit[i] = 1;
                        None
                    }
                }
            };

            vals[i] = if let Some(v) = v_opt {
                if v < 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "predicted missing boundary voxel",
                    ));
                }
                v as u16
            } else {
                let mut avail = 0usize;
                for &item in &mtf {
                    let it = i32::from(item);
                    if it != l && it != b && it != d {
                        avail += 1;
                    }
                }
                if avail == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "no available MTF literal symbol",
                    ));
                }
                let adj_rank = if avail == 1 {
                    0
                } else if palette_len <= 256 {
                    let r = if avail == 2 {
                        self.rc.decode(CTX_LIT2_BASE + prev_rank_nz)
                    } else if avail == 3 {
                        self.rc.decode(CTX_LIT3_BASE + prev_rank_nz)
                    } else {
                        let sym = self.rc.decode(CTX_LIT_BASE + prev_rank_nz);
                        if sym < 15 {
                            sym
                        } else {
                            usize::from(self.literals_u8.take_u8()?)
                        }
                    };
                    prev_rank_nz = usize::from(r != 0);
                    r
                } else {
                    let b_bytes = self.literals_u16.take(2)?;
                    usize::from(u16::from_le_bytes([b_bytes[0], b_bytes[1]]))
                };
                if adj_rank >= avail {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "MTF literal rank out of range",
                    ));
                }
                let mut rank = 0usize;
                let mut seen = 0usize;
                for (pos, &item) in mtf.iter().enumerate() {
                    let it = i32::from(item);
                    if it == l || it == b || it == d {
                        continue;
                    }
                    if seen == adj_rank {
                        rank = pos;
                        break;
                    }
                    seen += 1;
                }
                let val = mtf[rank];
                if rank > 0 {
                    mtf.copy_within(0..rank, 1);
                    mtf[0] = val;
                }
                val
            };
        }

        Ok(vals)
    }

    fn decode_light(&mut self, cn: &[u8], cp: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        let mode = self
            .light_flags
            .get_mut(cn)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing light flags"))?
            .take_u8()?;
        if mode == 2 {
            let mut p = cp.to_vec();
            return self.decode_tag(7, &mut p, out, None, 1);
        }
        out.put_i32(2048);
        self.decode_light_body(mode, cn, out)
    }

    fn decode_light_bytes(&mut self, cn: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        let mode = self
            .light_flags
            .get_mut(cn)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing light flags"))?
            .take_u8()?;
        self.decode_light_body(mode, cn, out)
    }

    fn decode_light_body(&mut self, mode: u8, cn: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        match mode {
            1 => {
                let val = self
                    .light_flags
                    .get_mut(cn)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing light val"))?
                    .take_u8()?;
                out.resize(out.len() + 2048, val);
                Ok(())
            }
            0 => {
                let mut nibs = [0u8; 4096];
                let sky = usize::from(cn == b"SkyLight");
                let mut zero_run = 0u32;
                for step in 0..4096 {
                    let y_scan = step >> 8;
                    let y = if sky != 0 { 15 - y_scan } else { y_scan };
                    let z = (step >> 4) & 15;
                    let x = step & 15;
                    let i = (y << 8) | (z << 4) | x;
                    let l = if x > 0 {
                        nibs[i - 1]
                    } else if z > 0 {
                        nibs[i - 16]
                    } else if y_scan > 0 {
                        nibs[if sky != 0 { i + 256 } else { i - 256 }]
                    } else {
                        0
                    };
                    let b = if z > 0 { nibs[i - 16] } else { l };
                    let d = if y_scan > 0 {
                        nibs[if sky != 0 { i + 256 } else { i - 256 }]
                    } else {
                        l
                    };
                    let all_eq = usize::from(l == b && l == d);
                    let pred = if all_eq != 0 {
                        l
                    } else if sky != 0 {
                        if d == l || d == b {
                            d
                        } else if l == b {
                            l
                        } else {
                            d
                        }
                    } else {
                        l.max(b).max(d).saturating_sub(1)
                    };
                    let rb = match zero_run {
                        0 => 0,
                        1..=3 => 1,
                        4..=15 => 2,
                        _ => 3,
                    };
                    let extreme = usize::from(pred == 0 || pred == 15);
                    let zctx =
                        CTX_LIGHT_ZERO_BASE + (sky << 4) + (all_eq << 3) + (extreme << 2) + rb;
                    let delta = if self.rc.decode(zctx) == 0 {
                        zero_run += 1;
                        0u8
                    } else {
                        zero_run = 0;
                        (self.rc.decode(CTX_LIGHT_NZ_BASE + (sky << 1) + all_eq) + 1) as u8
                    };
                    nibs[i] = pred.wrapping_add(delta) & 0xF;
                }
                out.reserve(2048);
                for bi in 0..2048 {
                    out.push(nibs[bi * 2] | (nibs[bi * 2 + 1] << 4));
                }
                Ok(())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid light mode",
            )),
        }
    }

    #[expect(clippy::too_many_lines)]
    fn decode_chunk_pchk(&mut self) -> io::Result<Bytes> {
        let mut out = Vec::with_capacity(16 * 1024);
        out.extend_from_slice(b"PCHK");
        let hdr = self.take_field(b"pchk/hdr", 27)?;
        let flags = hdr[18];
        out.extend_from_slice(hdr);
        let hm_specs: [(u8, &[u8]); 3] = [
            (2, b"WORLD_SURFACE"),
            (4, b"MOTION_BLOCKING"),
            (8, b"MOTION_BLOCKING_NO_LEAVES"),
        ];
        let mut base_vals: Option<[u16; 256]> = None;
        for (bit, name) in hm_specs {
            if (flags & bit) == 0 {
                continue;
            }
            let mode = self
                .hm_meta
                .get_mut(name)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing hm_meta"))?
                .take_u8()?;
            let dc = self
                .hm_deltas
                .get_mut(name)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing hm_deltas"))?;
            let mut vals = [0u16; 256];
            if mode == 1 {
                for i in 0..256 {
                    let diff = read_varint_zigzag(dc.data, &mut dc.pos)?;
                    let (x, z) = (i & 15, i >> 4);
                    let pred = if x > 0 {
                        i32::from(vals[i - 1])
                    } else if z > 0 {
                        i32::from(vals[i - 16])
                    } else {
                        0
                    };
                    vals[i] = ((pred + diff) & 0x1FF) as u16;
                }
                base_vals = Some(vals);
            } else if mode == 2 {
                let base = base_vals
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing base hm"))?;
                let mut prev_r = 0i32;
                for i in 0..256 {
                    prev_r += read_varint_zigzag(dc.data, &mut dc.pos)?;
                    vals[i] = ((i32::from(base[i]) + prev_r) & 0x1FF) as u16;
                }
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid pchk hm mode",
                ));
            }
            pack_longs_raw(&vals, 9, &mut out);
        }
        let sc_b = self.take_field(b"pchk/sc", 2)?;
        let sc = usize::from(u16::from_be_bytes([sc_b[0], sc_b[1]]));
        out.extend_from_slice(sc_b);
        for _ in 0..sc {
            let bmode = self.take_field_u8(b"pchk/bmode")?;
            out.push(bmode);
            let bw = if matches!(bmode, 3..=5) { 4 } else { 2 };
            match bmode {
                0 | 3 => out.extend_from_slice(self.take_field(b"pchk/bhom", bw)?),
                1 | 4 => {
                    let plen_b = self.take_field(b"pchk/bplen", 2)?;
                    let plen = usize::from(u16::from_be_bytes([plen_b[0], plen_b[1]]));
                    out.extend_from_slice(plen_b);
                    let exact = self.take_field_u8(b"pchk/bcexact")? != 0;
                    let pal_b = self.take_field(
                        b"pchk/bpal",
                        if exact { plen * bw } else { plen * (bw + 2) },
                    )?;
                    let mut indices = [0u8; 4096];
                    if plen > 1 {
                        if self.block_meta.take_u8()? != 2 {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid pchk block_meta",
                            ));
                        }
                        let vals = self.decode_block_indices(plen)?;
                        for (d, &v) in indices.iter_mut().zip(vals.iter()) {
                            *d = v as u8;
                        }
                    }
                    if exact {
                        let mut hist = [0u16; 256];
                        for &idx in &indices {
                            hist[usize::from(idx)] += 1;
                        }
                        for (k, c) in hist.iter().take(plen).enumerate() {
                            out.extend_from_slice(&pal_b[k * bw..(k + 1) * bw]);
                            out.put_u16(*c);
                        }
                    } else {
                        out.extend_from_slice(pal_b);
                    }
                    out.extend_from_slice(&indices);
                }
                2 | 5 => out.extend_from_slice(self.take_field(b"pchk/bdense", 4096 * bw)?),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid pchk bmode",
                    ));
                }
            }
            let biomode = self.take_field_u8(b"pchk/bio")?;
            out.push(biomode);
            match biomode {
                0 => out.push(self.take_field_u8(b"pchk/bio")?),
                1 => {
                    let plen = self.take_field_u8(b"pchk/bio")?;
                    out.push(plen);
                    out.extend_from_slice(
                        self.take_field(b"pchk/bio", usize::from(plen) * 3 + 64)?,
                    );
                }
                2 => {
                    let plen = self.take_field_u8(b"pchk/bio")?;
                    out.push(plen);
                    for _ in 0..usize::from(plen) {
                        let sb = self.take_field(b"pchk/bio", 4)?;
                        let slen = u32::from_be_bytes([sb[0], sb[1], sb[2], sb[3]]) as usize;
                        out.extend_from_slice(sb);
                        out.extend_from_slice(self.take_field(b"pchk/bio", slen)?);
                    }
                    let dlen = self.take_field_u8(b"pchk/bio")?;
                    out.push(dlen);
                    out.extend_from_slice(self.take_field(b"pchk/bio", usize::from(dlen) * 8)?);
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid pchk biomode",
                    ));
                }
            }
            let lf = self.take_field_u8(b"pchk/lflags")?;
            out.push(lf);
            if (lf & 1) != 0 {
                self.decode_light_bytes(b"BlockLight", &mut out)?;
            }
            if (lf & 2) != 0 {
                self.decode_light_bytes(b"SkyLight", &mut out)?;
            }
        }
        let tc = self
            .fields
            .get_mut(b"pchk/tail".as_slice())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing pchk/tail"))?;
        let tlen = read_varint_u32(tc.data, &mut tc.pos)? as usize;
        out.extend_from_slice(tc.take(tlen)?);
        Ok(out.into())
    }
}

/// Decode an entire Pump v2 region file into its individual chunks.
/// Decode a complete legacy Pump v2 region file.
pub fn decode_region(raw: &[u8]) -> Result<V2Region, ChunkReadingError> {
    if raw.len() < HEADER_BYTES_V2 || raw[..8] != SIGNATURE_V2 {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let mut header = &raw[8..28];
    let region_x = header.get_i32();
    let region_z = header.get_i32();
    let chunk_count = usize::from(header.get_u16());
    let codec = header.get_u8();
    let _flags = header.get_u8();
    let expected_checksum = header.get_u64();

    let body = &raw[28..];
    if xxh64(body, 0) != expected_checksum {
        return Err(ChunkReadingError::IoError(io::Error::new(
            io::ErrorKind::InvalidData,
            "pump v2 region checksum mismatch",
        )));
    }
    let chunks = decode_chunk_bundle(chunk_count, codec, body)?;
    Ok(V2Region {
        region_x,
        region_z,
        chunks,
    })
}

/// Verify and decode a single Pump v3 chunk group body.
pub fn decode_v3_group(
    entry: &V3GroupEntry,
    raw_body: &[u8],
) -> Result<Vec<V2Chunk>, ChunkReadingError> {
    if entry.chunk_count == 0 {
        return Ok(Vec::new());
    }
    if raw_body.len() != entry.compressed_len as usize {
        return Err(ChunkReadingError::IoError(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "pump v3 group length mismatch",
        )));
    }
    if xxh64(raw_body, 0) != entry.checksum {
        return Err(ChunkReadingError::IoError(io::Error::new(
            io::ErrorKind::InvalidData,
            "pump v3 group checksum mismatch",
        )));
    }
    decode_chunk_bundle(usize::from(entry.chunk_count), entry.codec, raw_body)
}

#[expect(clippy::too_many_lines)]
fn decode_chunk_bundle(
    chunk_count: usize,
    codec: u8,
    body: &[u8],
) -> Result<Vec<V2Chunk>, ChunkReadingError> {
    if body.len() < 8 || chunk_count > CHUNK_COUNT {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let mut hdr = &body[..8];
    let rc_len = hdr.get_u32() as usize;
    let uncompressed_len = hdr.get_u32() as usize;
    if uncompressed_len > MAX_REGION_UNCOMPRESSED_BYTES {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let rc_end = 8usize
        .checked_add(rc_len)
        .filter(|&end| end <= body.len())
        .ok_or(ChunkReadingError::InvalidHeader)?;
    let rc_bytes = &body[8..rc_end];
    let compressed_blob = &body[rc_end..];

    let blob = match codec {
        CODEC_ZSTD => zrip::decompress_with_limit(compressed_blob, uncompressed_len)
            .map_err(|e| ChunkReadingError::IoError(io::Error::other(e)))?,
        CODEC_DEFLATE => {
            let decoder = DeflateDecoder::new(compressed_blob);
            let mut buf = Vec::with_capacity(uncompressed_len.min(1024 * 1024));
            decoder
                .take(uncompressed_len as u64 + 1)
                .read_to_end(&mut buf)
                .map_err(ChunkReadingError::IoError)?;
            buf
        }
        _ => return Err(ChunkReadingError::InvalidHeader),
    };
    if blob.len() != uncompressed_len {
        return Err(ChunkReadingError::IoError(io::Error::new(
            io::ErrorKind::InvalidData,
            "pump v2 uncompressed length mismatch",
        )));
    }

    let mut cur: &[u8] = &blob;
    let dir_bytes = read_slice(&mut cur).map_err(ChunkReadingError::IoError)?;
    let raw_payloads_bytes = read_slice(&mut cur).map_err(ChunkReadingError::IoError)?;
    let literals_u8 = read_slice(&mut cur).map_err(ChunkReadingError::IoError)?;
    let literals_u16 = read_slice(&mut cur).map_err(ChunkReadingError::IoError)?;
    let block_meta = read_slice(&mut cur).map_err(ChunkReadingError::IoError)?;
    let string_table_bytes = read_slice(&mut cur).map_err(ChunkReadingError::IoError)?;
    let mut strings = Vec::new();
    let mut sp = 0usize;
    while sp < string_table_bytes.len() {
        let slen = usize::from(
            read_u16_be(string_table_bytes, sp).ok_or(ChunkReadingError::InvalidHeader)?,
        );
        let send = sp
            .checked_add(2)
            .and_then(|v| v.checked_add(slen))
            .filter(|&end| end <= string_table_bytes.len())
            .ok_or(ChunkReadingError::InvalidHeader)?;
        strings.push(&string_table_bytes[sp..send]);
        sp = send;
    }

    if cur.remaining() < 2 {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let hm_count = usize::from(cur.get_u16());
    let mut hm_meta = BTreeMap::new();
    let mut hm_deltas = BTreeMap::new();
    for _ in 0..hm_count {
        if cur.remaining() < 2 {
            return Err(ChunkReadingError::InvalidHeader);
        }
        let nlen = usize::from(cur.get_u16());
        if cur.remaining() < nlen {
            return Err(ChunkReadingError::InvalidHeader);
        }
        let name = &cur[..nlen];
        cur.advance(nlen);
        let meta = read_slice(&mut cur).map_err(ChunkReadingError::IoError)?;
        let deltas = read_slice(&mut cur).map_err(ChunkReadingError::IoError)?;
        hm_meta.insert(name, StreamCursor::new(meta));
        hm_deltas.insert(name, StreamCursor::new(deltas));
    }

    if cur.remaining() < 1 {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let light_count = usize::from(cur.get_u8());
    let mut light_flags = BTreeMap::new();
    for _ in 0..light_count {
        if cur.remaining() < 2 {
            return Err(ChunkReadingError::InvalidHeader);
        }
        let nlen = usize::from(cur.get_u16());
        if cur.remaining() < nlen {
            return Err(ChunkReadingError::InvalidHeader);
        }
        let name = &cur[..nlen];
        cur.advance(nlen);
        let flags = read_slice(&mut cur).map_err(ChunkReadingError::IoError)?;
        light_flags.insert(name, StreamCursor::new(flags));
    }

    if cur.remaining() < 4 {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let field_count = cur.get_u32() as usize;
    let mut fields = BTreeMap::new();
    for _ in 0..field_count {
        let key = read_slice(&mut cur).map_err(ChunkReadingError::IoError)?;
        let val = read_slice(&mut cur).map_err(ChunkReadingError::IoError)?;
        fields.insert(key, StreamCursor::new(val));
    }

    let mut decoder = ColumnDecoder {
        fields,
        strings,
        rc: RangeDecoder::new(rc_bytes),
        literals_u8: StreamCursor::new(literals_u8),
        literals_u16: StreamCursor::new(literals_u16),
        block_meta: StreamCursor::new(block_meta),
        hm_meta,
        hm_deltas,
        light_flags,
    };

    if dir_bytes.len() != chunk_count * 11 {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let mut dir_cur = dir_bytes;
    let mut raw_cur = raw_payloads_bytes;
    let mut chunks = Vec::with_capacity(chunk_count);
    for _ in 0..chunk_count {
        let index = dir_cur.get_u16();
        let kind = dir_cur.get_u8();
        let timestamp = dir_cur.get_u64();
        if usize::from(index) >= CHUNK_COUNT {
            return Err(ChunkReadingError::InvalidHeader);
        }
        let payload = match kind {
            KIND_JAVA_NBT => decoder
                .decode_chunk_nbt()
                .map_err(ChunkReadingError::IoError)?,
            KIND_PCHK => decoder
                .decode_chunk_pchk()
                .map_err(ChunkReadingError::IoError)?,
            KIND_RAW => {
                let slice = read_slice(&mut raw_cur).map_err(ChunkReadingError::IoError)?;
                Bytes::copy_from_slice(slice)
            }
            _ => return Err(ChunkReadingError::InvalidHeader),
        };
        chunks.push(V2Chunk {
            index,
            timestamp,
            payload,
        });
    }

    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn div_by_total_is_exact_for_all_model_totals() {
        let test_ranges = [
            0x0100_0000u32,
            0x0100_0001,
            0x7FFF_FFFF,
            0x8000_0000,
            0xFFFF_FFFE,
            u32::MAX,
            0x1234_5678,
            0xABCD_EF01,
        ];
        for tot in 2u32..=16_016 {
            for &r in &test_ranges {
                assert_eq!(div_by_total(r, tot), r / tot, "r={r:#x} tot={tot}");
            }
        }
    }

    #[test]
    fn range_coder_round_trips_all_contexts() {
        let mut enc = RangeEncoder::new();
        let mut seq = Vec::new();
        let mut state = 0x1234_5678u32;
        for step in 0..4000usize {
            let ctx = step % NUM_CTX;
            let arity = ctx_arity(ctx);
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let sym = (state as usize) % arity;
            enc.encode(ctx, sym);
            seq.push((ctx, sym));
        }
        let bytes = enc.finish();
        let mut dec = RangeDecoder::new(&bytes);
        for (ctx, expected) in seq {
            assert_eq!(dec.decode(ctx), expected);
        }
    }
}
