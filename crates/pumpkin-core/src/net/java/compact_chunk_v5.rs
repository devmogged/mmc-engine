//! Compact negotiated chunk-and-light wire encoding (`moddedmc:compact_chunk`, v5).
//!
//! Keeps the exact v4 chunk/light framing (shared batch block-state dictionary,
//! zero-byte heightmaps, vertical biome deduplication, and deterministic intra-chunk
//! 6-neighbor BFS light prediction) and replaces the multi-symbol range coder with
//! a compact L1-resident 12-bit adaptive binary range coder (`shift = 4`).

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
    compact_chunk::CHANNEL,
    logical_shapes::{self, SectionSnapshot},
};

pub const CAPABILITY_V5: u32 = 0x0001_0000;
const VERSION: u8 = 5;
const BIOME_REPEAT_TAG: u8 = 0xFF;

#[inline]
const fn update_prob(prob: &mut u16, bit: u32) {
    if bit == 0 {
        *prob += (4096 - *prob) >> 4;
    } else {
        *prob -= *prob >> 4;
    }
}

struct BinRangeEncoder {
    low: u64,
    range: u32,
    cache: u8,
    cache_size: u64,
    out: Vec<u8>,
}

impl BinRangeEncoder {
    fn new() -> Self {
        Self {
            low: 0,
            range: u32::MAX,
            cache: 0,
            cache_size: 1,
            out: Vec::with_capacity(4096),
        }
    }

    fn shift_low(&mut self) {
        let carry = (self.low >> 32) as u8;
        if carry != 0 || (self.low as u32) < 0xFF00_0000 {
            let mut temp = self.cache;
            loop {
                self.out.push(temp.wrapping_add(carry));
                temp = 0xFF;
                self.cache_size -= 1;
                if self.cache_size == 0 {
                    break;
                }
            }
            self.cache = ((self.low >> 24) & 0xFF) as u8;
        }
        self.cache_size += 1;
        self.low = (self.low << 8) & 0xFFFF_FFFF;
    }

    #[inline]
    fn encode_bit(&mut self, prob: &mut u16, bit: u32) {
        let bound = (self.range >> 12) * u32::from(*prob);
        if bit == 0 {
            self.range = bound;
        } else {
            self.low += u64::from(bound);
            self.range -= bound;
        }
        update_prob(prob, bit);
        while self.range < 0x0100_0000 {
            self.range <<= 8;
            self.shift_low();
        }
    }

    #[inline]
    fn encode_tree4(&mut self, probs: &mut [u16; 16], val: u8) {
        let mut node = 1usize;
        for shift in (0..4).rev() {
            let bit = u32::from((val >> shift) & 1);
            self.encode_bit(&mut probs[node], bit);
            node = (node << 1) | (bit as usize);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        for _ in 0..5 {
            self.shift_low();
        }
        if !self.out.is_empty() {
            self.out.remove(0);
        }
        self.out
    }
}

struct V5BlockModels {
    ae: [u16; 64],
    c0: [u16; 512],
    c1: [u16; 512],
    c2: [u16; 256],
    c3: [u16; 256],
    c4: [u16; 128],
    aec: [u16; 64],
    lu: [[u16; 4]; 8],
    lb: [[u16; 16]; 8],
    le: [u16; 8],
}

impl V5BlockModels {
    const fn new() -> Self {
        Self {
            ae: [3584; 64],
            c0: [2048; 512],
            c1: [2048; 512],
            c2: [2048; 256],
            c3: [2048; 256],
            c4: [2048; 128],
            aec: [2048; 64],
            lu: [[2048; 4]; 8],
            lb: [[2048; 16]; 8],
            le: [2048; 8],
        }
    }

