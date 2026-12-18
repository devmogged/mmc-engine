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

fn unpack_longs_i64_into(longs: &[i64], count: usize, bits: u8, out: &mut Vec<u16>) {
    let per_long = 64 / usize::from(bits);
    let mask = (1u64 << bits) - 1;
    out.resize(count, 0);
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
    if idx < count {
        out[idx..count].fill(0);
    }
}

fn deduplicate_palette(
    palette: &[u16],
    vals: &mut [u16],
    seen: &mut FxHashMap<u16, u16>,
    remap: &mut Vec<u16>,
) -> Vec<u16> {
    let mut unique: Vec<u16> = Vec::with_capacity(palette.len());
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
    unique
}

#[expect(clippy::too_many_lines)]
fn encode_block_section(
    vals: &[u16],
    palette_len: usize,
    rc: &mut RangeEncoder,
    literal_escapes: &mut Vec<u8>,
    mtf: &mut Vec<u16>,
) {
    mtf.clear();
    mtf.extend(0..palette_len as u16);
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
            rc.encode(zctx, 0);
            zero_run += 1;
        } else {
            rc.encode(zctx, 1);
            rc.encode(CTX_LIGHT_NZ_BASE | (sky_bit << 1) | all_eq, delta - 1);
            zero_run = 0;
        }
    }
}

