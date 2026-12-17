//! Compact negotiated chunk-and-light wire encoding (`moddedmc:compact_chunk`, v4).
//!
//! Encodes an entire chunk batch in one payload using:
//! - a shared batch block-state dictionary (deduplicated vanilla carriers),
//! - one continuous 106-context adaptive range coder across all chunks in the batch
//!   (64 3D-neighbor block contexts + 6 excluded-MTF literal-rank contexts + 36 light
//!   residual/direct contexts) with pre-warmed run/zero priors,
//! - zero-byte heightmaps and section block/fluid counts (recomputed on the client),
//! - vertical biome section deduplication (`0xFF` repeat tag),
//! - deterministic intra-chunk 6-neighbor sky-light and block-light BFS prediction
//!   (`mode = 3` exact match = 1 byte, `mode = 4` lossless residual).
//!
//! The companion decodes each chunk in the batch into an identical vanilla
//! `ClientboundLevelChunkWithLightPacket`.

use pumpkin_data::BlockStateId;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::{
    codec::var_int::VarInt,
    java::client::play::CCustomPayload,
    ser::{NetworkWriteExt, WritingError},
};
use pumpkin_util::{
    math::{position::get_local_cord, vector3::Vector3},
    version::JavaMinecraftVersion,
};
use std::cell::RefCell;

use pumpkin_world::chunk::{
    ChunkData,
    format::LightContainer,
    palette::{NetworkBlockUnpack, NetworkPalette},
};
use rustc_hash::FxHashMap;

use super::{
    chunk_data::{util::write_compound_nbt, v1_18::block_entity_client_nbt},
    logical_shapes::{self, SectionSnapshot},
};

pub const CAPABILITY: u32 = 1024;
pub const CHANNEL: &str = "moddedmc:compact_chunk";
const VERSION: u8 = 4;
const BIOME_REPEAT_TAG: u8 = 0xFF;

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

/// Bit-exact reciprocal table for `range / tot` over `tot <= 16_016` (`2^46` shift).
const RECIP_46_LEN: usize = 16_017;
static RECIP_46: [u64; RECIP_46_LEN] = {
    let mut table = [0u64; RECIP_46_LEN];
    let mut d = 1usize;
    while d < RECIP_46_LEN {
        table[d] = (1u64 << 46).div_ceil(d as u64);
        d += 1;
    }
    table
};

