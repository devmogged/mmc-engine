use std::{io, sync::LazyLock};

use bytes::{BufMut, Bytes};
use pumpkin_data::{Block, BlockStateId};
use rustc_hash::{FxBuildHasher, FxHashMap};

use super::{anvil::CHUNK_COUNT, pump_v2::V2Chunk, zstd as chunk_zstd};
use crate::chunk::{ChunkHeightmapType, ChunkReadingError};

pub const CODEC_ZSTD_V3: u8 = 4;

const MAX_UNCOMPRESSED_META: usize = 64 * 1024 * 1024;
const PROB_BITS: u32 = 15;
const PROB_MAX: u32 = 1 << PROB_BITS;
const PROB_HALF: u16 = 16_384;
const Y_STRIDE: usize = 18 * 18;
const Z_STRIDE: usize = 18;
const PAD_LEN: usize = 17 * Y_STRIDE;

struct LogitLut {
    stretch: [i16; 256],
    squash: [u16; 1025],
}

static LOGIT_LUT: LazyLock<LogitLut> = LazyLock::new(|| {
    let mut stretch = [0i16; 256];
    for (i, slot) in stretch.iter_mut().enumerate() {
        let p = (i as f64 + 0.5) / 256.0;
        *slot = ((p / (1.0 - p)).ln() * 64.0).round().clamp(-512.0, 512.0) as i16;
    }
    let mut squash = [0u16; 1025];
    for (i, slot) in squash.iter_mut().enumerate() {
        let x = (i as f64 - 512.0) / 64.0;
        let p = 1.0 / (1.0 + (-x).exp());
        *slot = (p * 32_768.0).round().clamp(4.0, 32_764.0) as u16;
    }
    LogitLut { stretch, squash }
});

impl LogitLut {
    #[inline]
    fn mix3(&self, p1: u16, p2: u16, p3: u16) -> u16 {
        let l = (i32::from(self.stretch[usize::from(p1 >> 7)]) * 3
            + i32::from(self.stretch[usize::from(p2 >> 7)]) * 3
            + i32::from(self.stretch[usize::from(p3 >> 7)]) * 2)
            >> 3;
        self.squash[(l.clamp(-512, 512) + 512) as usize]
    }
}

#[inline]
fn upd_prob(pr: &mut u16, bit: usize, shift: u32) {
    let p = u32::from(*pr);
    *pr = if bit == 0 {
        (p + ((PROB_MAX - p) >> shift)) as u16
    } else {
        (p - (p >> shift)) as u16
    };
}

struct BinEnc {
    low: u64,
    range: u32,
    cache: u8,
    cache_size: u64,
    out: Vec<u8>,
}

impl BinEnc {
    fn new(cap: usize) -> Self {
        Self {
            low: 0,
            range: 0xFFFF_FFFF,
            cache: 0,
            cache_size: 1,
            out: Vec::with_capacity(cap),
        }
    }

    #[inline]
    fn shift(&mut self) {
        let hi = (self.low >> 32) as u32;
        if hi != 0 || (self.low as u32) < 0xFF00_0000 {
            let mut temp = self.cache;
            loop {
                self.out.push(temp.wrapping_add(hi as u8));
                temp = 0xFF;
                self.cache_size -= 1;
                if self.cache_size == 0 {
                    break;
                }
            }
            self.cache = ((self.low as u32) >> 24) as u8;
        }
        self.cache_size += 1;
        self.low = u64::from((self.low as u32) << 8);
    }

    #[inline]
    fn raw_bit(&mut self, p: u16, bit: usize) {
        let bound = (self.range >> PROB_BITS) * u32::from(p);
        if bit == 0 {
            self.range = bound;
        } else {
            self.low += u64::from(bound);
            self.range -= bound;
        }
        if self.range < 0x0100_0000 {
            self.range <<= 8;
            self.shift();
        }
    }

    #[inline]
    fn bit(&mut self, pr: &mut u16, bit: usize) {
        self.raw_bit(*pr, bit);
        upd_prob(pr, bit, 5);
    }

    #[inline]
    fn bit_mix3(&mut self, lut: &LogitLut, p1: &mut u16, p2: &mut u16, p3: &mut u16, bit: usize) {
        let pm = lut.mix3(*p1, *p2, *p3);
        self.raw_bit(pm, bit);
        upd_prob(p1, bit, 5);
        upd_prob(p2, bit, 4);
        upd_prob(p3, bit, 5);
    }

    #[inline]
    fn bounded(&mut self, probs: &mut [u16], avail: usize, sym: usize) {
        let (mut lo, mut hi, mut node) = (0usize, avail, 1usize);
        while hi - lo > 1 {
            let mid = lo + ((hi - lo) >> 1);
            let b = usize::from(sym >= mid);
            self.bit(&mut probs[node], b);
            if b == 0 {
                hi = mid;
                node <<= 1;
            } else {
                lo = mid;
                node = (node << 1) | 1;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        for _ in 0..5 {
            self.shift();
        }
        self.out
    }
}

struct BinDec<'a> {
    data: &'a [u8],
    pos: usize,
    code: u32,
    range: u32,
}

impl<'a> BinDec<'a> {
    fn new(data: &'a [u8]) -> Self {
        let mut d = Self {
            data,
            pos: 0,
            code: 0,
            range: 0xFFFF_FFFF,
        };
        for _ in 0..5 {
            d.code = (d.code << 8) | u32::from(d.read_byte());
        }
        d
    }

    #[inline]
    const fn read_byte(&mut self) -> u8 {
        if self.pos < self.data.len() {
            let b = self.data[self.pos];
            self.pos += 1;
            b
        } else {
            0
        }
    }

    #[inline]
    fn raw_bit(&mut self, p: u16) -> usize {
        let bound = (self.range >> PROB_BITS) * u32::from(p);
        let bit = if self.code < bound {
            self.range = bound;
            0
        } else {
            self.code -= bound;
            self.range -= bound;
            1
        };
        if self.range < 0x0100_0000 {
            self.range <<= 8;
            self.code = (self.code << 8) | u32::from(self.read_byte());
        }
        bit
    }

    #[inline]
    fn bit(&mut self, pr: &mut u16) -> usize {
        let b = self.raw_bit(*pr);
        upd_prob(pr, b, 5);
        b
    }

    #[inline]
    fn bit_mix3(&mut self, lut: &LogitLut, p1: &mut u16, p2: &mut u16, p3: &mut u16) -> usize {
        let pm = lut.mix3(*p1, *p2, *p3);
        let b = self.raw_bit(pm);
        upd_prob(p1, b, 5);
        upd_prob(p2, b, 4);
        upd_prob(p3, b, 5);
        b
    }

    #[inline]
    fn bounded(&mut self, probs: &mut [u16], avail: usize) -> usize {
        let (mut lo, mut hi, mut node) = (0usize, avail, 1usize);
        while hi - lo > 1 {
            let mid = lo + ((hi - lo) >> 1);
            if self.bit(&mut probs[node]) == 0 {
                hi = mid;
                node <<= 1;
            } else {
                lo = mid;
                node = (node << 1) | 1;
            }
        }
        lo
    }
}

#[inline]
fn write_varint_u32(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v & 0x7F) as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn write_varint_u64(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v & 0x7F) as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn write_zigzag_i64(v: i64, out: &mut Vec<u8>) {
    let zz = ((v << 1) ^ (v >> 63)) as u64;
    write_varint_u64(zz, out);
}

fn read_varint_u32(data: &[u8], pos: &mut usize) -> Result<u32, ChunkReadingError> {
    let mut v = 0u32;
    let mut shift = 0u32;
    loop {
        if *pos >= data.len() || shift >= 35 {
            return Err(ChunkReadingError::InvalidHeader);
        }
        let b = data[*pos];
        *pos += 1;
        v |= u32::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Ok(v);
        }
        shift += 7;
    }
}

fn read_varint_u64(data: &[u8], pos: &mut usize) -> Result<u64, ChunkReadingError> {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        if *pos >= data.len() || shift >= 70 {
            return Err(ChunkReadingError::InvalidHeader);
        }
        let b = data[*pos];
        *pos += 1;
        v |= u64::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Ok(v);
        }
        shift += 7;
    }
}

fn read_zigzag_i64(data: &[u8], pos: &mut usize) -> Result<i64, ChunkReadingError> {
    let zz = read_varint_u64(data, pos)?;
    Ok(((zz >> 1) as i64) ^ -((zz & 1) as i64))
}

fn read_bytes<'a>(
    data: &'a [u8],
    pos: &mut usize,
    len: usize,
) -> Result<&'a [u8], ChunkReadingError> {
    let end = pos
        .checked_add(len)
        .ok_or(ChunkReadingError::InvalidHeader)?;
    if end > data.len() {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let slice = &data[*pos..end];
    *pos = end;
    Ok(slice)
}

