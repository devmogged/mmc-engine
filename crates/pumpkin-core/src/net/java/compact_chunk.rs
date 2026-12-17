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

use std::cell::RefCell;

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
use pumpkin_world::chunk::{ChunkData, format::LightContainer, palette::NetworkPalette};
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

#[derive(Clone, Copy)]
struct RangeModel {
    freqs: [[u16; MAX_ARITY]; NUM_CTX],
    totals: [u16; NUM_CTX],
}

const INITIAL_RANGE_MODEL: RangeModel = {
    let mut freqs = [[0u16; MAX_ARITY]; NUM_CTX];
    let mut totals = [0u16; NUM_CTX];
    let mut ctx = 0usize;
    while ctx < NUM_CTX {
        let a = ctx_arity(ctx);
        let mut s = 0usize;
        while s < a {
            freqs[ctx][s] = 1;
            s += 1;
        }
        if (ctx >= 8 && ctx < 32) || (ctx >= CTX_LIGHT_ZERO_BASE && ctx < CTX_LIGHT_NZ_BASE) {
            freqs[ctx][0] = 16;
            totals[ctx] = 17;
        } else {
            totals[ctx] = a as u16;
        }
        ctx += 1;
    }
    RangeModel { freqs, totals }
};

impl RangeModel {
    const fn new() -> Self {
        INITIAL_RANGE_MODEL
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

    fn reset(&mut self) {
        self.low = 0;
        self.range = u32::MAX;
        self.cache = 0;
        self.cache_size = 1;
        self.first = true;
        self.out.clear();
        self.model = INITIAL_RANGE_MODEL;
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
                let count = self.cache_size.saturating_sub(1) as usize;
                if count > 0 {
                    self.out.resize(self.out.len() + count, fill);
                }
            }
            self.cache = (low32 >> 24) as u8;
            self.cache_size = 1;
        } else {
            self.cache_size += 1;
        }
        self.low = u64::from(low32 << 8);
    }

    /// Fast path for binary contexts (`ctx_arity(ctx) == 2`) encoding symbol `0`.
    #[inline]
    fn encode_bit0(&mut self, ctx: usize) {
        let f0 = self.model.freqs[ctx][0];
        let tot = self.model.totals[ctx];
        let step = div_range_by_total(self.range, usize::from(tot));
        self.range = u32::from(f0) * step;
        while self.range < 0x0100_0000 {
            self.range <<= 8;
            self.shift_low();
        }
        let new_f0 = f0 + 16;
        let new_tot = tot + 16;
        if new_tot > 16_000 {
            let r0 = (new_f0 + 1) >> 1;
            let r1 = (self.model.freqs[ctx][1] + 1) >> 1;
            self.model.freqs[ctx][0] = r0;
            self.model.freqs[ctx][1] = r1;
            self.model.totals[ctx] = r0 + r1;
        } else {
            self.model.freqs[ctx][0] = new_f0;
            self.model.totals[ctx] = new_tot;
        }
    }

    /// Fast path for binary contexts (`ctx_arity(ctx) == 2`) encoding symbol `1`.
    #[inline]
    fn encode_bit1(&mut self, ctx: usize) {
        let f0 = self.model.freqs[ctx][0];
        let f1 = self.model.freqs[ctx][1];
        let tot = self.model.totals[ctx];
        let step = div_range_by_total(self.range, usize::from(tot));
        self.low += u64::from(f0) * u64::from(step);
        self.range = u32::from(f1) * step;
        while self.range < 0x0100_0000 {
            self.range <<= 8;
            self.shift_low();
        }
        let new_f1 = f1 + 16;
        let new_tot = tot + 16;
        if new_tot > 16_000 {
            let r0 = (f0 + 1) >> 1;
            let r1 = (new_f1 + 1) >> 1;
            self.model.freqs[ctx][0] = r0;
            self.model.freqs[ctx][1] = r1;
            self.model.totals[ctx] = r0 + r1;
        } else {
            self.model.freqs[ctx][1] = new_f1;
            self.model.totals[ctx] = new_tot;
        }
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
        if cum != 0 {
            self.low += u64::from(cum) * u64::from(step);
        }
        self.range = u32::from(row[sym]) * step;
        while self.range < 0x0100_0000 {
            self.range <<= 8;
            self.shift_low();
        }
        self.model.update(ctx, sym);
    }

    fn finish_into_slice(&mut self) -> &[u8] {
        for _ in 0..5 {
            self.shift_low();
        }
        &self.out
    }
}

fn unpack_longs_i64_into(longs: &[i64], bits: u8, out: &mut [u16; 4096]) {
    let per_long = 64 / usize::from(bits);
    let mask = (1u64 << bits) - 1;
    let mut idx = 0usize;
    for &raw in longs {
        let mut val = raw as u64;
        for _ in 0..per_long {
            if idx >= 4096 {
                return;
            }
            out[idx] = (val & mask) as u16;
            val >>= bits;
            idx += 1;
        }
    }
    if idx < 4096 {
        out[idx..4096].fill(0);
    }
}

fn deduplicate_palette(
    palette: &[u16],
    vals: &mut [u16; 4096],
    seen: &mut FxHashMap<u16, u16>,
    remap: &mut Vec<u16>,
    unique: &mut Vec<u16>,
) {
    unique.clear();
    seen.clear();
    remap.clear();
    let mut changed = false;
    for (old_idx, &state_id) in palette.iter().enumerate() {
        let new_idx = *seen.entry(state_id).or_insert_with(|| {
            let idx = unique.len() as u16;
            unique.push(state_id);
            idx
        });
        if usize::from(new_idx) != old_idx {
            changed = true;
        }
        remap.push(new_idx);
    }
    if changed {
        for v in vals.iter_mut() {
            if let Some(&mapped) = remap.get(usize::from(*v)) {
                *v = mapped;
            }
        }
    }
}

#[inline]
#[expect(clippy::too_many_arguments)]
fn encode_block_literal(
    target: u16,
    l: i32,
    b: i32,
    d: i32,
    prev_rank_nz: &mut usize,
    rc: &mut RangeEncoder,
    literal_escapes: &mut Vec<u8>,
    mtf: &mut [u16],
) {
    let excluded = usize::from(l >= 0)
        + usize::from(b >= 0 && b != l)
        + usize::from(d >= 0 && d != l && d != b);
    let avail = mtf.len().saturating_sub(excluded);
    let mut rank = 0usize;
    let mut adj_rank = 0usize;
    for (pos, &item) in mtf.iter().enumerate() {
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
        mtf.copy_within(0..rank, 1);
        mtf[0] = target;
    }
    if avail > 1 {
        if avail == 2 {
            if adj_rank == 0 {
                rc.encode_bit0(CTX_LIT2_BASE + *prev_rank_nz);
            } else {
                rc.encode_bit1(CTX_LIT2_BASE + *prev_rank_nz);
            }
        } else if avail == 3 {
            rc.encode(CTX_LIT3_BASE + *prev_rank_nz, adj_rank);
        } else if adj_rank < 15 {
            rc.encode(CTX_LIT_BASE + *prev_rank_nz, adj_rank);
        } else {
            rc.encode(CTX_LIT_BASE + *prev_rank_nz, 15);
            literal_escapes.push(adj_rank as u8);
        }
        *prev_rank_nz = usize::from(adj_rank != 0);
    }
}

