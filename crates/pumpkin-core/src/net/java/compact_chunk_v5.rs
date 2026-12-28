//! Compact negotiated chunk-and-light wire encoding (`moddedmc:compact_chunk`, v5).
//!
//! Keeps the v4 chunk/light framing (shared batch block-state dictionary,
//! zero-byte heightmaps, vertical biome deduplication, and deterministic intra-chunk
//! 6-neighbor BFS light prediction) and replaces the multi-symbol range coder with
//! a compact L1-resident 12-bit adaptive binary range coder (`shift = 4`).

use std::sync::Mutex;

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
use pumpkin_world::biome::cached_chunk_resolver::BiomeZoom;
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
const fn run_bucket(run: u32) -> usize {
    match run {
        0 => 0,
        1 => 1,
        2..=7 => 2,
        _ => 3,
    }
}

#[inline]
const fn zrun_bucket(zrun: u32) -> usize {
    match zrun {
        0 => 0,
        1..=3 => 1,
        4..=15 => 2,
        _ => 3,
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

    fn reset(&mut self) {
        self.low = 0;
        self.range = u32::MAX;
        self.cache = 0;
        self.cache_size = 1;
        self.out.clear();
        if self.out.capacity() > 256 * 1024 {
            self.out.shrink_to(64 * 1024);
        }
    }

    #[cold]
    #[inline(never)]
    fn renorm(&mut self) {
        while self.range < 0x0100_0000 {
            self.range <<= 8;
            self.shift_low();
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
    fn encode_bit0(&mut self, prob: &mut u16) {
        let p = u32::from(*prob);
        self.range = (self.range >> 12) * p;
        *prob = (p + ((4096 - p) >> 4)) as u16;
        if self.range < 0x0100_0000 {
            self.renorm();
        }
    }

    #[inline]
    fn encode_bit1(&mut self, prob: &mut u16) {
        let p = u32::from(*prob);
        let bound = (self.range >> 12) * p;
        self.low += u64::from(bound);
        self.range -= bound;
        *prob = (p - (p >> 4)) as u16;
        if self.range < 0x0100_0000 {
            self.renorm();
        }
    }

    #[inline]
    fn encode_bit(&mut self, prob: &mut u16, bit: u32) {
        if bit == 0 {
            self.encode_bit0(prob);
        } else {
            self.encode_bit1(prob);
        }
    }

    #[inline]
    fn encode_tree4(&mut self, probs: &mut [u16; 16], val: u8) {
        let b3 = u32::from((val >> 3) & 1);
        self.encode_bit(&mut probs[1], b3);
        let n1 = 2 | (b3 as usize);
        let b2 = u32::from((val >> 2) & 1);
        self.encode_bit(&mut probs[n1], b2);
        let n2 = (n1 << 1) | (b2 as usize);
        let b1 = u32::from((val >> 1) & 1);
        self.encode_bit(&mut probs[n2], b1);
        let n3 = (n2 << 1) | (b1 as usize);
        let b0 = u32::from(val & 1);
        self.encode_bit(&mut probs[n3], b0);
    }

    fn finish_slice(&mut self) -> &[u8] {
        for _ in 0..5 {
            self.shift_low();
        }
        if self.out.is_empty() {
            &[]
        } else {
            &self.out[1..]
        }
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

    fn reset(&mut self) {
        self.ae.fill(3584);
        self.c0.fill(2048);
        self.c1.fill(2048);
        self.c2.fill(2048);
        self.c3.fill(2048);
        self.c4.fill(2048);
        self.aec.fill(2048);
        self.lu = [[2048; 4]; 8];
        self.lb = [[2048; 16]; 8];
        self.le.fill(2048);
    }

    #[inline]
    #[expect(clippy::too_many_arguments)]
    fn encode_lit(
        &mut self,
        enc: &mut BinRangeEncoder,
        escapes: &mut Vec<u8>,
        mtf: &mut [u16],
        e0: u16,
        e1: u16,
        e2: u16,
        e3: u16,
        e4: u16,
        n_excl: usize,
        target: u16,
        prev_lit: usize,
    ) {
        let rem = mtf.len().saturating_sub(n_excl);
        let mut pos = 0usize;
        let mut adj_rank = 0usize;
        if n_excl == 1 {
            for (idx, &item) in mtf.iter().enumerate() {
                if item == e0 {
                    continue;
                }
                if item == target {
                    pos = idx;
                    break;
                }
                adj_rank += 1;
            }
        } else if n_excl == 2 {
            for (idx, &item) in mtf.iter().enumerate() {
                if item == e0 || item == e1 {
                    continue;
                }
                if item == target {
                    pos = idx;
                    break;
                }
                adj_rank += 1;
            }
        } else {
            for (idx, &item) in mtf.iter().enumerate() {
                if item == e0 || item == e1 || item == e2 || item == e3 || item == e4 {
                    continue;
                }
                if item == target {
                    pos = idx;
                    break;
                }
                adj_rank += 1;
            }
        }
        if pos > 0 {
            mtf.copy_within(0..pos, 1);
            mtf[0] = target;
        }
        if rem <= 1 {
            return;
        }
        let lctx = (prev_lit << 2) | (usize::from(rem > 4) << 1) | usize::from(rem > 16);
        if adj_rank == 0 {
            enc.encode_bit0(&mut self.lu[lctx][0]);
            return;
        }
        enc.encode_bit1(&mut self.lu[lctx][0]);
        if rem == 2 {
            return;
        }
        if adj_rank == 1 {
            enc.encode_bit0(&mut self.lu[lctx][1]);
            return;
        }
        enc.encode_bit1(&mut self.lu[lctx][1]);
        if rem == 3 {
            return;
        }
        if adj_rank == 2 {
            enc.encode_bit0(&mut self.lu[lctx][2]);
            return;
        }
        enc.encode_bit1(&mut self.lu[lctx][2]);
        let tail_rem = rem - 3;
        let tail_val = adj_rank - 3;
        if tail_rem <= 1 {
            return;
        }
        if tail_rem <= 16 {
            enc.encode_tree4(&mut self.lb[lctx], tail_val as u8);
        } else if tail_val < 16 {
            enc.encode_bit0(&mut self.le[lctx]);
            enc.encode_tree4(&mut self.lb[lctx], tail_val as u8);
        } else {
            enc.encode_bit1(&mut self.le[lctx]);
            escapes.push(adj_rank as u8);
        }
    }
}

#[inline]
fn row_is_zero(row: &[u8]) -> bool {
    let arr: [u8; 16] = match row.try_into() {
        Ok(a) => a,
        Err(_) => return false,
    };
    u128::from_ne_bytes(arr) == 0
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

    fn reset(&mut self) {
        self.res_zero.fill(3800);
        self.res_match.fill(2048);
        self.res_tree = [[2048; 16]; 4];
        self.nib_zero.fill(3800);
        self.nib_tree = [[2048; 16]; 4];
    }

    fn encode_residual(&mut self, res: &[u8; 4096], sky: bool, enc: &mut BinRangeEncoder) {
        let sb = usize::from(sky);
        let sb_shift = sb << 5;
        let mut zrun = 0u32;
        for y_scan in 0..16usize {
            let y = if sky { 15 - y_scan } else { y_scan };
            let y_base = y << 8;
            let d_y_base = if sky {
                (y + 1) << 8
            } else {
                (y.wrapping_sub(1)) << 8
            };
            for z in 0..16usize {
                let row_off = y_base | (z << 4);
                let border_z = usize::from(z == 0 || z == 15);
                let cur_zero = row_is_zero(&res[row_off..row_off + 16]);
                let b_zero = z == 0 || row_is_zero(&res[row_off - 16..row_off]);
                let d_zero = y_scan == 0
                    || row_is_zero(&res[(d_y_base | (z << 4))..(d_y_base | (z << 4)) + 16]);

                if cur_zero && b_zero && d_zero {
                    if zrun >= 16 {
                        enc.encode_bit0(&mut self.res_zero[sb_shift | 4 | 3]);
                        let mid_prob = &mut self.res_zero[sb_shift | (border_z << 2) | 3];
                        for _ in 0..14 {
                            enc.encode_bit0(mid_prob);
                        }
                        enc.encode_bit0(&mut self.res_zero[sb_shift | 4 | 3]);
                        zrun += 16;
                    } else {
                        for x in 0..16usize {
                            let border = border_z | usize::from(x == 0 || x == 15);
                            let rb = zrun_bucket(zrun);
                            enc.encode_bit0(&mut self.res_zero[sb_shift | (border << 2) | rb]);
                            zrun += 1;
                        }
                    }
                    continue;
                }

                let d_row_off = d_y_base | (z << 4);
                for x in 0..16usize {
                    let i = row_off | x;
                    let l = if x > 0 { res[i - 1] } else { 0 };
                    let b = if z > 0 { res[i - 16] } else { 0 };
                    let d = if y_scan > 0 { res[d_row_off | x] } else { 0 };
                    let cnt_nz = usize::from(l != 0) + usize::from(b != 0) + usize::from(d != 0);
                    let border = border_z | usize::from(x == 0 || x == 15);
                    let rb = zrun_bucket(zrun);
                    let zctx = sb_shift | (cnt_nz << 3) | (border << 2) | rb;
                    let v = res[i] & 0xF;
                    if v == 0 {
                        enc.encode_bit0(&mut self.res_zero[zctx]);
                        zrun += 1;
                    } else {
                        enc.encode_bit1(&mut self.res_zero[zctx]);
                        zrun = 0;
                        let pnz = usize::from((l | b | d) != 0);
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
                                enc.encode_bit0(&mut self.res_match[mctx]);
                                continue;
                            }
                            enc.encode_bit1(&mut self.res_match[mctx]);
                        }
                        enc.encode_tree4(&mut self.res_tree[(sb << 1) | pnz], v - 1);
                    }
                }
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
            let rb = zrun_bucket(zrun);
            let extreme = usize::from(pred == 0 || pred == 15);
            let zctx = (sb << 4) | (all_eq << 3) | (extreme << 2) | rb;
            if delta == 0 {
                enc.encode_bit0(&mut self.nib_zero[zctx]);
                zrun += 1;
            } else {
                enc.encode_bit1(&mut self.nib_zero[zctx]);
                enc.encode_tree4(&mut self.nib_tree[(sb << 1) | all_eq], delta - 1);
                zrun = 0;
            }
        }
    }
}

#[inline]
fn row_all_eq_u16(row: &[u16], v: u16) -> bool {
    let mut diff = 0u16;
    for &x in row.iter().take(16) {
        diff |= x ^ v;
    }
    diff == 0
}
#[inline]
const fn add_candidate(cands: &mut [i16; 5], wf: &mut [u16; 5], nc: &mut usize, v: i16, awf: u16) {
    let n = *nc;
    let mut k = 0usize;
    while k < n {
        if cands[k] == v {
            wf[k] = ((wf[k] & !0x3Fu16) + (awf & !0x3Fu16)) | ((wf[k] | awf) & 0x3Fu16);
            return;
        }
        k += 1;
    }
    if n < 5 {
        cands[n] = v;
        wf[n] = awf;
        *nc = n + 1;
    }
}
#[inline]
#[expect(clippy::too_many_arguments)]
fn encode_ae_miss(
    row_slot: &mut u16,
    x_bit: u16,
    l: i16,
    dr: i16,
    df: i16,
    ab_loc: i16,
    sub: usize,
    target_u16: u16,
    prev_lit: &mut usize,
    models: &mut V5BlockModels,
    enc: &mut BinRangeEncoder,
    escapes: &mut Vec<u8>,
    mtf: &mut [u16],
) {
    let target = target_u16 as i16;
    let m0 = mtf[0] as i16;
    let mut extra = [-1i16; 4];
    let mut ne = if ab_loc >= 0 && ab_loc != l {
        extra[0] = ab_loc;
        1
    } else {
        0
    };
    if dr >= 0 && dr != l && dr != extra[0] {
        extra[ne] = dr;
        ne += 1;
    }
    if df >= 0 && df != l && df != extra[0] && df != extra[1] {
        extra[ne] = df;
        ne += 1;
    }
    if m0 != l && m0 != extra[0] && m0 != extra[1] && m0 != extra[2] {
        extra[ne] = m0;
        ne += 1;
    }
    let base_ctx = sub << 1;
    for (ci, &cand) in extra[..ne].iter().enumerate() {
        let actx = (ci << 4) | base_ctx | usize::from(cand == ab_loc);
        if target == cand {
            enc.encode_bit0(&mut models.aec[actx]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.aec[actx]);
    }
    *row_slot |= x_bit;
    models.encode_lit(
        enc,
        escapes,
        mtf,
        l as u16,
        if ne > 0 { extra[0] as u16 } else { u16::MAX },
        if ne > 1 { extra[1] as u16 } else { u16::MAX },
        if ne > 2 { extra[2] as u16 } else { u16::MAX },
        if ne > 3 { extra[3] as u16 } else { u16::MAX },
        ne + 1,
        target_u16,
        *prev_lit,
    );
    *prev_lit = 1;
}
#[inline]
#[expect(clippy::too_many_arguments, clippy::too_many_lines)]
fn encode_non_uniform_voxel(
    row_slot: &mut u16,
    x_bit: u16,
    l: i16,
    b: i16,
    d: i16,
    dr: i16,
    df: i16,
    hl: i16,
    vw: i16,
    vf: i16,
    ab_loc: i16,
    sub: usize,
    target_u16: u16,
    prev_lit: &mut usize,
    models: &mut V5BlockModels,
    enc: &mut BinRangeEncoder,
    escapes: &mut Vec<u8>,
    mtf: &mut [u16],
) {
    let target = target_u16 as i16;
    let g1_b = hl >= 0 && hl == l && b >= 0 && b != l;
    let g1_l = !g1_b && hl >= 0 && hl == b && l >= 0 && l != b;
    let g2_d = vw >= 0 && vw == l && d >= 0 && d != l;
    let g2_l = !g2_d && vw >= 0 && vw == d && l >= 0 && l != d;
    let g3_d = vf >= 0 && vf == b && d >= 0 && d != b;
    let g3_b = !g3_d && vf >= 0 && vf == d && b >= 0 && b != d;
    let mut cands = [-1i16; 5];
    let mut wf = [0u16; 5];
    let mut nc = if l >= 0 {
        let w = 6 + ((u16::from(g1_l) + u16::from(g2_l)) << 2);
        let f = 0x20 | (u16::from(g1_l | g2_l) << 2);
        cands[0] = l;
        wf[0] = (w << 6) | f;
        1
    } else {
        0
    };
    if b >= 0 {
        let w = 6 + ((u16::from(g1_b) + u16::from(g3_b)) << 2);
        let f = 0x10 | (u16::from(g1_b | g3_b) << 2);
        add_candidate(&mut cands, &mut wf, &mut nc, b, (w << 6) | f);
    }
    if d >= 0 {
        let w = 5 + ((u16::from(g2_d) + u16::from(g3_d)) << 2);
        let f = 0x08 | (u16::from(g2_d | g3_d) << 2);
        add_candidate(&mut cands, &mut wf, &mut nc, d, (w << 6) | f);
    }
    if dr >= 0 {
        add_candidate(&mut cands, &mut wf, &mut nc, dr, (2 << 6) | 0x02);
    }
    if df >= 0 {
        add_candidate(&mut cands, &mut wf, &mut nc, df, (2 << 6) | 0x02);
    }
    if ab_loc >= 0 {
        add_candidate(&mut cands, &mut wf, &mut nc, ab_loc, (3 << 6) | 0x01);
    }
    let s6 = sub << 6;
    if nc == 2 {
        if (wf[0] >> 6) < (wf[1] >> 6) {
            cands.swap(0, 1);
            wf.swap(0, 1);
        }
        if target == cands[0] {
            enc.encode_bit0(&mut models.c0[s6 | usize::from(wf[0] & 0x3F)]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c0[s6 | usize::from(wf[0] & 0x3F)]);
        if target == cands[1] {
            enc.encode_bit0(&mut models.c1[s6 | usize::from(wf[1] & 0x3F)]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c1[s6 | usize::from(wf[1] & 0x3F)]);
        *row_slot |= x_bit;
        models.encode_lit(
            enc,
            escapes,
            mtf,
            cands[0] as u16,
            cands[1] as u16,
            u16::MAX,
            u16::MAX,
            u16::MAX,
            2,
            target_u16,
            *prev_lit,
        );
        *prev_lit = 1;
        return;
    }
    if nc == 1 {
        if target == cands[0] {
            enc.encode_bit0(&mut models.c0[s6 | usize::from(wf[0] & 0x3F)]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c0[s6 | usize::from(wf[0] & 0x3F)]);
        *row_slot |= x_bit;
        models.encode_lit(
            enc,
            escapes,
            mtf,
            cands[0] as u16,
            u16::MAX,
            u16::MAX,
            u16::MAX,
            u16::MAX,
            1,
            target_u16,
            *prev_lit,
        );
        *prev_lit = 1;
        return;
    }
    for k in 1..nc {
        let cv = cands[k];
        let wfv = wf[k];
        let wv = wfv >> 6;
        let mut j = k;
        while j > 0 && (wf[j - 1] >> 6) < wv {
            cands[j] = cands[j - 1];
            wf[j] = wf[j - 1];
            j -= 1;
        }
        cands[j] = cv;
        wf[j] = wfv;
    }
    if nc > 0 {
        if target == cands[0] {
            enc.encode_bit0(&mut models.c0[s6 | usize::from(wf[0] & 0x3F)]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c0[s6 | usize::from(wf[0] & 0x3F)]);
    }
    if nc > 1 {
        if target == cands[1] {
            enc.encode_bit0(&mut models.c1[s6 | usize::from(wf[1] & 0x3F)]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c1[s6 | usize::from(wf[1] & 0x3F)]);
    }
    if nc > 2 {
        let f = usize::from(wf[2] & 0x3F);
        let idx = (sub << 5) | ((f & 0x38) >> 1) | (usize::from((f & 0x06) != 0) << 1) | (f & 1);
        if target == cands[2] {
            enc.encode_bit0(&mut models.c2[idx]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c2[idx]);
    }
    if nc > 3 {
        let f = usize::from(wf[3] & 0x3F);
        let idx = (sub << 5) | ((f & 0x38) >> 1) | (usize::from((f & 0x06) != 0) << 1) | (f & 1);
        if target == cands[3] {
            enc.encode_bit0(&mut models.c3[idx]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c3[idx]);
    }
    if nc > 4 {
        let f = usize::from(wf[4] & 0x3F);
        let idx = (sub << 4) | (usize::from((f & 0x38) != 0) << 3) | (f & 0x07);
        if target == cands[4] {
            enc.encode_bit0(&mut models.c4[idx]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c4[idx]);
    }
    *row_slot |= x_bit;
    models.encode_lit(
        enc,
        escapes,
        mtf,
        if nc > 0 { cands[0] as u16 } else { u16::MAX },
        if nc > 1 { cands[1] as u16 } else { u16::MAX },
        if nc > 2 { cands[2] as u16 } else { u16::MAX },
        if nc > 3 { cands[3] as u16 } else { u16::MAX },
        if nc > 4 { cands[4] as u16 } else { u16::MAX },
        nc,
        target_u16,
        *prev_lit,
    );
    *prev_lit = 1;
}
#[inline]
#[expect(clippy::too_many_arguments, clippy::too_many_lines)]
fn encode_non_uniform_voxel_interior(
    row_slot: &mut u16,
    x_bit: u16,
    l: i16,
    b: i16,
    d: i16,
    dr: i16,
    df: i16,
    hl: i16,
    vw: i16,
    vf: i16,
    ab_loc: i16,
    sub: usize,
    target_u16: u16,
    prev_lit: &mut usize,
    models: &mut V5BlockModels,
    enc: &mut BinRangeEncoder,
    escapes: &mut Vec<u8>,
    mtf: &mut [u16],
) {
    let target = target_u16 as i16;
    let g1_b = hl == l && b != l;
    let g1_l = !g1_b && hl == b && l != b;
    let g2_d = vw == l && d != l;
    let g2_l = !g2_d && vw == d && l != d;
    let g3_d = vf == b && d != b;
    let g3_b = !g3_d && vf == d && b != d;

    let mut cands = [-1i16; 5];
    let mut wf = [0u16; 5];
    let wl = 6 + ((u16::from(g1_l) + u16::from(g2_l)) << 2);
    let fl = 0x20 | (u16::from(g1_l | g2_l) << 2);
    cands[0] = l;
    wf[0] = (wl << 6) | fl;

    let wb = 6 + ((u16::from(g1_b) + u16::from(g3_b)) << 2);
    let fb = 0x10 | (u16::from(g1_b | g3_b) << 2);
    let wfb = (wb << 6) | fb;
    let mut nc = if b == l {
        wf[0] = ((wf[0] & !0x3Fu16) + (wfb & !0x3Fu16)) | ((wf[0] | wfb) & 0x3Fu16);
        1usize
    } else {
        cands[1] = b;
        wf[1] = wfb;
        2usize
    };

    let wd = 5 + ((u16::from(g2_d) + u16::from(g3_d)) << 2);
    let fd = 0x08 | (u16::from(g2_d | g3_d) << 2);
    let wfd = (wd << 6) | fd;
    if d == cands[0] {
        wf[0] = ((wf[0] & !0x3Fu16) + (wfd & !0x3Fu16)) | ((wf[0] | wfd) & 0x3Fu16);
    } else if nc == 2 && d == cands[1] {
        wf[1] = ((wf[1] & !0x3Fu16) + (wfd & !0x3Fu16)) | ((wf[1] | wfd) & 0x3Fu16);
    } else {
        cands[nc] = d;
        wf[nc] = wfd;
        nc += 1;
    }

    add_candidate(&mut cands, &mut wf, &mut nc, dr, (2 << 6) | 0x02);
    add_candidate(&mut cands, &mut wf, &mut nc, df, (2 << 6) | 0x02);
    if ab_loc >= 0 {
        add_candidate(&mut cands, &mut wf, &mut nc, ab_loc, (3 << 6) | 0x01);
    }

    let s6 = sub << 6;
    if nc == 2 {
        if (wf[0] >> 6) < (wf[1] >> 6) {
            cands.swap(0, 1);
            wf.swap(0, 1);
        }
        if target == cands[0] {
            enc.encode_bit0(&mut models.c0[s6 | usize::from(wf[0] & 0x3F)]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c0[s6 | usize::from(wf[0] & 0x3F)]);
        if target == cands[1] {
            enc.encode_bit0(&mut models.c1[s6 | usize::from(wf[1] & 0x3F)]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c1[s6 | usize::from(wf[1] & 0x3F)]);
        *row_slot |= x_bit;
        models.encode_lit(
            enc,
            escapes,
            mtf,
            cands[0] as u16,
            cands[1] as u16,
            u16::MAX,
            u16::MAX,
            u16::MAX,
            2,
            target_u16,
            *prev_lit,
        );
        *prev_lit = 1;
        return;
    }

    for k in 1..nc {
        let cv = cands[k];
        let wfv = wf[k];
        let wv = wfv >> 6;
        let mut j = k;
        while j > 0 && (wf[j - 1] >> 6) < wv {
            cands[j] = cands[j - 1];
            wf[j] = wf[j - 1];
            j -= 1;
        }
        cands[j] = cv;
        wf[j] = wfv;
    }

    if target == cands[0] {
        enc.encode_bit0(&mut models.c0[s6 | usize::from(wf[0] & 0x3F)]);
        *prev_lit = 0;
        return;
    }
    enc.encode_bit1(&mut models.c0[s6 | usize::from(wf[0] & 0x3F)]);

    if target == cands[1] {
        enc.encode_bit0(&mut models.c1[s6 | usize::from(wf[1] & 0x3F)]);
        *prev_lit = 0;
        return;
    }
    enc.encode_bit1(&mut models.c1[s6 | usize::from(wf[1] & 0x3F)]);

    let f2 = usize::from(wf[2] & 0x3F);
    let idx2 = (sub << 5) | ((f2 & 0x38) >> 1) | (usize::from((f2 & 0x06) != 0) << 1) | (f2 & 1);
    if target == cands[2] {
        enc.encode_bit0(&mut models.c2[idx2]);
        *prev_lit = 0;
        return;
    }
    enc.encode_bit1(&mut models.c2[idx2]);

    if nc > 3 {
        let f3 = usize::from(wf[3] & 0x3F);
        let idx3 =
            (sub << 5) | ((f3 & 0x38) >> 1) | (usize::from((f3 & 0x06) != 0) << 1) | (f3 & 1);
        if target == cands[3] {
            enc.encode_bit0(&mut models.c3[idx3]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c3[idx3]);
    }
    if nc > 4 {
        let f4 = usize::from(wf[4] & 0x3F);
        let idx4 = (sub << 4) | (usize::from((f4 & 0x38) != 0) << 3) | (f4 & 0x07);
        if target == cands[4] {
            enc.encode_bit0(&mut models.c4[idx4]);
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.c4[idx4]);
    }
    *row_slot |= x_bit;
    models.encode_lit(
        enc,
        escapes,
        mtf,
        cands[0] as u16,
        cands[1] as u16,
        cands[2] as u16,
        if nc > 3 { cands[3] as u16 } else { u16::MAX },
        if nc > 4 { cands[4] as u16 } else { u16::MAX },
        nc,
        target_u16,
        *prev_lit,
    );
    *prev_lit = 1;
}

#[inline]
#[expect(clippy::too_many_arguments)]
fn encode_block_voxel_general(
    i: usize,
    x: usize,
    z: usize,
    target_u16: u16,
    grid: &[i16; 4352],
    lit_rows: &mut [u16; 272],
    local_above: &mut [i16; 256],
    dirty: &mut [bool; 256],
    run: &mut u32,
    prev_lit: &mut usize,
    models: &mut V5BlockModels,
    enc: &mut BinRangeEncoder,
    escapes: &mut Vec<u8>,
    mtf: &mut [u16],
) {
    let row = i >> 4;
    let l = if x > 0 { grid[i - 1] } else { -1 };
    let b = if z > 0 { grid[i - 16] } else { -1 };
    let d = grid[i - 256];
    let target = target_u16 as i16;
    let pl = if x > 0 {
        usize::from((lit_rows[row] >> (x - 1)) & 1)
    } else {
        0
    };
    let pz = if z > 0 {
        usize::from((lit_rows[row - 1] >> x) & 1)
    } else {
        0
    };
    let pd = usize::from((lit_rows[row - 16] >> x) & 1);
    let sub = pl | (pz << 1) | (pd << 2);
    let dr = if x < 15 { grid[i - 255] } else { -1 };
    let df = if z < 15 { grid[i - 240] } else { -1 };
    if l >= 0 && l == b && l == d {
        let ctx = sub | (run_bucket(*run) << 3) | (usize::from(dr == l && df == l) << 5);
        if target == l {
            enc.encode_bit0(&mut models.ae[ctx]);
            *run += 1;
            *prev_lit = 0;
            return;
        }
        enc.encode_bit1(&mut models.ae[ctx]);
        *run = 0;
        let ab_loc = local_above[d as usize];
        encode_ae_miss(
            &mut lit_rows[row],
            1u16 << x,
            l,
            dr,
            df,
            ab_loc,
            sub,
            target_u16,
            prev_lit,
            models,
            enc,
            escapes,
            mtf,
        );
    } else {
        *run = 0;
        let ab_loc = if d >= 0 { local_above[d as usize] } else { -1 };
        let hl = if x > 0 && z > 0 { grid[i - 17] } else { -1 };
        let vw = if x > 0 { grid[i - 257] } else { -1 };
        let vf = if z > 0 { grid[i - 272] } else { -1 };
        encode_non_uniform_voxel(
            &mut lit_rows[row],
            1u16 << x,
            l,
            b,
            d,
            dr,
            df,
            hl,
            vw,
            vf,
            ab_loc,
            sub,
            target_u16,
            prev_lit,
            models,
            enc,
            escapes,
            mtf,
        );
    }
    if d >= 0 && target != d {
        local_above[d as usize] = target;
        dirty[d as usize] = true;
    }
}
#[expect(clippy::too_many_arguments, clippy::too_many_lines)]
fn encode_block_section_v5(
    vals: &[u16; 4096],
    sec_dict_ids: &[usize],
    prev_top: &mut [i16; 256],
    above_of: &mut [i16],
    dict_to_local: &mut [i16],
    grid: &mut [i16; 4352],
    lit_rows: &mut [u16; 272],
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
    let mut local_above = [-1i16; 256];
    let mut dirty = [false; 256];
    for (loc, &d_idx) in sec_dict_ids.iter().enumerate() {
        let ab = above_of[d_idx];
        if ab >= 0 && (ab as usize) < dict_to_local.len() {
            local_above[loc] = dict_to_local[ab as usize];
        }
    }
    for xz in 0..256 {
        let pt = prev_top[xz];
        grid[xz] = if pt >= 0 && (pt as usize) < dict_to_local.len() {
            dict_to_local[pt as usize]
        } else {
            -1
        };
    }
    for (dst, &src) in grid[256..4352].iter_mut().zip(vals.iter()) {
        *dst = src as i16;
    }
    lit_rows.fill(0);
    let mut run = 0u32;
    let mut prev_lit = 0usize;
    for z in 0..16usize {
        for x in 0..16usize {
            let idx = (z << 4) | x;
            encode_block_voxel_general(
                idx + 256,
                x,
                z,
                vals[idx],
                grid,
                lit_rows,
                &mut local_above,
                &mut dirty,
                &mut run,
                &mut prev_lit,
                models,
                enc,
                escapes,
                mtf,
            );
        }
    }
    for y in 1..16usize {
        let y_off = y << 8;
        for x in 0..16usize {
            let idx = y_off | x;
            encode_block_voxel_general(
                idx + 256,
                x,
                0,
                vals[idx],
                grid,
                lit_rows,
                &mut local_above,
                &mut dirty,
                &mut run,
                &mut prev_lit,
                models,
                enc,
                escapes,
                mtf,
            );
        }
        for z in 1..15usize {
            let row_idx = y_off | (z << 4);
            let row = (row_idx + 256) >> 4;
            encode_block_voxel_general(
                row_idx + 256,
                0,
                z,
                vals[row_idx],
                grid,
                lit_rows,
                &mut local_above,
                &mut dirty,
                &mut run,
                &mut prev_lit,
                models,
                enc,
                escapes,
                mtf,
            );
            let v0 = vals[row_idx];
            if (lit_rows[row] | lit_rows[row - 1] | lit_rows[row - 16]) == 0
                && row_all_eq_u16(&vals[row_idx..row_idx + 16], v0)
                && row_all_eq_u16(&vals[row_idx - 16..row_idx], v0)
                && row_all_eq_u16(&vals[row_idx - 256..row_idx - 240], v0)
                && row_all_eq_u16(&vals[row_idx - 240..row_idx - 224], v0)
            {
                let mut r = run;
                for _ in 1..15usize {
                    enc.encode_bit0(&mut models.ae[(run_bucket(r) << 3) | 32]);
                    r += 1;
                }
                run = r;
                prev_lit = 0;
            } else {
                let mut cur_r = lit_rows[row];
                let back_r = lit_rows[row - 1];
                let down_r = lit_rows[row - 16];
                for x in 1..15usize {
                    let idx = row_idx | x;
                    let i = idx + 256;
                    let target_u16 = vals[idx];
                    let target = target_u16 as i16;
                    let l = grid[i - 1];
                    let b = grid[i - 16];
                    let d = grid[i - 256];
                    let sub = usize::from((cur_r >> (x - 1)) & 1)
                        | (usize::from((back_r >> x) & 1) << 1)
                        | (usize::from((down_r >> x) & 1) << 2);
                    let dr = grid[i - 255];
                    let df = grid[i - 240];
                    if l == b && l == d {
                        let ctx =
                            sub | (run_bucket(run) << 3) | (usize::from(dr == l && df == l) << 5);
                        if target == l {
                            enc.encode_bit0(&mut models.ae[ctx]);
                            run += 1;
                            prev_lit = 0;
                            continue;
                        }
                        enc.encode_bit1(&mut models.ae[ctx]);
                        run = 0;
                        let ab_loc = local_above[d as usize];
                        encode_ae_miss(
                            &mut cur_r,
                            1u16 << x,
                            l,
                            dr,
                            df,
                            ab_loc,
                            sub,
                            target_u16,
                            &mut prev_lit,
                            models,
                            enc,
                            escapes,
                            mtf,
                        );
                        local_above[d as usize] = target;
                        dirty[d as usize] = true;
                    } else {
                        run = 0;
                        let ab_loc = local_above[d as usize];
                        encode_non_uniform_voxel_interior(
                            &mut cur_r,
                            1u16 << x,
                            l,
                            b,
                            d,
                            dr,
                            df,
                            grid[i - 17],
                            grid[i - 257],
                            grid[i - 272],
                            ab_loc,
                            sub,
                            target_u16,
                            &mut prev_lit,
                            models,
                            enc,
                            escapes,
                            mtf,
                        );
                        if target != d {
                            local_above[d as usize] = target;
                            dirty[d as usize] = true;
                        }
                    }
                }
                lit_rows[row] = cur_r;
            }
            encode_block_voxel_general(
                (row_idx | 15) + 256,
                15,
                z,
                vals[row_idx | 15],
                grid,
                lit_rows,
                &mut local_above,
                &mut dirty,
                &mut run,
                &mut prev_lit,
                models,
                enc,
                escapes,
                mtf,
            );
        }
        for x in 0..16usize {
            let idx = y_off | (15 << 4) | x;
            encode_block_voxel_general(
                idx + 256,
                x,
                15,
                vals[idx],
                grid,
                lit_rows,
                &mut local_above,
                &mut dirty,
                &mut run,
                &mut prev_lit,
                models,
                enc,
                escapes,
                mtf,
            );
        }
    }
    for (loc, &is_dirty) in dirty.iter().enumerate().take(pal_len) {
        if is_dirty {
            above_of[sec_dict_ids[loc]] = sec_dict_ids[local_above[loc] as usize] as i16;
        }
    }
    for (xz, slot) in prev_top.iter_mut().enumerate() {
        *slot = sec_dict_ids[grid[256 + 3840 + xz] as usize] as i16;
    }
    for &d_idx in sec_dict_ids {
        dict_to_local[d_idx] = -1;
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

#[derive(Clone, Copy)]
enum SectionLightProps {
    Uniform { op: u8, em: u8 },
    Slab { offset: usize, any_emissive: bool },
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
            // `LightContainer::new` only layers a section that is not uniform.
            LightContainer::Layered(_) => true,
            LightContainer::Full(data) => {
                let slice = data.as_slice();
                let first = slice[0];
                !slice.iter().all(|&b| b == first)
            }
        })
}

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

struct V5Scratch {
    enc: BinRangeEncoder,
    block_models: V5BlockModels,
    light_models: V5LightModels,
    literal_escapes: Vec<u8>,
    dict: Vec<u16>,
    dict_map: FxHashMap<u16, i32>,
    chunk_headers: Vec<u8>,
    light_headers: Vec<u8>,
    all_decoded: Vec<Vec<SectionLightProps>>,
    op_em_slab: Vec<u8>,
    dedup_seen: FxHashMap<u16, u16>,
    dedup_remap: Vec<u16>,
    raw_pal: Vec<u16>,
    unique_pal: Vec<u16>,
    mtf: Vec<u16>,
    sec_dict_ids: Vec<usize>,
    above_of: Vec<i16>,
    dict_to_local: Vec<i16>,
    prev_biome_wire: Vec<u8>,
    cur_biome_wire: Vec<u8>,
    op: Vec<u8>,
    light: Vec<u8>,
    buckets: [Vec<u32>; 16],
    cur_bucket: Vec<u32>,
    vals: Box<[u16; 4096]>,
    grid: Box<[i16; 4352]>,
    lit_rows: [u16; 272],
    nibs: Box<[u8; 4096]>,
    res: Box<[u8; 4096]>,
}

impl V5Scratch {
    fn new() -> Self {
        Self {
            enc: BinRangeEncoder::new(),
            block_models: V5BlockModels::new(),
            light_models: V5LightModels::new(),
            literal_escapes: Vec::with_capacity(256),
            dict: Vec::with_capacity(128),
            dict_map: FxHashMap::default(),
            chunk_headers: Vec::with_capacity(4096),
            light_headers: Vec::with_capacity(512),
            all_decoded: Vec::with_capacity(16),
            op_em_slab: Vec::with_capacity(64 * 1024),
            dedup_seen: FxHashMap::default(),
            dedup_remap: Vec::with_capacity(64),
            raw_pal: Vec::with_capacity(64),
            unique_pal: Vec::with_capacity(64),
            mtf: Vec::with_capacity(64),
            sec_dict_ids: Vec::with_capacity(64),
            above_of: Vec::with_capacity(128),
            dict_to_local: Vec::with_capacity(128),
            prev_biome_wire: Vec::with_capacity(64),
            cur_biome_wire: Vec::with_capacity(64),
            op: Vec::new(),
            light: Vec::new(),
            buckets: std::array::from_fn(|_| Vec::new()),
            cur_bucket: Vec::new(),
            vals: Box::new([0u16; 4096]),
            grid: Box::new([-1i16; 4352]),
            lit_rows: [0u16; 272],
            nibs: Box::new([0u8; 4096]),
            res: Box::new([0u8; 4096]),
        }
    }

    fn reset_and_trim(&mut self) {
        self.enc.reset();
        self.block_models.reset();
        self.light_models.reset();
        self.literal_escapes.clear();
        self.dict.clear();
        self.dict_map.clear();
        self.chunk_headers.clear();
        self.light_headers.clear();
        self.all_decoded.clear();
        self.op_em_slab.clear();
        self.above_of.clear();
        self.dict_to_local.clear();
        if self.op_em_slab.capacity() > 512 * 1024 {
            self.op_em_slab.shrink_to(256 * 1024);
        }
        if self.chunk_headers.capacity() > 128 * 1024 {
            self.chunk_headers.shrink_to(32 * 1024);
        }
    }
}

static V5_SCRATCH_POOL: Mutex<Vec<Box<V5Scratch>>> = Mutex::new(Vec::new());
const MAX_V5_SCRATCH_POOL: usize = 2;

/// Releases pooled `compact_chunk` v5 encoder scratch buffers once chunk streaming settles.
pub fn clear_v5_scratch_pool() {
    if let Ok(mut pool) = V5_SCRATCH_POOL.try_lock() {
        pool.clear();
        pool.shrink_to_fit();
    }
}

struct V5ScratchGuard(Option<Box<V5Scratch>>);

impl V5ScratchGuard {
    fn acquire() -> Self {
        let scratch = V5_SCRATCH_POOL
            .lock()
            .ok()
            .and_then(|mut pool| pool.pop())
            .unwrap_or_else(|| Box::new(V5Scratch::new()));
        Self(Some(scratch))
    }

    fn get_mut(&mut self) -> &mut V5Scratch {
        self.0.get_or_insert_with(|| Box::new(V5Scratch::new()))
    }
}

impl Drop for V5ScratchGuard {
    fn drop(&mut self) {
        if let Some(scratch) = self.0.take()
            && let Ok(mut pool) = V5_SCRATCH_POOL.lock()
            && pool.len() < MAX_V5_SCRATCH_POOL
        {
            pool.push(scratch);
        }
    }
}

/// Encodes a batch of chunks into one `moddedmc:compact_chunk` v5 custom-payload body.
pub fn encode_compact_chunk_batch_payload_v5(
    chunks: &[&ChunkData],
    zoom: &BiomeZoom,
    version: JavaMinecraftVersion,
    shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<Vec<u8>, WritingError> {
    let mut guard = V5ScratchGuard::acquire();
    encode_compact_chunk_batch_payload_v5_with_scratch(
        guard.get_mut(),
        chunks,
        zoom,
        version,
        shapes,
    )
}

#[expect(clippy::too_many_lines)]
fn encode_compact_chunk_batch_payload_v5_with_scratch(
    s: &mut V5Scratch,
    chunks: &[&ChunkData],
    zoom: &BiomeZoom,
    version: JavaMinecraftVersion,
    mut shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<Vec<u8>, WritingError> {
    s.reset_and_trim();
    let intern_state =
        |dict: &mut Vec<u16>, dict_map: &mut FxHashMap<u16, i32>, state_id: u16| -> i32 {
            *dict_map.entry(state_id).or_insert_with(|| {
                let idx = dict.len() as i32;
                dict.push(state_id);
                idx
            })
        };

    for chunk in chunks {
        s.chunk_headers.write_i32_be(chunk.x)?;
        s.chunk_headers.write_i32_be(chunk.z)?;

        let decoded_sections: Vec<SectionLightProps> = {
            let block_sections =
                chunk.section.block_sections.read().map_err(|_| {
                    WritingError::Message("block_sections read lock poisoned".into())
                })?;
            let biome_sections = zoom.sections(chunk);

            let mut sec_props = Vec::with_capacity(block_sections.len());
            s.prev_biome_wire.clear();
            let mut prev_top = [-1i16; 256];
            s.chunk_headers.write_u8(block_sections.len() as u8)?;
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

                let encode_single = |registry_id: u16,
                                     s: &mut V5Scratch,
                                     prev_top: &mut [i16; 256],
                                     sec_props: &mut Vec<SectionLightProps>|
                 -> Result<(), WritingError> {
                    let d = intern_state(&mut s.dict, &mut s.dict_map, registry_id);
                    s.chunk_headers.write_u8(0)?;
                    s.chunk_headers.write_var_int(&VarInt(d))?;
                    prev_top.fill(d as i16);
                    let (op, em) = state_opacity_and_emission(registry_id);
                    sec_props.push(SectionLightProps::Uniform { op, em });
                    Ok(())
                };

                let encode_indirect_v5 = |s: &mut V5Scratch,
                                          prev_top: &mut [i16; 256],
                                          sec_props: &mut Vec<SectionLightProps>|
                 -> Result<(), WritingError> {
                    deduplicate_palette(
                        &s.raw_pal,
                        &mut s.vals,
                        &mut s.dedup_seen,
                        &mut s.dedup_remap,
                        &mut s.unique_pal,
                    );
                    if s.unique_pal.len() == 1 {
                        let id = s.unique_pal[0];
                        let d = intern_state(&mut s.dict, &mut s.dict_map, id);
                        s.chunk_headers.write_u8(0)?;
                        s.chunk_headers.write_var_int(&VarInt(d))?;
                        prev_top.fill(d as i16);
                        let (op, em) = state_opacity_and_emission(id);
                        sec_props.push(SectionLightProps::Uniform { op, em });
                    } else {
                        let bits = ((s.unique_pal.len() - 1).ilog2() as u8 + 1).max(4);
                        s.chunk_headers.write_u8(1)?;
                        s.chunk_headers.write_u8(bits)?;
                        s.chunk_headers
                            .write_var_int(&VarInt(s.unique_pal.len() as i32))?;
                        s.sec_dict_ids.clear();
                        let mut pal_oe = [0u8; 256];
                        let mut any_em = false;
                        for (pi, &id) in s.unique_pal.iter().enumerate() {
                            let d = intern_state(&mut s.dict, &mut s.dict_map, id);
                            s.chunk_headers.write_var_int(&VarInt(d))?;
                            s.sec_dict_ids.push(d as usize);
                            let (o, e) = state_opacity_and_emission(id);
                            pal_oe[pi] = o | (e << 4);
                            if e != 0 {
                                any_em = true;
                            }
                        }
                        if s.above_of.len() < s.dict.len() {
                            s.above_of.resize(s.dict.len(), -1);
                            s.dict_to_local.resize(s.dict.len(), -1);
                        }
                        encode_block_section_v5(
                            &s.vals,
                            &s.sec_dict_ids,
                            prev_top,
                            &mut s.above_of,
                            &mut s.dict_to_local,
                            &mut s.grid,
                            &mut s.lit_rows,
                            &mut s.block_models,
                            &mut s.enc,
                            &mut s.literal_escapes,
                            &mut s.mtf,
                        );
                        let first_oe = pal_oe[0];
                        if pal_oe[..s.unique_pal.len()].iter().all(|&x| x == first_oe) {
                            sec_props.push(SectionLightProps::Uniform {
                                op: first_oe & 0x0F,
                                em: first_oe >> 4,
                            });
                        } else {
                            let offset = s.op_em_slab.len();
                            s.op_em_slab.reserve(4096);
                            for &v in &*s.vals {
                                s.op_em_slab.push(pal_oe[usize::from(v)]);
                            }
                            sec_props.push(SectionLightProps::Slab {
                                offset,
                                any_emissive: any_em,
                            });
                        }
                    }
                    Ok(())
                };

                if let Some(fast) =
                    block_palette.decode_for_compact_chunk_into(&mut s.raw_pal, &mut s.vals)
                {
                    if let Some(registry_id) = fast {
                        encode_single(registry_id, s, &mut prev_top, &mut sec_props)?;
                    } else {
                        encode_indirect_v5(s, &mut prev_top, &mut sec_props)?;
                    }
                } else {
                    let block_net = block_palette.convert_network();
                    match block_net.palette {
                        NetworkPalette::Single(registry_id) => {
                            encode_single(registry_id, s, &mut prev_top, &mut sec_props)?;
                        }
                        NetworkPalette::Indirect(palette)
                            if palette.len() > 1
                                && palette.len() <= 256
                                && block_net.bits_per_entry >= 4 =>
                        {
                            unpack_longs_i64_into(
                                &block_net.packed_data,
                                block_net.bits_per_entry,
                                &mut s.vals,
                            );
                            s.raw_pal.clear();
                            s.raw_pal.extend_from_slice(&palette);
                            encode_indirect_v5(s, &mut prev_top, &mut sec_props)?;
                        }
                        NetworkPalette::Indirect(palette) => {
                            s.chunk_headers.write_u8(2)?;
                            s.chunk_headers.write_u8(block_net.bits_per_entry)?;
                            s.chunk_headers
                                .write_var_int(&VarInt(palette.len() as i32))?;
                            for &id in &palette {
                                s.chunk_headers.write_var_int(&id.into())?;
                            }
                            s.chunk_headers
                                .write_var_int(&VarInt(block_net.packed_data.len() as i32))?;
                            for packed in &block_net.packed_data {
                                s.chunk_headers.write_i64_be(*packed)?;
                            }
                            unpack_longs_i64_into(
                                &block_net.packed_data,
                                block_net.bits_per_entry,
                                &mut s.vals,
                            );
                            prev_top.fill(-1);
                            let offset = s.op_em_slab.len();
                            s.op_em_slab.reserve(4096);
                            let mut any_em = false;
                            for &v in &*s.vals {
                                let id = palette.get(usize::from(v)).copied().unwrap_or(0);
                                let (o, e) = state_opacity_and_emission(id);
                                if e != 0 {
                                    any_em = true;
                                }
                                s.op_em_slab.push(o | (e << 4));
                            }
                            sec_props.push(SectionLightProps::Slab {
                                offset,
                                any_emissive: any_em,
                            });
                        }
                        NetworkPalette::Direct => {
                            s.chunk_headers.write_u8(2)?;
                            s.chunk_headers.write_u8(block_net.bits_per_entry)?;
                            s.chunk_headers.write_var_int(&VarInt(0))?;
                            s.chunk_headers
                                .write_var_int(&VarInt(block_net.packed_data.len() as i32))?;
                            for packed in &block_net.packed_data {
                                s.chunk_headers.write_i64_be(*packed)?;
                            }
                            unpack_longs_i64_into(
                                &block_net.packed_data,
                                block_net.bits_per_entry,
                                &mut s.vals,
                            );
                            prev_top.fill(-1);
                            let offset = s.op_em_slab.len();
                            s.op_em_slab.reserve(4096);
                            let mut any_em = false;
                            for &id in &*s.vals {
                                let (o, e) = state_opacity_and_emission(id);
                                if e != 0 {
                                    any_em = true;
                                }
                                s.op_em_slab.push(o | (e << 4));
                            }
                            sec_props.push(SectionLightProps::Slab {
                                offset,
                                any_emissive: any_em,
                            });
                        }
                    }
                }

                s.cur_biome_wire.clear();
                let biome_net = biome_palette.convert_network();
                s.cur_biome_wire.write_u8(biome_net.bits_per_entry)?;
                match biome_net.palette {
                    NetworkPalette::Single(id) => s.cur_biome_wire.write_var_int(&id.into())?,
                    NetworkPalette::Indirect(palette) => {
                        s.cur_biome_wire
                            .write_var_int(&VarInt(palette.len() as i32))?;
                        for id in palette {
                            s.cur_biome_wire.write_var_int(&id.into())?;
                        }
                        s.cur_biome_wire
                            .write_var_int(&VarInt(biome_net.packed_data.len() as i32))?;
                        for packed in &biome_net.packed_data {
                            s.cur_biome_wire.write_i64_be(*packed)?;
                        }
                    }
                    NetworkPalette::Direct => {
                        s.cur_biome_wire
                            .write_var_int(&VarInt(biome_net.packed_data.len() as i32))?;
                        for packed in &biome_net.packed_data {
                            s.cur_biome_wire.write_i64_be(*packed)?;
                        }
                    }
                }
                if section_index > 0 && s.cur_biome_wire == s.prev_biome_wire {
                    s.chunk_headers.write_u8(BIOME_REPEAT_TAG)?;
                } else {
                    s.chunk_headers.write_slice(&s.cur_biome_wire)?;
                    s.prev_biome_wire.clear();
                    s.prev_biome_wire.extend_from_slice(&s.cur_biome_wire);
                }
            }
            sec_props
        };
        s.all_decoded.push(decoded_sections);

        let block_entities = chunk
            .pending_block_entities
            .lock()
            .map_err(|_| WritingError::Message("block_entities lock poisoned".into()))?;
        s.chunk_headers
            .write_var_int(&VarInt(block_entities.len() as i32))?;
        for (pos, nbt) in block_entities.iter() {
            let local_xz = ((get_local_cord(pos.0.x) & 0xF) << 4) | (get_local_cord(pos.0.z) & 0xF);
            s.chunk_headers.write_u8(local_xz as u8)?;
            s.chunk_headers.write_i16_be(pos.0.y as i16)?;
            let id = nbt.get_string("id").map_or(0, |id_str| {
                let name = id_str.split(':').next_back().unwrap_or(id_str);
                pumpkin_data::block_properties::BLOCK_ENTITY_TYPES
                    .iter()
                    .position(|&n| n == name)
                    .unwrap_or(0)
            });
            s.chunk_headers.write_var_int(&VarInt(id as i32))?;
            let client_nbt: NbtCompound = block_entity_client_nbt(nbt);
            write_compound_nbt(&mut s.chunk_headers, &client_nbt, version)?;
        }
    }

    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let light_engine = chunk
            .light_engine
            .lock()
            .map_err(|_| WritingError::Message("light_engine lock poisoned".into()))?;
        let num_sections = light_engine.sky_light.len();
        s.light_headers.write_u8(num_sections as u8)?;

        let block_sec_len = s.all_decoded[chunk_idx].len();
        let need_sky = section_has_non_uniform_full(&light_engine.sky_light, block_sec_len);
        let need_blk = section_has_non_uniform_full(&light_engine.block_light, block_sec_len);

        if need_sky || need_blk {
            fill_chunk_opacity(&s.all_decoded[chunk_idx], &s.op_em_slab, &mut s.op);
        }

        if need_sky {
            compute_sky_light_prediction(
                &s.all_decoded[chunk_idx],
                &s.op,
                &mut s.light,
                &mut s.buckets,
                &mut s.cur_bucket,
            );
        }
        for (sec_idx, section) in light_engine.sky_light.iter().enumerate() {
            match section {
                LightContainer::Empty(_) => s.light_headers.write_u8(0)?,
                LightContainer::Uniform(level) => {
                    s.light_headers.write_u8(1)?;
                    s.light_headers.write_u8((*level << 4) | *level)?;
                }
                LightContainer::Full(_) | LightContainer::Layered(_) => {
                    // Layered sections are encoded from their decoded nibbles, like full ones.
                    let decoded;
                    let slice: &[u8] = if let LightContainer::Full(data) = section {
                        data.as_slice()
                    } else {
                        let mut nibbles = [0u8; LightContainer::ARRAY_SIZE];
                        section.write_nibble_array(&mut nibbles);
                        decoded = nibbles;
                        &decoded
                    };
                    let first = slice[0];
                    if slice.iter().all(|&b| b == first) {
                        s.light_headers.write_u8(1)?;
                        s.light_headers.write_u8(first)?;
                    } else if sec_idx < block_sec_len {
                        let pred = &s.light[(sec_idx << 12)..((sec_idx + 1) << 12)];
                        let mut exact = true;
                        for (bi, &bv) in slice.iter().enumerate().take(2048) {
                            let r0 = (bv & 0xF).wrapping_sub(pred[bi * 2]) & 0xF;
                            let r1 = (bv >> 4).wrapping_sub(pred[bi * 2 + 1]) & 0xF;
                            s.res[bi * 2] = r0;
                            s.res[bi * 2 + 1] = r1;
                            if (r0 | r1) != 0 {
                                exact = false;
                            }
                        }
                        if exact {
                            s.light_headers.write_u8(3)?;
                        } else {
                            s.light_headers.write_u8(4)?;
                            s.light_models.encode_residual(&s.res, true, &mut s.enc);
                        }
                    } else {
                        for (bi, &bv) in slice.iter().enumerate().take(2048) {
                            s.nibs[bi * 2] = bv & 0xF;
                            s.nibs[bi * 2 + 1] = bv >> 4;
                        }
                        s.light_headers.write_u8(2)?;
                        s.light_models.encode_nibbles(&s.nibs, true, &mut s.enc);
                    }
                }
            }
        }

        let has_blk_pred = need_blk
            && compute_block_light_prediction(
                &s.all_decoded[chunk_idx],
                &s.op_em_slab,
                &s.op,
                &mut s.light,
                &mut s.buckets,
                &mut s.cur_bucket,
            );
        for (sec_idx, section) in light_engine.block_light.iter().enumerate() {
            match section {
                LightContainer::Empty(_) => s.light_headers.write_u8(0)?,
                LightContainer::Uniform(level) => {
                    s.light_headers.write_u8(1)?;
                    s.light_headers.write_u8((*level << 4) | *level)?;
                }
                LightContainer::Full(_) | LightContainer::Layered(_) => {
                    // Layered sections are encoded from their decoded nibbles, like full ones.
                    let decoded;
                    let slice: &[u8] = if let LightContainer::Full(data) = section {
                        data.as_slice()
                    } else {
                        let mut nibbles = [0u8; LightContainer::ARRAY_SIZE];
                        section.write_nibble_array(&mut nibbles);
                        decoded = nibbles;
                        &decoded
                    };
                    let first = slice[0];
                    if slice.iter().all(|&b| b == first) {
                        s.light_headers.write_u8(1)?;
                        s.light_headers.write_u8(first)?;
                    } else if sec_idx < block_sec_len {
                        let mut exact = true;
                        if has_blk_pred {
                            let pred = &s.light[(sec_idx << 12)..((sec_idx + 1) << 12)];
                            for (bi, &bv) in slice.iter().enumerate().take(2048) {
                                let r0 = (bv & 0xF).wrapping_sub(pred[bi * 2]) & 0xF;
                                let r1 = (bv >> 4).wrapping_sub(pred[bi * 2 + 1]) & 0xF;
                                s.res[bi * 2] = r0;
                                s.res[bi * 2 + 1] = r1;
                                if (r0 | r1) != 0 {
                                    exact = false;
                                }
                            }
                        } else {
                            exact = false;
                            for (bi, &bv) in slice.iter().enumerate().take(2048) {
                                s.res[bi * 2] = bv & 0xF;
                                s.res[bi * 2 + 1] = bv >> 4;
                            }
                        }
                        if exact {
                            s.light_headers.write_u8(3)?;
                        } else {
                            s.light_headers.write_u8(4)?;
                            s.light_models.encode_residual(&s.res, false, &mut s.enc);
                        }
                    } else {
                        for (bi, &bv) in slice.iter().enumerate().take(2048) {
                            s.nibs[bi * 2] = bv & 0xF;
                            s.nibs[bi * 2 + 1] = bv >> 4;
                        }
                        s.light_headers.write_u8(2)?;
                        s.light_models.encode_nibbles(&s.nibs, false, &mut s.enc);
                    }
                }
            }
        }
    }

    let rc_bytes = s.enc.finish_slice();
    let mut out = Vec::with_capacity(
        32 + s.dict.len() * 3
            + s.chunk_headers.len()
            + s.light_headers.len()
            + s.literal_escapes.len()
            + rc_bytes.len(),
    );
    out.push(VERSION);
    out.write_var_int(&VarInt(chunks.len() as i32))?;
    out.write_var_int(&VarInt(s.dict.len() as i32))?;
    for &state_id in &s.dict {
        out.write_var_int(&state_id.into())?;
    }
    out.write_slice(&s.chunk_headers)?;
    out.write_slice(&s.light_headers)?;
    out.write_var_int(&VarInt(s.literal_escapes.len() as i32))?;
    out.write_slice(&s.literal_escapes)?;
    out.write_var_int(&VarInt(rc_bytes.len() as i32))?;
    out.write_slice(rc_bytes)?;

    Ok(out)
}

/// Serializes one or more chunks into a single clientbound `CCustomPayload` packet
/// (with packet id prefix) for `moddedmc:compact_chunk` v5.
pub fn serialize_compact_chunk_batch_packet_v5(
    chunks: &[&ChunkData],
    zoom: &BiomeZoom,
    version: JavaMinecraftVersion,
    shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<Vec<u8>, WritingError> {
    use pumpkin_protocol::{ClientPacket, MultiVersionJavaPacket};
    let payload = encode_compact_chunk_batch_payload_v5(chunks, zoom, version, shapes)?;
    let packet = CCustomPayload::new(CHANNEL, &payload);
    let mut framed = Vec::with_capacity(32 + payload.len());
    framed.write_var_int(&VarInt(CCustomPayload::to_id(version)))?;
    packet.write_packet_data(&mut framed, &version)?;
    Ok(framed)
}

/// Serializes a single chunk as a clientbound `CCustomPayload` packet for `moddedmc:compact_chunk` v5.
pub fn serialize_compact_chunk_packet_v5(
    chunk: &ChunkData,
    zoom: &BiomeZoom,
    version: JavaMinecraftVersion,
    shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<Vec<u8>, WritingError> {
    serialize_compact_chunk_batch_packet_v5(&[chunk], zoom, version, shapes)
}

#[cfg(test)]
mod interior_parity_tests {
    use super::*;

    #[test]
    fn encode_non_uniform_voxel_interior_matches_general() {
        let mut rng: u64 = 0x5EED_CAFE_BABE_1234;
        let mut next = || -> u64 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        let mut models_a = V5BlockModels::new();
        let mut models_b = V5BlockModels::new();
        let mut enc_a = BinRangeEncoder::new();
        let mut enc_b = BinRangeEncoder::new();
        let mut esc_a = Vec::new();
        let mut esc_b = Vec::new();
        let mut mtf_a: Vec<u16> = (0..16).collect();
        let mut mtf_b: Vec<u16> = (0..16).collect();
        let mut prev_a = 0usize;
        let mut prev_b = 0usize;

        for _ in 0..50_000 {
            let l = (next() % 8) as i16;
            let b = (next() % 8) as i16;
            let mut d = (next() % 8) as i16;
            if l == b && l == d {
                d = (d + 1) % 8;
            }
            let dr = (next() % 8) as i16;
            let df = (next() % 8) as i16;
            let hl = (next() % 8) as i16;
            let vw = (next() % 8) as i16;
            let vf = (next() % 8) as i16;
            let ab_loc = if next() % 4 == 0 {
                -1
            } else {
                (next() % 8) as i16
            };
            let sub = (next() % 8) as usize;
            let target = (next() % 16) as u16;
            let x_bit = 1u16 << ((next() % 14) + 1);
            let mut row_a = 0u16;
            let mut row_b = 0u16;

            encode_non_uniform_voxel(
                &mut row_a,
                x_bit,
                l,
                b,
                d,
                dr,
                df,
                hl,
                vw,
                vf,
                ab_loc,
                sub,
                target,
                &mut prev_a,
                &mut models_a,
                &mut enc_a,
                &mut esc_a,
                &mut mtf_a,
            );
            encode_non_uniform_voxel_interior(
                &mut row_b,
                x_bit,
                l,
                b,
                d,
                dr,
                df,
                hl,
                vw,
                vf,
                ab_loc,
                sub,
                target,
                &mut prev_b,
                &mut models_b,
                &mut enc_b,
                &mut esc_b,
                &mut mtf_b,
            );
            assert_eq!(row_a, row_b);
            assert_eq!(prev_a, prev_b);
        }

        assert_eq!(enc_a.finish_slice(), enc_b.finish_slice());
        assert_eq!(esc_a, esc_b);
        assert_eq!(mtf_a, mtf_b);
    }

    #[test]
    fn direct_palette_decode_matches_convert_network_for_all_storage_modes() {
        use pumpkin_world::chunk::palette::BlockPalette;

        // Exercise Homogeneous (1), Packed1 (2), Packed2 (4), Packed4 (12), and Indexed (24)
        // palettes across both layered and non-layered patterns.
        for distinct in [1usize, 2, 4, 12, 24] {
            let mut palette = BlockPalette::default();
            for y in 0..16 {
                for z in 0..16 {
                    for x in 0..16 {
                        let id = ((x * 7 + y * 13 + z * 3) % distinct) as u16;
                        if let Some(state) = BlockStateId::new(id) {
                            palette.set(x, y, z, state);
                        }
                    }
                }
            }

            let net = palette.convert_network();
            let mut direct_pal = Vec::new();
            let mut direct_vals = Box::new([0u16; 4096]);
            let direct = palette.decode_for_compact_chunk_into(&mut direct_pal, &mut direct_vals);

            match net.palette {
                NetworkPalette::Single(id) => {
                    assert_eq!(direct, Some(Some(id)));
                }
                NetworkPalette::Indirect(net_pal) => {
                    assert_eq!(direct, Some(None));
                    assert_eq!(direct_pal.as_slice(), &*net_pal);
                    let mut net_vals = Box::new([0u16; 4096]);
                    unpack_longs_i64_into(&net.packed_data, net.bits_per_entry, &mut net_vals);
                    assert_eq!(direct_vals, net_vals);
                }
                NetworkPalette::Direct => {
                    assert_eq!(direct, None);
                }
            }
        }
    }
}