#[inline]
fn read_u16_be(data: &[u8], pos: usize) -> Option<u16> {
    let b = data.get(pos..pos + 2)?;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

#[inline]
fn read_u32_be(data: &[u8], pos: usize) -> Option<u32> {
    let b = data.get(pos..pos + 4)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

#[inline]
const fn state_class(s: u32) -> u8 {
    match s {
        0 => 0,
        1 => 1,
        33_774 => 2,
        88 => 3,
        85..=100 => 4,
        9..=12 | 127 => 5,
        2 | 4 | 6 | 26_809 => 6,
        _ => 7,
    }
}

#[inline]
const fn pair_class(c_maj: u8, c_min: u8) -> usize {
    let m_air = c_maj == 0 || c_maj == 4;
    let n_air = c_min == 0 || c_min == 4;
    if m_air && !n_air {
        1
    } else if !m_air && n_air {
        2
    } else if c_maj == 5 || c_min == 5 {
        3
    } else if c_maj == 1 || c_maj == 2 {
        0
    } else {
        4
    }
}

#[inline]
fn pair_hash(a: u16, b: u16, typ: usize) -> usize {
    let x = u32::from(a).wrapping_mul(2_654_435_761)
        ^ u32::from(b).wrapping_mul(2_246_822_519)
        ^ (typ as u32).wrapping_mul(3_266_489_917);
    ((x ^ (x >> 13)) as usize) & 2047
}

#[inline]
const fn push_trans(slot: &mut [u16; 2], v: u16) {
    if slot[0] != v {
        slot[1] = slot[0];
        slot[0] = v;
    }
}

fn pack_heightmap_296(vals: &[u16; 256]) -> [u8; 296] {
    let mut out = [0u8; 296];
    let mut idx = 0usize;
    for chunk in out.as_chunks_mut::<8>().0 {
        let mut v = 0u64;
        for slot in 0..7 {
            if idx >= 256 {
                break;
            }
            v |= (u64::from(vals[idx]) & 0x1FF) << (slot * 9);
            idx += 1;
        }
        *chunk = v.to_be_bytes();
    }
    out
}

fn build_heightmap_tables(dict_raw: &[u32]) -> (Vec<bool>, Vec<bool>, Vec<bool>) {
    let mut is_ws = vec![true; dict_raw.len()];
    let mut is_mb = vec![true; dict_raw.len()];
    let mut is_mbnl = vec![true; dict_raw.len()];
    for (i, &raw) in dict_raw.iter().enumerate() {
        if let Some(state) = u16::try_from(raw)
            .ok()
            .and_then(BlockStateId::new)
            .map(BlockStateId::to_state)
        {
            is_ws[i] = ChunkHeightmapType::WorldSurface.is_opaque(state);
            is_mb[i] = ChunkHeightmapType::MotionBlocking.is_opaque(state);
            is_mbnl[i] = ChunkHeightmapType::MotionBlockingNoLeaves.is_opaque(state);
        }
    }
    (is_ws, is_mb, is_mbnl)
}

fn compute_heightmaps(
    is_ws: &[bool],
    is_mb: &[bool],
    is_mbnl: &[bool],
    sec_blocks: &[Vec<u16>],
    sec_uniform: &[Option<u16>],
) -> ([u8; 296], [u8; 296], [u8; 296]) {
    let sc_n = sec_uniform.len();
    let (mut cws, mut cmb, mut cmbnl) = ([0u16; 256], [0u16; 256], [0u16; 256]);
    let mut rem_ws = 256usize;
    let mut rem_mb = 256usize;
    let mut rem_mbnl = 256usize;
    for sidx in (0..sc_n).rev() {
        if (rem_ws | rem_mb | rem_mbnl) == 0 {
            break;
        }
        if let Some(uniform_d) = sec_uniform[sidx] {
            let hi = usize::from(uniform_d);
            let ytop = (sidx * 16 + 16) as u16;
            if rem_ws > 0 && is_ws[hi] {
                for slot in &mut cws {
                    if *slot == 0 {
                        *slot = ytop;
                    }
                }
                rem_ws = 0;
            }
            if rem_mb > 0 && is_mb[hi] {
                for slot in &mut cmb {
                    if *slot == 0 {
                        *slot = ytop;
                    }
                }
                rem_mb = 0;
            }
            if rem_mbnl > 0 && is_mbnl[hi] {
                for slot in &mut cmbnl {
                    if *slot == 0 {
                        *slot = ytop;
                    }
                }
                rem_mbnl = 0;
            }
            continue;
        }
        let sec = &sec_blocks[sidx];
        for ly in (0..16usize).rev() {
            if (rem_ws | rem_mb | rem_mbnl) == 0 {
                break;
            }
            let yv = (sidx * 16 + ly + 1) as u16;
            let row = &sec[ly << 8..(ly << 8) + 256];
            for col in 0..256usize {
                let did = usize::from(row[col]);
                if cws[col] == 0 && is_ws[did] {
                    cws[col] = yv;
                    rem_ws -= 1;
                }
                if cmb[col] == 0 && is_mb[did] {
                    cmb[col] = yv;
                    rem_mb -= 1;
                }
                if cmbnl[col] == 0 && is_mbnl[did] {
                    cmbnl[col] = yv;
                    rem_mbnl -= 1;
                }
            }
        }
    }
    (
        pack_heightmap_296(&cws),
        pack_heightmap_296(&cmb),
        pack_heightmap_296(&cmbnl),
    )
}

struct BlockModels {
    psurf: [u16; 16],
    peq_s: Vec<u16>,
    peq_b: [u16; 8 * 2 * 4 * 3],
    p2a_g: [u16; 4 * 64],
    p2a_p: [u16; 2048],
    p2a_c: [u16; 5 * 4 * 4],
    p2b_g: [u16; 4 * 64],
    p2b_p: [u16; 2048],
    p2b_c: [u16; 5 * 4 * 4],
    p3a: [u16; 8 * 8],
    p3b: [u16; 8 * 8],
    p3c: [u16; 8 * 8],
    pbed: [u16; 4],
    pds: [u16; 8],
    psh: [u16; 8 * 8],
    psi: [u16; 7 * 16],
    plit: [u16; 8 * 256],
}

impl BlockModels {
    fn new(dn: usize) -> Self {
        Self {
            psurf: [32_000; 16],
            peq_s: vec![PROB_HALF; dn.max(1) * 12],
            peq_b: [PROB_HALF; 8 * 2 * 4 * 3],
            p2a_g: [PROB_HALF; 4 * 64],
            p2a_p: [PROB_HALF; 2048],
            p2a_c: [PROB_HALF; 5 * 4 * 4],
            p2b_g: [PROB_HALF; 4 * 64],
            p2b_p: [PROB_HALF; 2048],
            p2b_c: [PROB_HALF; 5 * 4 * 4],
            p3a: [PROB_HALF; 8 * 8],
            p3b: [PROB_HALF; 8 * 8],
            p3c: [PROB_HALF; 8 * 8],
            pbed: [26_214, 19_661, 13_107, 6_554],
            pds: [30_500, 28_672, 24_576, 20_480, 16_384, 12_288, 8_192, 4_096],
            psh: [PROB_HALF; 8 * 8],
            psi: [PROB_HALF; 7 * 16],
            plit: [PROB_HALF; 8 * 256],
        }
    }
}

struct ChunkBlockMeta {
    index: u16,
    min_y: i32,
    sc_n: usize,
    sec_uniform: Vec<Option<u16>>,
    pals: Vec<Vec<u16>>,
    pal_idx: Vec<Vec<u8>>,
    sec_dict: Vec<Vec<u16>>,
}

#[inline]
fn get_sec_dict(chunk: &ChunkBlockMeta, sidx: usize, pos: usize) -> u16 {
    chunk.sec_uniform[sidx].unwrap_or_else(|| chunk.sec_dict[sidx][pos])
}

fn fill_pad_faces(
    pad: &mut [u8; PAD_LEN],
    d2p: &[u8],
    chunks: &[ChunkBlockMeta],
    west_ci: Option<usize>,
    north_ci: Option<usize>,
    cur_ci: usize,
    sidx: usize,
) {
    pad.fill(0xFF);
    if let Some(wi) = west_ci
        && sidx < chunks[wi].sc_n
    {
        let wch = &chunks[wi];
        if let Some(h) = wch.sec_uniform[sidx] {
            let p = d2p[usize::from(h)];
            if p != 0xFF {
                for ly in 0..16 {
                    let base = ly * Y_STRIDE;
                    for lz in 0..16 {
                        pad[base + (lz + 1) * Z_STRIDE] = p;
                    }
                }
            }
        } else {
            let ws = &wch.sec_dict[sidx];
            for ly in 0..16 {
                let base = ly * Y_STRIDE;
                for lz in 0..16 {
                    pad[base + (lz + 1) * Z_STRIDE] =
                        d2p[usize::from(ws[(ly << 8) | (lz << 4) | 15])];
                }
            }
        }
    }
    if let Some(ni) = north_ci
        && sidx < chunks[ni].sc_n
    {
        let nch = &chunks[ni];
        if let Some(h) = nch.sec_uniform[sidx] {
            let p = d2p[usize::from(h)];
            if p != 0xFF {
                for ly in 0..16 {
                    let base = ly * Y_STRIDE;
                    for lx in 0..16 {
                        pad[base + (lx + 1)] = p;
                    }
                }
            }
        } else {
            let ns = &nch.sec_dict[sidx];
            for ly in 0..16 {
                let base = ly * Y_STRIDE;
                for lx in 0..16 {
                    pad[base + (lx + 1)] = d2p[usize::from(ns[(ly << 8) | (15 << 4) | lx])];
                }
            }
        }
    }
    let cur = &chunks[cur_ci];
    if sidx + 1 < cur.sc_n {
        let base = 16 * Y_STRIDE;
        if let Some(h) = cur.sec_uniform[sidx + 1] {
            let p = d2p[usize::from(h)];
            if p != 0xFF {
                for lz in 0..16 {
                    let row = base + (lz + 1) * Z_STRIDE;
                    for lx in 0..16 {
                        pad[row + lx + 1] = p;
                    }
                }
            }
        } else {
            let ab = &cur.sec_dict[sidx + 1];
            for lz in 0..16 {
                let row = base + (lz + 1) * Z_STRIDE;
                for lx in 0..16 {
                    pad[row + lx + 1] = d2p[usize::from(ab[(lz << 4) | lx])];
                }
            }
        }
    }
}

#[expect(clippy::too_many_lines)]
fn encode_blocks(
    chunks: &[ChunkBlockMeta],
    dict_cls: &[u8],
    air_d: u16,
    bed_d: u16,
    ds_d: u16,
    st_d: u16,
) -> Vec<u8> {
    let lut = &*LOGIT_LUT;
    let dn = dict_cls.len();
    let mut e = BinEnc::new(chunks.len() * 1400);
    let mut m = BlockModels::new(dn);
    let mut d2p = vec![0xFFu8; dn.max(1)];
    let mut tr_d = vec![[0xFFFFu16; 2]; dn.max(1)];
    let mut tr_a = vec![[0xFFFFu16; 2]; dn.max(1)];
    let mut grid = [None::<usize>; CHUNK_COUNT];
    let mut mtf_o = [0u8; 256];
    let mut mtf_p = [0u8; 256];
    let mut pad = [0xFFu8; PAD_LEN];

    for (ci, ch) in chunks.iter().enumerate() {
        let slot = usize::from(ch.index & 1023);
        let lx_ch = slot & 31;
        let lz_ch = slot >> 5;
        let west_ci = if lx_ch > 0 { grid[slot - 1] } else { None };
        let north_ci = if lz_ch > 0 { grid[slot - 32] } else { None };
        let mut hit_surf = [false; 256];

        for sidx in (0..ch.sc_n).rev() {
            if let Some(h) = ch.sec_uniform[sidx] {
                if h != air_d {
                    hit_surf.fill(true);
                }
                continue;
            }
            let pal = &ch.pals[sidx];
            let plen = pal.len();
            if plen <= 1 {
                if pal.first().copied() != Some(air_d) {
                    hit_surf.fill(true);
                }
                continue;
            }
            let mut pal_cls = [0u8; 256];
            for (k, &did) in pal.iter().enumerate() {
                d2p[usize::from(did)] = k as u8;
                pal_cls[k] = dict_cls[usize::from(did)];
                mtf_o[k] = k as u8;
                mtf_p[k] = k as u8;
            }
            let air_p = if air_d == 0xFFFF {
                0xFF
            } else {
                d2p[usize::from(air_d)]
            };
            let bed_p = if bed_d == 0xFFFF {
                0xFF
            } else {
                d2p[usize::from(bed_d)]
            };
            let ds_p = if ds_d == 0xFFFF {
                0xFF
            } else {
                d2p[usize::from(ds_d)]
            };
            let st_p = if st_d == 0xFFFF {
                0xFF
            } else {
                d2p[usize::from(st_d)]
            };
            fill_pad_faces(&mut pad, &d2p, chunks, west_ci, north_ci, ci, sidx);
            let sec_p = &ch.pal_idx[sidx];

            for ly in (0..16usize).rev() {
                let wy = ch.min_y + (sidx * 16 + ly) as i32;
                let g_bed = (-63..=-60).contains(&wy) && bed_p != 0xFF && ds_p != 0xFF;
                let g_ds = (0..=7).contains(&wy) && ds_p != 0xFF && st_p != 0xFF;
                let (norm_from, norm_to) = if g_bed {
                    (ds_p, bed_p)
                } else if g_ds {
                    (st_p, ds_p)
                } else {
                    (0xFF, 0xFF)
                };
                let norm = |p: u8| -> u8 { if p == norm_from { norm_to } else { p } };
                let yoff = ly << 8;
                let p_y = ly * Y_STRIDE;
                for lz in 0..16usize {
                    let zyoff = yoff | (lz << 4);
                    let p_yz = p_y + (lz + 1) * Z_STRIDE;
                    let mut run_x = 0usize;
                    for lx in 0..16usize {
                        let idx = zyoff | lx;
                        let col = (lz << 4) | lx;
                        let p = p_yz + lx + 1;
                        let raw_sym = sec_p[idx];
                        pad[p] = raw_sym;

                        if !hit_surf[col] && air_p != 0xFF {
                            let h_w = lx > 0 && hit_surf[col - 1];
                            let h_n = lz > 0 && hit_surf[col - 16];
                            let is_air = raw_sym == air_p;
                            let sctx = (usize::from(h_w) | (usize::from(h_n) << 1)) * 2
                                + usize::from(run_x > 0);
                            e.bit(&mut m.psurf[sctx], usize::from(!is_air));
                            if is_air {
                                run_x += 1;
                                continue;
                            }
                            hit_surf[col] = true;
                        } else if raw_sym != air_p {
                            hit_surf[col] = true;
                        }

                        let a_raw = pad[p - 1];
                        let b_raw = pad[p - Z_STRIDE];
                        let d_raw = pad[p + Y_STRIDE];
                        let dxp_r = pad[p + Y_STRIDE + 1];
                        let dzp_r = pad[p + Y_STRIDE + Z_STRIDE];
                        let fast3 =
                            !g_bed && !g_ds && a_raw != 0xFF && a_raw == b_raw && a_raw == d_raw;
                        if fast3 {
                            let fbm = usize::from(dxp_r == d_raw) + usize::from(dzp_r == d_raw);
                            let sctx =
                                usize::from(pal[usize::from(a_raw)]) * 12 + run_x.min(3) * 3 + fbm;
                            let h = raw_sym == a_raw;
                            e.bit(&mut m.peq_s[sctx], usize::from(!h));
                            if h {
                                run_x += 1;
                                continue;
                            }
                        }

                        let (eq_sym, grad_kind, grad_bit) =
                            if g_bed && (raw_sym == bed_p || raw_sym == ds_p) {
                                (bed_p, 1u8, usize::from(raw_sym != bed_p))
                            } else if g_ds && (raw_sym == ds_p || raw_sym == st_p) {
                                (ds_p, 2u8, usize::from(raw_sym != ds_p))
                            } else {
                                (raw_sym, 0u8, 0usize)
                            };
                        let a = norm(a_raw);
                        let b = norm(b_raw);
                        let d0 = norm(d_raw);
                        let (a_ok, b_ok, d_ok) = (a != 0xFF, b != 0xFF, d0 != 0xFF);
                        let dxp = norm(dxp_r);
                        let dzp = norm(dzp_r);
                        let dxm = norm(pad[p + Y_STRIDE - 1]);
                        let dzm = norm(pad[p + Y_STRIDE - Z_STRIDE]);
                        let ab = norm(pad[p - Z_STRIDE - 1]);
                        let mut cand = [0xFFu8; 3];
                        let mut cn = 0usize;
                        if a_ok {
                            cand[cn] = a;
                            cn += 1;
                        }
                        if b_ok && b != a {
                            cand[cn] = b;
                            cn += 1;
                        }
                        if d_ok && d0 != a && d0 != b {
                            cand[cn] = d0;
                            cn += 1;
                        }

                        let mut hit = false;
                        if !fast3 {
                            if cn == 1 {
                                let c0 = cand[0];
                                let ncnt =
                                    usize::from(a_ok) + usize::from(b_ok) + usize::from(d_ok);
                                let fbm = usize::from(dxp == c0) + usize::from(dzp == c0);
                                let h = eq_sym == c0;
                                if ncnt == 3 {
                                    let sctx = usize::from(pal[usize::from(c0)]) * 12
                                        + run_x.min(3) * 3
                                        + fbm;
                                    e.bit(&mut m.peq_s[sctx], usize::from(!h));
                                } else {
                                    let ctx = ((usize::from(pal_cls[usize::from(c0)]) * 2
                                        + (ncnt - 1))
                                        * 4
                                        + run_x.min(3))
                                        * 3
                                        + fbm;
                                    e.bit(&mut m.peq_b[ctx], usize::from(!h));
                                }
                                hit = h;
                            } else if cn == 2 {
                                let (maj, min_c, typ) = if a_ok && b_ok && a == b {
                                    (a, d0, 0)
                                } else if a_ok && d_ok && a == d0 {
                                    (a, b, 1)
                                } else if b_ok && d_ok && b == d0 {
                                    (b, a, 2)
                                } else {
                                    (cand[0], cand[1], 3)
                                };
                                let a2_m = lx > 0 && norm(pad[p - 2]) == maj;
                                let geom = usize::from(dxm == maj)
                                    | (usize::from(dzm == maj) << 1)
                                    | (usize::from(dxp == maj) << 2)
                                    | (usize::from(dzp == maj) << 3)
                                    | (usize::from(ab == maj) << 4)
                                    | (usize::from(a2_m) << 5);
                                let gctx = typ * 64 + geom;
                                let pctx =
                                    pair_hash(pal[usize::from(maj)], pal[usize::from(min_c)], typ);
                                let pc = pair_class(
                                    pal_cls[usize::from(maj)],
                                    pal_cls[usize::from(min_c)],
                                );
                                let cctx = (pc * 4 + typ) * 4
                                    + usize::from(dxp == maj)
                                    + usize::from(dzp == maj);
                                if eq_sym == maj {
                                    e.bit_mix3(
                                        lut,
                                        &mut m.p2a_g[gctx],
                                        &mut m.p2a_p[pctx],
                                        &mut m.p2a_c[cctx],
                                        0,
                                    );
                                    hit = true;
                                } else {
                                    e.bit_mix3(
                                        lut,
                                        &mut m.p2a_g[gctx],
                                        &mut m.p2a_p[pctx],
                                        &mut m.p2a_c[cctx],
                                        1,
                                    );
                                    let h1 = eq_sym == min_c;
                                    e.bit_mix3(
                                        lut,
                                        &mut m.p2b_g[gctx],
                                        &mut m.p2b_p[pctx],
                                        &mut m.p2b_c[cctx],
                                        usize::from(!h1),
                                    );
                                    hit = h1;
                                }
                            } else if cn == 3 {
                                let g0 = usize::from(dxm == cand[0])
                                    + usize::from(dxp == cand[0])
                                    + usize::from(ab == cand[0]);
                                let g1 = usize::from(dzm == cand[1])
                                    + usize::from(dzp == cand[1])
                                    + usize::from(ab == cand[1]);
                                let g2 = usize::from(dxp == cand[2]) + usize::from(dzp == cand[2]);
                                if eq_sym == cand[0] {
                                    e.bit(
                                        &mut m.p3a
                                            [usize::from(pal_cls[usize::from(cand[0])]) * 8 + g0],
                                        0,
                                    );
                                    hit = true;
                                } else {
                                    e.bit(
                                        &mut m.p3a
                                            [usize::from(pal_cls[usize::from(cand[0])]) * 8 + g0],
                                        1,
                                    );
                                    if eq_sym == cand[1] {
                                        e.bit(
                                            &mut m.p3b[usize::from(pal_cls[usize::from(cand[1])])
                                                * 8
                                                + g1],
                                            0,
                                        );
                                        hit = true;
                                    } else {
                                        e.bit(
                                            &mut m.p3b[usize::from(pal_cls[usize::from(cand[1])])
                                                * 8
                                                + g1],
                                            1,
                                        );
                                        let h2 = eq_sym == cand[2];
                                        e.bit(
                                            &mut m.p3c[usize::from(pal_cls[usize::from(cand[2])])
                                                * 8
                                                + g2],
                                            usize::from(!h2),
                                        );
                                        hit = h2;
                                    }
                                }
                            }
                        }

                        if !hit {
                            let sa_d = if a_raw != 0xFF {
                                pal[usize::from(a_raw)]
                            } else if lx == 0 {
                                west_ci.map_or(0xFFFF, |wi| {
                                    if sidx < chunks[wi].sc_n {
                                        get_sec_dict(&chunks[wi], sidx, zyoff | 15)
                                    } else {
                                        0xFFFF
                                    }
                                })
                            } else {
                                0xFFFF
                            };
                            let sd_d = if d_raw != 0xFF {
                                pal[usize::from(d_raw)]
                            } else if ly == 15 && sidx + 1 < ch.sc_n {
                                get_sec_dict(ch, sidx + 1, col)
                            } else {
                                0xFFFF
                            };
                            let mut sec_c = [0xFFu8; 7];
                            let mut sn = 0usize;
                            let mut push_p = |pi: u8| {
                                if pi != 0xFF
                                    && pi != a
                                    && pi != b
                                    && pi != d0
                                    && !sec_c[..sn].contains(&pi)
                                    && sn < 7
                                {
                                    sec_c[sn] = pi;
                                    sn += 1;
                                }
                            };
                            push_p(dxp);
                            push_p(dzp);
                            push_p(ab);
                            if sd_d != 0xFFFF {
                                let t = tr_d[usize::from(sd_d)];
                                if t[0] != 0xFFFF {
                                    push_p(norm(d2p[usize::from(t[0])]));
                                }
                                if t[1] != 0xFFFF {
                                    push_p(norm(d2p[usize::from(t[1])]));
                                }
                            }
                            if sa_d != 0xFFFF {
                                let t = tr_a[usize::from(sa_d)];
                                if t[0] != 0xFFFF {
                                    push_p(norm(d2p[usize::from(t[0])]));
                                }
                                if t[1] != 0xFFFF {
                                    push_p(norm(d2p[usize::from(t[1])]));
                                }
                            }
                            let sa_cls = if sa_d == 0xFFFF {
                                0
                            } else {
                                usize::from(dict_cls[usize::from(sa_d)])
                            };
                            let mut sh = false;
                            if sn > 0 {
                                let found = sec_c[..sn].iter().position(|&x| x == eq_sym);
                                e.bit(
                                    &mut m.psh[sa_cls * 8 + (sn - 1)],
                                    usize::from(found.is_none()),
                                );
                                if let Some(fi) = found {
                                    if sn > 1 {
                                        e.bounded(&mut m.psi[(sn - 2) * 16..(sn - 1) * 16], sn, fi);
                                    }
                                    sh = true;
                                }
                            }
                            if !sh {
                                let mut excl = [false; 256];
                                for &c in &cand[..cn] {
                                    excl[usize::from(c)] = true;
                                }
                                for &c in &sec_c[..sn] {
                                    excl[usize::from(c)] = true;
                                }
                                if g_bed {
                                    excl[usize::from(ds_p)] = true;
                                }
                                if g_ds {
                                    excl[usize::from(st_p)] = true;
                                }
                                let (mut rem, mut rank) = (0usize, 0usize);
                                for &v in &mtf_o[..plen] {
                                    if excl[usize::from(v)] {
                                        continue;
                                    }
                                    if v == eq_sym {
                                        rank = rem;
                                    }
                                    rem += 1;
                                }
                                if rem > 1 {
                                    e.bounded(
                                        &mut m.plit[sa_cls * 256..(sa_cls + 1) * 256],
                                        rem,
                                        rank,
                                    );
                                }
                                let pos_m = usize::from(mtf_p[usize::from(eq_sym)]);
                                for k in (1..=pos_m).rev() {
                                    let v = mtf_o[k - 1];
                                    mtf_o[k] = v;
                                    mtf_p[usize::from(v)] = k as u8;
                                }
                                mtf_o[0] = eq_sym;
                                mtf_p[usize::from(eq_sym)] = 0;
                            }
                            let eq_d = pal[usize::from(eq_sym)];
                            if sd_d != 0xFFFF {
                                push_trans(&mut tr_d[usize::from(sd_d)], eq_d);
                            }
                            if sa_d != 0xFFFF {
                                push_trans(&mut tr_a[usize::from(sa_d)], eq_d);
                            }
                        }

                        if grad_kind == 1 {
                            e.bit(&mut m.pbed[(wy + 63) as usize], grad_bit);
                        } else if grad_kind == 2 {
                            e.bit(&mut m.pds[wy as usize], grad_bit);
                        }
                        run_x = if eq_sym == a { run_x + 1 } else { 0 };
                    }
                }
            }
            for &did in pal {
                d2p[usize::from(did)] = 0xFF;
            }
        }
        grid[slot] = Some(ci);
    }
    e.finish()
}

#[expect(clippy::too_many_lines)]
fn decode_blocks(
    data: &[u8],
    chunks: &mut [ChunkBlockMeta],
    dict_cls: &[u8],
    air_d: u16,
    bed_d: u16,
    ds_d: u16,
    st_d: u16,
) -> Result<(), ChunkReadingError> {
    let lut = &*LOGIT_LUT;
    let dn = dict_cls.len();
    let mut d = BinDec::new(data);
    let mut m = BlockModels::new(dn);
    let mut d2p = vec![0xFFu8; dn.max(1)];
    let mut tr_d = vec![[0xFFFFu16; 2]; dn.max(1)];
    let mut tr_a = vec![[0xFFFFu16; 2]; dn.max(1)];
    let mut grid = [None::<usize>; CHUNK_COUNT];
    let mut mtf_o = [0u8; 256];
    let mut mtf_p = [0u8; 256];
    let mut pad = [0xFFu8; PAD_LEN];

    for ci in 0..chunks.len() {
        let slot = usize::from(chunks[ci].index & 1023);
        let lx_ch = slot & 31;
        let lz_ch = slot >> 5;
        let west_ci = if lx_ch > 0 { grid[slot - 1] } else { None };
        let north_ci = if lz_ch > 0 { grid[slot - 32] } else { None };
        let sc_n = chunks[ci].sc_n;
        let min_y = chunks[ci].min_y;
        let mut hit_surf = [false; 256];

        for sidx in (0..sc_n).rev() {
            if let Some(h) = chunks[ci].sec_uniform[sidx] {
                if h != air_d {
                    hit_surf.fill(true);
                }
                continue;
            }
            let plen = chunks[ci].pals[sidx].len();
            if plen == 0 || plen > 256 {
                return Err(ChunkReadingError::InvalidHeader);
            }
            if plen == 1 {
                let d0 = chunks[ci].pals[sidx][0];
                if d0 != air_d {
                    hit_surf.fill(true);
                }
                chunks[ci].pal_idx[sidx] = vec![0u8; 4096];
                chunks[ci].sec_dict[sidx] = vec![d0; 4096];
                continue;
            }
            let mut pal_local = [0u16; 256];
            let mut pal_cls = [0u8; 256];
            for (k, &did) in chunks[ci].pals[sidx].iter().enumerate() {
                if usize::from(did) >= dn {
                    return Err(ChunkReadingError::InvalidHeader);
                }
                pal_local[k] = did;
                d2p[usize::from(did)] = k as u8;
                pal_cls[k] = dict_cls[usize::from(did)];
                mtf_o[k] = k as u8;
                mtf_p[k] = k as u8;
            }
            let air_p = if air_d == 0xFFFF {
                0xFF
            } else {
                d2p[usize::from(air_d)]
            };
            let bed_p = if bed_d == 0xFFFF {
                0xFF
            } else {
                d2p[usize::from(bed_d)]
            };
            let ds_p = if ds_d == 0xFFFF {
                0xFF
            } else {
                d2p[usize::from(ds_d)]
            };
            let st_p = if st_d == 0xFFFF {
                0xFF
            } else {
                d2p[usize::from(st_d)]
            };
            fill_pad_faces(&mut pad, &d2p, chunks, west_ci, north_ci, ci, sidx);
            let mut sec_p = vec![0u8; 4096];

            for ly in (0..16usize).rev() {
                let wy = min_y + (sidx * 16 + ly) as i32;
                let g_bed = (-63..=-60).contains(&wy) && bed_p != 0xFF && ds_p != 0xFF;
                let g_ds = (0..=7).contains(&wy) && ds_p != 0xFF && st_p != 0xFF;
                let (norm_from, norm_to) = if g_bed {
                    (ds_p, bed_p)
                } else if g_ds {
                    (st_p, ds_p)
                } else {
                    (0xFF, 0xFF)
                };
                let norm = |p: u8| -> u8 { if p == norm_from { norm_to } else { p } };
                let yoff = ly << 8;
                let p_y = ly * Y_STRIDE;
                for lz in 0..16usize {
                    let zyoff = yoff | (lz << 4);
                    let p_yz = p_y + (lz + 1) * Z_STRIDE;
                    let mut run_x = 0usize;
                    for lx in 0..16usize {
                        let idx = zyoff | lx;
                        let col = (lz << 4) | lx;
                        let p = p_yz + lx + 1;

                        if !hit_surf[col] && air_p != 0xFF {
                            let h_w = lx > 0 && hit_surf[col - 1];
                            let h_n = lz > 0 && hit_surf[col - 16];
                            let sctx = (usize::from(h_w) | (usize::from(h_n) << 1)) * 2
                                + usize::from(run_x > 0);
                            if d.bit(&mut m.psurf[sctx]) == 0 {
                                sec_p[idx] = air_p;
                                pad[p] = air_p;
                                run_x += 1;
                                continue;
                            }
                            hit_surf[col] = true;
                        }

                        let a_raw = pad[p - 1];
                        let b_raw = pad[p - Z_STRIDE];
                        let d_raw = pad[p + Y_STRIDE];
                        let dxp_r = pad[p + Y_STRIDE + 1];
                        let dzp_r = pad[p + Y_STRIDE + Z_STRIDE];
                        let fast3 =
                            !g_bed && !g_ds && a_raw != 0xFF && a_raw == b_raw && a_raw == d_raw;
                        if fast3 {
                            let fbm = usize::from(dxp_r == d_raw) + usize::from(dzp_r == d_raw);
                            let sctx = usize::from(pal_local[usize::from(a_raw)]) * 12
                                + run_x.min(3) * 3
                                + fbm;
                            if d.bit(&mut m.peq_s[sctx]) == 0 {
                                sec_p[idx] = a_raw;
                                pad[p] = a_raw;
                                if a_raw != air_p {
                                    hit_surf[col] = true;
                                }
                                run_x += 1;
                                continue;
                            }
                        }

                        let a = norm(a_raw);
                        let b = norm(b_raw);
                        let d0 = norm(d_raw);
                        let (a_ok, b_ok, d_ok) = (a != 0xFF, b != 0xFF, d0 != 0xFF);
                        let dxp = norm(dxp_r);
                        let dzp = norm(dzp_r);
                        let dxm = norm(pad[p + Y_STRIDE - 1]);
                        let dzm = norm(pad[p + Y_STRIDE - Z_STRIDE]);
                        let ab = norm(pad[p - Z_STRIDE - 1]);
                        let mut cand = [0xFFu8; 3];
                        let mut cn = 0usize;
                        if a_ok {
                            cand[cn] = a;
                            cn += 1;
                        }
                        if b_ok && b != a {
                            cand[cn] = b;
                            cn += 1;
                        }
                        if d_ok && d0 != a && d0 != b {
                            cand[cn] = d0;
                            cn += 1;
                        }

                        let mut eq_sym = 0xFFu8;
                        if !fast3 {
                            if cn == 1 {
                                let c0 = cand[0];
                                let ncnt =
                                    usize::from(a_ok) + usize::from(b_ok) + usize::from(d_ok);
                                let fbm = usize::from(dxp == c0) + usize::from(dzp == c0);
                                let bhit = if ncnt == 3 {
                                    let sctx = usize::from(pal_local[usize::from(c0)]) * 12
                                        + run_x.min(3) * 3
                                        + fbm;
                                    d.bit(&mut m.peq_s[sctx])
                                } else {
                                    let ctx = ((usize::from(pal_cls[usize::from(c0)]) * 2
                                        + (ncnt - 1))
                                        * 4
                                        + run_x.min(3))
                                        * 3
                                        + fbm;
                                    d.bit(&mut m.peq_b[ctx])
                                };
                                if bhit == 0 {
                                    eq_sym = c0;
                                }
                            } else if cn == 2 {
                                let (maj, min_c, typ) = if a_ok && b_ok && a == b {
                                    (a, d0, 0)
                                } else if a_ok && d_ok && a == d0 {
                                    (a, b, 1)
                                } else if b_ok && d_ok && b == d0 {
                                    (b, a, 2)
                                } else {
                                    (cand[0], cand[1], 3)
                                };
                                let a2_m = lx > 0 && norm(pad[p - 2]) == maj;
                                let geom = usize::from(dxm == maj)
                                    | (usize::from(dzm == maj) << 1)
                                    | (usize::from(dxp == maj) << 2)
                                    | (usize::from(dzp == maj) << 3)
                                    | (usize::from(ab == maj) << 4)
                                    | (usize::from(a2_m) << 5);
                                let gctx = typ * 64 + geom;
                                let pctx = pair_hash(
                                    pal_local[usize::from(maj)],
                                    pal_local[usize::from(min_c)],
                                    typ,
                                );
                                let pc = pair_class(
                                    pal_cls[usize::from(maj)],
                                    pal_cls[usize::from(min_c)],
                                );
                                let cctx = (pc * 4 + typ) * 4
                                    + usize::from(dxp == maj)
                                    + usize::from(dzp == maj);
                                if d.bit_mix3(
                                    lut,
                                    &mut m.p2a_g[gctx],
                                    &mut m.p2a_p[pctx],
                                    &mut m.p2a_c[cctx],
                                ) == 0
                                {
                                    eq_sym = maj;
                                } else if d.bit_mix3(
                                    lut,
                                    &mut m.p2b_g[gctx],
                                    &mut m.p2b_p[pctx],
                                    &mut m.p2b_c[cctx],
                                ) == 0
                                {
                                    eq_sym = min_c;
                                }
                            } else if cn == 3 {
                                let g0 = usize::from(dxm == cand[0])
                                    + usize::from(dxp == cand[0])
                                    + usize::from(ab == cand[0]);
                                let g1 = usize::from(dzm == cand[1])
                                    + usize::from(dzp == cand[1])
                                    + usize::from(ab == cand[1]);
                                let g2 = usize::from(dxp == cand[2]) + usize::from(dzp == cand[2]);
                                if d.bit(
                                    &mut m.p3a[usize::from(pal_cls[usize::from(cand[0])]) * 8 + g0],
                                ) == 0
                                {
                                    eq_sym = cand[0];
                                } else if d.bit(
                                    &mut m.p3b[usize::from(pal_cls[usize::from(cand[1])]) * 8 + g1],
                                ) == 0
                                {
                                    eq_sym = cand[1];
                                } else if d.bit(
                                    &mut m.p3c[usize::from(pal_cls[usize::from(cand[2])]) * 8 + g2],
                                ) == 0
                                {
                                    eq_sym = cand[2];
                                }
                            }
                        }

                        if eq_sym == 0xFF {
                            let sa_d = if a_raw != 0xFF {
                                pal_local[usize::from(a_raw)]
                            } else if lx == 0 {
                                west_ci.map_or(0xFFFF, |wi| {
                                    if sidx < chunks[wi].sc_n {
                                        get_sec_dict(&chunks[wi], sidx, zyoff | 15)
                                    } else {
                                        0xFFFF
                                    }
                                })
                            } else {
                                0xFFFF
                            };
                            let sd_d = if d_raw != 0xFF {
                                pal_local[usize::from(d_raw)]
                            } else if ly == 15 && sidx + 1 < sc_n {
                                get_sec_dict(&chunks[ci], sidx + 1, col)
                            } else {
                                0xFFFF
                            };
                            let mut sec_c = [0xFFu8; 7];
                            let mut sn = 0usize;
                            let mut push_p = |pi: u8| {
                                if pi != 0xFF
                                    && pi != a
                                    && pi != b
                                    && pi != d0
                                    && !sec_c[..sn].contains(&pi)
                                    && sn < 7
                                {
                                    sec_c[sn] = pi;
                                    sn += 1;
                                }
                            };
                            push_p(dxp);
                            push_p(dzp);
                            push_p(ab);
                            if sd_d != 0xFFFF {
                                let t = tr_d[usize::from(sd_d)];
                                if t[0] != 0xFFFF {
                                    push_p(norm(d2p[usize::from(t[0])]));
                                }
                                if t[1] != 0xFFFF {
                                    push_p(norm(d2p[usize::from(t[1])]));
                                }
                            }
                            if sa_d != 0xFFFF {
                                let t = tr_a[usize::from(sa_d)];
                                if t[0] != 0xFFFF {
                                    push_p(norm(d2p[usize::from(t[0])]));
                                }
                                if t[1] != 0xFFFF {
                                    push_p(norm(d2p[usize::from(t[1])]));
                                }
                            }
                            let sa_cls = if sa_d == 0xFFFF {
                                0
                            } else {
                                usize::from(dict_cls[usize::from(sa_d)])
                            };
                            if sn > 0 && d.bit(&mut m.psh[sa_cls * 8 + (sn - 1)]) == 0 {
                                let fi = if sn > 1 {
                                    d.bounded(&mut m.psi[(sn - 2) * 16..(sn - 1) * 16], sn)
                                } else {
                                    0
                                };
                                eq_sym = sec_c[fi];
                            }
                            if eq_sym == 0xFF {
                                let mut excl = [false; 256];
                                for &c in &cand[..cn] {
                                    excl[usize::from(c)] = true;
                                }
                                for &c in &sec_c[..sn] {
                                    excl[usize::from(c)] = true;
                                }
                                if g_bed {
                                    excl[usize::from(ds_p)] = true;
                                }
                                if g_ds {
                                    excl[usize::from(st_p)] = true;
                                }
                                let mut rem = 0usize;
                                let mut avail = [0u8; 256];
                                for &v in &mtf_o[..plen] {
                                    if !excl[usize::from(v)] {
                                        avail[rem] = v;
                                        rem += 1;
                                    }
                                }
                                if rem == 0 {
                                    return Err(ChunkReadingError::InvalidHeader);
                                }
                                let rank = if rem > 1 {
                                    d.bounded(&mut m.plit[sa_cls * 256..(sa_cls + 1) * 256], rem)
                                } else {
                                    0
                                };
                                eq_sym = avail[rank];
                                let pos_m = usize::from(mtf_p[usize::from(eq_sym)]);
                                for k in (1..=pos_m).rev() {
                                    let v = mtf_o[k - 1];
                                    mtf_o[k] = v;
                                    mtf_p[usize::from(v)] = k as u8;
                                }
                                mtf_o[0] = eq_sym;
                                mtf_p[usize::from(eq_sym)] = 0;
                            }
                            let eq_d = pal_local[usize::from(eq_sym)];
                            if sd_d != 0xFFFF {
                                push_trans(&mut tr_d[usize::from(sd_d)], eq_d);
                            }
                            if sa_d != 0xFFFF {
                                push_trans(&mut tr_a[usize::from(sa_d)], eq_d);
                            }
                        }

                        let raw_sym = if g_bed && eq_sym == bed_p {
                            if d.bit(&mut m.pbed[(wy + 63) as usize]) == 1 {
                                ds_p
                            } else {
                                bed_p
                            }
                        } else if g_ds && eq_sym == ds_p {
                            if d.bit(&mut m.pds[wy as usize]) == 1 {
                                st_p
                            } else {
                                ds_p
                            }
                        } else {
                            eq_sym
                        };
                        sec_p[idx] = raw_sym;
                        pad[p] = raw_sym;
                        if raw_sym != air_p {
                            hit_surf[col] = true;
                        }
                        run_x = if eq_sym == a { run_x + 1 } else { 0 };
                    }
                }
            }
            let mut sec_d = vec![0u16; 4096];
            for (dst, &idx) in sec_d.iter_mut().zip(&sec_p) {
                *dst = pal_local[usize::from(idx)];
            }
            chunks[ci].pal_idx[sidx] = sec_p;
            chunks[ci].sec_dict[sidx] = sec_d;
            for &did in &pal_local[..plen] {
                d2p[usize::from(did)] = 0xFF;
            }
        }
        grid[slot] = Some(ci);
    }
    Ok(())
}

#[derive(Clone)]
enum LightSec {
    None,
    Uniform(u8),
    Raw(Vec<u8>), // 4096 nibbles (0..=15)
}

#[inline]
fn light_at(sec: &LightSec, idx: usize, default: u8) -> u8 {
    match sec {
        LightSec::None => default,
        LightSec::Uniform(b) => {
            if (idx & 1) == 0 {
                b & 0xF
            } else {
                b >> 4
            }
        }
        LightSec::Raw(v) => v[idx],
    }
}

#[inline]
fn light_predict(is_sky: bool, op: u8, em: u8, la: u8, lb: u8, ld: u8) -> (u8, usize, bool) {
    let all_eq = la == lb && la == ld;
    if !is_sky && em > 0 {
        (em, 0, all_eq)
    } else if op >= 15 {
        (0, 1, all_eq)
    } else if all_eq {
        let p = if is_sky && la == 15 && op == 0 {
            15
        } else if la == 0 {
            0
        } else {
            la
        };
        (p, if p == 0 || p == 15 { 2 } else { 3 }, true)
    } else if is_sky {
        let step = op.max(1);
        let pa = la.saturating_sub(step);
        let pb = lb.saturating_sub(step);
        let pd = if ld == 15 && op == 0 {
            15
        } else {
            ld.saturating_sub(step)
        };
        let p = pa.max(pb).max(pd);
        (p, if p == 0 || p == 15 { 4 } else { 5 }, false)
    } else {
        let p = la.max(lb).max(ld).saturating_sub(op.max(1));
        (p, if p == 0 { 4 } else { 5 }, false)
    }
}

fn encode_light(
    chunks: &[ChunkBlockMeta],
    lights: &[Vec<LightSec>],
    op_tbl: &[u8],
    em_tbl: &[u8],
    is_sky: bool,
) -> Vec<u8> {
    let mut e = BinEnc::new(chunks.len() * 64);
    let mut phit = [PROB_HALF; 256];
    let mut pdel = [PROB_HALF; 8 * 16];
    let mut grid = [None::<usize>; CHUNK_COUNT];
    let def_v = if is_sky { 15u8 } else { 0u8 };

    for (ci, ch) in chunks.iter().enumerate() {
        let slot = usize::from(ch.index & 1023);
        let west_ci = if (slot & 31) > 0 {
            grid[slot - 1]
        } else {
            None
        };
        let north_ci = if (slot >> 5) > 0 {
            grid[slot - 32]
        } else {
            None
        };
        let sc_n = ch.sc_n;

        for sidx in (0..sc_n).rev() {
            let LightSec::Raw(arr) = &lights[ci][sidx] else {
                continue;
            };
            let ab_nbr = (sidx + 1 < sc_n).then(|| &lights[ci][sidx + 1]);
            let w_nbr = west_ci.and_then(|wi| lights[wi].get(sidx));
            let n_nbr = north_ci.and_then(|ni| lights[ni].get(sidx));
            let sec_uniform = ch.sec_uniform[sidx];
            let sec_dict = ch.sec_dict[sidx].as_slice();
            let mut zrun = 0u32;

            for ly in (0..16usize).rev() {
                let yoff = ly << 8;
                for lz in 0..16usize {
                    let zyoff = yoff | (lz << 4);
                    for lx in 0..16usize {
                        let idx = zyoff | lx;
                        let did = usize::from(sec_uniform.unwrap_or_else(|| sec_dict[idx]));
                        let op = op_tbl[did];
                        let em = em_tbl[did];
                        let cur = arr[idx];
                        let rb = match zrun {
                            0 => 0,
                            1..=3 => 1,
                            4..=15 => 2,
                            _ => 3,
                        };
                        if op >= 15 && (is_sky || em == 0) && cur == 0 {
                            e.bit(&mut phit[(4 + rb) * 2 + 1], 0);
                            zrun += 1;
                            continue;
                        }
                        let la = if lx > 0 {
                            arr[idx - 1]
                        } else {
                            w_nbr.map_or(0, |w| light_at(w, zyoff | 15, 0))
                        };
                        let lb = if lz > 0 {
                            arr[idx - 16]
                        } else {
                            n_nbr.map_or(0, |n| light_at(n, yoff | (15 << 4) | lx, 0))
                        };
                        let ld = if ly < 15 {
                            arr[idx + 256]
                        } else {
                            ab_nbr.map_or(def_v, |ab| light_at(ab, (lz << 4) | lx, def_v))
                        };
                        let (pred, kind, all_eq) = light_predict(is_sky, op, em, la, lb, ld);
                        let ctx = (kind * 4 + rb) * 2 + usize::from(op > 0);
                        let delta = usize::from(cur.wrapping_sub(pred) & 0xF);
                        if delta == 0 {
                            e.bit(&mut phit[ctx], 0);
                            zrun += 1;
                        } else {
                            e.bit(&mut phit[ctx], 1);
                            let dctx = (usize::from(all_eq) * 2
                                + usize::from(pred == 0 || pred == 15))
                                * 16;
                            e.bounded(&mut pdel[dctx..dctx + 16], 15, delta - 1);
                            zrun = 0;
                        }
                    }
                }
            }
        }
        grid[slot] = Some(ci);
    }
    e.finish()
}

#[expect(clippy::too_many_lines)]
fn decode_light(
    data: &[u8],
    chunks: &[ChunkBlockMeta],
    lights: &mut [Vec<LightSec>],
    op_tbl: &[u8],
    em_tbl: &[u8],
    is_sky: bool,
) {
    let mut d = BinDec::new(data);
    let mut phit = [PROB_HALF; 256];
    let mut pdel = [PROB_HALF; 8 * 16];
    let mut grid = [None::<usize>; CHUNK_COUNT];
    let def_v = if is_sky { 15u8 } else { 0u8 };

    for (ci, ch) in chunks.iter().enumerate() {
        let slot = usize::from(ch.index & 1023);
        let west_ci = if (slot & 31) > 0 {
            grid[slot - 1]
        } else {
            None
        };
        let north_ci = if (slot >> 5) > 0 {
            grid[slot - 32]
        } else {
            None
        };
        let sc_n = ch.sc_n;

        for sidx in (0..sc_n).rev() {
            if !matches!(lights[ci][sidx], LightSec::Raw(_)) {
                continue;
            }
            let sec_uniform = ch.sec_uniform[sidx];
            let sec_dict = ch.sec_dict[sidx].as_slice();
            let mut arr = vec![0u8; 4096];
            let mut zrun = 0u32;

            for ly in (0..16usize).rev() {
                let yoff = ly << 8;
                for lz in 0..16usize {
                    let zyoff = yoff | (lz << 4);
                    for lx in 0..16usize {
                        let idx = zyoff | lx;
                        let did = usize::from(sec_uniform.unwrap_or_else(|| sec_dict[idx]));
                        let op = op_tbl[did];
                        let em = em_tbl[did];
                        let rb = match zrun {
                            0 => 0,
                            1..=3 => 1,
                            4..=15 => 2,
                            _ => 3,
                        };
                        if op >= 15 && (is_sky || em == 0) {
                            if d.bit(&mut phit[(4 + rb) * 2 + 1]) == 0 {
                                zrun += 1;
                                continue;
                            }
                            let la = if lx > 0 {
                                arr[idx - 1]
                            } else {
                                west_ci
                                    .and_then(|wi| lights[wi].get(sidx))
                                    .map_or(0, |w| light_at(w, zyoff | 15, 0))
                            };
                            let lb = if lz > 0 {
                                arr[idx - 16]
                            } else {
                                north_ci
                                    .and_then(|ni| lights[ni].get(sidx))
                                    .map_or(0, |n| light_at(n, yoff | (15 << 4) | lx, 0))
                            };
                            let ld = if ly < 15 {
                                arr[idx + 256]
                            } else if sidx + 1 < sc_n {
                                light_at(&lights[ci][sidx + 1], (lz << 4) | lx, def_v)
                            } else {
                                def_v
                            };
                            let dctx = (usize::from(la == lb && la == ld) * 2 + 1) * 16;
                            arr[idx] =
                                ((d.bounded(&mut pdel[dctx..dctx + 16], 15) + 1) as u8) & 0xF;
                            zrun = 0;
                            continue;
                        }
                        let la = if lx > 0 {
                            arr[idx - 1]
                        } else {
                            west_ci
                                .and_then(|wi| lights[wi].get(sidx))
                                .map_or(0, |w| light_at(w, zyoff | 15, 0))
                        };
                        let lb = if lz > 0 {
                            arr[idx - 16]
                        } else {
                            north_ci
                                .and_then(|ni| lights[ni].get(sidx))
                                .map_or(0, |n| light_at(n, yoff | (15 << 4) | lx, 0))
                        };
                        let ld = if ly < 15 {
                            arr[idx + 256]
                        } else if sidx + 1 < sc_n {
                            light_at(&lights[ci][sidx + 1], (lz << 4) | lx, def_v)
                        } else {
                            def_v
                        };
                        let (pred, kind, all_eq) = light_predict(is_sky, op, em, la, lb, ld);
                        let ctx = (kind * 4 + rb) * 2 + usize::from(op > 0);
                        arr[idx] = if d.bit(&mut phit[ctx]) == 0 {
                            zrun += 1;
                            pred
                        } else {
                            let dctx = (usize::from(all_eq) * 2
                                + usize::from(pred == 0 || pred == 15))
                                * 16;
                            zrun = 0;
                            pred.wrapping_add((d.bounded(&mut pdel[dctx..dctx + 16], 15) + 1) as u8)
                                & 0xF
                        };
                    }
                }
            }
            lights[ci][sidx] = LightSec::Raw(arr);
        }
        grid[slot] = Some(ci);
    }
}

fn build_light_tables(dict_raw: &[u32]) -> (Vec<u8>, Vec<u8>) {
    let mut op_tbl = vec![15u8; dict_raw.len()];
    let mut em_tbl = vec![0u8; dict_raw.len()];
    for (i, &raw) in dict_raw.iter().enumerate() {
        if let Some(state) = u16::try_from(raw)
            .ok()
            .and_then(BlockStateId::new)
            .map(BlockStateId::to_state)
        {
            op_tbl[i] = if state.can_occlude() {
                state.opacity.max(1)
            } else {
                state.opacity
            };
            em_tbl[i] = state.luminance;
        }
    }
    (op_tbl, em_tbl)
}

fn parse_biome_len(data: &[u8], start: usize) -> Option<usize> {
    let mut pos = start;
    if pos >= data.len() {
        return None;
    }
    let biomode = data[pos];
    pos += 1;
    match biomode {
        0 => pos = pos.checked_add(1)?,
        1 => {
            if pos >= data.len() {
                return None;
            }
            let plen = usize::from(data[pos]);
            pos = pos.checked_add(1)?.checked_add(plen * 3)?.checked_add(64)?;
        }
        2 => {
            if pos >= data.len() {
                return None;
            }
            let plen = usize::from(data[pos]);
            pos += 1;
            for _ in 0..plen {
                let slen = usize::try_from(read_u32_be(data, pos)?).ok()?;
                pos = pos.checked_add(4)?.checked_add(slen)?;
                if pos > data.len() {
                    return None;
                }
            }
            if pos >= data.len() {
                return None;
            }
            let longs = usize::from(data[pos]);
            pos = pos.checked_add(1)?.checked_add(longs * 8)?;
        }
        _ => return None,
    }
    (pos <= data.len()).then_some(pos - start)
}

fn unpack_light_sec(raw: &[u8]) -> LightSec {
    let first = raw[0];
    if raw.iter().all(|&b| b == first) {
        return LightSec::Uniform(first);
    }
    let mut arr = vec![0u8; 4096];
    for (i, &b) in raw.iter().take(2048).enumerate() {
        arr[i * 2] = b & 0xF;
        arr[i * 2 + 1] = b >> 4;
    }
    LightSec::Raw(arr)
}

fn pack_light_sec(sec: &LightSec, out: &mut Vec<u8>) {
    match sec {
        LightSec::None => {}
        LightSec::Uniform(b) => {
            let start = out.len();
            out.resize(start + 2048, *b);
        }
        LightSec::Raw(arr) => {
            out.reserve(2048);
            let (pairs, _) = arr.as_chunks::<2>();
            for &[lo, hi] in pairs {
                out.push((lo & 0xF) | ((hi & 0xF) << 4));
            }
        }
    }
}

struct ParsedPchk<'a> {
    orig_idx: usize,
    index: u16,
    timestamp: u64,
    hdr: &'a [u8],
    min_y: i32,
    hm_ws: Option<&'a [u8]>,
    hm_mb: Option<&'a [u8]>,
    hm_mbnl: Option<&'a [u8]>,
    sc_n: usize,
    bmodes: Vec<u8>,
    uniform_raw: Vec<Option<u32>>,
    pal_raw: Vec<Vec<u32>>,
    pal_idx: Vec<&'a [u8]>,
    biomes: Vec<&'a [u8]>,
    blk_lights: Vec<LightSec>,
    sky_lights: Vec<LightSec>,
    bt_cnt: u32,
    bt_bytes: &'a [u8],
    ft_cnt: u32,
    ft_bytes: &'a [u8],
    be_items: Vec<&'a [u8]>,
    cust: Option<&'a [u8]>,
    pres: Option<&'a [u8]>,
    pp: Option<&'a [u8]>,
}

#[expect(clippy::too_many_lines)]
fn parse_pchk<'a>(orig_idx: usize, chunk: &'a V2Chunk) -> Option<ParsedPchk<'a>> {
    let data = chunk.payload.as_ref();
    if data.len() < 33 || &data[..4] != b"PCHK" || !matches!(data[4], 1 | 2) {
        return None;
    }
    let chunk_version = data[4];
    let min_y = i32::from_be_bytes([data[17], data[18], data[19], data[20]]);
    let flags = data[22];
    if (flags & 0x80) != 0 {
        return None;
    }
    let mut pos = 31usize;
    let mut read_hm = |bit: u8| -> Option<Option<&'a [u8]>> {
        if (flags & bit) == 0 {
            return Some(None);
        }
        let end = pos.checked_add(296)?;
        if end > data.len() {
            return None;
        }
        let s = &data[pos..end];
        pos = end;
        Some(Some(s))
    };
    let hm_ws = read_hm(2)?;
    let hm_mb = read_hm(4)?;
    let hm_mbnl = read_hm(8)?;

    let sc_n = usize::from(read_u16_be(data, pos)?);
    pos += 2;
    if sc_n == 0 || sc_n > 64 {
        return None;
    }
    let mut bmodes = Vec::with_capacity(sc_n);
    let mut uniform_raw = Vec::with_capacity(sc_n);
    let mut pal_raw = Vec::with_capacity(sc_n);
    let mut pal_idx: Vec<&'a [u8]> = Vec::with_capacity(sc_n);
    let mut biomes = Vec::with_capacity(sc_n);
    let mut blk_lights = Vec::with_capacity(sc_n);
    let mut sky_lights = Vec::with_capacity(sc_n);

    for _ in 0..sc_n {
        if pos >= data.len() {
            return None;
        }
        let bmode = data[pos];
        pos += 1;
        let bw = match bmode {
            0 | 1 => 2usize,
            3 | 4 => 4usize,
            _ => return None,
        };
        bmodes.push(bmode);
        if bmode == 0 || bmode == 3 {
            let raw_id = if bw == 4 {
                read_u32_be(data, pos)?
            } else {
                u32::from(read_u16_be(data, pos)?)
            };
            pos += bw;
            uniform_raw.push(Some(raw_id));
            pal_raw.push(Vec::new());
            pal_idx.push(&[]);
        } else {
            let plen = usize::from(read_u16_be(data, pos)?);
            pos += 2;
            if plen == 0 || plen > 256 {
                return None;
            }
            let pal_bytes = plen.checked_mul(bw + 2)?;
            let idx_start = pos.checked_add(pal_bytes)?;
            let idx_end = idx_start.checked_add(4096)?;
            if idx_end > data.len() {
                return None;
            }
            let indices = &data[idx_start..idx_end];
            let mut hist = [0u16; 256];
            for &idx in indices {
                let ui = usize::from(idx);
                if ui >= plen {
                    return None;
                }
                hist[ui] += 1;
            }
            let mut entries = Vec::with_capacity(plen);
            for (k, &expected) in hist.iter().enumerate().take(plen) {
                let o = pos + k * (bw + 2);
                let raw_id = if bw == 4 {
                    read_u32_be(data, o)?
                } else {
                    u32::from(read_u16_be(data, o)?)
                };
                let stored_cnt = read_u16_be(data, o + bw)?;
                if stored_cnt != expected {
                    return None;
                }
                entries.push(raw_id);
            }
            pos = idx_end;
            uniform_raw.push(None);
            pal_raw.push(entries);
            pal_idx.push(indices);
        }
        let bio_len = parse_biome_len(data, pos)?;
        biomes.push(&data[pos..pos + bio_len]);
        pos += bio_len;

        if pos >= data.len() {
            return None;
        }
        let lf = data[pos];
        pos += 1;
        if (lf & !3) != 0 {
            return None;
        }
        if (lf & 1) != 0 {
            let end = pos.checked_add(2048)?;
            if end > data.len() {
                return None;
            }
            blk_lights.push(unpack_light_sec(&data[pos..end]));
            pos = end;
        } else {
            blk_lights.push(LightSec::None);
        }
        if (lf & 2) != 0 {
            let end = pos.checked_add(2048)?;
            if end > data.len() {
                return None;
            }
            sky_lights.push(unpack_light_sec(&data[pos..end]));
            pos = end;
        } else {
            sky_lights.push(LightSec::None);
        }
    }

    let tick_sz = if chunk_version == 2 { 19usize } else { 16usize };
    let bt_cnt = read_u32_be(data, pos)?;
    pos += 4;
    let bt_len = usize::try_from(bt_cnt).ok()?.checked_mul(tick_sz)?;
    let bt_end = pos.checked_add(bt_len)?;
    if bt_end > data.len() {
        return None;
    }
    let bt_bytes = &data[pos..bt_end];
    pos = bt_end;

    let ft_cnt = read_u32_be(data, pos)?;
    pos += 4;
    let ft_len = usize::try_from(ft_cnt).ok()?.checked_mul(tick_sz)?;
    let ft_end = pos.checked_add(ft_len)?;
    if ft_end > data.len() {
        return None;
    }
    let ft_bytes = &data[pos..ft_end];
    pos = ft_end;

    let be_cnt = usize::try_from(read_u32_be(data, pos)?).ok()?;
    pos += 4;
    let mut be_items = Vec::with_capacity(be_cnt.min(64));
    for _ in 0..be_cnt {
        let len = usize::try_from(read_u32_be(data, pos)?).ok()?;
        pos += 4;
        let end = pos.checked_add(len)?;
        if end > data.len() {
            return None;
        }
        be_items.push(&data[pos..end]);
        pos = end;
    }

    let mut read_opt_blob = |bit: u8| -> Option<Option<&'a [u8]>> {
        if (flags & bit) == 0 {
            return Some(None);
        }
        let len = usize::try_from(read_u32_be(data, pos)?).ok()?;
        pos += 4;
        let end = pos.checked_add(len)?;
        if end > data.len() {
            return None;
        }
        let s = &data[pos..end];
        pos = end;
        Some(Some(s))
    };
    let cust = read_opt_blob(16)?;
    let pres = read_opt_blob(32)?;
    let pp = read_opt_blob(64)?;
    if pos != data.len() {
        return None;
    }

    Some(ParsedPchk {
        orig_idx,
        index: chunk.index,
        timestamp: chunk.timestamp,
        hdr: &data[4..31],
        min_y,
        hm_ws,
        hm_mb,
        hm_mbnl,
        sc_n,
        bmodes,
        uniform_raw,
        pal_raw,
        pal_idx,
        biomes,
        blk_lights,
        sky_lights,
        bt_cnt,
        bt_bytes,
        ft_cnt,
        ft_bytes,
        be_items,
        cust,
        pres,
        pp,
    })
}

