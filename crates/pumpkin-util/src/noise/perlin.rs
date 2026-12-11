use crate::{
    math::{floor_to_i32, lerp3},
    random::{RandomDeriverImpl, RandomImpl},
};

use super::volume::DensityVolume;
use crate::math::smoothstep;

const GRADIENTS: [[f32; 3]; 16] = [
    [1.0, 1.0, 0.0],
    [-1.0, 1.0, 0.0],
    [1.0, -1.0, 0.0],
    [-1.0, -1.0, 0.0],
    [1.0, 0.0, 1.0],
    [-1.0, 0.0, 1.0],
    [1.0, 0.0, -1.0],
    [-1.0, 0.0, -1.0],
    [0.0, 1.0, 1.0],
    [0.0, -1.0, 1.0],
    [0.0, 1.0, -1.0],
    [0.0, -1.0, -1.0],
    [1.0, 1.0, 0.0],
    [0.0, -1.0, 1.0],
    [-1.0, 1.0, 0.0],
    [0.0, -1.0, -1.0],
];

const ROUND_OFF: f64 = 33_554_432.0;
const HALF_ROUND_OFF: f64 = f64::from_bits(0x416F_FFFF_FFFF_FFFF);
const NOISE_OFFSET_SCALE: f64 = 256.0;
const SHIFT_UP_EPSILON: f64 = 1.0E-7f32 as f64;
const STANDARD_DEVIATION: f64 = 0.270_224_783_124_521_1;
const TARGET_DEVIATION: f64 = 0.333_333_333_333_333_3;
const INPUT_FACTOR: f64 = 1.018_126_888_217_522_7;
const PERSISTENCE: f64 = 0.5;
const LACUNARITY: f64 = 2.0;

pub trait Noise {
    fn get(&self, x: f64, y: f64, z: f64) -> f32;

    fn add_to_volume(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        xz_scale: f64,
        y_scale: f64,
        amplitude: f32,
    );
}

#[inline]
fn grad_dot(hash: i32, x: f32, y: f32, z: f32) -> f32 {
    let g = &GRADIENTS[(hash & 15) as usize];
    g[0] * x + g[1] * y + g[2] * z
}

#[inline]
fn grad_dot_xz(g: &[f32; 3], x: f32, z: f32) -> f32 {
    g[0] * x + g[2] * z
}

#[inline]
#[must_use]
pub fn wrap(x: f64) -> f64 {
    if (-HALF_ROUND_OFF..HALF_ROUND_OFF).contains(&x) {
        x
    } else {
        x - (x / ROUND_OFF + 0.5).floor() * ROUND_OFF
    }
}

#[derive(Clone)]
pub struct PerlinNoise {
    perms: [u8; 256],
    pub offset_x: f64,
    pub offset_y: f64,
    pub offset_z: f64,
}

struct Corners {
    d000_xz: f32,
    d100_xz: f32,
    d010_xz: f32,
    d110_xz: f32,
    d001_xz: f32,
    d101_xz: f32,
    d011_xz: f32,
    d111_xz: f32,
    g000_y: f32,
    g100_y: f32,
    g010_y: f32,
    g110_y: f32,
    g001_y: f32,
    g101_y: f32,
    g011_y: f32,
    g111_y: f32,
}

impl Corners {
    const fn zero() -> Self {
        Self {
            d000_xz: 0.0,
            d100_xz: 0.0,
            d010_xz: 0.0,
            d110_xz: 0.0,
            d001_xz: 0.0,
            d101_xz: 0.0,
            d011_xz: 0.0,
            d111_xz: 0.0,
            g000_y: 0.0,
            g100_y: 0.0,
            g010_y: 0.0,
            g110_y: 0.0,
            g001_y: 0.0,
            g101_y: 0.0,
            g011_y: 0.0,
            g111_y: 0.0,
        }
    }

    /// Shifts the previous cell's top Y-plane (`y + 1`) down into the bottom plane (`y`)
    /// when stepping to `floor_y + 1`, avoiding half of all permutation and gradient lookups.
    #[inline]
    const fn shift_top_to_bottom(&mut self) {
        self.d000_xz = self.d010_xz;
        self.d100_xz = self.d110_xz;
        self.d001_xz = self.d011_xz;
        self.d101_xz = self.d111_xz;
        self.g000_y = self.g010_y;
        self.g100_y = self.g110_y;
        self.g001_y = self.g011_y;
        self.g101_y = self.g111_y;
    }

    #[inline]
    fn lerp(&self, alpha_x: f32, alpha_y: f32, alpha_z: f32, relative_y: f32) -> f32 {
        let ry1 = relative_y - 1.0;
        lerp3(
            alpha_x,
            alpha_y,
            alpha_z,
            self.d000_xz + self.g000_y * relative_y,
            self.d100_xz + self.g100_y * relative_y,
            self.d010_xz + self.g010_y * ry1,
            self.d110_xz + self.g110_y * ry1,
            self.d001_xz + self.g001_y * relative_y,
            self.d101_xz + self.g101_y * relative_y,
            self.d011_xz + self.g011_y * ry1,
            self.d111_xz + self.g111_y * ry1,
        )
    }
}

