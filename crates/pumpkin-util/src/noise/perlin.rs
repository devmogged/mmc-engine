#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{
    _mm_add_ps, _mm_cvtss_f32, _mm_loadu_ps, _mm_mul_ps, _mm_set_ps, _mm_set1_ps, _mm_shuffle_ps,
    _mm_storeu_ps, _mm_sub_ps, _mm256_add_ps, _mm256_loadu_ps, _mm256_mul_ps, _mm256_set_ps,
    _mm256_set1_ps, _mm256_storeu_ps, _mm256_sub_ps,
};

use crate::{
    math::{floor_to_i32, lerp3, smoothstep},
    random::{RandomDeriverImpl, RandomImpl},
};

use super::volume::DensityVolume;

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

#[cfg(target_arch = "x86_64")]
const GRAD_X: [f32; 16] = [
    1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, -1.0, 0.0,
];
#[cfg(target_arch = "x86_64")]
const GRAD_Y: [f32; 16] = [
    1.0, 1.0, -1.0, -1.0, 0.0, 0.0, 0.0, 0.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0, 1.0, -1.0,
];
#[cfg(target_arch = "x86_64")]
const GRAD_Z: [f32; 16] = [
    0.0, 0.0, 0.0, 0.0, 1.0, 1.0, -1.0, -1.0, 1.0, 1.0, -1.0, -1.0, 0.0, 1.0, 0.0, -1.0,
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

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn grad_dot(hash: usize, x: f32, y: f32, z: f32) -> f32 {
    let g = &GRADIENTS[hash];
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
    /// Doubled permutation table (`perms[i + 256] == perms[i]`) so
    /// `perms[a + b]` and `perms[a + b + 1]` for `a, b in 0..=255` never need `& 0xFF`.
    perms: [u8; 512],
    pub offset_x: f64,
    pub offset_y: f64,
    pub offset_z: f64,
}

type YRun = (i32, usize, usize);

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

#[cfg(target_arch = "x86_64")]
macro_rules! simd_add_run_loop {
    ($self:expr, $out:expr, $y_rel:expr, $y_alpha:expr, $ax:expr, $az:expr, $amp:expr,
     $width:literal, $set1:ident, $loadu:ident, $storeu:ident, $add:ident, $sub:ident, $mul:ident, $i:ident) => {{
        let ones = $set1(1.0);
        let ax = $set1($ax);
        let az = $set1($az);
        let amp = $set1($amp);
        let len = $out.len();
        while $i + $width <= len {
            let ry = $loadu($y_rel.as_ptr().add($i));
            let ay = $loadu($y_alpha.as_ptr().add($i));
            let ry1 = $sub(ry, ones);

            // Plane z = 0 (kept separate from z = 1 so peak SIMD register usage stays <= 11).
            let d000 = $add($set1($self.d000_xz), $mul($set1($self.g000_y), ry));
            let d100 = $add($set1($self.d100_xz), $mul($set1($self.g100_y), ry));
            let lx00 = $add(d000, $mul(ax, $sub(d100, d000)));
            let d010 = $add($set1($self.d010_xz), $mul($set1($self.g010_y), ry1));
            let d110 = $add($set1($self.d110_xz), $mul($set1($self.g110_y), ry1));
            let lx10 = $add(d010, $mul(ax, $sub(d110, d010)));
            let ly0 = $add(lx00, $mul(ay, $sub(lx10, lx00)));

            // Plane z = 1.
            let d001 = $add($set1($self.d001_xz), $mul($set1($self.g001_y), ry));
            let d101 = $add($set1($self.d101_xz), $mul($set1($self.g101_y), ry));
            let lx01 = $add(d001, $mul(ax, $sub(d101, d001)));
            let d011 = $add($set1($self.d011_xz), $mul($set1($self.g011_y), ry1));
            let d111 = $add($set1($self.d111_xz), $mul($set1($self.g111_y), ry1));
            let lx11 = $add(d011, $mul(ax, $sub(d111, d011)));
            let ly1 = $add(lx01, $mul(ay, $sub(lx11, lx01)));

            let lz = $add(ly0, $mul(az, $sub(ly1, ly0)));
            let dst = $out.as_mut_ptr().add($i);
            $storeu(dst, $add($loadu(dst), $mul(amp, lz)));
            $i += $width;
        }
    }};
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

    #[inline]
    fn add_run_scalar(
        &self,
        out: &mut [f32],
        y_rel: &[f32],
        y_alpha: &[f32],
        alpha_x: f32,
        alpha_z: f32,
        amplitude: f32,
    ) {
        for ((dst, &ry), &ay) in out.iter_mut().zip(y_rel).zip(y_alpha) {
            *dst += amplitude * self.lerp(alpha_x, ay, alpha_z, ry);
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    fn add_run_sse2(
        &self,
        out: &mut [f32],
        y_rel: &[f32],
        y_alpha: &[f32],
        alpha_x: f32,
        alpha_z: f32,
        amplitude: f32,
    ) {
        let len = out.len();
        if len < 4 {
            self.add_run_scalar(out, y_rel, y_alpha, alpha_x, alpha_z, amplitude);
            return;
        }
        assert!(y_rel.len() >= len && y_alpha.len() >= len);
        // SAFETY: SSE2 is guaranteed on x86_64; bounds checked above.
        let i = unsafe {
            let mut i = 0;
            simd_add_run_loop!(
                self,
                out,
                y_rel,
                y_alpha,
                alpha_x,
                alpha_z,
                amplitude,
                4,
                _mm_set1_ps,
                _mm_loadu_ps,
                _mm_storeu_ps,
                _mm_add_ps,
                _mm_sub_ps,
                _mm_mul_ps,
                i
            );
            i
        };
        if i < len {
            self.add_run_scalar(
                &mut out[i..],
                &y_rel[i..len],
                &y_alpha[i..len],
                alpha_x,
                alpha_z,
                amplitude,
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn add_run_avx2(
        &self,
        out: &mut [f32],
        y_rel: &[f32],
        y_alpha: &[f32],
        alpha_x: f32,
        alpha_z: f32,
        amplitude: f32,
    ) {
        let len = out.len();
        if len < 4 {
            self.add_run_scalar(out, y_rel, y_alpha, alpha_x, alpha_z, amplitude);
            return;
        }
        assert!(y_rel.len() >= len && y_alpha.len() >= len);
        // SAFETY: AVX2 enabled by target_feature; bounds checked above.
        let i = unsafe {
            let mut i = 0;
            if len >= 8 {
                simd_add_run_loop!(
                    self,
                    out,
                    y_rel,
                    y_alpha,
                    alpha_x,
                    alpha_z,
                    amplitude,
                    8,
                    _mm256_set1_ps,
                    _mm256_loadu_ps,
                    _mm256_storeu_ps,
                    _mm256_add_ps,
                    _mm256_sub_ps,
                    _mm256_mul_ps,
                    i
                );
            }
            if i + 4 <= len {
                simd_add_run_loop!(
                    self,
                    out,
                    y_rel,
                    y_alpha,
                    alpha_x,
                    alpha_z,
                    amplitude,
                    4,
                    _mm_set1_ps,
                    _mm_loadu_ps,
                    _mm_storeu_ps,
                    _mm_add_ps,
                    _mm_sub_ps,
                    _mm_mul_ps,
                    i
                );
            }
            i
        };
        if i < len {
            self.add_run_scalar(
                &mut out[i..],
                &y_rel[i..len],
                &y_alpha[i..len],
                alpha_x,
                alpha_z,
                amplitude,
            );
        }
    }
}

macro_rules! walk_volume_runs {
    ($self:expr, $buffer:expr, $volume:expr, $xz_scale:expr, $x_samples:expr, $y_runs:expr, $on_run:expr) => {{
        let mut corners = Corners::zero();
        let size_y = $volume.size_y;
        let mut index = 0;
        for index_z in 0..$volume.size_z {
            let z = wrap(f64::from($volume.block_z(index_z)) * $xz_scale) + $self.offset_z;
            let floor_z = floor_to_i32(z);
            let z0 = (floor_z & 0xFF) as usize;
            let relative_z = (z - f64::from(floor_z)) as f32;
            let alpha_z = smoothstep(relative_z);
            for &(x0, x1, relative_x, alpha_x) in $x_samples {
                let col = &mut $buffer[index..index + size_y];
                index += size_y;
                let mut last_floor_y: Option<i32> = None;
                for &(floor_y, start, end) in $y_runs {
                    if last_floor_y.is_some_and(|prev| prev.wrapping_add(1) == floor_y) {
                        $self.step_up_corners(
                            x0,
                            x1,
                            floor_y,
                            z0,
                            relative_x,
                            relative_z,
                            &mut corners,
                        );
                    } else {
                        $self.corners(x0, x1, floor_y, z0, relative_x, relative_z, &mut corners);
                    }
                    last_floor_y = Some(floor_y);
                    $on_run(&corners, &mut col[start..end], start, end, alpha_x, alpha_z);
                }
            }
        }
    }};
}

impl PerlinNoise {
    pub fn new(random: &mut impl RandomImpl) -> Self {
        let offset_x = random.next_f64() * NOISE_OFFSET_SCALE;
        let offset_y = random.next_f64() * NOISE_OFFSET_SCALE;
        let offset_z = random.next_f64() * NOISE_OFFSET_SCALE;
        let mut perms = [0u8; 512];
        for (i, perm) in perms[..256].iter_mut().enumerate() {
            *perm = i as u8;
        }
        for i in 0..256 {
            let offset = random.next_bounded_i32((256 - i) as i32) as usize;
            perms.swap(i, offset + i);
        }
        perms.copy_within(0..256, 256);
        Self {
            perms,
            offset_x,
            offset_y,
            offset_z,
        }
    }

    #[inline]
    fn perm_grad(&self, idx: usize) -> &'static [f32; 3] {
        &GRADIENTS[usize::from(self.perms[idx] & 15)]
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
        let p = &self.perms;
        let xi = (x & 0xFF) as usize;
        let yi = (y & 0xFF) as usize;
        let zi = (z & 0xFF) as usize;
        let x0 = usize::from(p[xi]);
        let x1 = usize::from(p[xi + 1]);
        let xy00 = usize::from(p[x0 + yi]);
        let xy01 = usize::from(p[x0 + yi + 1]);
        let xy10 = usize::from(p[x1 + yi]);
        let xy11 = usize::from(p[x1 + yi + 1]);
        let (h000, h100, h010, h110) = (
            usize::from(p[xy00 + zi] & 15),
            usize::from(p[xy10 + zi] & 15),
            usize::from(p[xy01 + zi] & 15),
            usize::from(p[xy11 + zi] & 15),
        );
        let (h001, h101, h011, h111) = (
            usize::from(p[xy00 + zi + 1] & 15),
            usize::from(p[xy10 + zi + 1] & 15),
            usize::from(p[xy01 + zi + 1] & 15),
            usize::from(p[xy11 + zi + 1] & 15),
        );
        let alpha_x = smoothstep(relative_x);
        let alpha_y = smoothstep(original_relative_y);
        let alpha_z = smoothstep(relative_z);

        #[cfg(target_arch = "x86_64")]
        // SAFETY: SSE2 is guaranteed on x86_64; exact IEEE-754 mul/add/sub order matches scalar.
        unsafe {
            let rx0 = _mm_set1_ps(relative_x);
            let rx1 = _mm_set1_ps(relative_x - 1.0);
            let ry = _mm_set_ps(relative_y - 1.0, relative_y, relative_y - 1.0, relative_y);
            let rz = _mm_set_ps(relative_z - 1.0, relative_z - 1.0, relative_z, relative_z);
            let d0 = _mm_add_ps(
                _mm_add_ps(
                    _mm_mul_ps(
                        _mm_set_ps(GRAD_X[h011], GRAD_X[h001], GRAD_X[h010], GRAD_X[h000]),
                        rx0,
                    ),
                    _mm_mul_ps(
                        _mm_set_ps(GRAD_Y[h011], GRAD_Y[h001], GRAD_Y[h010], GRAD_Y[h000]),
                        ry,
                    ),
                ),
                _mm_mul_ps(
                    _mm_set_ps(GRAD_Z[h011], GRAD_Z[h001], GRAD_Z[h010], GRAD_Z[h000]),
                    rz,
                ),
            );
            let d1 = _mm_add_ps(
                _mm_add_ps(
                    _mm_mul_ps(
                        _mm_set_ps(GRAD_X[h111], GRAD_X[h101], GRAD_X[h110], GRAD_X[h100]),
                        rx1,
                    ),
                    _mm_mul_ps(
                        _mm_set_ps(GRAD_Y[h111], GRAD_Y[h101], GRAD_Y[h110], GRAD_Y[h100]),
                        ry,
                    ),
                ),
                _mm_mul_ps(
                    _mm_set_ps(GRAD_Z[h111], GRAD_Z[h101], GRAD_Z[h110], GRAD_Z[h100]),
                    rz,
                ),
            );
            let lx = _mm_add_ps(d0, _mm_mul_ps(_mm_set1_ps(alpha_x), _mm_sub_ps(d1, d0)));
            let ly_lo = _mm_shuffle_ps::<0x88>(lx, lx);
            let ly_hi = _mm_shuffle_ps::<0xDD>(lx, lx);
            let ly = _mm_add_ps(
                ly_lo,
                _mm_mul_ps(_mm_set1_ps(alpha_y), _mm_sub_ps(ly_hi, ly_lo)),
            );
            let ly0 = _mm_cvtss_f32(ly);
            let ly1 = _mm_cvtss_f32(_mm_shuffle_ps::<0x55>(ly, ly));
            ly0 + alpha_z * (ly1 - ly0)
        }
        #[cfg(not(target_arch = "x86_64"))]
        lerp3(
            alpha_x,
            alpha_y,
            alpha_z,
            grad_dot(h000, relative_x, relative_y, relative_z),
            grad_dot(h100, relative_x - 1.0, relative_y, relative_z),
            grad_dot(h010, relative_x, relative_y - 1.0, relative_z),
            grad_dot(h110, relative_x - 1.0, relative_y - 1.0, relative_z),
            grad_dot(h001, relative_x, relative_y, relative_z - 1.0),
            grad_dot(h101, relative_x - 1.0, relative_y, relative_z - 1.0),
            grad_dot(h011, relative_x, relative_y - 1.0, relative_z - 1.0),
            grad_dot(h111, relative_x - 1.0, relative_y - 1.0, relative_z - 1.0),
        )
    }

    #[expect(clippy::too_many_arguments)]
    #[inline]
    fn corners(
        &self,
        x0: usize,
        x1: usize,
        floor_y: i32,
        z0: usize,
        rx: f32,
        rz: f32,
        c: &mut Corners,
    ) {
        let p = &self.perms;
        let y0 = (floor_y & 0xFF) as usize;
        let (xy00, xy01) = (usize::from(p[x0 + y0]), usize::from(p[x0 + y0 + 1]));
        let (xy10, xy11) = (usize::from(p[x1 + y0]), usize::from(p[x1 + y0 + 1]));
        let (rx1, rz1) = (rx - 1.0, rz - 1.0);
        let g = self.perm_grad(xy00 + z0);
        c.d000_xz = grad_dot_xz(g, rx, rz);
        c.g000_y = g[1];
        let g = self.perm_grad(xy10 + z0);
        c.d100_xz = grad_dot_xz(g, rx1, rz);
        c.g100_y = g[1];
        let g = self.perm_grad(xy01 + z0);
        c.d010_xz = grad_dot_xz(g, rx, rz);
        c.g010_y = g[1];
        let g = self.perm_grad(xy11 + z0);
        c.d110_xz = grad_dot_xz(g, rx1, rz);
        c.g110_y = g[1];
        let g = self.perm_grad(xy00 + z0 + 1);
        c.d001_xz = grad_dot_xz(g, rx, rz1);
        c.g001_y = g[1];
        let g = self.perm_grad(xy10 + z0 + 1);
        c.d101_xz = grad_dot_xz(g, rx1, rz1);
        c.g101_y = g[1];
        let g = self.perm_grad(xy01 + z0 + 1);
        c.d011_xz = grad_dot_xz(g, rx, rz1);
        c.g011_y = g[1];
        let g = self.perm_grad(xy11 + z0 + 1);
        c.d111_xz = grad_dot_xz(g, rx1, rz1);
        c.g111_y = g[1];
    }

    #[expect(clippy::too_many_arguments)]
    #[inline]
    fn step_up_corners(
        &self,
        x0: usize,
        x1: usize,
        floor_y: i32,
        z0: usize,
        rx: f32,
        rz: f32,
        c: &mut Corners,
    ) {
        c.d000_xz = c.d010_xz;
        c.g000_y = c.g010_y;
        c.d100_xz = c.d110_xz;
        c.g100_y = c.g110_y;
        c.d001_xz = c.d011_xz;
        c.g001_y = c.g011_y;
        c.d101_xz = c.d111_xz;
        c.g101_y = c.g111_y;
        let p = &self.perms;
        let y1 = ((floor_y & 0xFF) as usize) + 1;
        let (xy01, xy11) = (usize::from(p[x0 + y1]), usize::from(p[x1 + y1]));
        let (rx1, rz1) = (rx - 1.0, rz - 1.0);
        let g = self.perm_grad(xy01 + z0);
        c.d010_xz = grad_dot_xz(g, rx, rz);
        c.g010_y = g[1];
        let g = self.perm_grad(xy11 + z0);
        c.d110_xz = grad_dot_xz(g, rx1, rz);
        c.g110_y = g[1];
        let g = self.perm_grad(xy01 + z0 + 1);
        c.d011_xz = grad_dot_xz(g, rx, rz1);
        c.g011_y = g[1];
        let g = self.perm_grad(xy11 + z0 + 1);
        c.d111_xz = grad_dot_xz(g, rx1, rz1);
        c.g111_y = g[1];
    }

    #[inline]
    fn fill_x_samples(
        &self,
        volume: &DensityVolume,
        xz_scale: f64,
        x_samples: &mut [(usize, usize, f32, f32)],
    ) {
        let p = &self.perms;
        for (index_x, slot) in x_samples.iter_mut().enumerate() {
            let x = wrap(f64::from(volume.block_x(index_x)) * xz_scale) + self.offset_x;
            let floor_x = floor_to_i32(x);
            let relative_x = (x - f64::from(floor_x)) as f32;
            let xi = (floor_x & 0xFF) as usize;
            *slot = (
                usize::from(p[xi]),
                usize::from(p[xi + 1]),
                relative_x,
                smoothstep(relative_x),
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    #[inline]
    #[expect(clippy::too_many_arguments, clippy::too_many_lines)]
    unsafe fn eval_8_short_avx2(
        &self,
        out: &mut [f32],
        y_mod: &[u8],
        y_rel: &[f32],
        y_alpha: &[f32],
        x0: usize,
        x1: usize,
        z0: usize,
        alpha_x: f32,
        alpha_z: f32,
        amplitude: f32,
        lut00: &[f32; 16],
        lut10: &[f32; 16],
        lut01: &[f32; 16],
        lut11: &[f32; 16],
    ) {
        let len = out.len();
        let p = &self.perms;
        let ones = _mm256_set1_ps(1.0);
        let ax = _mm256_set1_ps(alpha_x);
        let az = _mm256_set1_ps(alpha_z);
        let amp = _mm256_set1_ps(amplitude);

        macro_rules! gather8 {
            ($lut:expr, $h:ident) => {
                _mm256_set_ps(
                    $lut[$h[7]],
                    $lut[$h[6]],
                    $lut[$h[5]],
                    $lut[$h[4]],
                    $lut[$h[3]],
                    $lut[$h[2]],
                    $lut[$h[1]],
                    $lut[$h[0]],
                )
            };
        }

        let mut i = 0;
        while i + 8 <= len {
            let mut xy00 = [0usize; 8];
            let mut xy01 = [0usize; 8];
            let mut xy10 = [0usize; 8];
            let mut xy11 = [0usize; 8];
            for k in 0..8 {
                let y0 = usize::from(y_mod[i + k]);
                xy00[k] = usize::from(p[x0 + y0]);
                xy01[k] = usize::from(p[x0 + y0 + 1]);
                xy10[k] = usize::from(p[x1 + y0]);
                xy11[k] = usize::from(p[x1 + y0 + 1]);
            }
            // SAFETY: AVX2 enabled by target_feature; i + 8 <= len verified by loop condition.
            unsafe {
                let ry = _mm256_loadu_ps(y_rel.as_ptr().add(i));
                let ay = _mm256_loadu_ps(y_alpha.as_ptr().add(i));
                let ry1 = _mm256_sub_ps(ry, ones);

                // Plane z = 0
                let h000 =
                    std::array::from_fn::<usize, 8, _>(|k| usize::from(p[xy00[k] + z0] & 15));
                let h100 =
                    std::array::from_fn::<usize, 8, _>(|k| usize::from(p[xy10[k] + z0] & 15));
                let d000 = _mm256_add_ps(
                    gather8!(lut00, h000),
                    _mm256_mul_ps(gather8!(GRAD_Y, h000), ry),
                );
                let d100 = _mm256_add_ps(
                    gather8!(lut10, h100),
                    _mm256_mul_ps(gather8!(GRAD_Y, h100), ry),
                );
                let lx00 = _mm256_add_ps(d000, _mm256_mul_ps(ax, _mm256_sub_ps(d100, d000)));

                let h010 =
                    std::array::from_fn::<usize, 8, _>(|k| usize::from(p[xy01[k] + z0] & 15));
                let h110 =
                    std::array::from_fn::<usize, 8, _>(|k| usize::from(p[xy11[k] + z0] & 15));
                let d010 = _mm256_add_ps(
                    gather8!(lut00, h010),
                    _mm256_mul_ps(gather8!(GRAD_Y, h010), ry1),
                );
                let d110 = _mm256_add_ps(
                    gather8!(lut10, h110),
                    _mm256_mul_ps(gather8!(GRAD_Y, h110), ry1),
                );
                let lx10 = _mm256_add_ps(d010, _mm256_mul_ps(ax, _mm256_sub_ps(d110, d010)));
                let ly0 = _mm256_add_ps(lx00, _mm256_mul_ps(ay, _mm256_sub_ps(lx10, lx00)));

                // Plane z = 1
                let z1 = z0 + 1;
                let h001 =
                    std::array::from_fn::<usize, 8, _>(|k| usize::from(p[xy00[k] + z1] & 15));
                let h101 =
                    std::array::from_fn::<usize, 8, _>(|k| usize::from(p[xy10[k] + z1] & 15));
                let d001 = _mm256_add_ps(
                    gather8!(lut01, h001),
                    _mm256_mul_ps(gather8!(GRAD_Y, h001), ry),
                );
                let d101 = _mm256_add_ps(
                    gather8!(lut11, h101),
                    _mm256_mul_ps(gather8!(GRAD_Y, h101), ry),
                );
                let lx01 = _mm256_add_ps(d001, _mm256_mul_ps(ax, _mm256_sub_ps(d101, d001)));

                let h011 =
                    std::array::from_fn::<usize, 8, _>(|k| usize::from(p[xy01[k] + z1] & 15));
                let h111 =
                    std::array::from_fn::<usize, 8, _>(|k| usize::from(p[xy11[k] + z1] & 15));
                let d011 = _mm256_add_ps(
                    gather8!(lut01, h011),
                    _mm256_mul_ps(gather8!(GRAD_Y, h011), ry1),
                );
                let d111 = _mm256_add_ps(
                    gather8!(lut11, h111),
                    _mm256_mul_ps(gather8!(GRAD_Y, h111), ry1),
                );
                let lx11 = _mm256_add_ps(d011, _mm256_mul_ps(ax, _mm256_sub_ps(d111, d011)));
                let ly1 = _mm256_add_ps(lx01, _mm256_mul_ps(ay, _mm256_sub_ps(lx11, lx01)));

                let lz = _mm256_add_ps(ly0, _mm256_mul_ps(az, _mm256_sub_ps(ly1, ly0)));
                let dst = out.as_mut_ptr().add(i);
                _mm256_storeu_ps(
                    dst,
                    _mm256_add_ps(_mm256_loadu_ps(dst), _mm256_mul_ps(amp, lz)),
                );
                i += 8;
            }
        }
        let z1 = z0 + 1;
        while i < len {
            let y0 = usize::from(y_mod[i]);
            let xy00 = usize::from(p[x0 + y0]);
            let xy01 = usize::from(p[x0 + y0 + 1]);
            let xy10 = usize::from(p[x1 + y0]);
            let xy11 = usize::from(p[x1 + y0 + 1]);
            let ry = y_rel[i];
            let ry1 = ry - 1.0;
            let h000 = usize::from(p[xy00 + z0] & 15);
            let h100 = usize::from(p[xy10 + z0] & 15);
            let h010 = usize::from(p[xy01 + z0] & 15);
            let h110 = usize::from(p[xy11 + z0] & 15);
            let h001 = usize::from(p[xy00 + z1] & 15);
            let h101 = usize::from(p[xy10 + z1] & 15);
            let h011 = usize::from(p[xy01 + z1] & 15);
            let h111 = usize::from(p[xy11 + z1] & 15);
            out[i] += amplitude
                * lerp3(
                    alpha_x,
                    y_alpha[i],
                    alpha_z,
                    lut00[h000] + GRAD_Y[h000] * ry,
                    lut10[h100] + GRAD_Y[h100] * ry,
                    lut00[h010] + GRAD_Y[h010] * ry1,
                    lut10[h110] + GRAD_Y[h110] * ry1,
                    lut01[h001] + GRAD_Y[h001] * ry,
                    lut11[h101] + GRAD_Y[h101] * ry,
                    lut01[h011] + GRAD_Y[h011] * ry1,
                    lut11[h111] + GRAD_Y[h111] * ry1,
                );
            i += 1;
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    #[expect(clippy::too_many_arguments)]
    unsafe fn add_to_volume_3d_short_avx2(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        xz_scale: f64,
        amplitude: f32,
        x_samples: &[(usize, usize, f32, f32)],
        y_mod: &[u8],
        y_rel: &[f32],
        y_alpha: &[f32],
    ) {
        let size_y = volume.size_y;
        assert!(y_mod.len() >= size_y && y_rel.len() >= size_y && y_alpha.len() >= size_y);
        let mut index = 0;
        for index_z in 0..volume.size_z {
            let z = wrap(f64::from(volume.block_z(index_z)) * xz_scale) + self.offset_z;
            let floor_z = floor_to_i32(z);
            let z0 = (floor_z & 0xFF) as usize;
            let rz = (z - f64::from(floor_z)) as f32;
            let rz1 = rz - 1.0;
            let alpha_z = smoothstep(rz);
            for &(x0, x1, rx, alpha_x) in x_samples {
                let rx1 = rx - 1.0;
                let lut00 = std::array::from_fn::<f32, 16, _>(|h| GRAD_X[h] * rx + GRAD_Z[h] * rz);
                let lut10 = std::array::from_fn::<f32, 16, _>(|h| GRAD_X[h] * rx1 + GRAD_Z[h] * rz);
                let lut01 = std::array::from_fn::<f32, 16, _>(|h| GRAD_X[h] * rx + GRAD_Z[h] * rz1);
                let lut11 =
                    std::array::from_fn::<f32, 16, _>(|h| GRAD_X[h] * rx1 + GRAD_Z[h] * rz1);
                let col = &mut buffer[index..index + size_y];
                index += size_y;
                // SAFETY: inside `#[target_feature(enable = "avx2")]`.
                unsafe {
                    self.eval_8_short_avx2(
                        col,
                        &y_mod[..size_y],
                        &y_rel[..size_y],
                        &y_alpha[..size_y],
                        x0,
                        x1,
                        z0,
                        alpha_x,
                        alpha_z,
                        amplitude,
                        &lut00,
                        &lut10,
                        &lut01,
                        &lut11,
                    );
                }
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    #[expect(clippy::too_many_arguments)]
    unsafe fn add_to_volume_3d_avx2(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        xz_scale: f64,
        amplitude: f32,
        x_samples: &[(usize, usize, f32, f32)],
        y_rel: &[f32],
        y_alpha: &[f32],
        y_runs: &[YRun],
    ) {
        walk_volume_runs!(
            self,
            buffer,
            volume,
            xz_scale,
            x_samples,
            y_runs,
            |c: &Corners, out, s, e, ax, az| {
                // SAFETY: inside `#[target_feature(enable = "avx2")]`.
                unsafe {
                    c.add_run_avx2(out, &y_rel[s..e], &y_alpha[s..e], ax, az, amplitude);
                }
            }
        );
    }

    #[expect(clippy::too_many_arguments)]
    fn add_to_volume_3d(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        xz_scale: f64,
        amplitude: f32,
        x_samples: &[(usize, usize, f32, f32)],
        y_mod: &[u8],
        y_rel: &[f32],
        y_alpha: &[f32],
        y_runs: &[YRun],
    ) {
        let total = volume.size_z * volume.size_x * volume.size_y;
        assert!(buffer.len() >= total);
        let buf = &mut buffer[..total];
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability verified immediately above.
            unsafe {
                if y_runs.len() * 4 > volume.size_y && volume.size_y >= 8 {
                    self.add_to_volume_3d_short_avx2(
                        buf, volume, xz_scale, amplitude, x_samples, y_mod, y_rel, y_alpha,
                    );
                } else {
                    self.add_to_volume_3d_avx2(
                        buf, volume, xz_scale, amplitude, x_samples, y_rel, y_alpha, y_runs,
                    );
                }
                return;
            }
        }
        let _ = y_mod;
        walk_volume_runs!(
            self,
            buf,
            volume,
            xz_scale,
            x_samples,
            y_runs,
            |c: &Corners, out, s, e, ax, az| {
                #[cfg(target_arch = "x86_64")]
                c.add_run_sse2(out, &y_rel[s..e], &y_alpha[s..e], ax, az, amplitude);
                #[cfg(not(target_arch = "x86_64"))]
                c.add_run_scalar(out, &y_rel[s..e], &y_alpha[s..e], ax, az, amplitude);
            }
        );
    }

    fn run_volume_with_y(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        xz_scale: f64,
        amplitude: f32,
        x_samples: &[(usize, usize, f32, f32)],
        mut eval_y: impl FnMut(usize) -> (i32, f32, f32),
    ) {
        let mut y_mod_stack = [0u8; 512];
        let mut y_rel_stack = [0.0f32; 512];
        let mut y_alpha_stack = [0.0f32; 512];
        let mut y_runs_stack = [(0i32, 0usize, 0usize); 512];
        let (mut y_mod_heap, mut y_rel_heap, mut y_alpha_heap, mut y_runs_heap) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (y_mod, y_rel, y_alpha, y_runs): (&mut [u8], &mut [f32], &mut [f32], &mut [YRun]) =
            if volume.size_y <= 512 {
                (
                    &mut y_mod_stack[..volume.size_y],
                    &mut y_rel_stack[..volume.size_y],
                    &mut y_alpha_stack[..volume.size_y],
                    &mut y_runs_stack[..volume.size_y],
                )
            } else {
                y_mod_heap.resize(volume.size_y, 0u8);
                y_rel_heap.resize(volume.size_y, 0.0f32);
                y_alpha_heap.resize(volume.size_y, 0.0f32);
                y_runs_heap.resize(volume.size_y, (0i32, 0usize, 0usize));
                (
                    &mut y_mod_heap,
                    &mut y_rel_heap,
                    &mut y_alpha_heap,
                    &mut y_runs_heap,
                )
            };
        let mut num_runs = 0;
        for index_y in 0..volume.size_y {
            let (floor_y, rel_y, alpha_y) = eval_y(index_y);
            y_mod[index_y] = (floor_y & 0xFF) as u8;
            y_rel[index_y] = rel_y;
            y_alpha[index_y] = alpha_y;
            if num_runs > 0 && y_runs[num_runs - 1].0 == floor_y {
                y_runs[num_runs - 1].2 = index_y + 1;
            } else {
                y_runs[num_runs] = (floor_y, index_y, index_y + 1);
                num_runs += 1;
            }
        }
        self.add_to_volume_3d(
            buffer,
            volume,
            xz_scale,
            amplitude,
            x_samples,
            y_mod,
            y_rel,
            y_alpha,
            &y_runs[..num_runs],
        );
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

    fn add_to_volume(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        xz_scale: f64,
        y_scale: f64,
        amplitude: f32,
    ) {
        let mut x_stack = [(0usize, 0usize, 0.0f32, 0.0f32); 64];
        let mut x_heap = Vec::new();
        let x_samples: &mut [(usize, usize, f32, f32)] = if volume.size_x <= x_stack.len() {
            &mut x_stack[..volume.size_x]
        } else {
            x_heap.resize(volume.size_x, (0usize, 0usize, 0.0f32, 0.0f32));
            &mut x_heap
        };
        self.fill_x_samples(volume, xz_scale, x_samples);

        if y_scale == 0.0 {
            let mut corners = Corners::zero();
            let y = self.offset_y;
            let floor_y = floor_to_i32(y);
            let relative_y = (y - f64::from(floor_y)) as f32;
            let alpha_y = smoothstep(relative_y);
            let mut index = 0;
            for index_z in 0..volume.size_z {
                let z = wrap(f64::from(volume.block_z(index_z)) * xz_scale) + self.offset_z;
                let floor_z = floor_to_i32(z);
                let z0 = (floor_z & 0xFF) as usize;
                let relative_z = (z - f64::from(floor_z)) as f32;
                let alpha_z = smoothstep(relative_z);
                for &(x0, x1, relative_x, alpha_x) in x_samples.iter() {
                    self.corners(x0, x1, floor_y, z0, relative_x, relative_z, &mut corners);
                    let val = amplitude * corners.lerp(alpha_x, alpha_y, alpha_z, relative_y);
                    if volume.size_y == 1 {
                        buffer[index] += val;
                        index += 1;
                    } else {
                        for out in &mut buffer[index..index + volume.size_y] {
                            *out += val;
                        }
                        index += volume.size_y;
                    }
                }
            }
            return;
        }

        self.run_volume_with_y(buffer, volume, xz_scale, amplitude, x_samples, |index_y| {
            let y = wrap(f64::from(volume.block_y(index_y)) * y_scale) + self.offset_y;
            let floor_y = floor_to_i32(y);
            let relative_y = (y - f64::from(floor_y)) as f32;
            (floor_y, relative_y, smoothstep(relative_y))
        });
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
        let mut x_stack = [(0usize, 0usize, 0.0f32, 0.0f32); 64];
        let mut x_heap = Vec::new();
        let x_samples: &mut [(usize, usize, f32, f32)] = if volume.size_x <= x_stack.len() {
            &mut x_stack[..volume.size_x]
        } else {
            x_heap.resize(volume.size_x, (0usize, 0usize, 0.0f32, 0.0f32));
            &mut x_heap
        };
        self.noise.fill_x_samples(volume, xz_scale, x_samples);
        self.noise
            .run_volume_with_y(buffer, volume, xz_scale, amplitude, x_samples, |index_y| {
                let original_y = f64::from(volume.block_y(index_y)) * y_scale;
                let y = wrap(original_y) + self.noise.offset_y;
                let floor_y = floor_to_i32(y);
                let relative_y = y - f64::from(floor_y);
                let alpha_y = smoothstep(relative_y as f32);
                let fudged_relative_y =
                    (relative_y - self.compute_fudge_y(original_y, relative_y)) as f32;
                (floor_y, fudged_relative_y, alpha_y)
            });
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
        if y_scale == 0.0 && volume.size_y > 1 && self.layers.len() > 1 {
            let flat = DensityVolume::new(
                volume.size_x,
                1,
                volume.size_z,
                volume.min_block_x,
                0,
                volume.min_block_z,
                volume.step_block_x,
                1,
                volume.step_block_z,
            );
            let cols = volume.size_x * volume.size_z;
            let mut col_stack = [0.0f32; 256];
            let mut col_heap = Vec::new();
            let col_buf: &mut [f32] = if cols <= col_stack.len() {
                &mut col_stack[..cols]
            } else {
                col_heap.resize(cols, 0.0f32);
                &mut col_heap
            };
            for layer in &self.layers {
                let frequency = layer.frequency;
                layer.noise.add_to_volume(
                    col_buf,
                    &flat,
                    xz_scale * frequency,
                    0.0,
                    amplitude * layer.amplitude,
                );
            }
            let size_y = volume.size_y;
            for (col_idx, &val) in col_buf.iter().enumerate() {
                let start = col_idx * size_y;
                for out in &mut buffer[start..start + size_y] {
                    *out += val;
                }
            }
            return;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::random::xoroshiro128::Xoroshiro;

    #[test]
    fn volume_matches_point_sampling_bit_exact() {
        let mut rng = Xoroshiro::from_seed(42);
        let perlin = PerlinNoise::new(&mut rng);
        let smeared = SmearedPerlinNoise::new(&mut rng, 0.125);
        for &(size_y, y_scale) in &[
            (1, 0.0),
            (17, 0.0),
            (37, 0.03125),
            (64, 0.25),
            (48, 1.37),
            (19, 3.5),
        ] {
            let vol = DensityVolume::new(5, size_y, 5, -16, -64, 32, 1, 1, 1);
            let total = vol.size_z * vol.size_x * vol.size_y;
            let amp = 0.375f32;
            let mut buf = vec![0.125f32; total];
            perlin.add_to_volume(&mut buf, &vol, 0.125, y_scale, amp);
            let mut idx = 0;
            for iz in 0..vol.size_z {
                let z = f64::from(vol.block_z(iz)) * 0.125;
                for ix in 0..vol.size_x {
                    let x = f64::from(vol.block_x(ix)) * 0.125;
                    for iy in 0..vol.size_y {
                        let y = f64::from(vol.block_y(iy)) * y_scale;
                        assert_eq!(
                            buf[idx].to_bits(),
                            (0.125f32 + amp * perlin.get(x, y, z)).to_bits()
                        );
                        idx += 1;
                    }
                }
            }
            if y_scale != 0.0 {
                let mut sbuf = vec![-0.25f32; total];
                smeared.add_to_volume(&mut sbuf, &vol, 0.125, y_scale, amp);
                let mut sidx = 0;
                for iz in 0..vol.size_z {
                    let z = f64::from(vol.block_z(iz)) * 0.125;
                    for ix in 0..vol.size_x {
                        let x = f64::from(vol.block_x(ix)) * 0.125;
                        for iy in 0..vol.size_y {
                            let y = f64::from(vol.block_y(iy)) * y_scale;
                            assert_eq!(
                                sbuf[sidx].to_bits(),
                                (-0.25f32 + amp * smeared.get(x, y, z)).to_bits()
                            );
                            sidx += 1;
                        }
                    }
                }
            }
        }
    }
}