#[inline]
#[expect(clippy::too_many_arguments)]
fn encode_block_voxel_boundary(
    i: usize,
    x: usize,
    z: usize,
    y: usize,
    vals: &[u16; 4096],
    is_lit: &mut [u8; 4096],
    run: &mut u32,
    prev_rank_nz: &mut usize,
    rc: &mut RangeEncoder,
    literal_escapes: &mut Vec<u8>,
    mtf: &mut [u16],
) {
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
        let rb = match *run {
            0 => 0,
            1 => 1,
            2..=7 => 2,
            _ => 3,
        };
        let c = sub | (rb << 3);
        if v == l {
            *run += 1;
            rc.encode_bit0(c);
            return;
        }
        is_lit[i] = 1;
        *run = 0;
        rc.encode_bit1(c);
        encode_block_literal(vals[i], l, b, d, prev_rank_nz, rc, literal_escapes, mtf);
        return;
    }

    *run = 0;
    let (ctx, sym) = if l == b {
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
        encode_block_literal(vals[i], l, b, d, prev_rank_nz, rc, literal_escapes, mtf);
    }
}

#[expect(clippy::too_many_lines)]
fn encode_block_section(
    vals: &[u16; 4096],
    palette_len: usize,
    rc: &mut RangeEncoder,
    literal_escapes: &mut Vec<u8>,
    mtf: &mut Vec<u16>,
) {
    mtf.clear();
    mtf.extend(0..palette_len as u16);
    let mtf_slice = mtf.as_mut_slice();
    let mut is_lit = [0u8; 4096];
    let mut run = 0u32;
    let mut prev_rank_nz = 0usize;

    for z in 0..16 {
        let row = z << 4;
        for x in 0..16 {
            encode_block_voxel_boundary(
                row | x,
                x,
                z,
                0,
                vals,
                &mut is_lit,
                &mut run,
                &mut prev_rank_nz,
                rc,
                literal_escapes,
                mtf_slice,
            );
        }
    }

    for y in 1..16 {
        let layer = y << 8;
        for x in 0..16 {
            encode_block_voxel_boundary(
                layer | x,
                x,
                0,
                y,
                vals,
                &mut is_lit,
                &mut run,
                &mut prev_rank_nz,
                rc,
                literal_escapes,
                mtf_slice,
            );
        }
        for z in 1..16 {
            let row = layer | (z << 4);
            encode_block_voxel_boundary(
                row,
                0,
                z,
                y,
                vals,
                &mut is_lit,
                &mut run,
                &mut prev_rank_nz,
                rc,
                literal_escapes,
                mtf_slice,
            );
            for x in 1..16 {
                let i = row | x;
                let v = vals[i];
                let l = vals[i - 1];
                let b = vals[i - 16];
                let d = vals[i - 256];
                let sub = usize::from(is_lit[i - 1])
                    | (usize::from(is_lit[i - 16]) << 1)
                    | (usize::from(is_lit[i - 256]) << 2);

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
                        rc.encode_bit0(c);
                    } else {
                        is_lit[i] = 1;
                        run = 0;
                        rc.encode_bit1(c);
                        encode_block_literal(
                            v,
                            i32::from(l),
                            i32::from(b),
                            i32::from(d),
                            &mut prev_rank_nz,
                            rc,
                            literal_escapes,
                            mtf_slice,
                        );
                    }
                    continue;
                }

                run = 0;
                let (ctx, sym) = if l == b {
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
                    encode_block_literal(
                        v,
                        i32::from(l),
                        i32::from(b),
                        i32::from(d),
                        &mut prev_rank_nz,
                        rc,
                        literal_escapes,
                        mtf_slice,
                    );
                }
            }
        }
    }
}

#[inline]
const fn light_zero_run_bucket(zero_run: u32) -> usize {
    match zero_run {
        0 => 0,
        1..=3 => 1,
        4..=15 => 2,
        _ => 3,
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
        let rb = light_zero_run_bucket(zero_run);
        let extreme = usize::from(pred == 0 || pred == 15);
        let zctx = CTX_LIGHT_ZERO_BASE | (sky_bit << 4) | (all_eq << 3) | (extreme << 2) | rb;
        if delta == 0 {
            rc.encode_bit0(zctx);
            zero_run += 1;
        } else {
            rc.encode_bit1(zctx);
            rc.encode(CTX_LIGHT_NZ_BASE | (sky_bit << 1) | all_eq, delta - 1);
            zero_run = 0;
        }
    }
}

