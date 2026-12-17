use core::f32;

use pumpkin_data::{BlockDirection, BlockState, BlockStateId};
use pumpkin_util::{
    math::{lerp, position::BlockPos, vector3::Vector3},
    random::{RandomGenerator, RandomImpl},
};

use crate::generation::proto_chunk::{GenerationCache, ProtoChunk};
use crate::{generation::rule::RuleTest, world::WorldPortalExt};

struct OreScratch {
    bit_set: Vec<u64>,
    ds: Vec<[f64; 4]>,
}

thread_local! {
    static ORE_SCRATCH: std::cell::RefCell<OreScratch> = const {
        std::cell::RefCell::new(OreScratch {
            bit_set: Vec::new(),
            ds: Vec::new(),
        })
    };
}

/// Releases the pooled ore feature scratch buffers cached on the calling thread.
pub(crate) fn clear_thread_local_ore_scratch() {
    let _ = ORE_SCRATCH.try_with(|cell| {
        if let Ok(mut scratch) = cell.try_borrow_mut() {
            scratch.bit_set = Vec::new();
            scratch.ds = Vec::new();
        }
    });
}

pub struct OreFeature {
    pub size: i32,
    pub discard_chance_on_air_exposure: f32,
    pub targets: Vec<OreTarget>,
}

pub struct OreTarget {
    pub target: RuleTest,
    pub state: &'static BlockState,
}

impl OreFeature {
    #[expect(clippy::too_many_arguments)]
    pub fn generate<T: GenerationCache>(
        &self,
        chunk: &mut T,
        _block_registry: &dyn WorldPortalExt,
        _min_y: i8,
        _height: u16,
        _feature: pumpkin_data::placed_feature::PlacedFeature, // This placed feature
        random: &mut RandomGenerator,
        pos: BlockPos,
    ) -> bool {
        let f = random.next_f32() * f32::consts::PI;
        let g = self.size as f32 / 8.0f32;
        let i = f32::midpoint(self.size as f32 / 16.0f32 * 2.0, 1.0).ceil() as i32;

        let d = pos.0.x as f64 + (f as f64).sin() * g as f64;
        let e = pos.0.x as f64 - (f as f64).sin() * g as f64;
        let h = pos.0.z as f64 + (f as f64).cos() * g as f64;
        let j = pos.0.z as f64 - (f as f64).cos() * g as f64;

        let l = pos.0.y as f64 + random.next_bounded_i32(3) as f64 - 2.0;
        let m = pos.0.y as f64 + random.next_bounded_i32(3) as f64 - 2.0;

        let n = pos.0.x - g.ceil() as i32 - i;
        let o = pos.0.y - 2 - i;
        let p = pos.0.z - g.ceil() as i32 - i;
        let q = 2 * (g.ceil() as i32 + i);
        let r = 2 * (2 + i);

        for xprobe in n..=(n + q) {
            for zprobe in p..=(p + q) {
                if o <= chunk.ocean_floor_wg_height_exclusive(xprobe, zprobe) {
                    return self.generate_vein_part(chunk, random, d, e, h, j, l, m, n, o, p, q, r);
                }
            }
        }
        false
    }