    #[inline]
    fn encode_lit(
        &mut self,
        enc: &mut BinRangeEncoder,
        escapes: &mut Vec<u8>,
        mtf: &mut [u16],
        excluded: &[i16],
        target: u16,
        prev_lit: usize,
    ) {
        let rem = mtf.len().saturating_sub(excluded.len());
        let mut pos = 0usize;
        let mut adj_rank = 0usize;
        for (idx, &item) in mtf.iter().enumerate() {
            if excluded.contains(&(item as i16)) {
                continue;
            }
            if item == target {
                pos = idx;
                break;
            }
            adj_rank += 1;
        }
        if pos > 0 {
            mtf.copy_within(0..pos, 1);
            mtf[0] = target;
        }
        if rem <= 1 {
            return;
        }
        let lctx = (prev_lit << 2) | (usize::from(rem > 4) << 1) | usize::from(rem > 16);
        for (u, prob) in self.lu[lctx].iter_mut().enumerate().take(3) {
            if rem == u + 1 {
                return;
            }
            if adj_rank == u {
                enc.encode_bit(prob, 0);
                return;
            }
            enc.encode_bit(prob, 1);
        }
        let tail_rem = rem - 3;
        let tail_val = adj_rank - 3;
        if tail_rem <= 1 {
            return;
        }
        if tail_rem <= 16 {
            enc.encode_tree4(&mut self.lb[lctx], tail_val as u8);
        } else if tail_val < 16 {
            enc.encode_bit(&mut self.le[lctx], 0);
            enc.encode_tree4(&mut self.lb[lctx], tail_val as u8);
        } else {
            enc.encode_bit(&mut self.le[lctx], 1);
            escapes.push(adj_rank as u8);
        }
    }
}

struct V5LightModels {
    res_zero: [u16; 64],
    res_match: [u16; 4],
    res_tree: [[u16; 16]; 4],
    nib_zero: [u16; 32],
    nib_tree: [[u16; 16]; 4],
}

impl V5LightModels {
    const fn new() -> Self {
        Self {
            res_zero: [3800; 64],
            res_match: [2048; 4],
            res_tree: [[2048; 16]; 4],
            nib_zero: [3800; 32],
            nib_tree: [[2048; 16]; 4],
        }
    }

    fn encode_residual(&mut self, res: &[u8; 4096], sky: bool, enc: &mut BinRangeEncoder) {
        let sb = usize::from(sky);
        let mut zrun = 0u32;
        for step in 0..4096 {
            let y_scan = step >> 8;
            let y = if sky { 15 - y_scan } else { y_scan };
            let z = (step >> 4) & 15;
            let x = step & 15;
            let i = (y << 8) | (z << 4) | x;
            let l = if x > 0 { res[i - 1] } else { 0 };
            let b = if z > 0 { res[i - 16] } else { 0 };
            let d = if y_scan > 0 {
                res[if sky { i + 256 } else { i - 256 }]
            } else {
                0
            };
            let pnz = usize::from((l | b | d) != 0);
            let cnt_nz = usize::from(l != 0) + usize::from(b != 0) + usize::from(d != 0);
            let border = usize::from(x == 0 || x == 15 || z == 0 || z == 15);
            let rb = match zrun {
                0 => 0,
                1..=3 => 1,
                4..=15 => 2,
                _ => 3,
            };
            let zctx = (sb << 5) | (cnt_nz.min(3) << 3) | (border << 2) | rb;
            let v = res[i] & 0xF;
            if v == 0 {
                enc.encode_bit(&mut self.res_zero[zctx], 0);
                zrun += 1;
            } else {
                enc.encode_bit(&mut self.res_zero[zctx], 1);
                zrun = 0;
                let nbr = if d != 0 && (d == l || d == b) {
                    d
                } else if l != 0 {
                    l
                } else if d != 0 {
                    d
                } else {
                    b
                };
                if nbr != 0 {
                    let mctx = (sb << 1) | usize::from(cnt_nz >= 2);
                    if v == nbr {
                        enc.encode_bit(&mut self.res_match[mctx], 0);
                        continue;
                    }
                    enc.encode_bit(&mut self.res_match[mctx], 1);
                }
                enc.encode_tree4(&mut self.res_tree[(sb << 1) | pnz], v - 1);
            }
        }
    }