/// Encodes a 4,096-nibble lossless BFS light residual `(actual - pred) & 0xF`.
fn encode_light_residual(res: &[u8; 4096], sky: bool, rc: &mut RangeEncoder) {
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

enum SectionLightProps {
    Uniform(u8),
    Dense(Box<[u8]>),
}

#[inline]
fn state_light_props(state_id: u16) -> u8 {
    if state_id == 0 {
        0
    } else {
        BlockStateId::new(state_id).map_or(0, |s| {
            let st = s.to_state();
            (st.opacity.min(15) << 4) | st.luminance.min(15)
        })
    }
}

fn section_light_props_from_palette(
    palette: &[u16],
    vals: &[u16],
    pp: &mut Vec<u8>,
) -> SectionLightProps {
    pp.clear();
    let (mut first, mut all_same) = (None, true);
    for &id in palette {
        let p = state_light_props(id);
        pp.push(p);
        match first {
            None => first = Some(p),
            Some(f) if f != p => all_same = false,
            _ => {}
        }
    }
    if all_same {
        return SectionLightProps::Uniform(first.unwrap_or(0));
    }
    SectionLightProps::Dense(
        vals.iter()
            .map(|&s| pp.get(usize::from(s)).copied().unwrap_or(0))
            .collect(),
    )
}

struct LightScratch {
    op: Vec<u8>,
    sky: Vec<u8>,
    blk: Vec<u8>,
    buckets: [Vec<u32>; 16],
    queue: Vec<u32>,
}

impl LightScratch {
    fn new() -> Self {
        Self {
            op: Vec::new(),
            sky: Vec::new(),
            blk: Vec::new(),
            buckets: std::array::from_fn(|_| Vec::new()),
            queue: Vec::new(),
        }
    }
}

fn propagate_light_bfs(
    light: &mut [u8],
    op: &[u8],
    height: usize,
    y_min: usize,
    y_max: usize,
    buckets: &mut [Vec<u32>; 16],
    queue: &mut Vec<u32>,
) {
    if height == 0 || y_min > y_max {
        return;
    }
    for b in &mut buckets[2..] {
        b.clear();
    }
    for idx in (y_min << 8)..((y_max + 1).min(height) << 8) {
        let lvl = light[idx];
        if lvl < 2 {
            continue;
        }
        let (x, z, y) = (idx & 15, (idx >> 4) & 15, idx >> 8);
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
        queue.clear();
        std::mem::swap(&mut buckets[lvl], queue);
        for &idx_u32 in queue.iter() {
            let idx = idx_u32 as usize;
            if usize::from(light[idx]) != lvl {
                continue;
            }
            let (x, z, y) = (idx & 15, (idx >> 4) & 15, idx >> 8);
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
fn compute_chunk_light_predictions(
    sections: &[SectionLightProps],
    need_sky: bool,
    need_blk: bool,
    scratch: &mut LightScratch,
) {
    let (n, total, height) = (sections.len(), sections.len() << 12, sections.len() << 4);
    scratch.op.resize(total, 0);
    if need_blk {
        scratch.blk.resize(total, 0);
    }
    let (mut em_min, mut em_max) = (height, 0usize);
    for (s, sec) in sections.iter().enumerate() {
        let base = s << 12;
        match sec {
            SectionLightProps::Uniform(p) => {
                scratch.op[base..base + 4096].fill(*p >> 4);
                if need_blk {
                    let e = *p & 0xF;
                    scratch.blk[base..base + 4096].fill(e);
                    if e != 0 {
                        em_min = em_min.min(s << 4);
                        em_max = em_max.max((s << 4) | 15);
                    }
                }
            }
            SectionLightProps::Dense(props) => {
                let op_sec = &mut scratch.op[base..base + 4096];
                if need_blk {
                    let blk_sec = &mut scratch.blk[base..base + 4096];
                    let mut any_e = false;
                    for ((o, b), &p) in op_sec.iter_mut().zip(blk_sec.iter_mut()).zip(props.iter())
                    {
                        *o = p >> 4;
                        let e = p & 0xF;
                        *b = e;
                        if e != 0 {
                            any_e = true;
                        }
                    }
                    if any_e {
                        em_min = em_min.min(s << 4);
                        em_max = em_max.max((s << 4) | 15);
                    }
                } else {
                    for (o, &p) in op_sec.iter_mut().zip(props.iter()) {
                        *o = p >> 4;
                    }
                }
            }
        }
    }
    if need_sky {
        scratch.sky.resize(total, 0);
        let mut col_lit = [15u8; 256];
        let (mut all_15, mut top_non_15, mut bot_nz, mut any_nz) = (true, None, height, true);
        for s in (0..n).rev() {
            let base_s = s << 12;
            if !any_nz {
                scratch.sky[base_s..base_s + 4096].fill(0);
                continue;
            }
            if all_15 && matches!(sections[s], SectionLightProps::Uniform(p) if (p >> 4) == 0) {
                scratch.sky[base_s..base_s + 4096].fill(15);
                bot_nz = s << 4;
                continue;
            }
            for y in (0..16).rev() {
                let (abs_y, row) = ((s << 4) | y, base_s | (y << 8));
                let (mut r15, mut rnz) = (true, false);
                for xz in 0..256 {
                    let o = scratch.op[row | xz];
                    if o > 0 {
                        col_lit[xz] = col_lit[xz].saturating_sub(o);
                    }
                    let v = col_lit[xz];
                    scratch.sky[row | xz] = v;
                    if v < 15 {
                        r15 = false;
                    }
                    if v > 0 {
                        rnz = true;
                    }
                }
                if !r15 && top_non_15.is_none() {
                    all_15 = false;
                    top_non_15 = Some(abs_y);
                }
                if rnz {
                    bot_nz = abs_y;
                } else {
                    any_nz = false;
                    if row > base_s {
                        scratch.sky[base_s..row].fill(0);
                    }
                    break;
                }
            }
        }
        if let Some(top_y) = top_non_15
            && bot_nz < height
        {
            propagate_light_bfs(
                &mut scratch.sky,
                &scratch.op,
                height,
                bot_nz,
                (top_y + 1).min(height - 1),
                &mut scratch.buckets,
                &mut scratch.queue,
            );
        }
    }
    if need_blk && em_min <= em_max && em_min < height {
        propagate_light_bfs(
            &mut scratch.blk,
            &scratch.op,
            height,
            em_min,
            em_max,
            &mut scratch.buckets,
            &mut scratch.queue,
        );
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
    let mut all_decoded: Vec<Vec<SectionLightProps>> = Vec::with_capacity(chunks.len());
    let mut vals_scratch: Vec<u16> = vec![0u16; 4096];
    let mut props_palette: Vec<u8> = Vec::with_capacity(256);
    let mut dedup_seen: FxHashMap<u16, u16> = FxHashMap::default();
    let mut dedup_remap: Vec<u16> = Vec::new();
    let mut mtf_scratch: Vec<u16> = Vec::new();

    // Pass 1: block & biome headers + block entities + range-coded block sections (blocks first).
    for chunk in chunks {
        chunk_headers.write_i32_be(chunk.x)?;
        chunk_headers.write_i32_be(chunk.z)?;

        let decoded_sections: Vec<SectionLightProps> = {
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

                let block_net = block_palette.convert_network();
                match block_net.palette {
                    NetworkPalette::Single(registry_id) => {
                        let d = intern(registry_id);
                        chunk_headers.write_u8(0)?;
                        chunk_headers.write_var_int(&VarInt(d))?;
                        sec_blocks.push(SectionLightProps::Uniform(state_light_props(registry_id)));
                    }
                    NetworkPalette::Indirect(palette)
                        if palette.len() > 1
                            && palette.len() <= 256
                            && block_net.bits_per_entry >= 4 =>
                    {
                        unpack_longs_i64_into(
                            &block_net.packed_data,
                            4096,
                            block_net.bits_per_entry,
                            &mut vals_scratch,
                        );
                        let unique = deduplicate_palette(
                            &palette,
                            &mut vals_scratch,
                            &mut dedup_seen,
                            &mut dedup_remap,
                        );
                        if unique.len() == 1 {
                            let d = intern(unique[0]);
                            chunk_headers.write_u8(0)?;
                            chunk_headers.write_var_int(&VarInt(d))?;
                            sec_blocks
                                .push(SectionLightProps::Uniform(state_light_props(unique[0])));
                        } else {
                            let bits = ((unique.len() - 1).ilog2() as u8 + 1).max(4);
                            chunk_headers.write_u8(1)?;
                            chunk_headers.write_u8(bits)?;
                            chunk_headers.write_var_int(&VarInt(unique.len() as i32))?;
                            for &id in &unique {
                                let d = intern(id);
                                chunk_headers.write_var_int(&VarInt(d))?;
                            }
                            encode_block_section(
                                &vals_scratch,
                                unique.len(),
                                &mut rc,
                                &mut literal_escapes,
                                &mut mtf_scratch,
                            );
                            sec_blocks.push(section_light_props_from_palette(
                                &unique,
                                &vals_scratch,
                                &mut props_palette,
                            ));
                        }
                    }
                    NetworkPalette::Indirect(palette) => {
                        chunk_headers.write_u8(2)?;
                        chunk_headers.write_u8(block_net.bits_per_entry)?;
                        chunk_headers.write_var_int(&VarInt(palette.len() as i32))?;
                        for &id in &palette {
                            chunk_headers.write_var_int(&id.into())?;
                        }
                        chunk_headers.write_var_int(&VarInt(block_net.packed_data.len() as i32))?;
                        for packed in &block_net.packed_data {
                            chunk_headers.write_i64_be(*packed)?;
                        }
                        unpack_longs_i64_into(
                            &block_net.packed_data,
                            4096,
                            block_net.bits_per_entry,
                            &mut vals_scratch,
                        );
                        sec_blocks.push(section_light_props_from_palette(
                            &palette,
                            &vals_scratch,
                            &mut props_palette,
                        ));
                    }
                    NetworkPalette::Direct => {
                        chunk_headers.write_u8(2)?;
                        chunk_headers.write_u8(block_net.bits_per_entry)?;
                        chunk_headers.write_var_int(&VarInt(0))?;
                        chunk_headers.write_var_int(&VarInt(block_net.packed_data.len() as i32))?;
                        for packed in &block_net.packed_data {
                            chunk_headers.write_i64_be(*packed)?;
                        }
                        unpack_longs_i64_into(
                            &block_net.packed_data,
                            4096,
                            block_net.bits_per_entry,
                            &mut vals_scratch,
                        );
                        sec_blocks.push(SectionLightProps::Dense(
                            vals_scratch
                                .iter()
                                .map(|&id| state_light_props(id))
                                .collect(),
                        ));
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
    let mut light_scratch = LightScratch::new();
    for (chunk, decoded_sections) in chunks.iter().zip(all_decoded.iter()) {
        let light_engine = chunk
            .light_engine
            .lock()
            .map_err(|_| WritingError::Message("light_engine lock poisoned".into()))?;
        let has_non_uniform_full = |sections: &[LightContainer]| {
            sections.iter().enumerate().any(|(i, sec)| i < decoded_sections.len() && matches!(sec, LightContainer::Full(d) if { let s = d.as_slice(); s.iter().any(|&b| b != s[0]) }))
        };
        let need_sky = has_non_uniform_full(&light_engine.sky_light);
        let need_blk = has_non_uniform_full(&light_engine.block_light);
        if need_sky || need_blk {
            compute_chunk_light_predictions(
                decoded_sections,
                need_sky,
                need_blk,
                &mut light_scratch,
            );
        }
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
                        let pred = &light_scratch.sky[(sec_idx << 12)..((sec_idx + 1) << 12)];
                        let mut exact = true;
                        for (bi, &bv) in slice.iter().enumerate().take(2048) {
                            let r0 = (bv & 0xF).wrapping_sub(pred[bi * 2]) & 0xF;
                            let r1 = (bv >> 4).wrapping_sub(pred[bi * 2 + 1]) & 0xF;
                            res[bi * 2] = r0;
                            res[bi * 2 + 1] = r1;
                            if (r0 | r1) != 0 {
                                exact = false;
                            }
                        }
                        if exact {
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
                        let pred = &light_scratch.blk[(sec_idx << 12)..((sec_idx + 1) << 12)];
                        let mut exact = true;
                        for (bi, &bv) in slice.iter().enumerate().take(2048) {
                            let r0 = (bv & 0xF).wrapping_sub(pred[bi * 2]) & 0xF;
                            let r1 = (bv >> 4).wrapping_sub(pred[bi * 2 + 1]) & 0xF;
                            res[bi * 2] = r0;
                            res[bi * 2 + 1] = r1;
                            if (r0 | r1) != 0 {
                                exact = false;
                            }
                        }
                        if exact {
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
    fn fast_light_prediction_matches_full_scan_reference() {
        use super::{
            LightScratch, SectionLightProps, compute_chunk_light_predictions, propagate_light_bfs,
        };
        let mut s2 = vec![0u8; 4096].into_boxed_slice();
        for z in 0..16 {
            for x in 0..16 {
                if !(x == 7 && z == 7) {
                    s2[(10 << 8) | (z << 4) | x] = 15 << 4;
                }
                if x < 4 {
                    s2[(6 << 8) | (z << 4) | x] = 2 << 4;
                }
            }
        }
        s2[(2 << 8) | (3 << 4) | 3] = (15 << 4) | 15;
        let mut s1 = vec![15u8 << 4; 4096].into_boxed_slice();
        for y in 4..12 {
            for z in 2..14 {
                for x in 2..14 {
                    s1[(y << 8) | (z << 4) | x] = 0;
                }
            }
        }
        s1[(6 << 8) | (8 << 4) | 8] = 14;
        let sections = vec![
            SectionLightProps::Uniform(15 << 4),
            SectionLightProps::Dense(s1),
            SectionLightProps::Dense(s2),
            SectionLightProps::Uniform(0),
        ];
        let mut scratch = LightScratch::new();
        compute_chunk_light_predictions(&sections, true, true, &mut scratch);
        let (n, total, height) = (sections.len(), sections.len() << 12, sections.len() << 4);
        let (mut ref_op, mut ref_blk, mut ref_sky, mut col_lit) = (
            vec![0u8; total],
            vec![0u8; total],
            vec![0u8; total],
            [15u8; 256],
        );
        for (s, sec) in sections.iter().enumerate() {
            let b = s << 12;
            match sec {
                SectionLightProps::Uniform(p) => {
                    ref_op[b..b + 4096].fill(*p >> 4);
                    ref_blk[b..b + 4096].fill(*p & 0xF);
                }
                SectionLightProps::Dense(pr) => {
                    for (i, &p) in pr.iter().enumerate() {
                        ref_op[b + i] = p >> 4;
                        ref_blk[b + i] = p & 0xF;
                    }
                }
            }
        }
        for s in (0..n).rev() {
            let bs = s << 12;
            for y in (0..16).rev() {
                let row = bs | (y << 8);
                for xz in 0..256 {
                    let o = ref_op[row | xz];
                    if o > 0 {
                        col_lit[xz] = col_lit[xz].saturating_sub(o);
                    }
                    ref_sky[row | xz] = col_lit[xz];
                }
            }
        }
        let (mut rb, mut rq) = (std::array::from_fn(|_| Vec::new()), Vec::new());
        propagate_light_bfs(
            &mut ref_sky,
            &ref_op,
            height,
            0,
            height - 1,
            &mut rb,
            &mut rq,
        );
        propagate_light_bfs(
            &mut ref_blk,
            &ref_op,
            height,
            0,
            height - 1,
            &mut rb,
            &mut rq,
        );
        assert_eq!(scratch.sky, ref_sky);
        assert_eq!(scratch.blk, ref_blk);
    }
}