    #[expect(clippy::too_many_arguments)]
    #[expect(clippy::too_many_lines)]
    fn generate_vein_part<T: GenerationCache>(
        &self,
        chunk: &mut T,
        random: &mut RandomGenerator,
        start_x: f64,
        end_x: f64,
        start_z: f64,
        end_z: f64,
        start_y: f64,
        end_y: f64,
        x_bound: i32,
        y_bound: i32,
        z_bound: i32,
        horizontal_size: i32,
        vertical_size: i32,
    ) -> bool {
        let mut placed_blocks_count = 0;
        let bitset_size = (horizontal_size * vertical_size * horizontal_size) as usize;
        let bitset_words = bitset_size.div_ceil(64);
        let j = self.size;
        let j_usize = j as usize;
        let z_stride = horizontal_size * vertical_size;
        let mut mutable_pos = BlockPos::ZERO;

        ORE_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            let OreScratch { bit_set, ds } = &mut *scratch;
            if bit_set.len() < bitset_words {
                bit_set.resize(bitset_words, 0);
            }
            bit_set[..bitset_words].fill(0);
            ds.resize(j_usize, [0.0; 4]);

            for (k, slot) in ds.iter_mut().enumerate() {
                let f = k as f32 / j as f32;
                let d = lerp(f as f64, start_x, end_x);
                let e = lerp(f as f64, start_y, end_y);
                let g = lerp(f as f64, start_z, end_z);
                let h = random.next_f64() * j as f64 / 16.0;
                let l = f64::midpoint(
                    (pumpkin_util::math::sin(f32::consts::PI * f) + 1.0) as f64 * h,
                    1.0,
                );
                *slot = [d, e, g, l];
            }

            for k in 0..j_usize.saturating_sub(1) {
                if ds[k][3] <= 0.0 {
                    continue;
                }
                for m in (k + 1)..j_usize {
                    if ds[m][3] <= 0.0 {
                        continue;
                    }
                    let h_val = ds[k][3] - ds[m][3];
                    let d_val = ds[k][0] - ds[m][0];
                    let e_val = ds[k][1] - ds[m][1];
                    let g_val = ds[k][2] - ds[m][2];

                    if h_val * h_val > d_val * d_val + e_val * e_val + g_val * g_val {
                        if h_val > 0.0 {
                            ds[m][3] = -1.0;
                            continue;
                        }
                        ds[k][3] = -1.0;
                        break;
                    }
                }
            }

            let cache_targets = self
                .targets
                .iter()
                .all(|t| t.target.is_deterministic_state_only());
            let mut cached_state: Option<BlockStateId> = None;
            let mut cached_target_idx: Option<usize> = None;
            let min_y = i32::from(chunk.bottom_y());
            let max_y = i32::from(chunk.top_y()) - 1;

            for &[e_val, g_val, h_val, d_val] in ds.iter() {
                if d_val < 0.0 {
                    continue;
                }
                let inv_d = 1.0 / d_val;
                let n_bound = ((e_val - d_val).floor() as i32).max(x_bound);
                let o_bound = ((g_val - d_val).floor() as i32).max(y_bound);
                let p_bound = ((h_val - d_val).floor() as i32).max(z_bound);
                let q_bound = ((e_val + d_val).floor() as i32).max(n_bound);
                let r_bound = ((g_val + d_val).floor() as i32).max(o_bound);
                let s_bound = ((h_val + d_val).floor() as i32).max(p_bound);

                let y_lo = o_bound.max(min_y);
                let y_hi = r_bound.min(max_y);
                if y_lo > y_hi {
                    continue;
                }

                for t_val in n_bound..=q_bound {
                    let u_val = (t_val as f64 + 0.5 - e_val) * inv_d;
                    let u2 = u_val * u_val;
                    if u2 >= 1.0 {
                        continue;
                    }
                    let x_off = t_val - x_bound;
                    let chunk_x = t_val >> 4;
                    for v_val in y_lo..=y_hi {
                        let w_val = (v_val as f64 + 0.5 - g_val) * inv_d;
                        let u2_w2 = u2 + w_val * w_val;
                        if u2_w2 >= 1.0 {
                            continue;
                        }
                        let base_idx = x_off + (v_val - y_bound) * horizontal_size;
                        let half_z = (1.0 - u2_w2).sqrt() * d_val + 1e-6;
                        let aa_lo = ((h_val - 0.5 - half_z).floor() as i32).max(p_bound);
                        let aa_hi = ((h_val - 0.5 + half_z).ceil() as i32).min(s_bound);

                        let mut seg_lo = aa_lo;
                        while seg_lo <= aa_hi {
                            let chunk_z = seg_lo >> 4;
                            let seg_hi = aa_hi.min((chunk_z << 4) + 15);
                            if cache_targets {
                                let border = chunk.get_chunk_mut(chunk_x, chunk_z).map(|proto| {
                                    self.place_proto_z_segment(
                                        proto,
                                        t_val,
                                        v_val,
                                        seg_lo,
                                        seg_hi,
                                        h_val,
                                        inv_d,
                                        u2_w2,
                                        base_idx,
                                        z_bound,
                                        z_stride,
                                        bit_set,
                                        random,
                                        &mut cached_state,
                                        &mut cached_target_idx,
                                        &mut placed_blocks_count,
                                    )
                                });
                                if let Some(hit) = border {
                                    if let Some((aa_val, block_state, idx)) = hit {
                                        mutable_pos.0.x = t_val;
                                        mutable_pos.0.y = v_val;
                                        mutable_pos.0.z = aa_val;
                                        self.place_after_discard_roll(
                                            chunk,
                                            &mutable_pos,
                                            block_state,
                                            idx,
                                            random,
                                            &mut placed_blocks_count,
                                        );
                                        seg_lo = aa_val + 1;
                                    } else {
                                        seg_lo = seg_hi + 1;
                                    }
                                    continue;
                                }
                            }
                            self.place_cache_z_segment(
                                chunk,
                                t_val,
                                v_val,
                                seg_lo,
                                seg_hi,
                                h_val,
                                inv_d,
                                u2_w2,
                                base_idx,
                                z_bound,
                                z_stride,
                                bit_set,
                                random,
                                cache_targets,
                                &mut cached_state,
                                &mut cached_target_idx,
                                &mut mutable_pos,
                                &mut placed_blocks_count,
                            );
                            seg_lo = seg_hi + 1;
                        }
                    }
                }
            }
        });
        placed_blocks_count > 0
    }

    pub fn should_place<T: GenerationCache>(
        discard_chance: f32,
        chunk: &T,
        state: BlockStateId,
        random: &mut RandomGenerator,
        target: &OreTarget,
        pos: &BlockPos,
    ) -> bool {
        if !target.target.test(state, pos.0.y, random) {
            return false;
        }
        if Self::should_not_discard(random, discard_chance) {
            return true;
        }
        !Self::is_exposed_to_air(chunk, pos)
    }

    pub fn should_not_discard(random: &mut RandomGenerator, chance: f32) -> bool {
        if chance <= 0.0f32 {
            return true;
        }
        if chance >= 1.0f32 {
            return false;
        }
        random.next_f32() >= chance
    }

    pub fn is_exposed_to_air<T: GenerationCache>(chunk: &T, pos: &BlockPos) -> bool {
        for dir in BlockDirection::all() {
            if GenerationCache::get_block_state(chunk, &pos.offset(dir.to_offset()).0)
                .to_state()
                .is_air()
            {
                return true;
            }
        }
        false
    }

    #[expect(clippy::too_many_arguments)]
    fn place_proto_z_segment(
        &self,
        proto: &mut ProtoChunk,
        t_val: i32,
        v_val: i32,
        seg_lo: i32,
        seg_hi: i32,
        h_val: f64,
        inv_d: f64,
        u2_w2: f64,
        base_idx: i32,
        z_bound: i32,
        z_stride: i32,
        bit_set: &mut [u64],
        random: &mut RandomGenerator,
        cached_state: &mut Option<BlockStateId>,
        cached_target_idx: &mut Option<usize>,
        placed_blocks_count: &mut i32,
    ) -> Option<(i32, BlockStateId, usize)> {
        let local_x = (t_val & 15) as usize;
        let local_y = (v_val - i32::from(proto.bottom_y())) as usize;
        let section_idx = local_y >> 4;
        let sec_local_y = local_y & 15;
        let chunk_height = usize::from(proto.height());
        if let Some(palette) = proto.section_palette(section_idx)
            && !palette.iter().any(|&state| {
                self.targets
                    .iter()
                    .any(|t| t.target.test(state, v_val, random))
            })
        {
            return None;
        }
        let interior_xy = (1..15).contains(&local_x) && (1..chunk_height - 1).contains(&local_y);
        for aa_val in seg_lo..=seg_hi {
            let ab_val = (aa_val as f64 + 0.5 - h_val) * inv_d;
            if u2_w2 + ab_val * ab_val >= 1.0 {
                continue;
            }
            let ac = (base_idx + (aa_val - z_bound) * z_stride) as usize;
            let word = &mut bit_set[ac >> 6];
            let bit = 1u64 << (ac & 63);
            if (*word & bit) != 0 {
                continue;
            }
            *word |= bit;

            let local_z = (aa_val & 15) as usize;
            let block_state =
                proto.get_block_state_in_section(section_idx, local_x, sec_local_y, local_z);
            if *cached_state != Some(block_state) {
                *cached_state = Some(block_state);
                *cached_target_idx = self
                    .targets
                    .iter()
                    .position(|t| t.target.test(block_state, v_val, random));
            }
            let Some(idx) = *cached_target_idx else {
                continue;
            };
            let pos_vec = Vector3::new(t_val, v_val, aa_val);
            let target = &self.targets[idx];
            if Self::should_not_discard(random, self.discard_chance_on_air_exposure) {
                proto.set_generation_block_state(&pos_vec, target.state);
                *placed_blocks_count += 1;
            } else if interior_xy && (1..15).contains(&local_z) {
                if Self::is_exposed_to_air_in_proto(
                    proto,
                    local_x as i32,
                    local_y as i32,
                    local_z as i32,
                ) {
                    for later in &self.targets[idx + 1..] {
                        if later.target.test(block_state, v_val, random)
                            && Self::should_not_discard(random, self.discard_chance_on_air_exposure)
                        {
                            proto.set_generation_block_state(&pos_vec, later.state);
                            *placed_blocks_count += 1;
                            break;
                        }
                    }
                } else {
                    proto.set_generation_block_state(&pos_vec, target.state);
                    *placed_blocks_count += 1;
                }
            } else {
                return Some((aa_val, block_state, idx));
            }
        }
        None
    }

    fn place_after_discard_roll<T: GenerationCache>(
        &self,
        chunk: &mut T,
        mutable_pos: &BlockPos,
        block_state: BlockStateId,
        idx: usize,
        random: &mut RandomGenerator,
        placed_blocks_count: &mut i32,
    ) {
        let target = &self.targets[idx];
        if Self::is_exposed_to_air(chunk, mutable_pos) {
            for later in &self.targets[idx + 1..] {
                if Self::should_place(
                    self.discard_chance_on_air_exposure,
                    chunk,
                    block_state,
                    random,
                    later,
                    mutable_pos,
                ) {
                    chunk.set_block_state(&mutable_pos.0, later.state);
                    *placed_blocks_count += 1;
                    break;
                }
            }
        } else {
            chunk.set_block_state(&mutable_pos.0, target.state);
            *placed_blocks_count += 1;
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn place_cache_z_segment<T: GenerationCache>(
        &self,
        chunk: &mut T,
        t_val: i32,
        v_val: i32,
        seg_lo: i32,
        seg_hi: i32,
        h_val: f64,
        inv_d: f64,
        u2_w2: f64,
        base_idx: i32,
        z_bound: i32,
        z_stride: i32,
        bit_set: &mut [u64],
        random: &mut RandomGenerator,
        cache_targets: bool,
        cached_state: &mut Option<BlockStateId>,
        cached_target_idx: &mut Option<usize>,
        mutable_pos: &mut BlockPos,
        placed_blocks_count: &mut i32,
    ) {
        for aa_val in seg_lo..=seg_hi {
            let ab_val = (aa_val as f64 + 0.5 - h_val) * inv_d;
            if u2_w2 + ab_val * ab_val >= 1.0 {
                continue;
            }
            let ac = (base_idx + (aa_val - z_bound) * z_stride) as usize;
            let word = &mut bit_set[ac >> 6];
            let bit = 1u64 << (ac & 63);
            if (*word & bit) != 0 {
                continue;
            }
            *word |= bit;

            mutable_pos.0.x = t_val;
            mutable_pos.0.y = v_val;
            mutable_pos.0.z = aa_val;
            let pos_vec = Vector3::new(t_val, v_val, aa_val);
            let block_state = GenerationCache::get_block_state(chunk, &pos_vec);

            if cache_targets {
                if *cached_state != Some(block_state) {
                    *cached_state = Some(block_state);
                    *cached_target_idx = self
                        .targets
                        .iter()
                        .position(|t| t.target.test(block_state, v_val, random));
                }
                if let Some(idx) = *cached_target_idx {
                    if Self::should_not_discard(random, self.discard_chance_on_air_exposure) {
                        chunk.set_block_state(&pos_vec, self.targets[idx].state);
                        *placed_blocks_count += 1;
                    } else {
                        self.place_after_discard_roll(
                            chunk,
                            mutable_pos,
                            block_state,
                            idx,
                            random,
                            placed_blocks_count,
                        );
                    }
                }
            } else {
                for target in &self.targets {
                    if Self::should_place(
                        self.discard_chance_on_air_exposure,
                        chunk,
                        block_state,
                        random,
                        target,
                        mutable_pos,
                    ) {
                        chunk.set_block_state(&pos_vec, target.state);
                        *placed_blocks_count += 1;
                        break;
                    }
                }
            }
        }
    }

    #[inline]
    fn is_exposed_to_air_in_proto(
        proto: &ProtoChunk,
        local_x: i32,
        local_y: i32,
        local_z: i32,
    ) -> bool {
        proto
            .get_block_state_raw(local_x, local_y - 1, local_z)
            .to_state()
            .is_air()
            || proto
                .get_block_state_raw(local_x, local_y + 1, local_z)
                .to_state()
                .is_air()
            || proto
                .get_block_state_raw(local_x, local_y, local_z - 1)
                .to_state()
                .is_air()
            || proto
                .get_block_state_raw(local_x, local_y, local_z + 1)
                .to_state()
                .is_air()
            || proto
                .get_block_state_raw(local_x - 1, local_y, local_z)
                .to_state()
                .is_air()
            || proto
                .get_block_state_raw(local_x + 1, local_y, local_z)
                .to_state()
                .is_air()
    }
}