#[inline]
fn add_y_run_scalar(
    out: &mut [f32],
    ry: &[f32],
    ay: &[f32],
    corners: &Corners,
    alpha_x: f32,
    alpha_z: f32,
    amplitude: f32,
) {
    for ((o, &r), &a) in out.iter_mut().zip(ry.iter()).zip(ay.iter()) {
        *o += amplitude * corners.lerp(alpha_x, a, alpha_z, r);
    }
}

/// Bit-exact 8-wide AVX2 evaluation of `Corners::lerp` (matching scalar IEEE-754 operation order
/// without FMA contraction so density parity fingerprints stay bit-identical).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn add_y_run_avx2(
    out: &mut [f32],
    ry: &[f32],
    ay: &[f32],
    corners: &Corners,
    alpha_x: f32,
    alpha_z: f32,
    amplitude: f32,
) {
    use std::arch::x86_64::{
        _mm256_add_ps, _mm256_loadu_ps, _mm256_mul_ps, _mm256_set1_ps, _mm256_storeu_ps,
        _mm256_sub_ps,
    };

    macro_rules! vlerp {
        ($t:expr, $a:expr, $b:expr) => {
            _mm256_add_ps($a, _mm256_mul_ps($t, _mm256_sub_ps($b, $a)))
        };
    }

    let len = out.len().min(ry.len()).min(ay.len());
    let vax = _mm256_set1_ps(alpha_x);
    let vaz = _mm256_set1_ps(alpha_z);
    let vamp = _mm256_set1_ps(amplitude);
    let vone = _mm256_set1_ps(1.0);

    let d000 = _mm256_set1_ps(corners.d000_xz);
    let d100 = _mm256_set1_ps(corners.d100_xz);
    let d010 = _mm256_set1_ps(corners.d010_xz);
    let d110 = _mm256_set1_ps(corners.d110_xz);
    let d001 = _mm256_set1_ps(corners.d001_xz);
    let d101 = _mm256_set1_ps(corners.d101_xz);
    let d011 = _mm256_set1_ps(corners.d011_xz);
    let d111 = _mm256_set1_ps(corners.d111_xz);

    let g000 = _mm256_set1_ps(corners.g000_y);
    let g100 = _mm256_set1_ps(corners.g100_y);
    let g010 = _mm256_set1_ps(corners.g010_y);
    let g110 = _mm256_set1_ps(corners.g110_y);
    let g001 = _mm256_set1_ps(corners.g001_y);
    let g101 = _mm256_set1_ps(corners.g101_y);
    let g011 = _mm256_set1_ps(corners.g011_y);
    let g111 = _mm256_set1_ps(corners.g111_y);

    let mut i = 0;
    while i + 8 <= len {
        // SAFETY: `i + 8 <= len <= out.len(), ry.len(), ay.len()`.
        unsafe {
            let vr = _mm256_loadu_ps(ry.as_ptr().add(i));
            let vr1 = _mm256_sub_ps(vr, vone);
            let vay = _mm256_loadu_ps(ay.as_ptr().add(i));
            let vo = _mm256_loadu_ps(out.as_ptr().add(i));

            let c000 = _mm256_add_ps(d000, _mm256_mul_ps(g000, vr));
            let c100 = _mm256_add_ps(d100, _mm256_mul_ps(g100, vr));
            let c010 = _mm256_add_ps(d010, _mm256_mul_ps(g010, vr1));
            let c110 = _mm256_add_ps(d110, _mm256_mul_ps(g110, vr1));
            let c001 = _mm256_add_ps(d001, _mm256_mul_ps(g001, vr));
            let c101 = _mm256_add_ps(d101, _mm256_mul_ps(g101, vr));
            let c011 = _mm256_add_ps(d011, _mm256_mul_ps(g011, vr1));
            let c111 = _mm256_add_ps(d111, _mm256_mul_ps(g111, vr1));

            let x00 = vlerp!(vax, c000, c100);
            let x10 = vlerp!(vax, c010, c110);
            let x01 = vlerp!(vax, c001, c101);
            let x11 = vlerp!(vax, c011, c111);

            let y0 = vlerp!(vay, x00, x10);
            let y1 = vlerp!(vay, x01, x11);
            let val = vlerp!(vaz, y0, y1);

            _mm256_storeu_ps(
                out.as_mut_ptr().add(i),
                _mm256_add_ps(vo, _mm256_mul_ps(vamp, val)),
            );
        };
        i += 8;
    }
    if i < len {
        add_y_run_scalar(
            &mut out[i..len],
            &ry[i..len],
            &ay[i..len],
            corners,
            alpha_x,
            alpha_z,
            amplitude,
        );
    }
}