#[inline]
fn div_range_by_total(range: u32, tot: usize) -> u32 {
    if tot < RECIP_46_LEN {
        ((u128::from(range) * u128::from(RECIP_46[tot])) >> 46) as u32
    } else {
        range / (tot as u32)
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
            if (8..32).contains(&ctx) || (CTX_LIGHT_ZERO_BASE..CTX_LIGHT_NZ_BASE).contains(&ctx) {
                freqs[ctx][0] = 16;
                totals[ctx] = 17;
            } else {
                totals[ctx] = a as u16;
            }
        }
        Self { freqs, totals }
    }

    #[cold]
    #[inline(never)]
    fn rescale(&mut self, ctx: usize) {
        let a = ctx_arity(ctx);
        let mut sum = 0u16;
        for slot in self.freqs[ctx].iter_mut().take(a) {
            *slot = (*slot + 1) >> 1;
            sum += *slot;
        }
        self.totals[ctx] = sum;
    }

    #[inline]
    fn update(&mut self, ctx: usize, sym: usize) {
        self.freqs[ctx][sym] += 16;
        self.totals[ctx] += 16;
        if self.totals[ctx] > 16_000 {
            self.rescale(ctx);
        }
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
            out: Vec::with_capacity(2048),
            model: RangeModel::new(),
        }
    }

    #[cold]
    #[inline(never)]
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
    fn encode_zero(&mut self, ctx: usize) {
        let tot = usize::from(self.model.totals[ctx]);
        let step = div_range_by_total(self.range, tot);
        self.range = u32::from(self.model.freqs[ctx][0]) * step;
        while self.range < 0x0100_0000 {
            self.range <<= 8;
            self.shift_low();
        }
        self.model.update(ctx, 0);
    }

    #[inline]
    fn encode_one(&mut self, ctx: usize) {
        let tot = usize::from(self.model.totals[ctx]);
        let step = div_range_by_total(self.range, tot);
        let row = &self.model.freqs[ctx];
        self.low += u64::from(row[0]) * u64::from(step);
        self.range = u32::from(row[1]) * step;
        while self.range < 0x0100_0000 {
            self.range <<= 8;
            self.shift_low();
        }
        self.model.update(ctx, 1);
    }

    #[inline]
    fn encode(&mut self, ctx: usize, sym: usize) {
        let tot = usize::from(self.model.totals[ctx]);
        let step = div_range_by_total(self.range, tot);
        let row = &self.model.freqs[ctx];
        let cum = match sym {
            0 => 0u32,
            1 => u32::from(row[0]),
            2 => u32::from(row[0]) + u32::from(row[1]),
            _ => {
                let mut acc = 0u32;
                for &freq in row.iter().take(sym) {
                    acc += u32::from(freq);
                }
                acc
            }
        };
        self.low += u64::from(cum) * u64::from(step);
        self.range = u32::from(row[sym]) * step;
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

fn unpack_longs_i64(longs: &[i64], count: usize, bits: u8) -> Vec<u16> {
    let per_long = 64 / usize::from(bits);
    let mask = (1u64 << bits) - 1;
    let mut out = vec![0u16; count];
    let mut idx = 0usize;
    for &raw in longs {
        let mut val = raw as u64;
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

fn deduplicate_palette_u8(
    palette: &[u16],
    indices: &mut [u8; 4096],
    seen: &mut FxHashMap<u16, u8>,
    palette_slab: &mut Vec<u16>,
) -> (u32, u16) {
    let start = palette_slab.len();
    let mut remap = [0u8; 256];
    let mut changed = false;

    if palette.len() <= 24 {
        for (old_idx, &state_id) in palette.iter().enumerate() {
            let pos = palette_slab[start..].iter().position(|&id| id == state_id);
            let new_idx = pos.map_or_else(
                || {
                    let idx = (palette_slab.len() - start) as u8;
                    palette_slab.push(state_id);
                    idx
                },
                |pos| pos as u8,
            );
            if usize::from(new_idx) != old_idx {
                changed = true;
            }
            remap[old_idx] = new_idx;
        }
    } else {
        seen.clear();
        for (old_idx, &state_id) in palette.iter().enumerate() {
            let new_idx = *seen.entry(state_id).or_insert_with(|| {
                let idx = (palette_slab.len() - start) as u8;
                palette_slab.push(state_id);
                idx
            });
            if usize::from(new_idx) != old_idx {
                changed = true;
            }
            remap[old_idx] = new_idx;
        }
    }

    if changed {
        for slot in indices.iter_mut() {
            *slot = remap[usize::from(*slot)];
        }
    }
    (start as u32, (palette_slab.len() - start) as u16)
}

#[expect(clippy::too_many_lines)]
fn encode_block_section(
    vals: &[u8; 4096],
    palette_len: usize,
    rc: &mut RangeEncoder,
    literal_escapes: &mut Vec<u8>,
) {
    let mut mtf = [0u8; 256];
    for (i, slot) in mtf.iter_mut().enumerate().take(palette_len) {
        *slot = i as u8;
    }
    let mtf_slice = &mut mtf[..palette_len];
    let mut is_lit = [0u8; 4096];
    let mut run = 0u32;
    let mut prev_rank_nz = 0usize;

    for y in 0..16 {
        let y_off = y << 8;
        for z in 0..16 {
            let yz_off = y_off | (z << 4);
            for x in 0..16 {
                let i = yz_off | x;
                let v = i32::from(vals[i]);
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

                if l == b && l == d {
                    let rb = match run {
                        0 => 0,
                        1 => 1,
                        2..=7 => 2,
                        _ => 3,
                    };
                    let c = sub | (rb << 3);
                    if v == l {
                        run += 1;
                        rc.encode_zero(c);
                        continue;
                    }
                    is_lit[i] = 1;
                    run = 0;
                    rc.encode_one(c);
                } else {
                    run = 0;
                    let lit = if l == b {
                        let c = 32 + sub;
                        if v == l {
                            rc.encode_zero(c);
                            false
                        } else if v == d {
                            rc.encode_one(c);
                            false
                        } else {
                            rc.encode(c, 2);
                            true
                        }
                    } else if l == d {
                        let c = 40 + sub;
                        if v == l {
                            rc.encode_zero(c);
                            false
                        } else if v == b {
                            rc.encode_one(c);
                            false
                        } else {
                            rc.encode(c, 2);
                            true
                        }
                    } else if b == d {
                        let c = 48 + sub;
                        if v == l {
                            rc.encode_zero(c);
                            false
                        } else if v == b {
                            rc.encode_one(c);
                            false
                        } else {
                            rc.encode(c, 2);
                            true
                        }
                    } else {
                        let c = 56 + sub;
                        if v == l {
                            rc.encode_zero(c);
                            false
                        } else if v == b {
                            rc.encode_one(c);
                            false
                        } else if v == d {
                            rc.encode(c, 2);
                            false
                        } else {
                            rc.encode(c, 3);
                            true
                        }
                    };
                    if !lit {
                        continue;
                    }
                    is_lit[i] = 1;
                }

                let target = vals[i];
                let excluded = usize::from(l >= 0)
                    + usize::from(b >= 0 && b != l)
                    + usize::from(d >= 0 && d != l && d != b);
                let avail = palette_len.saturating_sub(excluded);
                let mut rank = 0usize;
                let mut adj_rank = 0usize;
                for (pos, &item) in mtf_slice.iter().enumerate() {
                    let it = i32::from(item);
                    if it == l || it == b || it == d {
                        continue;
                    }
                    if item == target {
                        rank = pos;
                        break;
                    }
                    adj_rank += 1;
                }
                if rank > 0 {
                    mtf_slice.copy_within(0..rank, 1);
                    mtf_slice[0] = target;
                }
                if avail > 1 {
                    if avail == 2 {
                        if adj_rank == 0 {
                            rc.encode_zero(CTX_LIT2_BASE + prev_rank_nz);
                        } else {
                            rc.encode_one(CTX_LIT2_BASE + prev_rank_nz);
                        }
                    } else if avail == 3 {
                        rc.encode(CTX_LIT3_BASE + prev_rank_nz, adj_rank);
                    } else if adj_rank < 15 {
                        rc.encode(CTX_LIT_BASE + prev_rank_nz, adj_rank);
                    } else {
                        rc.encode(CTX_LIT_BASE + prev_rank_nz, 15);
                        literal_escapes.push(adj_rank as u8);
                    }
                    prev_rank_nz = usize::from(adj_rank != 0);
                }
            }
        }
    }
}

/// Encodes a 4,096-nibble light array directly with 36-context 3-neighbor prediction.
fn encode_light_nibbles(nibs: &[u8; 4096], sky: bool, rc: &mut RangeEncoder) {
    let sky_bit = usize::from(sky);
    let mut zero_run = 0u32;
    for step in 0..4096 {
        let y_scan = step >> 8;
        let y = if sky { 15 - y_scan } else { y_scan };
        let z = (step >> 4) & 15;
        let x = step & 15;
        let i = (y << 8) | (z << 4) | x;
        let l = if x > 0 {
            nibs[i - 1]
        } else if z > 0 {
            nibs[i - 16]
        } else if y_scan > 0 {
            nibs[if sky { i + 256 } else { i - 256 }]
        } else {
            0
        };
        let b = if z > 0 { nibs[i - 16] } else { l };
        let d = if y_scan > 0 {
            nibs[if sky { i + 256 } else { i - 256 }]
        } else {
            l
        };
        let all_eq = usize::from(l == b && l == d);
        let pred = if all_eq != 0 {
            l
        } else if sky {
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
        let zctx = CTX_LIGHT_ZERO_BASE | (sky_bit << 4) | (all_eq << 3) | (extreme << 2) | rb;
        if delta == 0 {
            rc.encode_zero(zctx);
            zero_run += 1;
        } else {
            rc.encode_one(zctx);
            rc.encode(CTX_LIGHT_NZ_BASE | (sky_bit << 1) | all_eq, delta - 1);
            zero_run = 0;
        }
    }
}

fn encode_light_residual_dir<const SKY: bool>(res: &[u8; 4096], rc: &mut RangeEncoder) {
    let sky_bit = usize::from(SKY);
    let mut zero_run = 0u32;
    for y_scan in 0..16 {
        let y = if SKY { 15 - y_scan } else { y_scan };
        let y_off = y << 8;
        for z in 0..16 {
            let yz_off = y_off | (z << 4);
            let z_border = usize::from(z == 0 || z == 15);
            for x in 0..16 {
                let i = yz_off | x;
                let prev_nz = usize::from(
                    (x > 0 && res[i - 1] != 0)
                        || (z > 0 && res[i - 16] != 0)
                        || (y_scan > 0 && res[if SKY { i + 256 } else { i - 256 }] != 0),
                );
                let border = z_border | usize::from(x == 0 || x == 15);
                let rb = match zero_run {
                    0 => 0,
                    1..=3 => 1,
                    4..=15 => 2,
                    _ => 3,
                };
                let zctx =
                    CTX_LIGHT_ZERO_BASE | (sky_bit << 4) | (prev_nz << 3) | (border << 2) | rb;
                let d = usize::from(res[i] & 0xF);
                if d == 0 {
                    rc.encode_zero(zctx);
                    zero_run += 1;
                } else {
                    rc.encode_one(zctx);
                    rc.encode(CTX_LIGHT_NZ_BASE | (sky_bit << 1) | prev_nz, d - 1);
                    zero_run = 0;
                }
            }
        }
    }
}

#[inline]
fn encode_light_residual(res: &[u8; 4096], sky: bool, rc: &mut RangeEncoder) {
    if sky {
        encode_light_residual_dir::<true>(res, rc);
    } else {
        encode_light_residual_dir::<false>(res, rc);
    }
}

enum SectionBlocks {
    Uniform(u16),
    Paletted {
        pal_start: u32,
        pal_len: u16,
        idx_offset: u32,
    },
    Dense(Vec<u16>),
}

#[inline]
fn state_opacity(state_id: u16) -> u8 {
    if state_id == 0 {
        0
    } else {
        BlockStateId::new(state_id).map_or(0, |s| s.to_state().opacity)
    }
}

#[inline]
fn state_emission(state_id: u16) -> u8 {
    if state_id == 0 {
        0
    } else {
        BlockStateId::new(state_id).map_or(0, |s| s.to_state().luminance)
    }
}

#[inline]
fn is_non_uniform_full(section: &LightContainer) -> bool {
    let LightContainer::Full(data) = section else {
        return false;
    };
    let slice = data.as_slice();
    let first = slice[0];
    slice.iter().any(|&b| b != first)
}

#[inline]
fn can_relax(light: &[u8], op: &[u8], n: usize, lvl: u8) -> bool {
    let cost = op[n].max(1);
    lvl > cost && lvl - cost > light[n]
}

#[inline]
fn has_relaxable_neighbor(light: &[u8], op: &[u8], idx: usize, height: usize, lvl: u8) -> bool {
    let x = idx & 15;
    let z = (idx >> 4) & 15;
    let y = idx >> 8;
    (x > 0 && can_relax(light, op, idx - 1, lvl))
        || (x < 15 && can_relax(light, op, idx + 1, lvl))
        || (z > 0 && can_relax(light, op, idx - 16, lvl))
        || (z < 15 && can_relax(light, op, idx + 16, lvl))
        || (y > 0 && can_relax(light, op, idx - 256, lvl))
        || (y + 1 < height && can_relax(light, op, idx + 256, lvl))
}

struct LightScratch {
    op: Vec<u8>,
    sky: Vec<u8>,
    blk: Vec<u8>,
    buckets: [Vec<u32>; 16],
    cur_bucket: Vec<u32>,
    emissive_seeds: Vec<u32>,
}

impl LightScratch {
    fn new() -> Self {
        Self {
            op: Vec::new(),
            sky: Vec::new(),
            blk: Vec::new(),
            buckets: std::array::from_fn(|_| Vec::new()),
            cur_bucket: Vec::new(),
            emissive_seeds: Vec::new(),
        }
    }
}

thread_local! {
    static LIGHT_SCRATCH: RefCell<LightScratch> = RefCell::new(LightScratch::new());
}

fn drain_light_buckets(
    light: &mut [u8],
    op: &[u8],
    height: usize,
    buckets: &mut [Vec<u32>; 16],
    cur_bucket: &mut Vec<u32>,
) {
    for lvl in (2usize..=15).rev() {
        cur_bucket.clear();
        std::mem::swap(cur_bucket, &mut buckets[lvl]);
        for &idx_u32 in cur_bucket.iter() {
            let idx = idx_u32 as usize;
            if usize::from(light[idx]) != lvl {
                continue;
            }
            let x = idx & 15;
            let z = (idx >> 4) & 15;
            let y = idx >> 8;
            let mut relax = |n: usize| {
                let o = usize::from(op[n]);
                if o >= lvl {
                    return;
                }
                let next = (lvl - o.max(1)) as u8;
                if next > light[n] {
                    light[n] = next;
                    if next >= 2 {
                        buckets[usize::from(next)].push(n as u32);
                    }
                }
            };
            if x > 0 {
                relax(idx - 1);
            }
            if x < 15 {
                relax(idx + 1);
            }
            if z > 0 {
                relax(idx - 16);
            }
            if z < 15 {
                relax(idx + 16);
            }
            if y > 0 {
                relax(idx - 256);
            }
            if y + 1 < height {
                relax(idx + 256);
            }
        }
    }
    cur_bucket.clear();
}

fn propagate_light_bfs_band(
    light: &mut [u8],
    op: &[u8],
    height: usize,
    y_start: usize,
    y_end: usize,
    buckets: &mut [Vec<u32>; 16],
    cur_bucket: &mut Vec<u32>,
) {
    for b in buckets.iter_mut() {
        b.clear();
    }
    for idx in (y_start << 8)..(y_end << 8) {
        let lvl = light[idx];
        if lvl >= 2 && has_relaxable_neighbor(light, op, idx, height, lvl) {
            buckets[usize::from(lvl)].push(idx as u32);
        }
    }
    drain_light_buckets(light, op, height, buckets, cur_bucket);
}

#[expect(clippy::too_many_lines)]
fn fill_opacity_and_emission(
    sections: &[SectionBlocks],
    palette_slab: &[u16],
    indices_slab: &[u8],
    needs_blk: bool,
    scratch: &mut LightScratch,
) -> (Option<usize>, bool, bool) {
    let total = sections.len() << 12;
    scratch.op.resize(total, 0);
    if needs_blk {
        scratch.blk.resize(total, 0);
        scratch.blk[..total].fill(0);
        scratch.emissive_seeds.clear();
    }
    let mut top_op_sec: Option<usize> = None;
    let mut any_emissive = false;
    let mut blk_uniform_emissive = false;

    for (s, sec) in sections.iter().enumerate() {
        let base = s << 12;
        match sec {
            SectionBlocks::Uniform(id) => {
                let o = state_opacity(*id);
                scratch.op[base..base + 4096].fill(o);
                if o != 0 {
                    top_op_sec = Some(s);
                }
                if needs_blk {
                    let e = state_emission(*id);
                    if e != 0 {
                        scratch.blk[base..base + 4096].fill(e);
                        any_emissive = true;
                        blk_uniform_emissive = true;
                    }
                }
            }
            SectionBlocks::Paletted {
                pal_start,
                pal_len,
                idx_offset,
            } => {
                let pal =
                    &palette_slab[*pal_start as usize..(*pal_start as usize + *pal_len as usize)];
                let indices = &indices_slab[*idx_offset as usize..(*idx_offset as usize + 4096)];
                let mut op_lut = [0u8; 256];
                let first_op = state_opacity(pal[0]);
                op_lut[0] = first_op;
                let mut all_same_op = true;
                let mut any_op = first_op != 0;
                for (p, &id) in pal.iter().enumerate().skip(1) {
                    let o = state_opacity(id);
                    op_lut[p] = o;
                    if o != first_op {
                        all_same_op = false;
                    }
                    if o != 0 {
                        any_op = true;
                    }
                }
                if all_same_op {
                    scratch.op[base..base + 4096].fill(first_op);
                } else {
                    for (dst, &idx) in scratch.op[base..base + 4096].iter_mut().zip(indices.iter())
                    {
                        *dst = op_lut[usize::from(idx)];
                    }
                }
                if any_op {
                    top_op_sec = Some(s);
                }
                if needs_blk {
                    let mut em_lut = [0u8; 256];
                    let mut sec_emissive = false;
                    for (p, &id) in pal.iter().enumerate() {
                        let e = state_emission(id);
                        em_lut[p] = e;
                        if e != 0 {
                            sec_emissive = true;
                        }
                    }
                    if sec_emissive {
                        for (i, &idx) in indices.iter().enumerate() {
                            let e = em_lut[usize::from(idx)];
                            if e != 0 {
                                scratch.blk[base + i] = e;
                                any_emissive = true;
                                if e >= 2 {
                                    scratch.emissive_seeds.push((base + i) as u32);
                                }
                            }
                        }
                    }
                }
            }
            SectionBlocks::Dense(ids) => {
                let mut sec_any_op = false;
                for (i, &id) in ids.iter().enumerate() {
                    let o = state_opacity(id);
                    scratch.op[base + i] = o;
                    if o != 0 {
                        sec_any_op = true;
                    }
                    if needs_blk {
                        let e = state_emission(id);
                        if e != 0 {
                            scratch.blk[base + i] = e;
                            any_emissive = true;
                            if e >= 2 {
                                scratch.emissive_seeds.push((base + i) as u32);
                            }
                        }
                    }
                }
                if sec_any_op {
                    top_op_sec = Some(s);
                }
            }
        }
    }
    (top_op_sec, any_emissive, blk_uniform_emissive)
}

#[expect(clippy::too_many_lines)]
fn compute_chunk_light_predictions_into(
    sections: &[SectionBlocks],
    palette_slab: &[u16],
    indices_slab: &[u8],
    needs_sky: bool,
    needs_blk: bool,
    scratch: &mut LightScratch,
) {
    let n = sections.len();
    if n == 0 || (!needs_sky && !needs_blk) {
        return;
    }
    let total = n << 12;
    let height = n << 4;
    let (top_op_sec, any_emissive, blk_uniform_emissive) =
        fill_opacity_and_emission(sections, palette_slab, indices_slab, needs_blk, scratch);

    if needs_sky {
        scratch.sky.resize(total, 0);
        if let Some(top_sec) = top_op_sec {
            let above_start = (top_sec + 1) << 12;
            if above_start < total {
                scratch.sky[above_start..total].fill(15);
            }
            let mut col_lit = [15u8; 256];
            let mut lit_cols = 256usize;
            let mut bottom_lit_y = 0usize;
            'sweep: for s in (0..=top_sec).rev() {
                let base_s = s << 12;
                for y in (0..16).rev() {
                    let row = base_s | (y << 8);
                    let op_row = &scratch.op[row..row + 256];
                    let sky_row = &mut scratch.sky[row..row + 256];
                    for xz in 0..256 {
                        let o = op_row[xz];
                        let cur = col_lit[xz];
                        if o > 0 && cur > 0 {
                            let next = cur.saturating_sub(o);
                            col_lit[xz] = next;
                            if next == 0 {
                                lit_cols -= 1;
                            }
                            sky_row[xz] = next;
                        } else {
                            sky_row[xz] = cur;
                        }
                    }
                    if lit_cols == 0 {
                        bottom_lit_y = ((s << 4) | y) + 1;
                        if row > 0 {
                            scratch.sky[..row].fill(0);
                        }
                        break 'sweep;
                    }
                }
            }
            let seed_y_end = (((top_sec + 1) << 4) + 1).min(height);
            if bottom_lit_y < seed_y_end {
                propagate_light_bfs_band(
                    &mut scratch.sky[..total],
                    &scratch.op[..total],
                    height,
                    bottom_lit_y,
                    seed_y_end,
                    &mut scratch.buckets,
                    &mut scratch.cur_bucket,
                );
            }
        } else {
            scratch.sky[..total].fill(15);
        }
    }

    if needs_blk && any_emissive {
        if blk_uniform_emissive {
            propagate_light_bfs_band(
                &mut scratch.blk[..total],
                &scratch.op[..total],
                height,
                0,
                height,
                &mut scratch.buckets,
                &mut scratch.cur_bucket,
            );
        } else {
            for b in &mut scratch.buckets {
                b.clear();
            }
            for &idx_u32 in &scratch.emissive_seeds {
                let idx = idx_u32 as usize;
                let lvl = scratch.blk[idx];
                if lvl >= 2
                    && has_relaxable_neighbor(
                        &scratch.blk[..total],
                        &scratch.op[..total],
                        idx,
                        height,
                        lvl,
                    )
                {
                    scratch.buckets[usize::from(lvl)].push(idx_u32);
                }
            }
            drain_light_buckets(
                &mut scratch.blk[..total],
                &scratch.op[..total],
                height,
                &mut scratch.buckets,
                &mut scratch.cur_bucket,
            );
        }
    }
}

/// Encodes a batch of chunks into one `moddedmc:compact_chunk` v3 custom-payload body.
#[expect(clippy::too_many_lines)]
pub fn encode_compact_chunk_batch_payload(
    chunks: &[&ChunkData],
    version: JavaMinecraftVersion,
    mut shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<Vec<u8>, WritingError> {
    let mut rc = RangeEncoder::new();
    let mut literal_escapes = Vec::new();
    let mut dict: Vec<u16> = Vec::with_capacity(64);
    let mut dict_map: FxHashMap<u16, i32> = FxHashMap::default();
    let mut intern = |state_id: u16| -> i32 {
        *dict_map.entry(state_id).or_insert_with(|| {
            let idx = dict.len() as i32;
            dict.push(state_id);
            idx
        })
    };

    let mut chunk_headers = Vec::with_capacity(chunks.len() * 512);
    let mut all_decoded: Vec<Vec<SectionBlocks>> = Vec::with_capacity(chunks.len());
    let mut palette_slab: Vec<u16> = Vec::with_capacity(chunks.len() * 256);
    let mut indices_slab: Vec<u8> = Vec::with_capacity(chunks.len() * 12 * 4096);
    let mut raw_palette: Vec<u16> = Vec::with_capacity(256);
    let mut dedup_seen: FxHashMap<u16, u8> = FxHashMap::default();

    // Pass 1: block & biome headers + block entities + range-coded block sections (blocks first).
    for chunk in chunks {
        chunk_headers.write_i32_be(chunk.x)?;
        chunk_headers.write_i32_be(chunk.z)?;

        let decoded_sections: Vec<SectionBlocks> = {
            let block_sections =
                chunk.section.block_sections.read().map_err(|_| {
                    WritingError::Message("block_sections read lock poisoned".into())
                })?;
            let biome_sections =
                chunk.section.biome_sections.read().map_err(|_| {
                    WritingError::Message("biome_sections read lock poisoned".into())
                })?;

            let mut sec_blocks = Vec::with_capacity(block_sections.len());
            let mut prev_biome_wire: Vec<u8> = Vec::new();
            let mut cur_biome_wire: Vec<u8> = Vec::with_capacity(64);
            chunk_headers.write_u8(block_sections.len() as u8)?;
            for (section_index, (block_palette, biome_palette)) in
                block_sections.iter().zip(biome_sections.iter()).enumerate()
            {
                if let Some(sidecar) = shapes.as_deref_mut()
                    && let Some(snapshot) = logical_shapes::snapshot(
                        Vector3::new(
                            chunk.x,
                            chunk.section.min_y.div_euclid(16) + section_index as i32,
                            chunk.z,
                        ),
                        block_palette,
                    )
                {
                    sidecar.push(snapshot);
                }

                let idx_offset = indices_slab.len();
                indices_slab.resize(idx_offset + 4096, 0);
                let indices_arr: &mut [u8; 4096] = (&mut indices_slab
                    [idx_offset..idx_offset + 4096])
                    .try_into()
                    .map_err(|_| WritingError::Message("indices slice length mismatch".into()))?;
                match block_palette.unpack_network_blocks(&mut raw_palette, indices_arr) {
                    NetworkBlockUnpack::Single(registry_id) => {
                        indices_slab.truncate(idx_offset);
                        let d = intern(registry_id);
                        chunk_headers.write_u8(0)?;
                        chunk_headers.write_var_int(&VarInt(d))?;
                        sec_blocks.push(SectionBlocks::Uniform(registry_id));
                    }
                    NetworkBlockUnpack::Indirect => {
                        let (pal_start, pal_len) = deduplicate_palette_u8(
                            &raw_palette,
                            indices_arr,
                            &mut dedup_seen,
                            &mut palette_slab,
                        );
                        if pal_len == 1 {
                            let only_id = palette_slab[pal_start as usize];
                            palette_slab.truncate(pal_start as usize);
                            indices_slab.truncate(idx_offset);
                            let d = intern(only_id);
                            chunk_headers.write_u8(0)?;
                            chunk_headers.write_var_int(&VarInt(d))?;
                            sec_blocks.push(SectionBlocks::Uniform(only_id));
                        } else {
                            let pal_len_usize = usize::from(pal_len);
                            let bits = ((pal_len_usize - 1).ilog2() as u8 + 1).max(4);
                            chunk_headers.write_u8(1)?;
                            chunk_headers.write_u8(bits)?;
                            chunk_headers.write_var_int(&VarInt(i32::from(pal_len)))?;
                            for &id in &palette_slab
                                [pal_start as usize..pal_start as usize + pal_len_usize]
                            {
                                let d = intern(id);
                                chunk_headers.write_var_int(&VarInt(d))?;
                            }
                            encode_block_section(
                                indices_arr,
                                pal_len_usize,
                                &mut rc,
                                &mut literal_escapes,
                            );
                            sec_blocks.push(SectionBlocks::Paletted {
                                pal_start,
                                pal_len,
                                idx_offset: idx_offset as u32,
                            });
                        }
                    }
                    NetworkBlockUnpack::Fallback => {
                        indices_slab.truncate(idx_offset);
                        let block_net = block_palette.convert_network();
                        match block_net.palette {
                            NetworkPalette::Single(registry_id) => {
                                let d = intern(registry_id);
                                chunk_headers.write_u8(0)?;
                                chunk_headers.write_var_int(&VarInt(d))?;
                                sec_blocks.push(SectionBlocks::Uniform(registry_id));
                            }
                            NetworkPalette::Indirect(palette) => {
                                chunk_headers.write_u8(2)?;
                                chunk_headers.write_u8(block_net.bits_per_entry)?;
                                chunk_headers.write_var_int(&VarInt(palette.len() as i32))?;
                                for &id in &palette {
                                    chunk_headers.write_var_int(&id.into())?;
                                }
                                chunk_headers
                                    .write_var_int(&VarInt(block_net.packed_data.len() as i32))?;
                                for packed in &block_net.packed_data {
                                    chunk_headers.write_i64_be(*packed)?;
                                }
                                let mut vals = unpack_longs_i64(
                                    &block_net.packed_data,
                                    4096,
                                    block_net.bits_per_entry,
                                );
                                for slot in &mut vals {
                                    *slot = palette.get(usize::from(*slot)).copied().unwrap_or(0);
                                }
                                sec_blocks.push(SectionBlocks::Dense(vals));
                            }
                            NetworkPalette::Direct => {
                                chunk_headers.write_u8(2)?;
                                chunk_headers.write_u8(block_net.bits_per_entry)?;
                                chunk_headers.write_var_int(&VarInt(0))?;
                                chunk_headers
                                    .write_var_int(&VarInt(block_net.packed_data.len() as i32))?;
                                for packed in &block_net.packed_data {
                                    chunk_headers.write_i64_be(*packed)?;
                                }
                                let vals = unpack_longs_i64(
                                    &block_net.packed_data,
                                    4096,
                                    block_net.bits_per_entry,
                                );
                                sec_blocks.push(SectionBlocks::Dense(vals));
                            }
                        }
                    }
                }

                // Biomes (deduplicated against the previous section in this chunk).
                cur_biome_wire.clear();
                let biome_net = biome_palette.convert_network();
                cur_biome_wire.write_u8(biome_net.bits_per_entry)?;
                match biome_net.palette {
                    NetworkPalette::Single(id) => cur_biome_wire.write_var_int(&id.into())?,
                    NetworkPalette::Indirect(palette) => {
                        cur_biome_wire.write_var_int(&VarInt(palette.len() as i32))?;
                        for id in palette {
                            cur_biome_wire.write_var_int(&id.into())?;
                        }
                        cur_biome_wire
                            .write_var_int(&VarInt(biome_net.packed_data.len() as i32))?;
                        for packed in &biome_net.packed_data {
                            cur_biome_wire.write_i64_be(*packed)?;
                        }
                    }
                    NetworkPalette::Direct => {
                        cur_biome_wire
                            .write_var_int(&VarInt(biome_net.packed_data.len() as i32))?;
                        for packed in &biome_net.packed_data {
                            cur_biome_wire.write_i64_be(*packed)?;
                        }
                    }
                }
                if section_index > 0 && cur_biome_wire == prev_biome_wire {
                    chunk_headers.write_u8(BIOME_REPEAT_TAG)?;
                } else {
                    chunk_headers.write_slice(&cur_biome_wire)?;
                    prev_biome_wire.clear();
                    prev_biome_wire.extend_from_slice(&cur_biome_wire);
                }
            }
            sec_blocks
        };
        all_decoded.push(decoded_sections);

        // Block entities (exact vanilla wire layout)
        let block_entities = chunk
            .pending_block_entities
            .lock()
            .map_err(|_| WritingError::Message("block_entities lock poisoned".into()))?;
        chunk_headers.write_var_int(&VarInt(block_entities.len() as i32))?;
        for (pos, nbt) in block_entities.iter() {
            let local_xz = ((get_local_cord(pos.0.x) & 0xF) << 4) | (get_local_cord(pos.0.z) & 0xF);
            chunk_headers.write_u8(local_xz as u8)?;
            chunk_headers.write_i16_be(pos.0.y as i16)?;
            let id = nbt.get_string("id").map_or(0, |id_str| {
                let name = id_str.split(':').next_back().unwrap_or(id_str);
                pumpkin_data::block_properties::BLOCK_ENTITY_TYPES
                    .iter()
                    .position(|&n| n == name)
                    .unwrap_or(0)
            });
            chunk_headers.write_var_int(&VarInt(id as i32))?;
            let client_nbt: NbtCompound = block_entity_client_nbt(nbt);
            write_compound_nbt(&mut chunk_headers, &client_nbt, version)?;
        }
    }

    // Pass 2: sky and block light headers + range-coded light nibbles / BFS residuals.
    let mut light_headers = Vec::with_capacity(chunks.len() * 64);
    let mut nibs = [0u8; 4096];
    let mut res = [0u8; 4096];
    LIGHT_SCRATCH.with(|cell| -> Result<(), WritingError> {
        let mut scratch = cell.borrow_mut();
        for (chunk, decoded_sections) in chunks.iter().zip(all_decoded.iter()) {
            let light_engine = chunk
                .light_engine
                .lock()
                .map_err(|_| WritingError::Message("light_engine lock poisoned".into()))?;
            let needs_sky = light_engine
                .sky_light
                .iter()
                .enumerate()
                .any(|(sec_idx, s)| sec_idx < decoded_sections.len() && is_non_uniform_full(s));
            let needs_blk = light_engine
                .block_light
                .iter()
                .enumerate()
                .any(|(sec_idx, s)| sec_idx < decoded_sections.len() && is_non_uniform_full(s));
            compute_chunk_light_predictions_into(
                decoded_sections,
                &palette_slab,
                &indices_slab,
                needs_sky,
                needs_blk,
                &mut scratch,
            );
            let num_sections = light_engine.sky_light.len();
            light_headers.write_u8(num_sections as u8)?;

            for (sec_idx, section) in light_engine.sky_light.iter().enumerate() {
                match section {
                    LightContainer::Empty(_) => light_headers.write_u8(0)?,
                    LightContainer::Uniform(level) => {
                        light_headers.write_u8(1)?;
                        light_headers.write_u8((*level << 4) | *level)?;
                    }
                    LightContainer::Full(data) => {
                        let slice = data.as_slice();
                        let first = slice[0];
                        if slice.iter().all(|&b| b == first) {
                            light_headers.write_u8(1)?;
                            light_headers.write_u8(first)?;
                        } else if sec_idx < decoded_sections.len() {
                            let pred = &scratch.sky[(sec_idx << 12)..((sec_idx + 1) << 12)];
                            let mut diff = 0u8;
                            for (bi, &bv) in slice.iter().enumerate().take(2048) {
                                let r0 = (bv & 0xF).wrapping_sub(pred[bi * 2]) & 0xF;
                                let r1 = (bv >> 4).wrapping_sub(pred[bi * 2 + 1]) & 0xF;
                                res[bi * 2] = r0;
                                res[bi * 2 + 1] = r1;
                                diff |= r0 | r1;
                            }
                            if diff == 0 {
                                light_headers.write_u8(3)?;
                            } else {
                                light_headers.write_u8(4)?;
                                encode_light_residual(&res, true, &mut rc);
                            }
                        } else {
                            for (bi, &bv) in slice.iter().enumerate().take(2048) {
                                nibs[bi * 2] = bv & 0xF;
                                nibs[bi * 2 + 1] = bv >> 4;
                            }
                            light_headers.write_u8(2)?;
                            encode_light_nibbles(&nibs, true, &mut rc);
                        }
                    }
                }
            }

            for (sec_idx, section) in light_engine.block_light.iter().enumerate() {
                match section {
                    LightContainer::Empty(_) => light_headers.write_u8(0)?,
                    LightContainer::Uniform(level) => {
                        light_headers.write_u8(1)?;
                        light_headers.write_u8((*level << 4) | *level)?;
                    }
                    LightContainer::Full(data) => {
                        let slice = data.as_slice();
                        let first = slice[0];
                        if slice.iter().all(|&b| b == first) {
                            light_headers.write_u8(1)?;
                            light_headers.write_u8(first)?;
                        } else if sec_idx < decoded_sections.len() {
                            let pred = &scratch.blk[(sec_idx << 12)..((sec_idx + 1) << 12)];
                            let mut diff = 0u8;
                            for (bi, &bv) in slice.iter().enumerate().take(2048) {
                                let r0 = (bv & 0xF).wrapping_sub(pred[bi * 2]) & 0xF;
                                let r1 = (bv >> 4).wrapping_sub(pred[bi * 2 + 1]) & 0xF;
                                res[bi * 2] = r0;
                                res[bi * 2 + 1] = r1;
                                diff |= r0 | r1;
                            }
                            if diff == 0 {
                                light_headers.write_u8(3)?;
                            } else {
                                light_headers.write_u8(4)?;
                                encode_light_residual(&res, false, &mut rc);
                            }
                        } else {
                            for (bi, &bv) in slice.iter().enumerate().take(2048) {
                                nibs[bi * 2] = bv & 0xF;
                                nibs[bi * 2 + 1] = bv >> 4;
                            }
                            light_headers.write_u8(2)?;
                            encode_light_nibbles(&nibs, false, &mut rc);
                        }
                    }
                }
            }
        }
        Ok(())
    })?;

    // Assemble final v3 payload: version + count + shared dict + chunk headers + light headers + tail.
    let rc_bytes = rc.finish();
    let mut out = Vec::with_capacity(
        32 + dict.len() * 3
            + chunk_headers.len()
            + light_headers.len()
            + literal_escapes.len()
            + rc_bytes.len(),
    );
    out.push(VERSION);
    out.write_var_int(&VarInt(chunks.len() as i32))?;
    out.write_var_int(&VarInt(dict.len() as i32))?;
    for state_id in dict {
        out.write_var_int(&state_id.into())?;
    }
    out.write_slice(&chunk_headers)?;
    out.write_slice(&light_headers)?;
    out.write_var_int(&VarInt(literal_escapes.len() as i32))?;
    out.write_slice(&literal_escapes)?;
    out.write_var_int(&VarInt(rc_bytes.len() as i32))?;
    out.write_slice(&rc_bytes)?;

    Ok(out)
}

/// Serializes one or more chunks into a single clientbound `CCustomPayload` packet
/// (with packet id prefix) for `moddedmc:compact_chunk` v3.
pub fn serialize_compact_chunk_batch_packet(
    chunks: &[&ChunkData],
    version: JavaMinecraftVersion,
    shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<Vec<u8>, WritingError> {
    use pumpkin_protocol::{ClientPacket, MultiVersionJavaPacket};
    let payload = encode_compact_chunk_batch_payload(chunks, version, shapes)?;
    let packet = CCustomPayload::new(CHANNEL, &payload);
    let mut framed = Vec::with_capacity(32 + payload.len());
    framed.write_var_int(&VarInt(CCustomPayload::to_id(version)))?;
    packet.write_packet_data(&mut framed, &version)?;
    Ok(framed)
}

/// Serializes a single chunk as a clientbound `CCustomPayload` packet for `moddedmc:compact_chunk`.
pub fn serialize_compact_chunk_packet(
    chunk: &ChunkData,
    version: JavaMinecraftVersion,
    shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<Vec<u8>, WritingError> {
    serialize_compact_chunk_batch_packet(&[chunk], version, shapes)
}

#[cfg(test)]
mod tests {
    use super::{RECIP_46_LEN, div_range_by_total};

    #[test]
    fn div_range_by_total_is_bit_exact_for_all_table_totals() {
        let probes = [
            0u32,
            1,
            0x00FF_FFFF,
            0x0100_0000,
            0x7FFF_FFFF,
            0xFFFF_FFFE,
            u32::MAX,
        ];
        for tot in 1..RECIP_46_LEN {
            for &r in &probes {
                assert_eq!(
                    div_range_by_total(r, tot),
                    r / (tot as u32),
                    "mismatch for range={r} tot={tot}"
                );
            }
            let near = u32::MAX - (u32::MAX % (tot as u32));
            for r in [near.saturating_sub(1), near] {
                assert_eq!(
                    div_range_by_total(r, tot),
                    r / (tot as u32),
                    "boundary mismatch for range={r} tot={tot}"
                );
            }
        }
    }

    #[test]
    #[expect(clippy::too_many_lines)]
    fn fast_light_predictions_match_reference_bfs_exactly() {
        use super::{
            LightScratch, SectionBlocks, compute_chunk_light_predictions_into, state_emission,
            state_opacity,
        };
        use pumpkin_data::Block;

        let air = Block::AIR.default_state.id.as_u16();
        let stone = Block::STONE.default_state.id.as_u16();
        let water = Block::WATER.default_state.id.as_u16();
        let torch = Block::TORCH.default_state.id.as_u16();
        let glass = Block::GLASS.default_state.id.as_u16();

        let mut pal_slab = Vec::new();
        let mut idx_slab = Vec::new();
        let mut add_pal = |pal: &[u16], build: &dyn Fn(usize, usize, usize) -> u8| {
            let pal_start = pal_slab.len() as u32;
            pal_slab.extend_from_slice(pal);
            let idx_offset = idx_slab.len() as u32;
            idx_slab.resize(idx_slab.len() + 4096, 0);
            let slice = &mut idx_slab[idx_offset as usize..idx_offset as usize + 4096];
            for y in 0..16 {
                for z in 0..16 {
                    for x in 0..16 {
                        slice[(y << 8) | (z << 4) | x] = build(x, y, z);
                    }
                }
            }
            SectionBlocks::Paletted {
                pal_start,
                pal_len: pal.len() as u16,
                idx_offset,
            }
        };

        let s1 = add_pal(&[stone, air, torch], &|x, y, z| {
            if x == 5 && y == 8 && z == 5 {
                2
            } else {
                u8::from((3..=11).contains(&x) && (6..=12).contains(&y) && (3..=11).contains(&z))
            }
        });
        let s2 = add_pal(&[air, stone, water, glass, torch], &|x, y, z| {
            if y < 6 {
                u8::from(!((4..=7).contains(&x) && (4..=7).contains(&z)))
            } else if y == 6 {
                if (4..=7).contains(&x) && (4..=7).contains(&z) {
                    3
                } else if x > 10 {
                    2
                } else {
                    1
                }
            } else if x == 2 && y == 10 && z == 2 {
                4
            } else {
                u8::from(y < 12 && x < 6)
            }
        });
        let s3 = add_pal(&[air, stone, water], &|x, y, z| {
            if y < (x + z) / 6 {
                1
            } else if y < 3 && x >= 12 {
                2
            } else {
                0
            }
        });

        let sections = vec![
            SectionBlocks::Uniform(stone),
            s1,
            s2,
            s3,
            SectionBlocks::Uniform(air),
            SectionBlocks::Uniform(air),
        ];
        let n = sections.len();
        let total = n << 12;
        let height = n << 4;
        let mut ref_op = vec![0u8; total];
        let mut ref_blk = vec![0u8; total];
        for (s, sec) in sections.iter().enumerate() {
            let base = s << 12;
            match sec {
                SectionBlocks::Uniform(id) => {
                    ref_op[base..base + 4096].fill(state_opacity(*id));
                    ref_blk[base..base + 4096].fill(state_emission(*id));
                }
                SectionBlocks::Paletted {
                    pal_start,
                    pal_len,
                    idx_offset,
                } => {
                    let pal =
                        &pal_slab[*pal_start as usize..(*pal_start as usize + *pal_len as usize)];
                    let idxs = &idx_slab[*idx_offset as usize..(*idx_offset as usize + 4096)];
                    for (i, &p) in idxs.iter().enumerate() {
                        let id = pal[usize::from(p)];
                        ref_op[base + i] = state_opacity(id);
                        ref_blk[base + i] = state_emission(id);
                    }
                }
                SectionBlocks::Dense(ids) => {
                    for (i, &id) in ids.iter().enumerate() {
                        ref_op[base + i] = state_opacity(id);
                        ref_blk[base + i] = state_emission(id);
                    }
                }
            }
        }
        let mut ref_sky = vec![0u8; total];
        let mut col_lit = [15u8; 256];
        for s in (0..n).rev() {
            for y in (0..16).rev() {
                let row = (s << 12) | (y << 8);
                for xz in 0..256 {
                    let o = ref_op[row | xz];
                    if o > 0 {
                        col_lit[xz] = col_lit[xz].saturating_sub(o);
                    }
                    ref_sky[row | xz] = col_lit[xz];
                }
            }
        }
        let ref_bfs = |light: &mut [u8], op: &[u8]| {
            let mut buckets: [Vec<u32>; 16] = std::array::from_fn(|_| Vec::new());
            for (idx, &lvl) in light.iter().enumerate() {
                if lvl >= 2 {
                    buckets[usize::from(lvl)].push(idx as u32);
                }
            }
            for lvl in (2usize..=15).rev() {
                let q = std::mem::take(&mut buckets[lvl]);
                for idx_u32 in q {
                    let idx = idx_u32 as usize;
                    if usize::from(light[idx]) != lvl {
                        continue;
                    }
                    let (x, z, y) = (idx & 15, (idx >> 4) & 15, idx >> 8);
                    let mut relax = |nb: usize| {
                        let cost = usize::from(op[nb]).max(1);
                        if lvl > cost {
                            let next = (lvl - cost) as u8;
                            if next > light[nb] {
                                light[nb] = next;
                                if next >= 2 {
                                    buckets[usize::from(next)].push(nb as u32);
                                }
                            }
                        }
                    };
                    if x > 0 {
                        relax(idx - 1);
                    }
                    if x < 15 {
                        relax(idx + 1);
                    }
                    if z > 0 {
                        relax(idx - 16);
                    }
                    if z < 15 {
                        relax(idx + 16);
                    }
                    if y > 0 {
                        relax(idx - 256);
                    }
                    if y + 1 < height {
                        relax(idx + 256);
                    }
                }
            }
        };
        ref_bfs(&mut ref_sky, &ref_op);
        ref_bfs(&mut ref_blk, &ref_op);

        let mut scratch = LightScratch::new();
        scratch.op = vec![0xAA; total + 128];
        scratch.sky = vec![0xBB; total + 128];
        scratch.blk = vec![0xCC; total + 128];
        compute_chunk_light_predictions_into(
            &sections,
            &pal_slab,
            &idx_slab,
            true,
            true,
            &mut scratch,
        );
        assert_eq!(&scratch.op[..total], &ref_op[..]);
        assert_eq!(&scratch.sky[..total], &ref_sky[..]);
        assert_eq!(&scratch.blk[..total], &ref_blk[..]);
    }

    #[test]
    fn range_encoder_encode_zero_and_one_match_general_encode() {
        use super::RangeEncoder;
        let mut rc_fast = RangeEncoder::new();
        let mut rc_ref = RangeEncoder::new();
        for step in 0..4000usize {
            let ctx = step % 32;
            let sym = usize::from(step % 7 == 0);
            if sym == 0 {
                rc_fast.encode_zero(ctx);
            } else {
                rc_fast.encode_one(ctx);
            }
            rc_ref.encode(ctx, sym);
        }
        assert_eq!(rc_fast.finish(), rc_ref.finish());
    }
}