/// Encodes a 4,096-nibble lossless BFS light residual `(actual - pred) & 0xF`.
fn encode_light_residual(res: &[u8; 4096], sky: bool, rc: &mut RangeEncoder) {
    let sky_bit = usize::from(sky);
    let zbase = CTX_LIGHT_ZERO_BASE | (sky_bit << 4);
    let nzbase = CTX_LIGHT_NZ_BASE | (sky_bit << 1);
    let (rows, _) = res.as_chunks::<16>();
    let mut zero_run = 0u32;

    for y_scan in 0..16 {
        let y = if sky { 15 - y_scan } else { y_scan };
        let prev_y_base = (y_scan > 0).then(|| if sky { (y + 1) << 4 } else { (y - 1) << 4 });
        let y_row_base = y << 4;

        for z in 0..16 {
            let row_idx = y_row_base | z;
            let cur_bits = u128::from_ne_bytes(rows[row_idx]);
            let pz_bits = if z > 0 {
                u128::from_ne_bytes(rows[row_idx - 1])
            } else {
                0
            };
            let py_bits = prev_y_base.map_or(0, |pb| u128::from_ne_bytes(rows[pb | z]));

            if (cur_bits | pz_bits | py_bits) == 0 {
                if z == 0 || z == 15 {
                    let bctx = zbase | 4;
                    if zero_run >= 16 {
                        let c = bctx | 3;
                        for _ in 0..16 {
                            rc.encode_bit0(c);
                        }
                        zero_run += 16;
                    } else {
                        for _ in 0..16 {
                            rc.encode_bit0(bctx | light_zero_run_bucket(zero_run));
                            zero_run += 1;
                        }
                    }
                } else {
                    rc.encode_bit0(zbase | 4 | light_zero_run_bucket(zero_run));
                    zero_run += 1;
                    if zero_run >= 16 {
                        let c = zbase | 3;
                        for _ in 1..15 {
                            rc.encode_bit0(c);
                        }
                        zero_run += 14;
                    } else {
                        for _ in 1..15 {
                            rc.encode_bit0(zbase | light_zero_run_bucket(zero_run));
                            zero_run += 1;
                        }
                    }
                    rc.encode_bit0(zbase | 4 | light_zero_run_bucket(zero_run));
                    zero_run += 1;
                }
                continue;
            }

            let cur_row = &rows[row_idx];
            let pz_row = (z > 0).then(|| &rows[row_idx - 1]);
            let py_row = prev_y_base.map(|pb| &rows[pb | z]);
            let z_border = z == 0 || z == 15;
            let mut prev_x_nz = false;

            for x in 0..16 {
                let prev_nz = usize::from(
                    prev_x_nz
                        || pz_row.is_some_and(|r| r[x] != 0)
                        || py_row.is_some_and(|r| r[x] != 0),
                );
                let border = usize::from(z_border || x == 0 || x == 15);
                let rb = light_zero_run_bucket(zero_run);
                let zctx = zbase | (prev_nz << 3) | (border << 2) | rb;
                let d = usize::from(cur_row[x] & 0xF);
                prev_x_nz = d != 0;
                if d == 0 {
                    rc.encode_bit0(zctx);
                    zero_run += 1;
                } else {
                    rc.encode_bit1(zctx);
                    rc.encode(nzbase | prev_nz, d - 1);
                    zero_run = 0;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum SectionLightProps {
    Uniform {
        op: u8,
        em: u8,
    },
    /// Offset into `CompactScratch::op_em_slab` storing 4,096 packed `op | (em << 4)` bytes.
    Slab {
        offset: usize,
        any_emissive: bool,
    },
}

#[inline]
fn state_opacity_and_emission(state_id: u16) -> (u8, u8) {
    if state_id == 0 {
        (0, 0)
    } else {
        BlockStateId::new(state_id).map_or((0, 0), |s| {
            let st = s.to_state();
            (st.opacity.min(15), st.luminance.min(15))
        })
    }
}

#[inline]
fn section_has_non_uniform_full(sections: &[LightContainer], block_section_count: usize) -> bool {
    sections
        .iter()
        .take(block_section_count)
        .any(|section| match section {
            LightContainer::Empty(_) | LightContainer::Uniform(_) => false,
            LightContainer::Full(data) => {
                let slice = data.as_slice();
                let first = slice[0];
                !slice.iter().all(|&b| b == first)
            }
        })
}

/// Exact bucketed 6-neighbor intra-chunk light propagation (`next = lvl - max(1, op[n])`).
/// Only scans `seed_min_y..seed_max_y` for initial seeds (callers guarantee no voxel outside
/// that Y range can relax any neighbor), while BFS relaxation runs over the full `0..height`.
fn propagate_light_bfs_bounded(
    light: &mut [u8],
    op: &[u8],
    height: usize,
    seed_min_y: usize,
    seed_max_y: usize,
    buckets: &mut [Vec<u32>; 16],
    cur_bucket: &mut Vec<u32>,
) {
    if seed_min_y >= seed_max_y {
        return;
    }
    for b in buckets.iter_mut() {
        b.clear();
    }
    let start_idx = seed_min_y << 8;
    let end_idx = (seed_max_y.min(height)) << 8;

    for idx in start_idx..end_idx {
        let lvl = light[idx];
        if lvl < 2 {
            continue;
        }
        let x = idx & 15;
        let z = (idx >> 4) & 15;
        let y = idx >> 8;
        let has_relaxable = (x > 0 && light[idx - 1] + op[idx - 1].max(1) < lvl)
            || (x < 15 && light[idx + 1] + op[idx + 1].max(1) < lvl)
            || (z > 0 && light[idx - 16] + op[idx - 16].max(1) < lvl)
            || (z < 15 && light[idx + 16] + op[idx + 16].max(1) < lvl)
            || (y > 0 && light[idx - 256] + op[idx - 256].max(1) < lvl)
            || (y + 1 < height && light[idx + 256] + op[idx + 256].max(1) < lvl);
        if has_relaxable {
            buckets[usize::from(lvl)].push(idx as u32);
        }
    }

    for lvl in (2u8..=15).rev() {
        let lvl_idx = usize::from(lvl);
        if buckets[lvl_idx].is_empty() {
            continue;
        }
        cur_bucket.clear();
        std::mem::swap(cur_bucket, &mut buckets[lvl_idx]);
        for &idx_u32 in cur_bucket.iter() {
            let idx = idx_u32 as usize;
            if light[idx] != lvl {
                continue;
            }
            let x = idx & 15;
            let z = (idx >> 4) & 15;
            let y = idx >> 8;
            let mut relax = |n: usize| {
                let cost = op[n].max(1);
                if lvl > cost {
                    let next = lvl - cost;
                    if next > light[n] {
                        light[n] = next;
                        if next >= 2 {
                            buckets[usize::from(next)].push(n as u32);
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
}

fn fill_chunk_opacity(sections: &[SectionLightProps], slab: &[u8], op: &mut Vec<u8>) {
    let total = sections.len() << 12;
    op.resize(total, 0);
    for (s, &sec) in sections.iter().enumerate() {
        let base = s << 12;
        match sec {
            SectionLightProps::Uniform { op: o, .. } => {
                op[base..base + 4096].fill(o);
            }
            SectionLightProps::Slab { offset, .. } => {
                let src = &slab[offset..offset + 4096];
                let dst = &mut op[base..base + 4096];
                for (d, &packed) in dst.iter_mut().zip(src.iter()) {
                    *d = packed & 0x0F;
                }
            }
        }
    }
}

fn compute_sky_light_prediction(
    sections: &[SectionLightProps],
    op: &[u8],
    sky: &mut Vec<u8>,
    buckets: &mut [Vec<u32>; 16],
    cur_bucket: &mut Vec<u32>,
) {
    let n = sections.len();
    let total = n << 12;
    let height = n << 4;
    sky.resize(total, 0);

    let Some(top_opaque_sec) = sections
        .iter()
        .rposition(|s| !matches!(s, SectionLightProps::Uniform { op: 0, .. }))
    else {
        sky[..total].fill(15);
        return;
    };

    let above_start = (top_opaque_sec + 1) << 12;
    if above_start < total {
        sky[above_start..total].fill(15);
    }

    let mut col_lit = [15u8; 256];
    let mut lowest_lit_y = (top_opaque_sec + 1) << 4;

    'down: for s in (0..=top_opaque_sec).rev() {
        let base_s = s << 12;
        match sections[s] {
            SectionLightProps::Uniform { op: 0, .. } => {
                for y in 0..16 {
                    let row = base_s | (y << 8);
                    sky[row..row + 256].copy_from_slice(&col_lit);
                }
                lowest_lit_y = s << 4;
            }
            SectionLightProps::Uniform { op: 15, .. } => {
                sky[..base_s + 4096].fill(0);
                break 'down;
            }
            SectionLightProps::Uniform { op: o, .. } => {
                for y in (0..16).rev() {
                    let row = base_s | (y << 8);
                    let mut any_lit = 0u8;
                    for xz in 0..256 {
                        let v = col_lit[xz].saturating_sub(o);
                        col_lit[xz] = v;
                        sky[row | xz] = v;
                        any_lit |= v;
                    }
                    if any_lit == 0 {
                        sky[..row].fill(0);
                        break 'down;
                    }
                    lowest_lit_y = (s << 4) | y;
                }
            }
            SectionLightProps::Slab { .. } => {
                for y in (0..16).rev() {
                    let row = base_s | (y << 8);
                    let op_row = &op[row..row + 256];
                    let sky_row = &mut sky[row..row + 256];
                    let mut any_lit = 0u8;
                    for xz in 0..256 {
                        let o = op_row[xz];
                        let v = if o > 0 {
                            let next = col_lit[xz].saturating_sub(o);
                            col_lit[xz] = next;
                            next
                        } else {
                            col_lit[xz]
                        };
                        sky_row[xz] = v;
                        any_lit |= v;
                    }
                    if any_lit == 0 {
                        sky[..row].fill(0);
                        break 'down;
                    }
                    lowest_lit_y = (s << 4) | y;
                }
            }
        }
    }

    let seed_max_y = ((top_opaque_sec + 1) << 4).min(height);
    propagate_light_bfs_bounded(
        sky,
        op,
        height,
        lowest_lit_y,
        seed_max_y,
        buckets,
        cur_bucket,
    );
}

/// Computes block-light prediction into `blk`. Returns `false` if no emissive blocks exist
/// in the chunk (meaning predicted block light is uniformly `0` everywhere).
fn compute_block_light_prediction(
    sections: &[SectionLightProps],
    slab: &[u8],
    op: &[u8],
    blk: &mut Vec<u8>,
    buckets: &mut [Vec<u32>; 16],
    cur_bucket: &mut Vec<u32>,
) -> bool {
    let mut min_em_sec = usize::MAX;
    let mut max_em_sec = 0usize;
    for (s, &sec) in sections.iter().enumerate() {
        let has_em = match sec {
            SectionLightProps::Uniform { em, .. } => em != 0,
            SectionLightProps::Slab { any_emissive, .. } => any_emissive,
        };
        if has_em {
            min_em_sec = min_em_sec.min(s);
            max_em_sec = max_em_sec.max(s);
        }
    }
    if min_em_sec == usize::MAX {
        return false;
    }

    let n = sections.len();
    let total = n << 12;
    let height = n << 4;
    blk.resize(total, 0);
    blk[..total].fill(0);

    for (s, &sec) in sections
        .iter()
        .enumerate()
        .take(max_em_sec + 1)
        .skip(min_em_sec)
    {
        let base = s << 12;
        match sec {
            SectionLightProps::Uniform { em, .. } => {
                if em != 0 {
                    blk[base..base + 4096].fill(em);
                }
            }
            SectionLightProps::Slab {
                offset,
                any_emissive,
            } => {
                if any_emissive {
                    let src = &slab[offset..offset + 4096];
                    let dst = &mut blk[base..base + 4096];
                    for (d, &packed) in dst.iter_mut().zip(src.iter()) {
                        *d = packed >> 4;
                    }
                }
            }
        }
    }

    propagate_light_bfs_bounded(
        blk,
        op,
        height,
        min_em_sec << 4,
        (max_em_sec + 1) << 4,
        buckets,
        cur_bucket,
    );
    true
}

struct CompactScratch {
    rc: RangeEncoder,
    literal_escapes: Vec<u8>,
    dict: Vec<u16>,
    dict_map: FxHashMap<u16, i32>,
    chunk_headers: Vec<u8>,
    light_headers: Vec<u8>,
    all_decoded: Vec<Vec<SectionLightProps>>,
    op_em_slab: Vec<u8>,
    dedup_seen: FxHashMap<u16, u16>,
    dedup_remap: Vec<u16>,
    unique_pal: Vec<u16>,
    mtf: Vec<u16>,
    prev_biome_wire: Vec<u8>,
    cur_biome_wire: Vec<u8>,
    op: Vec<u8>,
    light: Vec<u8>,
    buckets: [Vec<u32>; 16],
    cur_bucket: Vec<u32>,
}

impl CompactScratch {
    fn new() -> Self {
        Self {
            rc: RangeEncoder::new(),
            literal_escapes: Vec::with_capacity(256),
            dict: Vec::with_capacity(128),
            dict_map: FxHashMap::default(),
            chunk_headers: Vec::with_capacity(4096),
            light_headers: Vec::with_capacity(512),
            all_decoded: Vec::with_capacity(16),
            op_em_slab: Vec::with_capacity(64 * 1024),
            dedup_seen: FxHashMap::default(),
            dedup_remap: Vec::with_capacity(64),
            unique_pal: Vec::with_capacity(64),
            mtf: Vec::with_capacity(64),
            prev_biome_wire: Vec::with_capacity(64),
            cur_biome_wire: Vec::with_capacity(64),
            op: Vec::new(),
            light: Vec::new(),
            buckets: std::array::from_fn(|_| Vec::new()),
            cur_bucket: Vec::new(),
        }
    }

    fn reset_and_trim(&mut self) {
        self.rc.reset();
        self.literal_escapes.clear();
        self.dict.clear();
        self.dict_map.clear();
        self.chunk_headers.clear();
        self.light_headers.clear();
        self.all_decoded.clear();
        self.op_em_slab.clear();
        if self.op_em_slab.capacity() > 512 * 1024 {
            self.op_em_slab.shrink_to(256 * 1024);
        }
        if self.rc.out.capacity() > 256 * 1024 {
            self.rc.out.shrink_to(64 * 1024);
        }
    }
}

thread_local! {
    static COMPACT_SCRATCH: RefCell<CompactScratch> = RefCell::new(CompactScratch::new());
}

/// Encodes a batch of chunks into one `moddedmc:compact_chunk` v4 custom-payload body.
pub fn encode_compact_chunk_batch_payload(
    chunks: &[&ChunkData],
    version: JavaMinecraftVersion,
    shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<Vec<u8>, WritingError> {
    COMPACT_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        encode_compact_chunk_batch_payload_with_scratch(chunks, version, shapes, &mut scratch)
    })
}

#[expect(clippy::too_many_lines)]
fn encode_compact_chunk_batch_payload_with_scratch(
    chunks: &[&ChunkData],
    version: JavaMinecraftVersion,
    mut shapes: Option<&mut Vec<SectionSnapshot>>,
    scratch: &mut CompactScratch,
) -> Result<Vec<u8>, WritingError> {
    scratch.reset_and_trim();
    let mut vals = [0u16; 4096];
    let mut pal_op_em = [0u8; 256];

    // Pass 1: block & biome headers + block entities + range-coded block sections (blocks first).
    for chunk in chunks {
        scratch.chunk_headers.write_i32_be(chunk.x)?;
        scratch.chunk_headers.write_i32_be(chunk.z)?;

        let decoded_sections: Vec<SectionLightProps> =
            {
                let block_sections = chunk.section.block_sections.read().map_err(|_| {
                    WritingError::Message("block_sections read lock poisoned".into())
                })?;
                let biome_sections = chunk.section.biome_sections.read().map_err(|_| {
                    WritingError::Message("biome_sections read lock poisoned".into())
                })?;

                let mut sec_props = Vec::with_capacity(block_sections.len());
                scratch.prev_biome_wire.clear();
                scratch.chunk_headers.write_u8(block_sections.len() as u8)?;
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

                    let block_net = block_palette.convert_network();
                    match block_net.palette {
                        NetworkPalette::Single(registry_id) => {
                            let d = *scratch.dict_map.entry(registry_id).or_insert_with(|| {
                                let idx = scratch.dict.len() as i32;
                                scratch.dict.push(registry_id);
                                idx
                            });
                            scratch.chunk_headers.write_u8(0)?;
                            scratch.chunk_headers.write_var_int(&VarInt(d))?;
                            let (op, em) = state_opacity_and_emission(registry_id);
                            sec_props.push(SectionLightProps::Uniform { op, em });
                        }
                        NetworkPalette::Indirect(palette)
                            if palette.len() > 1
                                && palette.len() <= 256
                                && block_net.bits_per_entry >= 4 =>
                        {
                            unpack_longs_i64_into(
                                &block_net.packed_data,
                                block_net.bits_per_entry,
                                &mut vals,
                            );
                            deduplicate_palette(
                                &palette,
                                &mut vals,
                                &mut scratch.dedup_seen,
                                &mut scratch.dedup_remap,
                                &mut scratch.unique_pal,
                            );
                            if scratch.unique_pal.len() == 1 {
                                let id = scratch.unique_pal[0];
                                let d = *scratch.dict_map.entry(id).or_insert_with(|| {
                                    let idx = scratch.dict.len() as i32;
                                    scratch.dict.push(id);
                                    idx
                                });
                                scratch.chunk_headers.write_u8(0)?;
                                scratch.chunk_headers.write_var_int(&VarInt(d))?;
                                let (op, em) = state_opacity_and_emission(id);
                                sec_props.push(SectionLightProps::Uniform { op, em });
                            } else {
                                let ulen = scratch.unique_pal.len();
                                let bits = ((ulen - 1).ilog2() as u8 + 1).max(4);
                                scratch.chunk_headers.write_u8(1)?;
                                scratch.chunk_headers.write_u8(bits)?;
                                scratch.chunk_headers.write_var_int(&VarInt(ulen as i32))?;
                                let mut all_same = true;
                                let mut first_packed = 0u8;
                                let mut any_emissive = false;
                                for (k, &id) in scratch.unique_pal.iter().enumerate() {
                                    let d = *scratch.dict_map.entry(id).or_insert_with(|| {
                                        let idx = scratch.dict.len() as i32;
                                        scratch.dict.push(id);
                                        idx
                                    });
                                    scratch.chunk_headers.write_var_int(&VarInt(d))?;
                                    let (op, em) = state_opacity_and_emission(id);
                                    let packed = op | (em << 4);
                                    pal_op_em[k] = packed;
                                    if k == 0 {
                                        first_packed = packed;
                                    } else if packed != first_packed {
                                        all_same = false;
                                    }
                                    if em != 0 {
                                        any_emissive = true;
                                    }
                                }
                                encode_block_section(
                                    &vals,
                                    ulen,
                                    &mut scratch.rc,
                                    &mut scratch.literal_escapes,
                                    &mut scratch.mtf,
                                );
                                if all_same {
                                    sec_props.push(SectionLightProps::Uniform {
                                        op: first_packed & 0x0F,
                                        em: first_packed >> 4,
                                    });
                                } else {
                                    let offset = scratch.op_em_slab.len();
                                    scratch.op_em_slab.reserve(4096);
                                    for &idx in &vals {
                                        scratch.op_em_slab.push(pal_op_em[usize::from(idx)]);
                                    }
                                    sec_props.push(SectionLightProps::Slab {
                                        offset,
                                        any_emissive,
                                    });
                                }
                            }
                        }
                        NetworkPalette::Indirect(palette) => {
                            scratch.chunk_headers.write_u8(2)?;
                            scratch.chunk_headers.write_u8(block_net.bits_per_entry)?;
                            scratch
                                .chunk_headers
                                .write_var_int(&VarInt(palette.len() as i32))?;
                            for &id in &palette {
                                scratch.chunk_headers.write_var_int(&id.into())?;
                            }
                            scratch
                                .chunk_headers
                                .write_var_int(&VarInt(block_net.packed_data.len() as i32))?;
                            for packed in &block_net.packed_data {
                                scratch.chunk_headers.write_i64_be(*packed)?;
                            }
                            unpack_longs_i64_into(
                                &block_net.packed_data,
                                block_net.bits_per_entry,
                                &mut vals,
                            );
                            let offset = scratch.op_em_slab.len();
                            scratch.op_em_slab.reserve(4096);
                            let mut any_emissive = false;
                            for &idx in &vals {
                                let id = palette.get(usize::from(idx)).copied().unwrap_or(0);
                                let (op, em) = state_opacity_and_emission(id);
                                if em != 0 {
                                    any_emissive = true;
                                }
                                scratch.op_em_slab.push(op | (em << 4));
                            }
                            sec_props.push(SectionLightProps::Slab {
                                offset,
                                any_emissive,
                            });
                        }
                        NetworkPalette::Direct => {
                            scratch.chunk_headers.write_u8(2)?;
                            scratch.chunk_headers.write_u8(block_net.bits_per_entry)?;
                            scratch.chunk_headers.write_var_int(&VarInt(0))?;
                            scratch
                                .chunk_headers
                                .write_var_int(&VarInt(block_net.packed_data.len() as i32))?;
                            for packed in &block_net.packed_data {
                                scratch.chunk_headers.write_i64_be(*packed)?;
                            }
                            unpack_longs_i64_into(
                                &block_net.packed_data,
                                block_net.bits_per_entry,
                                &mut vals,
                            );
                            let offset = scratch.op_em_slab.len();
                            scratch.op_em_slab.reserve(4096);
                            let mut any_emissive = false;
                            for &id in &vals {
                                let (op, em) = state_opacity_and_emission(id);
                                if em != 0 {
                                    any_emissive = true;
                                }
                                scratch.op_em_slab.push(op | (em << 4));
                            }
                            sec_props.push(SectionLightProps::Slab {
                                offset,
                                any_emissive,
                            });
                        }
                    }

                    // Biomes (deduplicated against the previous section in this chunk).
                    scratch.cur_biome_wire.clear();
                    let biome_net = biome_palette.convert_network();
                    scratch.cur_biome_wire.write_u8(biome_net.bits_per_entry)?;
                    match biome_net.palette {
                        NetworkPalette::Single(id) => {
                            scratch.cur_biome_wire.write_var_int(&id.into())?;
                        }
                        NetworkPalette::Indirect(palette) => {
                            scratch
                                .cur_biome_wire
                                .write_var_int(&VarInt(palette.len() as i32))?;
                            for id in palette {
                                scratch.cur_biome_wire.write_var_int(&id.into())?;
                            }
                            scratch
                                .cur_biome_wire
                                .write_var_int(&VarInt(biome_net.packed_data.len() as i32))?;
                            for packed in &biome_net.packed_data {
                                scratch.cur_biome_wire.write_i64_be(*packed)?;
                            }
                        }
                        NetworkPalette::Direct => {
                            scratch
                                .cur_biome_wire
                                .write_var_int(&VarInt(biome_net.packed_data.len() as i32))?;
                            for packed in &biome_net.packed_data {
                                scratch.cur_biome_wire.write_i64_be(*packed)?;
                            }
                        }
                    }
                    if section_index > 0 && scratch.cur_biome_wire == scratch.prev_biome_wire {
                        scratch.chunk_headers.write_u8(BIOME_REPEAT_TAG)?;
                    } else {
                        scratch.chunk_headers.write_slice(&scratch.cur_biome_wire)?;
                        scratch.prev_biome_wire.clear();
                        scratch
                            .prev_biome_wire
                            .extend_from_slice(&scratch.cur_biome_wire);
                    }
                }
                sec_props
            };
        scratch.all_decoded.push(decoded_sections);

        // Block entities (exact vanilla wire layout)
        let block_entities = chunk
            .pending_block_entities
            .lock()
            .map_err(|_| WritingError::Message("block_entities lock poisoned".into()))?;
        scratch
            .chunk_headers
            .write_var_int(&VarInt(block_entities.len() as i32))?;
        for (pos, nbt) in block_entities.iter() {
            let local_xz = ((get_local_cord(pos.0.x) & 0xF) << 4) | (get_local_cord(pos.0.z) & 0xF);
            scratch.chunk_headers.write_u8(local_xz as u8)?;
            scratch.chunk_headers.write_i16_be(pos.0.y as i16)?;
            let id = nbt.get_string("id").map_or(0, |id_str| {
                let name = id_str.split(':').next_back().unwrap_or(id_str);
                pumpkin_data::block_properties::BLOCK_ENTITY_TYPES
                    .iter()
                    .position(|&n| n == name)
                    .unwrap_or(0)
            });
            scratch.chunk_headers.write_var_int(&VarInt(id as i32))?;
            let client_nbt: NbtCompound = block_entity_client_nbt(nbt);
            write_compound_nbt(&mut scratch.chunk_headers, &client_nbt, version)?;
        }
    }

    // Pass 2: sky and block light headers + range-coded light nibbles / BFS residuals.
    let mut nibs = [0u8; 4096];
    let mut res = [0u8; 4096];
    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let decoded_sections = &scratch.all_decoded[chunk_idx];
        let light_engine = chunk
            .light_engine
            .lock()
            .map_err(|_| WritingError::Message("light_engine lock poisoned".into()))?;
        let num_sections = light_engine.sky_light.len();
        scratch.light_headers.write_u8(num_sections as u8)?;

        let need_sky =
            section_has_non_uniform_full(&light_engine.sky_light, decoded_sections.len());
        let need_blk =
            section_has_non_uniform_full(&light_engine.block_light, decoded_sections.len());

        let mut op_filled = false;
        if need_sky {
            fill_chunk_opacity(decoded_sections, &scratch.op_em_slab, &mut scratch.op);
            op_filled = true;
            compute_sky_light_prediction(
                decoded_sections,
                &scratch.op,
                &mut scratch.light,
                &mut scratch.buckets,
                &mut scratch.cur_bucket,
            );
        }

        for (sec_idx, section) in light_engine.sky_light.iter().enumerate() {
            match section {
                LightContainer::Empty(_) => scratch.light_headers.write_u8(0)?,
                LightContainer::Uniform(level) => {
                    scratch.light_headers.write_u8(1)?;
                    scratch.light_headers.write_u8((*level << 4) | *level)?;
                }
                LightContainer::Full(data) => {
                    let slice = data.as_slice();
                    let first = slice[0];
                    if slice.iter().all(|&b| b == first) {
                        scratch.light_headers.write_u8(1)?;
                        scratch.light_headers.write_u8(first)?;
                    } else if sec_idx < decoded_sections.len() {
                        let pred = &scratch.light[(sec_idx << 12)..((sec_idx + 1) << 12)];
                        let mut diff_or = 0u8;
                        for (bi, &bv) in slice.iter().enumerate().take(2048) {
                            let r0 = (bv & 0xF).wrapping_sub(pred[bi * 2]) & 0xF;
                            let r1 = (bv >> 4).wrapping_sub(pred[bi * 2 + 1]) & 0xF;
                            res[bi * 2] = r0;
                            res[bi * 2 + 1] = r1;
                            diff_or |= r0 | r1;
                        }
                        if diff_or == 0 {
                            scratch.light_headers.write_u8(3)?;
                        } else {
                            scratch.light_headers.write_u8(4)?;
                            encode_light_residual(&res, true, &mut scratch.rc);
                        }
                    } else {
                        for (bi, &bv) in slice.iter().enumerate().take(2048) {
                            nibs[bi * 2] = bv & 0xF;
                            nibs[bi * 2 + 1] = bv >> 4;
                        }
                        scratch.light_headers.write_u8(2)?;
                        encode_light_nibbles(&nibs, true, &mut scratch.rc);
                    }
                }
            }
        }

        let has_blk_pred = if need_blk {
            if !op_filled {
                fill_chunk_opacity(decoded_sections, &scratch.op_em_slab, &mut scratch.op);
            }
            compute_block_light_prediction(
                decoded_sections,
                &scratch.op_em_slab,
                &scratch.op,
                &mut scratch.light,
                &mut scratch.buckets,
                &mut scratch.cur_bucket,
            )
        } else {
            false
        };

        for (sec_idx, section) in light_engine.block_light.iter().enumerate() {
            match section {
                LightContainer::Empty(_) => scratch.light_headers.write_u8(0)?,
                LightContainer::Uniform(level) => {
                    scratch.light_headers.write_u8(1)?;
                    scratch.light_headers.write_u8((*level << 4) | *level)?;
                }
                LightContainer::Full(data) => {
                    let slice = data.as_slice();
                    let first = slice[0];
                    if slice.iter().all(|&b| b == first) {
                        scratch.light_headers.write_u8(1)?;
                        scratch.light_headers.write_u8(first)?;
                    } else if sec_idx < decoded_sections.len() {
                        let mut diff_or = 0u8;
                        if has_blk_pred {
                            let pred = &scratch.light[(sec_idx << 12)..((sec_idx + 1) << 12)];
                            for (bi, &bv) in slice.iter().enumerate().take(2048) {
                                let r0 = (bv & 0xF).wrapping_sub(pred[bi * 2]) & 0xF;
                                let r1 = (bv >> 4).wrapping_sub(pred[bi * 2 + 1]) & 0xF;
                                res[bi * 2] = r0;
                                res[bi * 2 + 1] = r1;
                                diff_or |= r0 | r1;
                            }
                        } else {
                            for (bi, &bv) in slice.iter().enumerate().take(2048) {
                                let r0 = bv & 0xF;
                                let r1 = bv >> 4;
                                res[bi * 2] = r0;
                                res[bi * 2 + 1] = r1;
                                diff_or |= r0 | r1;
                            }
                        }
                        if diff_or == 0 {
                            scratch.light_headers.write_u8(3)?;
                        } else {
                            scratch.light_headers.write_u8(4)?;
                            encode_light_residual(&res, false, &mut scratch.rc);
                        }
                    } else {
                        for (bi, &bv) in slice.iter().enumerate().take(2048) {
                            nibs[bi * 2] = bv & 0xF;
                            nibs[bi * 2 + 1] = bv >> 4;
                        }
                        scratch.light_headers.write_u8(2)?;
                        encode_light_nibbles(&nibs, false, &mut scratch.rc);
                    }
                }
            }
        }
    }

    // Assemble final v4 payload: version + count + shared dict + chunk headers + light headers + tail.
    let rc_bytes = scratch.rc.finish_into_slice();
    let mut out = Vec::with_capacity(
        32 + scratch.dict.len() * 3
            + scratch.chunk_headers.len()
            + scratch.light_headers.len()
            + scratch.literal_escapes.len()
            + rc_bytes.len(),
    );
    out.push(VERSION);
    out.write_var_int(&VarInt(chunks.len() as i32))?;
    out.write_var_int(&VarInt(scratch.dict.len() as i32))?;
    for &state_id in &scratch.dict {
        out.write_var_int(&state_id.into())?;
    }
    out.write_slice(&scratch.chunk_headers)?;
    out.write_slice(&scratch.light_headers)?;
    out.write_var_int(&VarInt(scratch.literal_escapes.len() as i32))?;
    out.write_slice(&scratch.literal_escapes)?;
    out.write_var_int(&VarInt(rc_bytes.len() as i32))?;
    out.write_slice(rc_bytes)?;

    Ok(out)
}

/// Serializes one or more chunks into a single clientbound `CCustomPayload` packet
/// (with packet id prefix) for `moddedmc:compact_chunk` v4.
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
    use super::{
        CTX_LIGHT_NZ_BASE, CTX_LIGHT_ZERO_BASE, CTX_LIT_BASE, CTX_LIT2_BASE, CTX_LIT3_BASE,
        RECIP_46_LEN, RangeEncoder, SectionLightProps, compute_block_light_prediction,
        compute_sky_light_prediction, div_range_by_total, encode_block_section,
        encode_light_nibbles, encode_light_residual, fill_chunk_opacity,
    };

    fn ref_propagate_light_bfs(light: &mut [u8], op: &[u8], height: usize) {
        let total = height << 8;
        let mut buckets: [Vec<u32>; 16] = std::array::from_fn(|_| Vec::new());
        for idx in 0..total {
            let lvl = light[idx];
            if lvl < 2 {
                continue;
            }
            let x = idx & 15;
            let z = (idx >> 4) & 15;
            let y = idx >> 8;
            let has_lower = (x > 0 && light[idx - 1] + 1 < lvl)
                || (x < 15 && light[idx + 1] + 1 < lvl)
                || (z > 0 && light[idx - 16] + 1 < lvl)
                || (z < 15 && light[idx + 16] + 1 < lvl)
                || (y > 0 && light[idx - 256] + 1 < lvl)
                || (y + 1 < height && light[idx + 256] + 1 < lvl);
            if has_lower {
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
                let x = idx & 15;
                let z = (idx >> 4) & 15;
                let y = idx >> 8;
                let mut relax = |n: usize| {
                    let cost = usize::from(op[n]).max(1);
                    if lvl > cost {
                        let next = (lvl - cost) as u8;
                        if next > light[n] {
                            light[n] = next;
                            if next >= 2 {
                                buckets[usize::from(next)].push(n as u32);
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
    }

    #[expect(clippy::too_many_lines)]
    fn ref_encode_block_section(
        vals: &[u16; 4096],
        palette_len: usize,
        rc: &mut RangeEncoder,
        literal_escapes: &mut Vec<u8>,
    ) {
        let mut mtf: Vec<u16> = (0..palette_len as u16).collect();
        let mut is_lit = [0u8; 4096];
        let mut run = 0u32;
        let mut prev_rank_nz = 0usize;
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
                let avail = mtf.len().saturating_sub(excluded);
                let mut rank = 0usize;
                let mut adj_rank = 0usize;
                for (pos, &item) in mtf.iter().enumerate() {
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
                    mtf.copy_within(0..rank, 1);
                    mtf[0] = target;
                }
                if avail > 1 {
                    if avail == 2 {
                        rc.encode(CTX_LIT2_BASE + prev_rank_nz, adj_rank);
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

    fn ref_encode_light_residual(res: &[u8; 4096], sky: bool, rc: &mut RangeEncoder) {
        let sky_bit = usize::from(sky);
        let mut zero_run = 0u32;
        for step in 0..4096 {
            let y_scan = step >> 8;
            let y = if sky { 15 - y_scan } else { y_scan };
            let z = (step >> 4) & 15;
            let x = step & 15;
            let i = (y << 8) | (z << 4) | x;
            let prev_nz = usize::from(
                (x > 0 && res[i - 1] != 0)
                    || (z > 0 && res[i - 16] != 0)
                    || (y_scan > 0 && res[if sky { i + 256 } else { i - 256 }] != 0),
            );
            let border = usize::from(x == 0 || x == 15 || z == 0 || z == 15);
            let rb = match zero_run {
                0 => 0,
                1..=3 => 1,
                4..=15 => 2,
                _ => 3,
            };
            let zctx = CTX_LIGHT_ZERO_BASE | (sky_bit << 4) | (prev_nz << 3) | (border << 2) | rb;
            let d = usize::from(res[i] & 0xF);
            if d == 0 {
                rc.encode(zctx, 0);
                zero_run += 1;
            } else {
                rc.encode(zctx, 1);
                rc.encode(CTX_LIGHT_NZ_BASE | (sky_bit << 1) | prev_nz, d - 1);
                zero_run = 0;
            }
        }
    }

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
                assert_eq!(div_range_by_total(r, tot), r / (tot as u32));
            }
            let near = u32::MAX - (u32::MAX % (tot as u32));
            for r in [near.saturating_sub(1), near] {
                assert_eq!(div_range_by_total(r, tot), r / (tot as u32));
            }
        }
    }

    #[test]
    fn fast_block_and_light_encoders_are_bit_exact() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for &pal_len in &[2usize, 3, 4, 12, 32, 200] {
            let mut vals = [0u16; 4096];
            for i in 0..4096 {
                vals[i] = if i % 7 == 0 {
                    (next() as usize % pal_len) as u16
                } else {
                    vals[i.saturating_sub(1)]
                };
            }
            let mut rc_fast = RangeEncoder::new();
            let mut esc_fast = Vec::new();
            let mut mtf = Vec::new();
            encode_block_section(&vals, pal_len, &mut rc_fast, &mut esc_fast, &mut mtf);
            let mut rc_ref = RangeEncoder::new();
            let mut esc_ref = Vec::new();
            ref_encode_block_section(&vals, pal_len, &mut rc_ref, &mut esc_ref);
            assert_eq!(esc_fast, esc_ref);
            assert_eq!(rc_fast.finish_into_slice(), rc_ref.finish_into_slice());
        }
        for sky in [false, true] {
            for density in [0u64, 1, 5, 30, 100] {
                let mut res = [0u8; 4096];
                for slot in &mut res {
                    if (next() % 100) < density {
                        *slot = ((next() % 15) + 1) as u8;
                    }
                }
                let mut rc_fast = RangeEncoder::new();
                encode_light_residual(&res, sky, &mut rc_fast);
                let mut rc_ref = RangeEncoder::new();
                ref_encode_light_residual(&res, sky, &mut rc_ref);
                assert_eq!(rc_fast.finish_into_slice(), rc_ref.finish_into_slice());
            }
        }
        let nibs = [7u8; 4096];
        let mut rc_a = RangeEncoder::new();
        encode_light_nibbles(&nibs, true, &mut rc_a);
        assert!(!rc_a.finish_into_slice().is_empty());
    }

    #[test]
    fn fast_light_predictions_match_reference_bfs() {
        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let n = 8usize;
        let total = n << 12;
        let height = n << 4;
        let mut slab = Vec::new();
        let mut sections = Vec::with_capacity(n);
        sections.push(SectionLightProps::Uniform { op: 15, em: 0 });
        let off1 = slab.len();
        for i in 0..4096 {
            let (x, z, y) = (i & 15, (i >> 4) & 15, i >> 8);
            let (op, em) = if (4..12).contains(&x) && (4..12).contains(&z) && (2..10).contains(&y) {
                if x == 7 && z == 7 && y == 4 {
                    (0, 14)
                } else {
                    (0, 0)
                }
            } else {
                (15, 0)
            };
            slab.push(op | (em << 4));
        }
        sections.push(SectionLightProps::Slab {
            offset: off1,
            any_emissive: true,
        });
        sections.push(SectionLightProps::Uniform { op: 0, em: 0 });
        let off3 = slab.len();
        for _ in 0..4096 {
            let (op, em) = match next() % 20 {
                0..=10 => (0, 0),
                11..=14 => (1, 0),
                15..=18 => (15, 0),
                _ => (0, 15),
            };
            slab.push(op | (em << 4));
        }
        sections.push(SectionLightProps::Slab {
            offset: off3,
            any_emissive: true,
        });
        sections.push(SectionLightProps::Uniform { op: 1, em: 0 });
        for _ in 5..n {
            sections.push(SectionLightProps::Uniform { op: 0, em: 0 });
        }
        let mut op = Vec::new();
        fill_chunk_opacity(&sections, &slab, &mut op);
        let mut ref_sky = vec![0u8; total];
        let mut col_lit = [15u8; 256];
        for s in (0..n).rev() {
            let base_s = s << 12;
            for y in (0..16).rev() {
                let row = base_s | (y << 8);
                for xz in 0..256 {
                    let o = op[row | xz];
                    if o > 0 {
                        col_lit[xz] = col_lit[xz].saturating_sub(o);
                    }
                    ref_sky[row | xz] = col_lit[xz];
                }
            }
        }
        ref_propagate_light_bfs(&mut ref_sky, &op, height);
        let mut ref_blk = vec![0u8; total];
        for (s, &sec) in sections.iter().enumerate() {
            let base = s << 12;
            match sec {
                SectionLightProps::Uniform { em, .. } => {
                    if em != 0 {
                        ref_blk[base..base + 4096].fill(em);
                    }
                }
                SectionLightProps::Slab { offset, .. } => {
                    for i in 0..4096 {
                        ref_blk[base + i] = slab[offset + i] >> 4;
                    }
                }
            }
        }
        ref_propagate_light_bfs(&mut ref_blk, &op, height);
        let mut fast_sky = Vec::new();
        let mut fast_blk = Vec::new();
        let mut buckets: [Vec<u32>; 16] = std::array::from_fn(|_| Vec::new());
        let mut cur_bucket = Vec::new();
        compute_sky_light_prediction(&sections, &op, &mut fast_sky, &mut buckets, &mut cur_bucket);
        assert_eq!(fast_sky, ref_sky);
        assert!(compute_block_light_prediction(
            &sections,
            &slab,
            &op,
            &mut fast_blk,
            &mut buckets,
            &mut cur_bucket
        ));
        assert_eq!(fast_blk, ref_blk);
    }
}