impl PerlinNoise {
    pub fn new(random: &mut impl RandomImpl) -> Self {
        let offset_x = random.next_f64() * NOISE_OFFSET_SCALE;
        let offset_y = random.next_f64() * NOISE_OFFSET_SCALE;
        let offset_z = random.next_f64() * NOISE_OFFSET_SCALE;
        let mut perms = [0u8; 256];
        for (i, perm) in perms.iter_mut().enumerate() {
            *perm = i as u8;
        }
        for i in 0..256 {
            let offset = random.next_bounded_i32((256 - i) as i32) as usize;
            perms.swap(i, offset + i);
        }
        Self {
            perms,
            offset_x,
            offset_y,
            offset_z,
        }
    }

    #[inline]
    fn permute(&self, x: i32) -> i32 {
        i32::from(self.perms[(x & 0xFF) as usize])
    }

    #[inline]
    fn permute_to_grad(&self, x: i32) -> &'static [f32; 3] {
        &GRADIENTS[(self.permute(x) & 15) as usize]
    }

    #[expect(clippy::too_many_arguments)]
    fn sample_and_lerp(
        &self,
        x: i32,
        y: i32,
        z: i32,
        relative_x: f32,
        relative_y: f32,
        relative_z: f32,
        original_relative_y: f32,
    ) -> f32 {
        let x0 = self.permute(x);
        let x1 = self.permute(x + 1);
        let xy00 = self.permute(x0 + y);
        let xy01 = self.permute(x0 + y + 1);
        let xy10 = self.permute(x1 + y);
        let xy11 = self.permute(x1 + y + 1);
        let d000 = grad_dot(self.permute(xy00 + z), relative_x, relative_y, relative_z);
        let d100 = grad_dot(
            self.permute(xy10 + z),
            relative_x - 1.0,
            relative_y,
            relative_z,
        );
        let d010 = grad_dot(
            self.permute(xy01 + z),
            relative_x,
            relative_y - 1.0,
            relative_z,
        );
        let d110 = grad_dot(
            self.permute(xy11 + z),
            relative_x - 1.0,
            relative_y - 1.0,
            relative_z,
        );
        let d001 = grad_dot(
            self.permute(xy00 + z + 1),
            relative_x,
            relative_y,
            relative_z - 1.0,
        );
        let d101 = grad_dot(
            self.permute(xy10 + z + 1),
            relative_x - 1.0,
            relative_y,
            relative_z - 1.0,
        );
        let d011 = grad_dot(
            self.permute(xy01 + z + 1),
            relative_x,
            relative_y - 1.0,
            relative_z - 1.0,
        );
        let d111 = grad_dot(
            self.permute(xy11 + z + 1),
            relative_x - 1.0,
            relative_y - 1.0,
            relative_z - 1.0,
        );
        let alpha_x = smoothstep(relative_x);
        let alpha_y = smoothstep(original_relative_y);
        let alpha_z = smoothstep(relative_z);
        lerp3(
            alpha_x, alpha_y, alpha_z, d000, d100, d010, d110, d001, d101, d011, d111,
        )
    }

    #[inline]
    #[expect(clippy::too_many_arguments)]
    fn fill_bottom_plane(
        &self,
        x0: i32,
        x1: i32,
        floor_y: i32,
        floor_z: i32,
        relative_x: f32,
        relative_z: f32,
        corners: &mut Corners,
    ) {
        let xy00 = self.permute(x0 + floor_y);
        let xy10 = self.permute(x1 + floor_y);
        let rx1 = relative_x - 1.0;
        let rz1 = relative_z - 1.0;

        let g000 = self.permute_to_grad(xy00 + floor_z);
        corners.d000_xz = grad_dot_xz(g000, relative_x, relative_z);
        corners.g000_y = g000[1];
        let g100 = self.permute_to_grad(xy10 + floor_z);
        corners.d100_xz = grad_dot_xz(g100, rx1, relative_z);
        corners.g100_y = g100[1];
        let g001 = self.permute_to_grad(xy00 + floor_z + 1);
        corners.d001_xz = grad_dot_xz(g001, relative_x, rz1);
        corners.g001_y = g001[1];
        let g101 = self.permute_to_grad(xy10 + floor_z + 1);
        corners.d101_xz = grad_dot_xz(g101, rx1, rz1);
        corners.g101_y = g101[1];
    }

    #[inline]
    #[expect(clippy::too_many_arguments)]
    fn fill_top_plane(
        &self,
        x0: i32,
        x1: i32,
        floor_y: i32,
        floor_z: i32,
        relative_x: f32,
        relative_z: f32,
        corners: &mut Corners,
    ) {
        let xy01 = self.permute(x0 + floor_y + 1);
        let xy11 = self.permute(x1 + floor_y + 1);
        let rx1 = relative_x - 1.0;
        let rz1 = relative_z - 1.0;

        let g010 = self.permute_to_grad(xy01 + floor_z);
        corners.d010_xz = grad_dot_xz(g010, relative_x, relative_z);
        corners.g010_y = g010[1];
        let g110 = self.permute_to_grad(xy11 + floor_z);
        corners.d110_xz = grad_dot_xz(g110, rx1, relative_z);
        corners.g110_y = g110[1];
        let g011 = self.permute_to_grad(xy01 + floor_z + 1);
        corners.d011_xz = grad_dot_xz(g011, relative_x, rz1);
        corners.g011_y = g011[1];
        let g111 = self.permute_to_grad(xy11 + floor_z + 1);
        corners.d111_xz = grad_dot_xz(g111, rx1, rz1);
        corners.g111_y = g111[1];
    }

    #[expect(clippy::too_many_arguments)]
    fn add_runs_to_volume(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        xz_scale: f64,
        amplitude: f32,
        runs: &[(i32, usize, usize)],
        ry_buf: &[f32],
        ay_buf: &[f32],
    ) {
        let mut x_stack = [(0i32, 0i32, 0.0f32, 0.0f32); 64];
        let mut x_heap = Vec::new();
        let x_samples: &mut [(i32, i32, f32, f32)] = if volume.size_x <= x_stack.len() {
            &mut x_stack[..volume.size_x]
        } else {
            x_heap.resize(volume.size_x, (0i32, 0i32, 0.0f32, 0.0f32));
            &mut x_heap
        };
        for (index_x, slot) in x_samples.iter_mut().enumerate() {
            let x = wrap(f64::from(volume.block_x(index_x)) * xz_scale) + self.offset_x;
            let floor_x = floor_to_i32(x);
            let relative_x = (x - f64::from(floor_x)) as f32;
            let x0 = self.permute(floor_x);
            let x1 = self.permute(floor_x + 1);
            let alpha_x = smoothstep(relative_x);
            *slot = (x0, x1, relative_x, alpha_x);
        }

        #[cfg(target_arch = "x86_64")]
        let use_avx2 = std::is_x86_feature_detected!("avx2");

        let mut corners = Corners::zero();
        let size_y = volume.size_y;
        let mut col_base = 0;
        for index_z in 0..volume.size_z {
            let z = wrap(f64::from(volume.block_z(index_z)) * xz_scale) + self.offset_z;
            let floor_z = floor_to_i32(z);
            let relative_z = (z - f64::from(floor_z)) as f32;
            let alpha_z = smoothstep(relative_z);
            for &(x0, x1, relative_x, alpha_x) in x_samples.iter() {
                let col = &mut buffer[col_base..col_base + size_y];
                let mut prev_floor_y = i32::MIN;

                for &(floor_y, start, end) in runs {
                    if floor_y == prev_floor_y.wrapping_add(1) {
                        corners.shift_top_to_bottom();
                    } else {
                        self.fill_bottom_plane(
                            x0,
                            x1,
                            floor_y,
                            floor_z,
                            relative_x,
                            relative_z,
                            &mut corners,
                        );
                    }
                    self.fill_top_plane(
                        x0,
                        x1,
                        floor_y,
                        floor_z,
                        relative_x,
                        relative_z,
                        &mut corners,
                    );
                    prev_floor_y = floor_y;

                    let len = end - start;
                    if len == 1 {
                        col[start] += amplitude
                            * corners.lerp(alpha_x, ay_buf[start], alpha_z, ry_buf[start]);
                    } else {
                        #[cfg(target_arch = "x86_64")]
                        if use_avx2 && len >= 8 {
                            // SAFETY: `use_avx2` verified AVX2 support on this CPU.
                            unsafe {
                                add_y_run_avx2(
                                    &mut col[start..end],
                                    &ry_buf[start..end],
                                    &ay_buf[start..end],
                                    &corners,
                                    alpha_x,
                                    alpha_z,
                                    amplitude,
                                );
                            };
                            continue;
                        }
                        add_y_run_scalar(
                            &mut col[start..end],
                            &ry_buf[start..end],
                            &ay_buf[start..end],
                            &corners,
                            alpha_x,
                            alpha_z,
                            amplitude,
                        );
                    }
                }
                col_base += size_y;
            }
        }
    }
}