    fn encode_nibbles(&mut self, nibs: &[u8; 4096], sky: bool, enc: &mut BinRangeEncoder) {
        let sb = usize::from(sky);
        let mut zrun = 0u32;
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
            let delta = nibs[i].wrapping_sub(pred) & 0xF;
            let rb = match zrun {
                0 => 0,
                1..=3 => 1,
                4..=15 => 2,
                _ => 3,
            };
            let extreme = usize::from(pred == 0 || pred == 15);
            let zctx = (sb << 4) | (all_eq << 3) | (extreme << 2) | rb;
            if delta == 0 {
                enc.encode_bit(&mut self.nib_zero[zctx], 0);
                zrun += 1;
            } else {
                enc.encode_bit(&mut self.nib_zero[zctx], 1);
                enc.encode_tree4(&mut self.nib_tree[(sb << 1) | all_eq], delta - 1);
                zrun = 0;
            }
        }
    }
}

#[expect(clippy::too_many_arguments, clippy::too_many_lines)]
fn encode_block_section_v5(
    vals: &[u16],
    sec_dict_ids: &[usize],
    prev_top: &mut [i16; 256],
    above_of: &mut [i16],
    dict_to_local: &mut [i16],
    models: &mut V5BlockModels,
    enc: &mut BinRangeEncoder,
    escapes: &mut Vec<u8>,
    mtf: &mut Vec<u16>,
) {
    let pal_len = sec_dict_ids.len();
    mtf.clear();
    mtf.extend(0..pal_len as u16);

    for (loc, &d_idx) in sec_dict_ids.iter().enumerate() {
        dict_to_local[d_idx] = loc as i16;
    }

    let mut grid = [-1i16; 4352];
    for xz in 0..256 {
        let pt = prev_top[xz];
        if pt >= 0 && (pt as usize) < dict_to_local.len() {
            grid[xz] = dict_to_local[pt as usize];
        }
    }
    let mut is_lit = [0u8; 4352];
    let mut run = 0u32;
    let mut prev_lit = 0usize;

    for (idx, &target_u16) in vals.iter().enumerate().take(4096) {
        let i = idx + 256;
        let x = i & 15;
        let z = (i >> 4) & 15;
        let l = if x > 0 { grid[i - 1] } else { -1 };
        let b = if z > 0 { grid[i - 16] } else { -1 };
        let d = grid[i - 256];
        let pl = if x > 0 { is_lit[i - 1] } else { 0 };
        let pz = if z > 0 { is_lit[i - 16] } else { 0 };
        let py = is_lit[i - 256];
        let sub = usize::from(pl | (pz << 1) | (py << 2));
        let dr = if x < 15 { grid[i - 255] } else { -1 };
        let df = if z < 15 { grid[i - 240] } else { -1 };
        let ab_loc = if d >= 0 {
            let ab_d = above_of[sec_dict_ids[d as usize]];
            if ab_d >= 0 && (ab_d as usize) < dict_to_local.len() {
                dict_to_local[ab_d as usize]
            } else {
                -1
            }
        } else {
            -1
        };
        let target = target_u16 as i16;

        if l >= 0 && l == b && l == d {
            let rb = match run {
                0 => 0,
                1 => 1,
                2..=7 => 2,
                _ => 3,
            };
            let eq_ahead = usize::from(dr == l && df == l);
            let ctx = sub | (rb << 3) | (eq_ahead << 5);
            if target == l {
                enc.encode_bit(&mut models.ae[ctx], 0);
                run += 1;
            } else {
                enc.encode_bit(&mut models.ae[ctx], 1);
                run = 0;
                let mut extra = [-1i16; 4];
                let mut ne = 0usize;
                for cand in [ab_loc, dr, df, mtf[0] as i16] {
                    if cand >= 0 && cand != l && !extra[..ne].contains(&cand) {
                        extra[ne] = cand;
                        ne += 1;
                    }
                }
                let mut matched = false;
                for (ci, &cand) in extra[..ne].iter().enumerate() {
                    let actx = (ci << 4) | (sub << 1) | usize::from(cand == ab_loc);
                    if target == cand {
                        enc.encode_bit(&mut models.aec[actx], 0);
                        matched = true;
                        break;
                    }
                    enc.encode_bit(&mut models.aec[actx], 1);
                }
                if !matched {
                    is_lit[i] = 1;
                    let mut excl = [0i16; 5];
                    excl[0] = l;
                    excl[1..=ne].copy_from_slice(&extra[..ne]);
                    models.encode_lit(enc, escapes, mtf, &excl[..=ne], target_u16, prev_lit);
                }
            }
        } else {
            run = 0;
            let hl = if x > 0 && z > 0 { grid[i - 17] } else { -1 };
            let vw = if x > 0 { grid[i - 257] } else { -1 };
            let vf = if z > 0 { grid[i - 272] } else { -1 };
            let g1 = if hl >= 0 && hl == l && b >= 0 && b != l {
                b
            } else if hl >= 0 && hl == b && l >= 0 && l != b {
                l
            } else {
                -1
            };
            let g2 = if vw >= 0 && vw == l && d >= 0 && d != l {
                d
            } else if vw >= 0 && vw == d && l >= 0 && l != d {
                l
            } else {
                -1
            };
            let g3 = if vf >= 0 && vf == b && d >= 0 && d != b {
                d
            } else if vf >= 0 && vf == d && b >= 0 && b != d {
                b
            } else {
                -1
            };

            let mut cands = [-1i16; 5];
            let mut weights = [0i32; 5];
            let mut nc = 0usize;
            for (v, bw) in [(l, 6), (b, 6), (d, 5), (dr, 2), (df, 2), (ab_loc, 3)] {
                if v < 0 {
                    continue;
                }
                if let Some(pos) = cands[..nc].iter().position(|&c| c == v) {
                    weights[pos] += bw;
                } else if nc < 5 {
                    cands[nc] = v;
                    weights[nc] = bw;
                    nc += 1;
                }
            }
            for k in 0..nc {
                let c = cands[k];
                if c == g1 {
                    weights[k] += 4;
                }
                if c == g2 {
                    weights[k] += 4;
                }
                if c == g3 {
                    weights[k] += 4;
                }
            }
            for k in 1..nc {
                let cv = cands[k];
                let wv = weights[k];
                let mut j = k;
                while j > 0 && weights[j - 1] < wv {
                    cands[j] = cands[j - 1];
                    weights[j] = weights[j - 1];
                    j -= 1;
                }
                cands[j] = cv;
                weights[j] = wv;
            }

            let mut matched = false;
            for (ci, &c) in cands[..nc].iter().enumerate() {
                let in_l = usize::from(c == l);
                let in_b = usize::from(c == b);
                let in_d = usize::from(c == d);
                let grad = usize::from(c == g1 || c == g2 || c == g3);
                let ahead = usize::from(c == dr || c == df);
                let ab = usize::from(c == ab_loc);
                let prob = match ci {
                    0 => {
                        &mut models.c0[(sub << 6)
                            | (in_l << 5)
                            | (in_b << 4)
                            | (in_d << 3)
                            | (grad << 2)
                            | (ahead << 1)
                            | ab]
                    }
                    1 => {
                        &mut models.c1[(sub << 6)
                            | (in_l << 5)
                            | (in_b << 4)
                            | (in_d << 3)
                            | (grad << 2)
                            | (ahead << 1)
                            | ab]
                    }
                    2 => {
                        &mut models.c2[(sub << 5)
                            | (in_l << 4)
                            | (in_b << 3)
                            | (in_d << 2)
                            | ((grad | ahead) << 1)
                            | ab]
                    }
                    3 => {
                        &mut models.c3[(sub << 5)
                            | (in_l << 4)
                            | (in_b << 3)
                            | (in_d << 2)
                            | ((grad | ahead) << 1)
                            | ab]
                    }
                    _ => {
                        &mut models.c4[(sub << 4)
                            | ((in_l | in_b | in_d) << 3)
                            | (grad << 2)
                            | (ahead << 1)
                            | ab]
                    }
                };
                if target == c {
                    enc.encode_bit(prob, 0);
                    matched = true;
                    break;
                }
                enc.encode_bit(prob, 1);
            }
            if !matched {
                is_lit[i] = 1;
                models.encode_lit(enc, escapes, mtf, &cands[..nc], target_u16, prev_lit);
            }
        }

        grid[i] = target;
        if d >= 0 && target != d {
            above_of[sec_dict_ids[d as usize]] = sec_dict_ids[target as usize] as i16;
        }
        prev_lit = usize::from(is_lit[i] != 0);
    }

    for (xz, slot) in prev_top.iter_mut().enumerate() {
        *slot = sec_dict_ids[grid[256 + 3840 + xz] as usize] as i16;
    }
    for &d_idx in sec_dict_ids {
        dict_to_local[d_idx] = -1;
    }
}