fn write_blob_dict(blobs: &[Option<&[u8]>], out: &mut Vec<u8>) {
    let mut dict: Vec<&[u8]> = Vec::new();
    let mut map: FxHashMap<&[u8], u32> = FxHashMap::default();
    let mut idxs: Vec<u32> = Vec::new();
    for b in blobs.iter().flatten() {
        let id = *map.entry(b).or_insert_with(|| {
            let next = dict.len() as u32;
            dict.push(b);
            next
        });
        idxs.push(id);
    }
    write_varint_u32(dict.len() as u32, out);
    for item in &dict {
        write_varint_u32(item.len() as u32, out);
        out.extend_from_slice(item);
    }
    for id in idxs {
        write_varint_u32(id, out);
    }
}

fn read_blob_dict<'a>(
    data: &'a [u8],
    pos: &mut usize,
    present_count: usize,
) -> Result<(Vec<&'a [u8]>, Vec<usize>), ChunkReadingError> {
    let dlen = read_varint_u32(data, pos)? as usize;
    if dlen > CHUNK_COUNT {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let mut dict = Vec::with_capacity(dlen);
    for _ in 0..dlen {
        let blen = read_varint_u32(data, pos)? as usize;
        dict.push(read_bytes(data, pos, blen)?);
    }
    let mut idxs = Vec::with_capacity(present_count);
    for _ in 0..present_count {
        let id = read_varint_u32(data, pos)? as usize;
        if id >= dlen {
            return Err(ChunkReadingError::InvalidHeader);
        }
        idxs.push(id);
    }
    Ok((dict, idxs))
}

fn write_pp_blobs(blobs: &[Option<&[u8]>], out: &mut Vec<u8>) {
    for pp in blobs.iter().flatten() {
        let mut parsed = false;
        if pp.len() >= 24
            && pp[0] == 0x0A
            && pp[1] == 0x09
            && pp[2] == 0x00
            && pp[3] == 0x0E
            && &pp[4..18] == b"PostProcessing"
            && pp[18] == 0x09
            && pp[pp.len() - 1] == 0x00
        {
            let outer = u32::from_be_bytes([pp[19], pp[20], pp[21], pp[22]]) as usize;
            let mut p = 23usize;
            let mut ok = outer <= 64;
            let mut lists: Vec<(u8, usize, usize)> = Vec::with_capacity(outer.min(64));
            for _ in 0..outer {
                if !ok || p + 5 > pp.len() - 1 {
                    ok = false;
                    break;
                }
                let etype = pp[p];
                let cnt = u32::from_be_bytes([pp[p + 1], pp[p + 2], pp[p + 3], pp[p + 4]]) as usize;
                p += 5;
                if etype == 0 && cnt == 0 {
                    lists.push((0, 0, p));
                } else if etype == 2 {
                    let end = p.saturating_add(cnt.saturating_mul(2));
                    if end > pp.len() - 1 {
                        ok = false;
                        break;
                    }
                    lists.push((2, cnt, p));
                    p = end;
                } else {
                    ok = false;
                    break;
                }
            }
            if ok && p + 1 == pp.len() {
                out.push(1);
                write_varint_u32(outer as u32, out);
                for (etype, cnt, start) in lists {
                    if etype == 0 {
                        write_varint_u32(0, out);
                    } else {
                        write_varint_u32((cnt as u32) + 1, out);
                        let mut prev = 0i32;
                        for k in 0..cnt {
                            let o = start + k * 2;
                            let val = i32::from(i16::from_be_bytes([pp[o], pp[o + 1]]));
                            let diff = val - prev;
                            prev = val;
                            write_varint_u32(((diff << 1) ^ (diff >> 31)) as u32, out);
                        }
                    }
                }
                parsed = true;
            }
        }
        if !parsed {
            out.push(0);
            write_varint_u32(pp.len() as u32, out);
            out.extend_from_slice(pp);
        }
    }
}

fn read_pp_blobs(
    data: &[u8],
    pos: &mut usize,
    present_count: usize,
) -> Result<Vec<Vec<u8>>, ChunkReadingError> {
    let mut out = Vec::with_capacity(present_count);
    for _ in 0..present_count {
        let mode = read_bytes(data, pos, 1)?[0];
        if mode == 0 {
            let blen = read_varint_u32(data, pos)? as usize;
            out.push(read_bytes(data, pos, blen)?.to_vec());
        } else if mode == 1 {
            let outer = read_varint_u32(data, pos)? as usize;
            if outer > 64 {
                return Err(ChunkReadingError::InvalidHeader);
            }
            let mut buf = Vec::with_capacity(24 + outer * 8);
            buf.extend_from_slice(&[0x0A, 0x09, 0x00, 0x0E]);
            buf.extend_from_slice(b"PostProcessing");
            buf.push(0x09);
            buf.put_u32(outer as u32);
            for _ in 0..outer {
                let code = read_varint_u32(data, pos)?;
                if code == 0 {
                    buf.push(0x00);
                    buf.put_u32(0);
                } else {
                    let cnt = (code - 1) as usize;
                    if cnt > 65_536 {
                        return Err(ChunkReadingError::InvalidHeader);
                    }
                    buf.push(0x02);
                    buf.put_u32(cnt as u32);
                    let mut prev = 0i32;
                    for _ in 0..cnt {
                        let zz = read_varint_u32(data, pos)?;
                        let diff = ((zz >> 1) as i32) ^ -((zz & 1) as i32);
                        prev = prev.wrapping_add(diff);
                        buf.put_i16(prev as i16);
                    }
                }
            }
            buf.push(0x00);
            out.push(buf);
        } else {
            return Err(ChunkReadingError::InvalidHeader);
        }
    }
    Ok(out)
}

#[expect(clippy::too_many_lines)]
pub fn try_encode_v3(chunks: &[V2Chunk]) -> io::Result<Option<Vec<u8>>> {
    if chunks.is_empty() || chunks.len() > CHUNK_COUNT {
        return Ok(None);
    }
    let n = chunks.len();
    let mut parsed = Vec::with_capacity(n);
    let mut seen_slot = [false; CHUNK_COUNT];
    for (orig_idx, chunk) in chunks.iter().enumerate() {
        let Some(p) = parse_pchk(orig_idx, chunk) else {
            return Ok(None);
        };
        let slot = usize::from(p.index & 1023);
        if seen_slot[slot] {
            return Ok(None);
        }
        seen_slot[slot] = true;
        parsed.push(p);
    }
    parsed.sort_unstable_by_key(|p| p.index);
    let has_perm = parsed.iter().enumerate().any(|(i, p)| p.orig_idx != i);

    let mut freqs: FxHashMap<u32, u32> = FxHashMap::default();
    let mut max_sc_n = 0usize;
    let mut total_secs = 0usize;
    for p in &parsed {
        max_sc_n = max_sc_n.max(p.sc_n);
        total_secs += p.sc_n;
        for sidx in 0..p.sc_n {
            if let Some(raw) = p.uniform_raw[sidx] {
                *freqs.entry(raw).or_insert(0) += 4;
            } else {
                for &raw in &p.pal_raw[sidx] {
                    *freqs.entry(raw).or_insert(0) += 1;
                }
            }
        }
    }
    if freqs.len() > 65_534 {
        return Ok(None);
    }
    let mut dict_pairs: Vec<(u32, u32)> = freqs.into_iter().collect();
    dict_pairs.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let dict_raw: Vec<u32> = dict_pairs.iter().map(|&(raw, _)| raw).collect();
    let mut raw_to_dict: FxHashMap<u32, u16> =
        FxHashMap::with_capacity_and_hasher(dict_raw.len(), FxBuildHasher);
    for (i, &raw) in dict_raw.iter().enumerate() {
        raw_to_dict.insert(raw, i as u16);
    }
    let air_raw = Block::AIR.default_state.id.as_u32();
    let st_raw = Block::STONE.default_state.id.as_u32();
    let bed_raw = Block::BEDROCK.default_state.id.as_u32();
    let ds_raw = Block::DEEPSLATE.default_state.id.as_u32();
    let air_d = raw_to_dict.get(&air_raw).copied().unwrap_or(0xFFFF);
    let bed_d = raw_to_dict.get(&bed_raw).copied().unwrap_or(0xFFFF);
    let ds_d = raw_to_dict.get(&ds_raw).copied().unwrap_or(0xFFFF);
    let st_d = raw_to_dict.get(&st_raw).copied().unwrap_or(0xFFFF);
    let dict_cls: Vec<u8> = dict_raw.iter().map(|&raw| state_class(raw)).collect();
    let (op_tbl, em_tbl) = build_light_tables(&dict_raw);
    let (is_ws, is_mb, is_mbnl) = build_heightmap_tables(&dict_raw);

    let mut metas = Vec::with_capacity(n);
    let mut blk_lights = Vec::with_capacity(n);
    let mut sky_lights = Vec::with_capacity(n);
    let mut any_raw_blk = false;
    let mut any_raw_sky = false;

    for p in &mut parsed {
        let mut sec_uniform = Vec::with_capacity(p.sc_n);
        let mut pals = Vec::with_capacity(p.sc_n);
        let mut pal_idx = Vec::with_capacity(p.sc_n);
        let mut sec_dict = Vec::with_capacity(p.sc_n);
        for sidx in 0..p.sc_n {
            if let Some(raw) = p.uniform_raw[sidx] {
                sec_uniform.push(Some(raw_to_dict[&raw]));
                pals.push(Vec::new());
                pal_idx.push(Vec::new());
                sec_dict.push(Vec::new());
            } else {
                let pal: Vec<u16> = p.pal_raw[sidx].iter().map(|raw| raw_to_dict[raw]).collect();
                let indices = p.pal_idx[sidx];
                let mut sd = Vec::with_capacity(4096);
                for &idx in indices {
                    sd.push(pal[usize::from(idx)]);
                }
                sec_uniform.push(None);
                pals.push(pal);
                pal_idx.push(indices.to_vec());
                sec_dict.push(sd);
            }
            if matches!(p.blk_lights[sidx], LightSec::Raw(_)) {
                any_raw_blk = true;
            }
            if matches!(p.sky_lights[sidx], LightSec::Raw(_)) {
                any_raw_sky = true;
            }
        }
        metas.push(ChunkBlockMeta {
            index: p.index,
            min_y: p.min_y,
            sc_n: p.sc_n,
            sec_uniform,
            pals,
            pal_idx,
            sec_dict,
        });
        blk_lights.push(std::mem::take(&mut p.blk_lights));
        sky_lights.push(std::mem::take(&mut p.sky_lights));
    }

    let mut meta = Vec::with_capacity(n * 256);
    write_varint_u32(n as u32, &mut meta);
    meta.push(u8::from(has_perm));
    if has_perm {
        for p in &parsed {
            write_varint_u32(p.orig_idx as u32, &mut meta);
        }
    }

    let mut prev_idx = 0u32;
    for p in &parsed {
        let cur = u32::from(p.index);
        write_varint_u32(cur - prev_idx, &mut meta);
        prev_idx = cur;
    }

    let mut prev_ts = 0i64;
    for p in &parsed {
        let cur = p.timestamp as i64;
        write_zigzag_i64(cur.wrapping_sub(prev_ts), &mut meta);
        prev_ts = cur;
    }

    meta.reserve(27 * n);
    for col in 0..27usize {
        for p in &parsed {
            meta.push(p.hdr[col]);
        }
    }

    write_varint_u32(dict_raw.len() as u32, &mut meta);
    for &raw in &dict_raw {
        write_varint_u32(raw, &mut meta);
    }

    for p in &parsed {
        meta.push(p.sc_n as u8);
    }

    meta.reserve(total_secs);
    for p in &parsed {
        meta.extend_from_slice(&p.bmodes);
    }

    for meta_ch in &metas {
        for &is_uniform in &meta_ch.sec_uniform {
            if let Some(uniform_d) = is_uniform {
                write_varint_u32(u32::from(uniform_d), &mut meta);
            }
        }
    }
    let mut bplens = Vec::with_capacity(total_secs * 2);
    let mut bpals = Vec::with_capacity(total_secs * 6);
    for sidx in 0..max_sc_n {
        let mut prev_pal: &[u16] = &[];
        for meta_ch in &metas {
            if sidx >= meta_ch.sc_n || meta_ch.sec_uniform[sidx].is_some() {
                continue;
            }
            let pal = meta_ch.pals[sidx].as_slice();
            let common = pal
                .iter()
                .zip(prev_pal.iter())
                .take_while(|(a, b)| a == b)
                .count();
            if common == pal.len() && pal.len() == prev_pal.len() {
                write_varint_u32(0, &mut bplens);
            } else {
                write_varint_u32(pal.len() as u32, &mut bplens);
                write_varint_u32(common as u32, &mut bplens);
                for &did in &pal[common..] {
                    write_varint_u32(u32::from(did), &mut bpals);
                }
                prev_pal = pal;
            }
        }
    }
    meta.extend_from_slice(&bplens);
    meta.extend_from_slice(&bpals);

    for p in &parsed {
        for bio in &p.biomes {
            meta.extend_from_slice(bio);
        }
    }

    let mut light_unif = Vec::with_capacity(total_secs);
    for ci in 0..n {
        for sidx in 0..metas[ci].sc_n {
            let bl_code = match blk_lights[ci][sidx] {
                LightSec::None => 0u8,
                LightSec::Uniform(v) => {
                    light_unif.push(v);
                    1u8
                }
                LightSec::Raw(_) => 2u8,
            };
            let sl_code = match sky_lights[ci][sidx] {
                LightSec::None => 0u8,
                LightSec::Uniform(v) => {
                    light_unif.push(v);
                    1u8
                }
                LightSec::Raw(_) => 2u8,
            };
            meta.push(bl_code | (sl_code << 2));
        }
    }
    meta.extend_from_slice(&light_unif);

    let mut hm_masks = Vec::with_capacity(n);
    let mut hm_fallback = Vec::new();
    for (ci, p) in parsed.iter().enumerate() {
        if p.hm_ws.is_none() && p.hm_mb.is_none() && p.hm_mbnl.is_none() {
            hm_masks.push(0);
            continue;
        }
        let (cws, cmb, cmbnl) = compute_heightmaps(
            &is_ws,
            &is_mb,
            &is_mbnl,
            &metas[ci].sec_dict,
            &metas[ci].sec_uniform,
        );
        let mut mask = 0u8;
        if let Some(raw) = p.hm_ws {
            if raw == cws.as_slice() {
                mask |= 1;
            } else {
                hm_fallback.extend_from_slice(raw);
            }
        }
        if let Some(raw) = p.hm_mb {
            if raw == cmb.as_slice() {
                mask |= 2;
            } else {
                hm_fallback.extend_from_slice(raw);
            }
        }
        if let Some(raw) = p.hm_mbnl {
            if raw == cmbnl.as_slice() {
                mask |= 4;
            } else {
                hm_fallback.extend_from_slice(raw);
            }
        }
        hm_masks.push(mask);
    }
    meta.extend_from_slice(&hm_masks);
    meta.extend_from_slice(&hm_fallback);

    let cust_blobs: Vec<Option<&[u8]>> = parsed.iter().map(|p| p.cust).collect();
    let pres_blobs: Vec<Option<&[u8]>> = parsed.iter().map(|p| p.pres).collect();
    let pp_blobs: Vec<Option<&[u8]>> = parsed.iter().map(|p| p.pp).collect();
    write_blob_dict(&cust_blobs, &mut meta);
    write_blob_dict(&pres_blobs, &mut meta);
    write_pp_blobs(&pp_blobs, &mut meta);

    for p in &parsed {
        write_varint_u32(p.bt_cnt, &mut meta);
        meta.extend_from_slice(p.bt_bytes);
    }
    for p in &parsed {
        write_varint_u32(p.ft_cnt, &mut meta);
        meta.extend_from_slice(p.ft_bytes);
    }
    for p in &parsed {
        write_varint_u32(p.be_items.len() as u32, &mut meta);
        for item in &p.be_items {
            write_varint_u32(item.len() as u32, &mut meta);
            meta.extend_from_slice(item);
        }
    }

    let mut meta_zstd = Vec::new();
    chunk_zstd::compress_append_compact(&meta, &mut meta_zstd).map_err(io::Error::other)?;
    let blocks_rc = encode_blocks(&metas, &dict_cls, air_d, bed_d, ds_d, st_d);
    let sky_rc = if any_raw_sky {
        encode_light(&metas, &sky_lights, &op_tbl, &em_tbl, true)
    } else {
        Vec::new()
    };
    let blk_rc = if any_raw_blk {
        encode_light(&metas, &blk_lights, &op_tbl, &em_tbl, false)
    } else {
        Vec::new()
    };

    let mut body =
        Vec::with_capacity(20 + meta_zstd.len() + blocks_rc.len() + sky_rc.len() + blk_rc.len());
    body.put_u32(meta.len() as u32);
    body.put_u32(meta_zstd.len() as u32);
    body.put_u32(blocks_rc.len() as u32);
    body.put_u32(sky_rc.len() as u32);
    body.put_u32(blk_rc.len() as u32);
    body.extend_from_slice(&meta_zstd);
    body.extend_from_slice(&blocks_rc);
    body.extend_from_slice(&sky_rc);
    body.extend_from_slice(&blk_rc);
    Ok(Some(body))
}

#[expect(clippy::too_many_lines)]
pub fn decode_v3(chunk_count: usize, body: &[u8]) -> Result<Vec<V2Chunk>, ChunkReadingError> {
    if body.len() < 20 || chunk_count == 0 || chunk_count > CHUNK_COUNT {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let meta_uncomp_len = read_u32_be(body, 0).ok_or(ChunkReadingError::InvalidHeader)? as usize;
    let meta_zstd_len = read_u32_be(body, 4).ok_or(ChunkReadingError::InvalidHeader)? as usize;
    let blocks_rc_len = read_u32_be(body, 8).ok_or(ChunkReadingError::InvalidHeader)? as usize;
    let sky_rc_len = read_u32_be(body, 12).ok_or(ChunkReadingError::InvalidHeader)? as usize;
    let blk_rc_len = read_u32_be(body, 16).ok_or(ChunkReadingError::InvalidHeader)? as usize;
    if meta_uncomp_len > MAX_UNCOMPRESSED_META {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let meta_end = 20usize
        .checked_add(meta_zstd_len)
        .filter(|&e| e <= body.len())
        .ok_or(ChunkReadingError::InvalidHeader)?;
    let blocks_end = meta_end
        .checked_add(blocks_rc_len)
        .filter(|&e| e <= body.len())
        .ok_or(ChunkReadingError::InvalidHeader)?;
    let sky_end = blocks_end
        .checked_add(sky_rc_len)
        .filter(|&e| e <= body.len())
        .ok_or(ChunkReadingError::InvalidHeader)?;
    let blk_end = sky_end
        .checked_add(blk_rc_len)
        .filter(|&e| e == body.len())
        .ok_or(ChunkReadingError::InvalidHeader)?;

    let meta_zstd = &body[20..meta_end];
    let blocks_rc = &body[meta_end..blocks_end];
    let sky_rc = &body[blocks_end..sky_end];
    let blk_rc = &body[sky_end..blk_end];

    let meta = zrip::decompress_with_limit(meta_zstd, meta_uncomp_len)
        .map_err(|e| ChunkReadingError::IoError(io::Error::other(e)))?;
    if meta.len() != meta_uncomp_len {
        return Err(ChunkReadingError::InvalidHeader);
    }

    let mut pos = 0usize;
    let n = read_varint_u32(&meta, &mut pos)? as usize;
    if n != chunk_count || n == 0 || n > CHUNK_COUNT {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let has_perm = read_bytes(&meta, &mut pos, 1)?[0];
    let mut perm = Vec::new();
    if has_perm == 1 {
        perm.reserve(n);
        let mut seen = vec![false; n];
        for _ in 0..n {
            let orig = read_varint_u32(&meta, &mut pos)? as usize;
            if orig >= n || seen[orig] {
                return Err(ChunkReadingError::InvalidHeader);
            }
            seen[orig] = true;
            perm.push(orig);
        }
    } else if has_perm != 0 {
        return Err(ChunkReadingError::InvalidHeader);
    }

    let mut indices = Vec::with_capacity(n);
    let mut prev_idx = 0u32;
    for _ in 0..n {
        let delta = read_varint_u32(&meta, &mut pos)?;
        prev_idx = prev_idx
            .checked_add(delta)
            .ok_or(ChunkReadingError::InvalidHeader)?;
        let idx_u16 = u16::try_from(prev_idx).map_err(|_| ChunkReadingError::InvalidHeader)?;
        indices.push(idx_u16);
    }

    let mut timestamps = Vec::with_capacity(n);
    let mut prev_ts = 0i64;
    for _ in 0..n {
        let delta = read_zigzag_i64(&meta, &mut pos)?;
        prev_ts = prev_ts.wrapping_add(delta);
        timestamps.push(prev_ts as u64);
    }

    let hdr_bytes = read_bytes(&meta, &mut pos, 27 * n)?;
    let mut hdrs = vec![[0u8; 27]; n];
    for (col, col_slice) in hdr_bytes.chunks_exact(n).enumerate() {
        for (hdr, &b) in hdrs.iter_mut().zip(col_slice) {
            hdr[col] = b;
        }
    }

    let dict_len = read_varint_u32(&meta, &mut pos)? as usize;
    if dict_len > 65_534 {
        return Err(ChunkReadingError::InvalidHeader);
    }
    let mut dict_raw = Vec::with_capacity(dict_len);
    for _ in 0..dict_len {
        dict_raw.push(read_varint_u32(&meta, &mut pos)?);
    }
    let mut air_d = 0xFFFFu16;
    let mut bed_d = 0xFFFFu16;
    let mut ds_d = 0xFFFFu16;
    let mut st_d = 0xFFFFu16;
    let air_raw = Block::AIR.default_state.id.as_u32();
    let st_raw = Block::STONE.default_state.id.as_u32();
    let bed_raw = Block::BEDROCK.default_state.id.as_u32();
    let ds_raw = Block::DEEPSLATE.default_state.id.as_u32();
    for (i, &raw) in dict_raw.iter().enumerate() {
        let di = i as u16;
        if raw == air_raw {
            air_d = di;
        } else if raw == st_raw {
            st_d = di;
        } else if raw == bed_raw {
            bed_d = di;
        } else if raw == ds_raw {
            ds_d = di;
        }
    }
    let dict_cls: Vec<u8> = dict_raw.iter().map(|&raw| state_class(raw)).collect();
    let (op_tbl, em_tbl) = build_light_tables(&dict_raw);
    let (is_ws, is_mb, is_mbnl) = build_heightmap_tables(&dict_raw);

    let sc_bytes = read_bytes(&meta, &mut pos, n)?;
    let mut sc_counts = Vec::with_capacity(n);
    let mut total_secs = 0usize;
    let mut max_sc_n = 0usize;
    for &b in sc_bytes {
        let sc_n = usize::from(b);
        if sc_n == 0 || sc_n > 64 {
            return Err(ChunkReadingError::InvalidHeader);
        }
        sc_counts.push(sc_n);
        total_secs += sc_n;
        max_sc_n = max_sc_n.max(sc_n);
    }

    let bmodes_flat = read_bytes(&meta, &mut pos, total_secs)?;
    let mut metas = Vec::with_capacity(n);
    let mut bmode_chunks = Vec::with_capacity(n);
    let mut bpos = 0usize;
    let mut pal_sec_coords: Vec<(usize, usize)> = Vec::new();
    for ci in 0..n {
        let sc_n = sc_counts[ci];
        let bms = &bmodes_flat[bpos..bpos + sc_n];
        bpos += sc_n;
        let min_y = i32::from_be_bytes([hdrs[ci][13], hdrs[ci][14], hdrs[ci][15], hdrs[ci][16]]);
        let mut sec_uniform = Vec::with_capacity(sc_n);
        let mut pals = Vec::with_capacity(sc_n);
        let mut pal_idx = Vec::with_capacity(sc_n);
        let mut sec_dict = Vec::with_capacity(sc_n);
        for (sidx, &bm) in bms.iter().enumerate() {
            match bm {
                0 | 3 => {
                    let hd = read_varint_u32(&meta, &mut pos)? as usize;
                    if hd >= dict_len {
                        return Err(ChunkReadingError::InvalidHeader);
                    }
                    sec_uniform.push(Some(hd as u16));
                    pals.push(Vec::new());
                    pal_idx.push(Vec::new());
                    sec_dict.push(Vec::new());
                }
                1 | 4 => {
                    sec_uniform.push(None);
                    pals.push(Vec::new());
                    pal_idx.push(Vec::new());
                    sec_dict.push(Vec::new());
                    pal_sec_coords.push((ci, sidx));
                }
                _ => return Err(ChunkReadingError::InvalidHeader),
            }
        }
        bmode_chunks.push(bms);
        metas.push(ChunkBlockMeta {
            index: indices[ci],
            min_y,
            sc_n,
            sec_uniform,
            pals,
            pal_idx,
            sec_dict,
        });
    }

    let mut sec_pal_coords: Vec<(usize, usize)> = Vec::with_capacity(pal_sec_coords.len());
    for sidx in 0..max_sc_n {
        for (ci, meta_ch) in metas.iter().enumerate() {
            if sidx < meta_ch.sc_n && meta_ch.sec_uniform[sidx].is_none() {
                sec_pal_coords.push((ci, sidx));
            }
        }
    }
    let mut pal_specs: Vec<(usize, usize)> = Vec::with_capacity(sec_pal_coords.len());
    for _ in 0..sec_pal_coords.len() {
        let plen = read_varint_u32(&meta, &mut pos)? as usize;
        if plen > 256 {
            return Err(ChunkReadingError::InvalidHeader);
        }
        if plen == 0 {
            pal_specs.push((0, 0));
        } else {
            let common = read_varint_u32(&meta, &mut pos)? as usize;
            if common > plen {
                return Err(ChunkReadingError::InvalidHeader);
            }
            pal_specs.push((plen, common));
        }
    }
    let mut prev_pal: Vec<u16> = Vec::new();
    let mut prev_sidx = usize::MAX;
    for (&(ci, sidx), &(plen, common)) in sec_pal_coords.iter().zip(pal_specs.iter()) {
        if sidx != prev_sidx {
            prev_pal.clear();
            prev_sidx = sidx;
        }
        if plen == 0 {
            if prev_pal.is_empty() {
                return Err(ChunkReadingError::InvalidHeader);
            }
            metas[ci].pals[sidx].clone_from(&prev_pal);
        } else {
            if common > prev_pal.len() {
                return Err(ChunkReadingError::InvalidHeader);
            }
            let mut pal = Vec::with_capacity(plen);
            pal.extend_from_slice(&prev_pal[..common]);
            for _ in common..plen {
                let did = read_varint_u32(&meta, &mut pos)? as usize;
                if did >= dict_len {
                    return Err(ChunkReadingError::InvalidHeader);
                }
                pal.push(did as u16);
            }
            prev_pal.clone_from(&pal);
            metas[ci].pals[sidx] = pal;
        }
    }

    let mut biomes: Vec<Vec<&[u8]>> = Vec::with_capacity(n);
    for &sc_n in &sc_counts {
        let mut ch_bio = Vec::with_capacity(sc_n);
        for _ in 0..sc_n {
            let blen = parse_biome_len(&meta, pos).ok_or(ChunkReadingError::InvalidHeader)?;
            ch_bio.push(&meta[pos..pos + blen]);
            pos += blen;
        }
        biomes.push(ch_bio);
    }

    let light_meta = read_bytes(&meta, &mut pos, total_secs)?;
    let mut unif_cnt = 0usize;
    for &lm in light_meta {
        if (lm & 3) == 1 {
            unif_cnt += 1;
        }
        if ((lm >> 2) & 3) == 1 {
            unif_cnt += 1;
        }
    }
    let light_unif = read_bytes(&meta, &mut pos, unif_cnt)?;
    let mut blk_lights = Vec::with_capacity(n);
    let mut sky_lights = Vec::with_capacity(n);
    let mut any_raw_blk = false;
    let mut any_raw_sky = false;
    let mut lpos = 0usize;
    let mut upos = 0usize;
    for &sc_n in &sc_counts {
        let mut ch_bl = Vec::with_capacity(sc_n);
        let mut ch_sl = Vec::with_capacity(sc_n);
        for _ in 0..sc_n {
            let lm = light_meta[lpos];
            lpos += 1;
            let bl = match lm & 3 {
                0 => LightSec::None,
                1 => {
                    let v = light_unif[upos];
                    upos += 1;
                    LightSec::Uniform(v)
                }
                2 => {
                    any_raw_blk = true;
                    LightSec::Raw(Vec::new())
                }
                _ => return Err(ChunkReadingError::InvalidHeader),
            };
            let sl = match (lm >> 2) & 3 {
                0 => LightSec::None,
                1 => {
                    let v = light_unif[upos];
                    upos += 1;
                    LightSec::Uniform(v)
                }
                2 => {
                    any_raw_sky = true;
                    LightSec::Raw(Vec::new())
                }
                _ => return Err(ChunkReadingError::InvalidHeader),
            };
            ch_bl.push(bl);
            ch_sl.push(sl);
        }
        blk_lights.push(ch_bl);
        sky_lights.push(ch_sl);
    }

    let hm_masks = read_bytes(&meta, &mut pos, n)?;
    let mut hm_fb_cnt = 0usize;
    let mut cust_cnt = 0usize;
    let mut pres_cnt = 0usize;
    let mut pp_cnt = 0usize;
    for ci in 0..n {
        let flags = hdrs[ci][18];
        let mask = hm_masks[ci];
        if (flags & 2) != 0 && (mask & 1) == 0 {
            hm_fb_cnt += 1;
        }
        if (flags & 4) != 0 && (mask & 2) == 0 {
            hm_fb_cnt += 1;
        }
        if (flags & 8) != 0 && (mask & 4) == 0 {
            hm_fb_cnt += 1;
        }
        if (flags & 16) != 0 {
            cust_cnt += 1;
        }
        if (flags & 32) != 0 {
            pres_cnt += 1;
        }
        if (flags & 64) != 0 {
            pp_cnt += 1;
        }
    }
    let hm_fallback = read_bytes(&meta, &mut pos, hm_fb_cnt * 296)?;
    let (cust_dict, cust_idxs) = read_blob_dict(&meta, &mut pos, cust_cnt)?;
    let (pres_dict, pres_idxs) = read_blob_dict(&meta, &mut pos, pres_cnt)?;
    let pp_list = read_pp_blobs(&meta, &mut pos, pp_cnt)?;

    let mut bt_list = Vec::with_capacity(n);
    for hdr in &hdrs {
        let tick_sz = match hdr[0] {
            1 => 16usize,
            2 => 19usize,
            _ => return Err(ChunkReadingError::InvalidHeader),
        };
        let cnt = read_varint_u32(&meta, &mut pos)?;
        let len = (cnt as usize)
            .checked_mul(tick_sz)
            .ok_or(ChunkReadingError::InvalidHeader)?;
        bt_list.push((cnt, read_bytes(&meta, &mut pos, len)?));
    }
    let mut ft_list = Vec::with_capacity(n);
    for hdr in &hdrs {
        let tick_sz = if hdr[0] == 2 { 19usize } else { 16usize };
        let cnt = read_varint_u32(&meta, &mut pos)?;
        let len = (cnt as usize)
            .checked_mul(tick_sz)
            .ok_or(ChunkReadingError::InvalidHeader)?;
        ft_list.push((cnt, read_bytes(&meta, &mut pos, len)?));
    }
    let mut be_list = Vec::with_capacity(n);
    for _ in 0..n {
        let cnt = read_varint_u32(&meta, &mut pos)? as usize;
        let mut items = Vec::with_capacity(cnt.min(64));
        for _ in 0..cnt {
            let blen = read_varint_u32(&meta, &mut pos)? as usize;
            items.push(read_bytes(&meta, &mut pos, blen)?);
        }
        be_list.push(items);
    }
    if pos != meta.len() {
        return Err(ChunkReadingError::InvalidHeader);
    }

    decode_blocks(blocks_rc, &mut metas, &dict_cls, air_d, bed_d, ds_d, st_d)?;
    if any_raw_sky {
        decode_light(sky_rc, &metas, &mut sky_lights, &op_tbl, &em_tbl, true);
    }
    if any_raw_blk {
        decode_light(blk_rc, &metas, &mut blk_lights, &op_tbl, &em_tbl, false);
    }

    let mut hm_fb_off = 0usize;
    let mut cust_pos = 0usize;
    let mut pres_pos = 0usize;
    let mut pp_pos = 0usize;
    let mut sorted_out = Vec::with_capacity(n);
    for ci in 0..n {
        let flags = hdrs[ci][18];
        let mask = hm_masks[ci];
        let sc_n = metas[ci].sc_n;
        let mut out = Vec::with_capacity(4096 + sc_n * 256);
        out.extend_from_slice(b"PCHK");
        out.extend_from_slice(&hdrs[ci]);

        if (flags & (2 | 4 | 8)) != 0 {
            let computed = ((mask & 7) != 0).then(|| {
                compute_heightmaps(
                    &is_ws,
                    &is_mb,
                    &is_mbnl,
                    &metas[ci].sec_dict,
                    &metas[ci].sec_uniform,
                )
            });
            if (flags & 2) != 0 {
                if let (true, Some((cws, _, _))) = ((mask & 1) != 0, &computed) {
                    out.extend_from_slice(cws);
                } else {
                    out.extend_from_slice(&hm_fallback[hm_fb_off..hm_fb_off + 296]);
                    hm_fb_off += 296;
                }
            }
            if (flags & 4) != 0 {
                if let (true, Some((_, cmb, _))) = ((mask & 2) != 0, &computed) {
                    out.extend_from_slice(cmb);
                } else {
                    out.extend_from_slice(&hm_fallback[hm_fb_off..hm_fb_off + 296]);
                    hm_fb_off += 296;
                }
            }
            if (flags & 8) != 0 {
                if let (true, Some((_, _, cmbnl))) = ((mask & 4) != 0, &computed) {
                    out.extend_from_slice(cmbnl);
                } else {
                    out.extend_from_slice(&hm_fallback[hm_fb_off..hm_fb_off + 296]);
                    hm_fb_off += 296;
                }
            }
        }

        out.put_u16(sc_n as u16);
        for sidx in 0..sc_n {
            let bm = bmode_chunks[ci][sidx];
            out.push(bm);
            let bw = if bm >= 3 { 4usize } else { 2usize };
            if let Some(uniform_d) = metas[ci].sec_uniform[sidx] {
                let raw = dict_raw[usize::from(uniform_d)];
                if bw == 4 {
                    out.put_u32(raw);
                } else {
                    out.put_u16(raw as u16);
                }
            } else {
                let pal = &metas[ci].pals[sidx];
                let indices = &metas[ci].pal_idx[sidx];
                let mut hist = [0u16; 256];
                for &idx in indices {
                    hist[usize::from(idx)] += 1;
                }
                out.put_u16(pal.len() as u16);
                for (k, &did) in pal.iter().enumerate() {
                    let raw = dict_raw[usize::from(did)];
                    if bw == 4 {
                        out.put_u32(raw);
                    } else {
                        out.put_u16(raw as u16);
                    }
                    out.put_u16(hist[k]);
                }
                out.extend_from_slice(indices);
            }
            out.extend_from_slice(biomes[ci][sidx]);
            let bl = &blk_lights[ci][sidx];
            let sl = &sky_lights[ci][sidx];
            let lf = u8::from(!matches!(bl, LightSec::None))
                | (u8::from(!matches!(sl, LightSec::None)) << 1);
            out.push(lf);
            pack_light_sec(bl, &mut out);
            pack_light_sec(sl, &mut out);
        }

        let (bt_cnt, bt_bytes) = bt_list[ci];
        out.put_u32(bt_cnt);
        out.extend_from_slice(bt_bytes);
        let (ft_cnt, ft_bytes) = ft_list[ci];
        out.put_u32(ft_cnt);
        out.extend_from_slice(ft_bytes);
        let bes = &be_list[ci];
        out.put_u32(bes.len() as u32);
        for item in bes {
            out.put_u32(item.len() as u32);
            out.extend_from_slice(item);
        }
        if (flags & 16) != 0 {
            let b = cust_dict[cust_idxs[cust_pos]];
            cust_pos += 1;
            out.put_u32(b.len() as u32);
            out.extend_from_slice(b);
        }
        if (flags & 32) != 0 {
            let b = pres_dict[pres_idxs[pres_pos]];
            pres_pos += 1;
            out.put_u32(b.len() as u32);
            out.extend_from_slice(b);
        }
        if (flags & 64) != 0 {
            let b = &pp_list[pp_pos];
            pp_pos += 1;
            out.put_u32(b.len() as u32);
            out.extend_from_slice(b);
        }

        sorted_out.push(V2Chunk {
            index: indices[ci],
            timestamp: timestamps[ci],
            payload: Bytes::from(out),
        });
    }

    if has_perm == 0 {
        return Ok(sorted_out);
    }
    let mut restored: Vec<Option<V2Chunk>> = (0..n).map(|_| None).collect();
    for (ci, chunk) in sorted_out.into_iter().enumerate() {
        restored[perm[ci]] = Some(chunk);
    }
    restored
        .into_iter()
        .map(|slot| slot.ok_or(ChunkReadingError::InvalidHeader))
        .collect()
}