impl Noise for PerlinNoise {
    fn get(&self, x: f64, y: f64, z: f64) -> f32 {
        let x = wrap(x) + self.offset_x;
        let y = wrap(y) + self.offset_y;
        let z = wrap(z) + self.offset_z;
        let floor_x = floor_to_i32(x);
        let floor_y = floor_to_i32(y);
        let floor_z = floor_to_i32(z);
        let relative_x = (x - f64::from(floor_x)) as f32;
        let relative_y = (y - f64::from(floor_y)) as f32;
        let relative_z = (z - f64::from(floor_z)) as f32;
        self.sample_and_lerp(
            floor_x, floor_y, floor_z, relative_x, relative_y, relative_z, relative_y,
        )
    }

    #[expect(clippy::too_many_lines)]
    fn add_to_volume(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        xz_scale: f64,
        y_scale: f64,
        amplitude: f32,
    ) {
        if volume.size_y == 0 {
            return;
        }
        if y_scale == 0.0 && volume.size_y > 1 {
            let mut corners = Corners::zero();
            let y = self.offset_y;
            let floor_y = floor_to_i32(y);
            let relative_y = (y - f64::from(floor_y)) as f32;
            let alpha_y = smoothstep(relative_y);
            let mut index = 0;
            for index_z in 0..volume.size_z {
                let z = wrap(f64::from(volume.block_z(index_z)) * xz_scale) + self.offset_z;
                let floor_z = floor_to_i32(z);
                let relative_z = (z - f64::from(floor_z)) as f32;
                let alpha_z = smoothstep(relative_z);
                for index_x in 0..volume.size_x {
                    let x = wrap(f64::from(volume.block_x(index_x)) * xz_scale) + self.offset_x;
                    let floor_x = floor_to_i32(x);
                    let relative_x = (x - f64::from(floor_x)) as f32;
                    let x0 = self.permute(floor_x);
                    let x1 = self.permute(floor_x + 1);
                    let alpha_x = smoothstep(relative_x);
                    self.fill_bottom_plane(
                        x0,
                        x1,
                        floor_y,
                        floor_z,
                        relative_x,
                        relative_z,
                        &mut corners,
                    );
                    self.fill_top_plane(
                        x0,
                        x1,
                        floor_y,
                        floor_z,
                        relative_x,
                        relative_z,
                        &mut corners,
                    );
                    let val = amplitude * corners.lerp(alpha_x, alpha_y, alpha_z, relative_y);
                    for out in &mut buffer[index..index + volume.size_y] {
                        *out += val;
                    }
                    index += volume.size_y;
                }
            }
            return;
        }

        let mut ry_stack = [0.0f32; 512];
        let mut ay_stack = [0.0f32; 512];
        let mut ry_heap = Vec::new();
        let mut ay_heap = Vec::new();
        let (ry_buf, ay_buf): (&mut [f32], &mut [f32]) = if volume.size_y <= ry_stack.len() {
            (
                &mut ry_stack[..volume.size_y],
                &mut ay_stack[..volume.size_y],
            )
        } else {
            ry_heap.resize(volume.size_y, 0.0);
            ay_heap.resize(volume.size_y, 0.0);
            (&mut ry_heap, &mut ay_heap)
        };

        let mut runs_stack = [(0i32, 0usize, 0usize); 512];
        let mut runs_heap = Vec::new();
        let mut num_runs = 0usize;
        let use_heap_runs = volume.size_y > runs_stack.len();

        let mut cur_floor_y = i32::MIN;
        let mut cur_start = 0usize;
        for index_y in 0..volume.size_y {
            let y = wrap(f64::from(volume.block_y(index_y)) * y_scale) + self.offset_y;
            let floor_y = floor_to_i32(y);
            let relative_y = (y - f64::from(floor_y)) as f32;
            ry_buf[index_y] = relative_y;
            ay_buf[index_y] = smoothstep(relative_y);
            if index_y == 0 {
                cur_floor_y = floor_y;
                cur_start = 0;
            } else if floor_y != cur_floor_y {
                if use_heap_runs {
                    runs_heap.push((cur_floor_y, cur_start, index_y));
                } else {
                    runs_stack[num_runs] = (cur_floor_y, cur_start, index_y);
                    num_runs += 1;
                }
                cur_floor_y = floor_y;
                cur_start = index_y;
            }
        }
        if use_heap_runs {
            runs_heap.push((cur_floor_y, cur_start, volume.size_y));
        } else {
            runs_stack[num_runs] = (cur_floor_y, cur_start, volume.size_y);
            num_runs += 1;
        }
        let runs: &[(i32, usize, usize)] = if use_heap_runs {
            &runs_heap
        } else {
            &runs_stack[..num_runs]
        };

        self.add_runs_to_volume(buffer, volume, xz_scale, amplitude, runs, ry_buf, ay_buf);
    }
}