fn unpack_longs_i64(packed: &[i64], count: usize, bits: u8) -> Vec<u16> {
    let bits_usize = usize::from(bits);
    let per_long = 64 / bits_usize;
    let mask = (1u64 << bits_usize) - 1;
    let mut out = Vec::with_capacity(count);
    for &word in packed {
        let mut v = word as u64;
        for _ in 0..per_long {
            if out.len() >= count {
                break;
            }
            out.push((v & mask) as u16);
            v >>= bits_usize;
        }
    }
    out.resize(count, 0);
    out
}

fn deduplicate_palette(
    palette: &[u16],
    vals: &mut [u16],
    seen: &mut FxHashMap<u16, u16>,
    remap: &mut Vec<u16>,
) -> Vec<u16> {
    seen.clear();
    remap.clear();
    remap.reserve(palette.len());
    let mut unique = Vec::with_capacity(palette.len());
    for &id in palette {
        let next = *seen.entry(id).or_insert_with(|| {
            let idx = unique.len() as u16;
            unique.push(id);
            idx
        });
        remap.push(next);
    }
    if unique.len() != palette.len() {
        for slot in vals.iter_mut() {
            *slot = remap.get(usize::from(*slot)).copied().unwrap_or(0);
        }
    }
    unique
}

enum SectionBlocks {
    Uniform(u16),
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

fn propagate_light_bfs(light: &mut [u8], op: &[u8], height: usize) {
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

fn compute_chunk_light_predictions(sections: &[SectionBlocks]) -> (Vec<u8>, Vec<u8>) {
    let n = sections.len();
    let total = n << 12;
    let height = n << 4;
    let mut op = vec![0u8; total];
    let mut blk = vec![0u8; total];
    let mut any_emissive = false;
    for (s, sec) in sections.iter().enumerate() {
        let base = s << 12;
        match sec {
            SectionBlocks::Uniform(id) => {
                if *id != 0 {
                    let o = state_opacity(*id);
                    if o != 0 {
                        op[base..base + 4096].fill(o);
                    }
                    let e = state_emission(*id);
                    if e != 0 {
                        blk[base..base + 4096].fill(e);
                        any_emissive = true;
                    }
                }
            }
            SectionBlocks::Dense(ids) => {
                for (i, &id) in ids.iter().enumerate() {
                    if id != 0 {
                        let o = state_opacity(id);
                        if o != 0 {
                            op[base + i] = o;
                        }
                        let e = state_emission(id);
                        if e != 0 {
                            blk[base + i] = e;
                            any_emissive = true;
                        }
                    }
                }
            }
        }
    }

    let mut sky = vec![0u8; total];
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
                sky[row | xz] = col_lit[xz];
            }
        }
    }
    propagate_light_bfs(&mut sky, &op, height);
    if any_emissive {
        propagate_light_bfs(&mut blk, &op, height);
    }
    (sky, blk)
}

