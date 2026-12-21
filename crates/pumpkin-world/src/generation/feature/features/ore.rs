use core::f32;

use pumpkin_data::{BlockDirection, BlockState, BlockStateId};
use pumpkin_util::{
    math::{lerp, position::BlockPos, vector3::Vector3},
    random::{RandomGenerator, RandomImpl},
};

use crate::generation::proto_chunk::GenerationCache;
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
        let x_stride = horizontal_size * vertical_size;
        let mut mutable_pos = BlockPos::ZERO;
        let no_air_discard = self.discard_chance_on_air_exposure <= 0.0f32;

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
                    }
                }
            }

            let cache_targets = self
                .targets
                .iter()
                .all(|t| t.target.is_deterministic_state_only());
            let mut cached_state: Option<BlockStateId> = None;
            let mut cached_target_idx: Option<usize> = None;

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

                for t_val in n_bound..=q_bound {
                    let u_val = (t_val as f64 + 0.5 - e_val) * inv_d;
                    let u2 = u_val * u_val;
                    if u2 >= 1.0 {
                        continue;
                    }
                    let x_row_base = (t_val - x_bound) * x_stride;
                    let cx = t_val >> 4;
                    let lx = t_val & 15;
                    for v_val in o_bound..=r_bound {
                        let w_val = (v_val as f64 + 0.5 - g_val) * inv_d;
                        let u2_w2 = u2 + w_val * w_val;
                        if u2_w2 >= 1.0 || chunk.out_of_height(v_val as i16) {
                            continue;
                        }
                        let half_z = (1.0 - u2_w2).sqrt() * d_val + 1e-6;
                        let mut aa_lo = ((h_val - 0.5 - half_z).floor() as i32).max(p_bound);
                        let mut aa_hi = ((h_val - 0.5 + half_z).ceil() as i32).min(s_bound);
                        while aa_lo <= aa_hi {
                            let ab_val = (aa_lo as f64 + 0.5 - h_val) * inv_d;
                            if u2_w2 + ab_val * ab_val < 1.0 {
                                break;
                            }
                            aa_lo += 1;
                        }
                        while aa_hi >= aa_lo {
                            let ab_val = (aa_hi as f64 + 0.5 - h_val) * inv_d;
                            if u2_w2 + ab_val * ab_val < 1.0 {
                                break;
                            }
                            aa_hi -= 1;
                        }
                        if aa_lo > aa_hi {
                            continue;
                        }

                        // Z is stride 1 in `bit_set`, so overlapping spheres skip visited rows in
                        // one bitwise AND while visiting unvisited voxels in exact ascending Z order.
                        let row_base = (x_row_base + (v_val - y_bound) * horizontal_size) as usize;
                        let bit_lo = row_base + (aa_lo - z_bound) as usize;
                        let bit_hi = row_base + (aa_hi - z_bound) as usize;
                        let w_lo = bit_lo >> 6;
                        let w_hi = bit_hi >> 6;

                        for (offset, word) in bit_set[w_lo..=w_hi].iter_mut().enumerate() {
                            let w = w_lo + offset;
                            let lo_shift = if w == w_lo { bit_lo & 63 } else { 0 };
                            let hi_shift = if w == w_hi { bit_hi & 63 } else { 63 };
                            let mask = (!0u64 << lo_shift) & (!0u64 >> (63 - hi_shift));
                            let mut new_bits = mask & !*word;
                            if new_bits == 0 {
                                continue;
                            }
                            *word |= new_bits;
                            let word_z_base = z_bound + ((w << 6) as i32 - row_base as i32);

                            if no_air_discard && cache_targets {
                                let first_z = word_z_base + new_bits.trailing_zeros() as i32;
                                let last_z = word_z_base + new_bits.ilog2() as i32;
                                let cz = first_z >> 4;
                                if cz == (last_z >> 4)
                                    && let Some(proto) = chunk.get_chunk_mut(cx, cz)
                                {
                                    let local_y = v_val - i32::from(proto.bottom_y());
                                    if local_y >= 0 && local_y < i32::from(proto.height()) {
                                        while new_bits != 0 {
                                            let tz = new_bits.trailing_zeros();
                                            new_bits &= new_bits - 1;
                                            let aa_val = word_z_base + tz as i32;
                                            let block_state =
                                                proto.get_block_state_raw(lx, local_y, aa_val & 15);
                                            if cached_state != Some(block_state) {
                                                cached_state = Some(block_state);
                                                cached_target_idx =
                                                    self.targets.iter().position(|t| {
                                                        t.target.test(block_state, v_val, random)
                                                    });
                                            }
                                            if let Some(idx) = cached_target_idx {
                                                let pos_vec = Vector3::new(t_val, v_val, aa_val);
                                                proto.set_generation_block_state(
                                                    &pos_vec,
                                                    self.targets[idx].state,
                                                );
                                                placed_blocks_count += 1;
                                            }
                                        }
                                        continue;
                                    }
                                }
                            }

                            while new_bits != 0 {
                                let tz = new_bits.trailing_zeros();
                                new_bits &= new_bits - 1;
                                let aa_val = word_z_base + tz as i32;

                                mutable_pos.0.x = t_val;
                                mutable_pos.0.y = v_val;
                                mutable_pos.0.z = aa_val;

                                let pos_vec = Vector3::new(t_val, v_val, aa_val);
                                let block_state = GenerationCache::get_block_state(chunk, &pos_vec);

                                if cache_targets {
                                    if cached_state != Some(block_state) {
                                        cached_state = Some(block_state);
                                        cached_target_idx = self.targets.iter().position(|t| {
                                            t.target.test(block_state, v_val, random)
                                        });
                                    }
                                    if let Some(idx) = cached_target_idx {
                                        let target = &self.targets[idx];
                                        if Self::should_not_discard(
                                            random,
                                            self.discard_chance_on_air_exposure,
                                        ) || !Self::is_exposed_to_air(chunk, &mutable_pos)
                                        {
                                            chunk.set_block_state(&pos_vec, target.state);
                                            placed_blocks_count += 1;
                                        } else {
                                            for target in &self.targets[idx + 1..] {
                                                if Self::should_place(
                                                    self.discard_chance_on_air_exposure,
                                                    chunk,
                                                    block_state,
                                                    random,
                                                    target,
                                                    &mutable_pos,
                                                ) {
                                                    chunk.set_block_state(&pos_vec, target.state);
                                                    placed_blocks_count += 1;
                                                    break;
                                                }
                                            }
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
                                            &mutable_pos,
                                        ) {
                                            chunk.set_block_state(&pos_vec, target.state);
                                            placed_blocks_count += 1;
                                            break;
                                        }
                                    }
                                }
                            }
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
}