#[derive(Clone)]
pub struct SmearedPerlinNoise {
    noise: PerlinNoise,
    fudge_y_scale: f64,
}

impl SmearedPerlinNoise {
    pub fn new(random: &mut impl RandomImpl, fudge_y_scale: f64) -> Self {
        Self {
            noise: PerlinNoise::new(random),
            fudge_y_scale,
        }
    }

    #[inline]
    fn compute_fudge_y(&self, original_y: f64, relative_y: f64) -> f64 {
        let fudge_limit = if original_y >= 0.0 && original_y < relative_y {
            original_y
        } else {
            relative_y
        };
        f64::from(floor_to_i32(
            fudge_limit / self.fudge_y_scale + SHIFT_UP_EPSILON,
        )) * self.fudge_y_scale
    }
}

impl Noise for SmearedPerlinNoise {
    fn get(&self, x: f64, original_y: f64, z: f64) -> f32 {
        let x = wrap(x) + self.noise.offset_x;
        let y = wrap(original_y) + self.noise.offset_y;
        let z = wrap(z) + self.noise.offset_z;
        let floor_x = floor_to_i32(x);
        let floor_y = floor_to_i32(y);
        let floor_z = floor_to_i32(z);
        let relative_x = (x - f64::from(floor_x)) as f32;
        let relative_y = y - f64::from(floor_y);
        let relative_z = (z - f64::from(floor_z)) as f32;
        let fudged_relative_y = (relative_y - self.compute_fudge_y(original_y, relative_y)) as f32;
        self.noise.sample_and_lerp(
            floor_x,
            floor_y,
            floor_z,
            relative_x,
            fudged_relative_y,
            relative_z,
            relative_y as f32,
        )
    }