/// Encodes a batch of chunks into one `moddedmc:compact_chunk` v5 custom-payload body.
#[expect(clippy::too_many_lines)]
pub fn encode_compact_chunk_batch_payload_v5(
    chunks: &[&ChunkData],
    version: JavaMinecraftVersion,
    mut shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<Vec<u8>, WritingError> {
    let mut enc = BinRangeEncoder::new();
    let mut block_models = V5BlockModels::new();
    let mut light_models = V5LightModels::new();
    let mut literal_escapes = Vec::new();
    let mut dict: Vec<u16> = Vec::with_capacity(64);
    let mut dict_map: FxHashMap<u16, i32> = FxHashMap::default();
    let intern_state =
        |dict: &mut Vec<u16>, dict_map: &mut FxHashMap<u16, i32>, state_id: u16| -> i32 {
            *dict_map.entry(state_id).or_insert_with(|| {
                let idx = dict.len() as i32;
                dict.push(state_id);
                idx
            })
        };

    let mut chunk_headers = Vec::with_capacity(chunks.len() * 512);
    let mut all_decoded: Vec<Vec<SectionBlocks>> = Vec::with_capacity(chunks.len());
    let mut dedup_seen: FxHashMap<u16, u16> = FxHashMap::default();
    let mut dedup_remap: Vec<u16> = Vec::new();
    let mut mtf_scratch: Vec<u16> = Vec::new();
    let mut sec_dict_ids: Vec<usize> = Vec::with_capacity(64);
    let mut above_of: Vec<i16> = Vec::with_capacity(128);
    let mut dict_to_local: Vec<i16> = Vec::with_capacity(128);

    // Pass 1: block & biome headers + block entities + v5 binary range-coded block sections.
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
            let mut prev_top = [-1i16; 256];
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
                        let d = intern_state(&mut dict, &mut dict_map, registry_id);
                        chunk_headers.write_u8(0)?;
                        chunk_headers.write_var_int(&VarInt(d))?;
                        prev_top.fill(d as i16);
                        sec_blocks.push(SectionBlocks::Uniform(registry_id));
                    }
                    NetworkPalette::Indirect(palette)
                        if palette.len() > 1
                            && palette.len() <= 256
                            && block_net.bits_per_entry >= 4 =>
                    {
                        let mut vals = unpack_longs_i64(
                            &block_net.packed_data,
                            4096,
                            block_net.bits_per_entry,
                        );
                        let unique = deduplicate_palette(
                            &palette,
                            &mut vals,
                            &mut dedup_seen,
                            &mut dedup_remap,
                        );
                        if unique.len() == 1 {
                            let d = intern_state(&mut dict, &mut dict_map, unique[0]);
                            chunk_headers.write_u8(0)?;
                            chunk_headers.write_var_int(&VarInt(d))?;
                            prev_top.fill(d as i16);
                            sec_blocks.push(SectionBlocks::Uniform(unique[0]));
                        } else {
                            let bits = ((unique.len() - 1).ilog2() as u8 + 1).max(4);
                            chunk_headers.write_u8(1)?;
                            chunk_headers.write_u8(bits)?;
                            chunk_headers.write_var_int(&VarInt(unique.len() as i32))?;
                            sec_dict_ids.clear();
                            for &id in &unique {
                                let d = intern_state(&mut dict, &mut dict_map, id);
                                chunk_headers.write_var_int(&VarInt(d))?;
                                sec_dict_ids.push(d as usize);
                            }
                            if above_of.len() < dict.len() {
                                above_of.resize(dict.len(), -1);
                                dict_to_local.resize(dict.len(), -1);
                            }
                            encode_block_section_v5(
                                &vals,
                                &sec_dict_ids,
                                &mut prev_top,
                                &mut above_of,
                                &mut dict_to_local,
                                &mut block_models,
                                &mut enc,
                                &mut literal_escapes,
                                &mut mtf_scratch,
                            );
                            for slot in &mut vals {
                                *slot = unique[usize::from(*slot)];
                            }
                            sec_blocks.push(SectionBlocks::Dense(vals));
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
                        let mut vals = unpack_longs_i64(
                            &block_net.packed_data,
                            4096,
                            block_net.bits_per_entry,
                        );
                        for slot in &mut vals {
                            *slot = palette.get(usize::from(*slot)).copied().unwrap_or(0);
                        }
                        prev_top.fill(-1);
                        sec_blocks.push(SectionBlocks::Dense(vals));
                    }
                    NetworkPalette::Direct => {
                        chunk_headers.write_u8(2)?;
                        chunk_headers.write_u8(block_net.bits_per_entry)?;
                        chunk_headers.write_var_int(&VarInt(0))?;
                        chunk_headers.write_var_int(&VarInt(block_net.packed_data.len() as i32))?;
                        for packed in &block_net.packed_data {
                            chunk_headers.write_i64_be(*packed)?;
                        }
                        let vals = unpack_longs_i64(
                            &block_net.packed_data,
                            4096,
                            block_net.bits_per_entry,
                        );
                        prev_top.fill(-1);
                        sec_blocks.push(SectionBlocks::Dense(vals));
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

    // Pass 2: sky and block light headers + v5 binary range-coded light residuals/nibbles.
    let mut light_headers = Vec::with_capacity(chunks.len() * 64);
    let mut nibs = [0u8; 4096];
    let mut res = [0u8; 4096];
    for (chunk, decoded_sections) in chunks.iter().zip(all_decoded.iter()) {
        let (base_sky, base_blk) = compute_chunk_light_predictions(decoded_sections);
        let light_engine = chunk
            .light_engine
            .lock()
            .map_err(|_| WritingError::Message("light_engine lock poisoned".into()))?;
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
                        let pred = &base_sky[(sec_idx << 12)..((sec_idx + 1) << 12)];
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
                            light_models.encode_residual(&res, true, &mut enc);
                        }
                    } else {
                        for (bi, &bv) in slice.iter().enumerate().take(2048) {
                            nibs[bi * 2] = bv & 0xF;
                            nibs[bi * 2 + 1] = bv >> 4;
                        }
                        light_headers.write_u8(2)?;
                        light_models.encode_nibbles(&nibs, true, &mut enc);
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
                        let pred = &base_blk[(sec_idx << 12)..((sec_idx + 1) << 12)];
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
                            light_models.encode_residual(&res, false, &mut enc);
                        }
                    } else {
                        for (bi, &bv) in slice.iter().enumerate().take(2048) {
                            nibs[bi * 2] = bv & 0xF;
                            nibs[bi * 2 + 1] = bv >> 4;
                        }
                        light_headers.write_u8(2)?;
                        light_models.encode_nibbles(&nibs, false, &mut enc);
                    }
                }
            }
        }
    }

    let rc_bytes = enc.finish();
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
/// (with packet id prefix) for `moddedmc:compact_chunk` v5.
pub fn serialize_compact_chunk_batch_packet_v5(
    chunks: &[&ChunkData],
    version: JavaMinecraftVersion,
    shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<Vec<u8>, WritingError> {
    use pumpkin_protocol::{ClientPacket, MultiVersionJavaPacket};
    let payload = encode_compact_chunk_batch_payload_v5(chunks, version, shapes)?;
    let packet = CCustomPayload::new(CHANNEL, &payload);
    let mut framed = Vec::with_capacity(32 + payload.len());
    framed.write_var_int(&VarInt(CCustomPayload::to_id(version)))?;
    packet.write_packet_data(&mut framed, &version)?;
    Ok(framed)
}

/// Serializes a single chunk as a clientbound `CCustomPayload` packet for `moddedmc:compact_chunk` v5.
pub fn serialize_compact_chunk_packet_v5(
    chunk: &ChunkData,
    version: JavaMinecraftVersion,
    shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<Vec<u8>, WritingError> {
    serialize_compact_chunk_batch_packet_v5(&[chunk], version, shapes)
}