    fn add_to_volume(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        xz_scale: f64,
        y_scale: f64,
        amplitude: f32,
    ) {
        if volume.size_y == 0 {
            return;
        }
        let mut ry_stack = [0.0f32; 512];
        let mut ay_stack = [0.0f32; 512];
        let mut ry_heap = Vec::new();
        let mut ay_heap = Vec::new();
        let (ry_buf, ay_buf): (&mut [f32], &mut [f32]) = if volume.size_y <= ry_stack.len() {
            (
                &mut ry_stack[..volume.size_y],
                &mut ay_stack[..volume.size_y],
            )
        } else {
            ry_heap.resize(volume.size_y, 0.0);
            ay_heap.resize(volume.size_y, 0.0);
            (&mut ry_heap, &mut ay_heap)
        };

        let mut runs_stack = [(0i32, 0usize, 0usize); 512];
        let mut runs_heap = Vec::new();
        let mut num_runs = 0usize;
        let use_heap_runs = volume.size_y > runs_stack.len();

        let mut cur_floor_y = i32::MIN;
        let mut cur_start = 0usize;
        for index_y in 0..volume.size_y {
            let original_y = f64::from(volume.block_y(index_y)) * y_scale;
            let y = wrap(original_y) + self.noise.offset_y;
            let floor_y = floor_to_i32(y);
            let relative_y = y - f64::from(floor_y);
            ry_buf[index_y] = (relative_y - self.compute_fudge_y(original_y, relative_y)) as f32;
            ay_buf[index_y] = smoothstep(relative_y as f32);
            if index_y == 0 {
                cur_floor_y = floor_y;
                cur_start = 0;
            } else if floor_y != cur_floor_y {
                if use_heap_runs {
                    runs_heap.push((cur_floor_y, cur_start, index_y));
                } else {
                    runs_stack[num_runs] = (cur_floor_y, cur_start, index_y);
                    num_runs += 1;
                }
                cur_floor_y = floor_y;
                cur_start = index_y;
            }
        }
        if use_heap_runs {
            runs_heap.push((cur_floor_y, cur_start, volume.size_y));
        } else {
            runs_stack[num_runs] = (cur_floor_y, cur_start, volume.size_y);
            num_runs += 1;
        }
        let runs: &[(i32, usize, usize)] = if use_heap_runs {
            &runs_heap
        } else {
            &runs_stack[..num_runs]
        };

        self.noise
            .add_runs_to_volume(buffer, volume, xz_scale, amplitude, runs, ry_buf, ay_buf);
    }
}

pub struct Layer<N> {
    pub noise: N,
    pub frequency: f64,
    pub amplitude: f32,
}

pub struct NoiseStack<N> {
    pub layers: Box<[Layer<N>]>,
}

impl<N: Noise> NoiseStack<N> {
    #[must_use]
    pub fn new(layers: Vec<Layer<N>>) -> Self {
        Self {
            layers: layers.into_boxed_slice(),
        }
    }
}

impl<N: Noise> Noise for NoiseStack<N> {
    fn get(&self, x: f64, y: f64, z: f64) -> f32 {
        let mut value = 0.0f32;
        for layer in &self.layers {
            let frequency = layer.frequency;
            value += layer.amplitude * layer.noise.get(x * frequency, y * frequency, z * frequency);
        }
        value
    }

    fn add_to_volume(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        xz_scale: f64,
        y_scale: f64,
        amplitude: f32,
    ) {
        for layer in &self.layers {
            let frequency = layer.frequency;
            layer.noise.add_to_volume(
                buffer,
                volume,
                xz_scale * frequency,
                y_scale * frequency,
                amplitude * layer.amplitude,
            );
        }
    }
}

struct OctaveInfo {
    index: i32,
    frequency: f64,
    amplitude: f64,
}

const fn amplitude_modifier(modifiers: &[f64], index: usize) -> f64 {
    if modifiers.is_empty() {
        1.0
    } else {
        modifiers[index]
    }
}

fn build_octaves(
    base_octave: i32,
    base_amplitude: f64,
    octave_count: usize,
    normalize: bool,
    modifiers: &[f64],
) -> Vec<OctaveInfo> {
    let mut frequency = LACUNARITY.powi(base_octave);
    let mut amplitude = if normalize {
        base_amplitude
            * (PERSISTENCE.powi(-(octave_count as i32 - 1))
                / (PERSISTENCE.powi(-(octave_count as i32)) - 1.0))
    } else {
        base_amplitude
    };
    let mut octaves = Vec::with_capacity(octave_count);
    for i in 0..octave_count {
        let modifier = amplitude_modifier(modifiers, i);
        if modifier != 0.0 {
            octaves.push(OctaveInfo {
                index: base_octave + i as i32,
                frequency,
                amplitude: amplitude * modifier,
            });
        }
        frequency *= LACUNARITY;
        amplitude *= PERSISTENCE;
    }
    octaves
}

fn estimate_deviation(octaves: &[OctaveInfo]) -> f64 {
    let mut variance = 0.0;
    for octave in octaves {
        let layer_deviation = STANDARD_DEVIATION * octave.amplitude.abs();
        variance += layer_deviation * layer_deviation;
    }
    variance.sqrt()
}

fn compute_normalization_factor(target_amplitude: f64, octaves: &[OctaveInfo]) -> f64 {
    let input_deviation = estimate_deviation(octaves);
    if input_deviation == 0.0 {
        0.0
    } else {
        let input_sum_deviation = input_deviation * 2.0f64.sqrt();
        let target_deviation = target_amplitude * TARGET_DEVIATION;
        target_deviation / input_sum_deviation
    }
}

fn parity_expected_deviation(octave_span: i32) -> f64 {
    0.1 * (1.0 + 1.0 / f64::from(octave_span + 1))
}

fn parity_normalization_factor(base_amplitude: f64, octave_count: usize, modifiers: &[f64]) -> f64 {
    let mut min_octave = i32::MAX;
    let mut max_octave = i32::MIN;
    for i in 0..octave_count {
        if amplitude_modifier(modifiers, i) != 0.0 {
            min_octave = min_octave.min(i as i32);
            max_octave = max_octave.max(i as i32);
        }
    }
    base_amplitude * 0.5 * TARGET_DEVIATION / parity_expected_deviation(max_octave - min_octave)
}

fn parity_base_amplitude(base_octave: i32, amplitudes: &[f64]) -> f64 {
    let octaves = build_octaves(base_octave, 1.0, amplitudes.len(), true, amplitudes);
    let target_amplitude: f64 = octaves.iter().map(|o| o.amplitude.abs()).sum();
    let new_normalization_factor = compute_normalization_factor(target_amplitude, &octaves);
    if new_normalization_factor == 0.0 {
        1.0
    } else {
        parity_normalization_factor(1.0, amplitudes.len(), amplitudes) / new_normalization_factor
    }
}

pub fn legacy_fbm(
    random: &mut impl RandomImpl,
    first_octave: i32,
    amplitudes: &[f64],
) -> NoiseStack<PerlinNoise> {
    let octaves = amplitudes.len();
    let zero_octave_index = -first_octave;
    let mut noise_levels: Vec<Option<PerlinNoise>> = (0..octaves).map(|_| None).collect();
    let zero_octave = PerlinNoise::new(random);
    if zero_octave_index >= 0
        && zero_octave_index < octaves as i32
        && amplitudes[zero_octave_index as usize] != 0.0
    {
        noise_levels[zero_octave_index as usize] = Some(zero_octave);
    }
    for i in (0..zero_octave_index).rev() {
        if i < octaves as i32 {
            if amplitudes[i as usize] == 0.0 {
                random.skip(262);
            } else {
                noise_levels[i as usize] = Some(PerlinNoise::new(random));
            }
        } else {
            random.skip(262);
        }
    }
    let mut factor = LACUNARITY.powi(-zero_octave_index);
    let mut value_factor =
        LACUNARITY.powi(octaves as i32 - 1) / (LACUNARITY.powi(octaves as i32) - 1.0);
    let mut layers = Vec::with_capacity(octaves);
    for (i, noise) in noise_levels.into_iter().enumerate() {
        if let Some(noise) = noise {
            layers.push(Layer {
                noise,
                frequency: factor,
                amplitude: (value_factor * amplitudes[i]) as f32,
            });
        }
        factor *= LACUNARITY;
        value_factor /= LACUNARITY;
    }
    NoiseStack::new(layers)
}

pub struct NormalNoise {
    stack: NoiseStack<PerlinNoise>,
    max_value: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoiseNormalization {
    Enabled,
    Disabled,
    Legacy,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NormalNoiseSettings {
    pub base_amplitude: f64,
    pub normalization: NoiseNormalization,
}

impl NormalNoise {
    pub fn new(
        random: &mut impl RandomImpl,
        first_octave: i32,
        amplitudes: &[f64],
        legacy: bool,
    ) -> Self {
        let octave_count = amplitudes.len();
        if legacy {
            let octaves = build_octaves(first_octave, 1.0, octave_count, true, amplitudes);
            let mut target_amplitude: f64 = octaves.iter().map(|o| o.amplitude.abs()).sum();
            let mut normalization_factor = compute_normalization_factor(target_amplitude, &octaves);
            if normalization_factor != 0.0 {
                let parity = parity_normalization_factor(1.0, octave_count, amplitudes);
                target_amplitude *= parity / normalization_factor;
                normalization_factor = parity;
            }
            return Self::from_legacy_layers(
                random,
                first_octave,
                amplitudes,
                normalization_factor as f32,
                (target_amplitude * TARGET_DEVIATION * 6.0) as f32,
            );
        }
        let base_amplitude = parity_base_amplitude(first_octave, amplitudes);
        let octaves = build_octaves(first_octave, base_amplitude, octave_count, true, amplitudes);
        let target_amplitude: f64 = octaves.iter().map(|o| o.amplitude.abs()).sum();
        let normalization_factor = compute_normalization_factor(target_amplitude, &octaves);
        Self::from_octaves(
            random,
            octaves,
            normalization_factor,
            (target_amplitude * TARGET_DEVIATION * 6.0) as f32,
        )
    }

    /// Constructs the sampler for the Java 26.3 normal-noise codec.
    pub fn from_parameters(
        random: &mut impl RandomImpl,
        first_octave: i32,
        amplitudes: &[f64],
        settings: NormalNoiseSettings,
        legacy: bool,
    ) -> Self {
        let octaves = build_octaves(
            first_octave,
            settings.base_amplitude,
            amplitudes.len(),
            settings.normalization != NoiseNormalization::Disabled,
            amplitudes,
        );
        // DoubleStream.sum uses compensated summation before computing the deviation.
        let mut sum = 0.0;
        let mut compensation = 0.0;
        for octave in &octaves {
            let adjusted = octave.amplitude.abs() - compensation;
            let next = sum + adjusted;
            compensation = (next - sum) - adjusted;
            sum = next;
        }
        let mut target_amplitude = sum - compensation;
        let mut normalization_factor = compute_normalization_factor(target_amplitude, &octaves);
        if settings.normalization == NoiseNormalization::Legacy && normalization_factor != 0.0 {
            let parity =
                parity_normalization_factor(settings.base_amplitude, amplitudes.len(), amplitudes);
            target_amplitude *= parity / normalization_factor;
            normalization_factor = parity;
        }
        let max = (target_amplitude * TARGET_DEVIATION * 6.0) as f32;
        if legacy {
            Self::from_legacy_layers(
                random,
                first_octave,
                amplitudes,
                (normalization_factor * settings.base_amplitude) as f32,
                max,
            )
        } else {
            Self::from_octaves(random, octaves, normalization_factor, max)
        }
    }

    fn from_legacy_layers(
        random: &mut impl RandomImpl,
        first_octave: i32,
        amplitudes: &[f64],
        value_factor: f32,
        max_value: f32,
    ) -> Self {
        let first = legacy_fbm(random, first_octave, amplitudes);
        let second = legacy_fbm(random, first_octave, amplitudes);
        let mut layers = Vec::with_capacity(first.layers.len() + second.layers.len());
        for (noise, frequency_scale) in [(first, 1.0), (second, INPUT_FACTOR)] {
            for layer in noise.layers {
                layers.push(Layer {
                    noise: layer.noise,
                    frequency: layer.frequency * frequency_scale,
                    amplitude: layer.amplitude * value_factor,
                });
            }
        }
        Self {
            stack: NoiseStack::new(layers),
            max_value,
        }
    }

    fn from_octaves(
        random: &mut impl RandomImpl,
        octaves: Vec<OctaveInfo>,
        normalization_factor: f64,
        max_value: f32,
    ) -> Self {
        let first_random = random.next_splitter();
        let second_random = random.next_splitter();
        let mut layers = Vec::with_capacity(octaves.len() * 2);
        for octave in octaves {
            let seed = format!("octave_{}", octave.index);
            let value_factor = (normalization_factor * octave.amplitude) as f32;
            layers.push(Layer {
                noise: PerlinNoise::new(&mut first_random.split_string(&seed)),
                frequency: octave.frequency,
                amplitude: value_factor,
            });
            layers.push(Layer {
                noise: PerlinNoise::new(&mut second_random.split_string(&seed)),
                frequency: octave.frequency * INPUT_FACTOR,
                amplitude: value_factor,
            });
        }
        Self {
            stack: NoiseStack::new(layers),
            max_value,
        }
    }

    #[must_use]
    pub const fn max_value(&self) -> f32 {
        self.max_value
    }
}

impl Noise for NormalNoise {
    #[inline]
    fn get(&self, x: f64, y: f64, z: f64) -> f32 {
        self.stack.get(x, y, z)
    }

    #[inline]
    fn add_to_volume(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        xz_scale: f64,
        y_scale: f64,
        amplitude: f32,
    ) {
        self.stack
            .add_to_volume(buffer, volume, xz_scale, y_scale, amplitude);
    }
}
