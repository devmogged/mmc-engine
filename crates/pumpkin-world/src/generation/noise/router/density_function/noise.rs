use pumpkin_data::noise_router::{InterpolatedNoiseSamplerData, NoiseData, ShiftedNoiseData};
use pumpkin_util::{
    math::{lerp, vector3::Vector3},
    noise::perlin::{Layer, Noise as _, NoiseStack, SmearedPerlinNoise},
    random::RandomImpl,
};

use crate::generation::{
    noise::perlin::DoublePerlinNoiseSampler,
    noise::router::{
        chunk_noise_router::{ChunkNoiseFunctionComponent, StaticChunkNoiseFunctionComponentImpl},
        density_volume::{DensityBuffer, DensityVolume},
        proto_noise_router::IndependentProtoNoiseFunctionComponent,
    },
};

use super::{NoiseFunctionComponentRange, StaticIndependentChunkNoiseFunctionComponentImpl};

const SHIFT_COORDINATE_FACTOR: f64 = 0.25;
const SHIFT_VALUE_FACTOR: f32 = 4.0;
const BLENDED_BASE_SCALE: f64 = 684.412;
const BLENDED_LIMIT_FACTOR: f64 = 0.999_984_74f32 as f64;
const BLENDED_MAIN_FACTOR: f64 = 12.75;
const BLENDED_LIMIT_FIRST_OCTAVE: i32 = -15;
const BLENDED_MAIN_FIRST_OCTAVE: i32 = -7;
const SMEARED_RANGE_BASE: f64 = 2.0;

pub struct Noise {
    sampler: DoublePerlinNoiseSampler,
    data: &'static NoiseData,
}

impl Noise {
    pub const fn new(sampler: DoublePerlinNoiseSampler, data: &'static NoiseData) -> Self {
        Self { sampler, data }
    }

    #[inline]
    pub(crate) const fn is_y_invariant(&self) -> bool {
        self.data.y_scale == 0.0
    }
}

impl NoiseFunctionComponentRange for Noise {
    #[inline]
    fn min(&self) -> f32 {
        -self.max()
    }

    #[inline]
    fn max(&self) -> f32 {
        self.sampler.max_value()
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for Noise {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        self.sampler.sample(
            f64::from(pos.x) * self.data.xz_scale,
            f64::from(pos.y) * self.data.y_scale,
            f64::from(pos.z) * self.data.xz_scale,
        )
    }

    fn sample_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        buffer.fill(0.0);
        self.sampler
            .add_to_volume(buffer, volume, self.data.xz_scale, self.data.y_scale, 1.0);
    }
}

pub struct ShiftA {
    sampler: DoublePerlinNoiseSampler,
}

impl ShiftA {
    pub const fn new(sampler: DoublePerlinNoiseSampler) -> Self {
        Self { sampler }
    }
}

impl NoiseFunctionComponentRange for ShiftA {
    #[inline]
    fn min(&self) -> f32 {
        -self.max()
    }

    #[inline]
    fn max(&self) -> f32 {
        self.sampler.max_value() * SHIFT_VALUE_FACTOR
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for ShiftA {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        self.sampler.sample(
            f64::from(pos.x) * SHIFT_COORDINATE_FACTOR,
            f64::from(pos.y) * 0.0,
            f64::from(pos.z) * SHIFT_COORDINATE_FACTOR,
        ) * SHIFT_VALUE_FACTOR
    }

    fn sample_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        buffer.fill(0.0);
        self.sampler.add_to_volume(
            buffer,
            volume,
            SHIFT_COORDINATE_FACTOR,
            0.0,
            SHIFT_VALUE_FACTOR,
        );
    }
}

pub struct ShiftB {
    sampler: DoublePerlinNoiseSampler,
}

impl ShiftB {
    pub const fn new(sampler: DoublePerlinNoiseSampler) -> Self {
        Self { sampler }
    }
}

impl NoiseFunctionComponentRange for ShiftB {
    #[inline]
    fn min(&self) -> f32 {
        -self.max()
    }

    #[inline]
    fn max(&self) -> f32 {
        self.sampler.max_value() * SHIFT_VALUE_FACTOR
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for ShiftB {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        self.sampler.sample(
            f64::from(pos.z) * SHIFT_COORDINATE_FACTOR,
            f64::from(pos.x) * SHIFT_COORDINATE_FACTOR,
            0.0,
        ) * SHIFT_VALUE_FACTOR
    }

    fn sample_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        let transposed = DensityVolume::new(
            volume.size_z,
            volume.size_x,
            1,
            volume.min_block_z,
            volume.min_block_x,
            0,
            volume.step_block_z,
            volume.step_block_x,
            1,
        );
        let column_count = volume.size_x * volume.size_z;
        let mut stack_columns = [0.0f32; 256];
        let mut heap_columns;
        let columns: &mut [f32] = if column_count <= stack_columns.len() {
            &mut stack_columns[..column_count]
        } else {
            heap_columns = DensityBuffer::acquire(&transposed);
            heap_columns.fill(0.0);
            &mut heap_columns
        };
        self.sampler.add_to_volume(
            columns,
            &transposed,
            SHIFT_COORDINATE_FACTOR,
            SHIFT_COORDINATE_FACTOR,
            SHIFT_VALUE_FACTOR,
        );
        for z in 0..volume.size_z {
            for x in 0..volume.size_x {
                let value = columns[transposed.index_unchecked(z, x, 0)];
                let index = volume.index_unchecked(x, 0, z);
                buffer[index..index + volume.size_y].fill(value);
            }
        }
    }
}

#[inline]
fn constant_input(stack: &[ChunkNoiseFunctionComponent], mut idx: usize) -> Option<f32> {
    loop {
        match &stack[idx] {
            ChunkNoiseFunctionComponent::Independent(
                IndependentProtoNoiseFunctionComponent::Constant(c),
            ) => return Some(c.min()),
            ChunkNoiseFunctionComponent::PassThrough(pt) => idx = pt.input_index(),
            _ => return None,
        }
    }
}

#[inline]
const fn is_y_invariant(stack: &[ChunkNoiseFunctionComponent], mut idx: usize) -> bool {
    loop {
        match &stack[idx] {
            ChunkNoiseFunctionComponent::Independent(
                IndependentProtoNoiseFunctionComponent::Constant(_)
                | IndependentProtoNoiseFunctionComponent::ShiftA(_)
                | IndependentProtoNoiseFunctionComponent::ShiftB(_)
                | IndependentProtoNoiseFunctionComponent::EndIsland(_),
            ) => return true,
            ChunkNoiseFunctionComponent::PassThrough(pt) => idx = pt.input_index(),
            _ => return false,
        }
    }
}

pub struct ShiftedNoise {
    pub(crate) input_x_index: usize,
    pub(crate) input_y_index: usize,
    pub(crate) input_z_index: usize,
    sampler: DoublePerlinNoiseSampler,
    data: &'static ShiftedNoiseData,
}

impl ShiftedNoise {
    #[inline]
    pub(crate) const fn y_scale_is_zero(&self) -> bool {
        self.data.y_scale == 0.0
    }

    #[inline]
    pub fn sample_with_shifts(
        &self,
        pos: &Vector3<i32>,
        x_shift: f32,
        y_shift: f32,
        z_shift: f32,
    ) -> f32 {
        self.sampler.sample(
            f64::from(pos.x) * self.data.xz_scale + f64::from(x_shift),
            f64::from(pos.y) * self.data.y_scale + f64::from(y_shift),
            f64::from(pos.z) * self.data.xz_scale + f64::from(z_shift),
        )
    }
}

impl NoiseFunctionComponentRange for ShiftedNoise {
    #[inline]
    fn min(&self) -> f32 {
        -self.max()
    }

    #[inline]
    fn max(&self) -> f32 {
        self.sampler.max_value()
    }
}

impl StaticChunkNoiseFunctionComponentImpl for ShiftedNoise {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let x_shift = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_x_index],
            pos,
        );
        let y_shift = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_y_index],
            pos,
        );
        let z_shift = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_z_index],
            pos,
        );

        self.sample_with_shifts(pos, x_shift, y_shift, z_shift)
    }

    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        let const_sy = constant_input(component_stack, self.input_y_index);
        if self.data.y_scale == 0.0
            && volume.size_y > 1
            && is_y_invariant(component_stack, self.input_x_index)
            && (const_sy.is_some() || is_y_invariant(component_stack, self.input_y_index))
            && is_y_invariant(component_stack, self.input_z_index)
        {
            self.sample_volume_2d(component_stack, buffer, volume, const_sy);
            return;
        }

        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_x_index],
            buffer,
            volume,
        );
        let y_shifts = if const_sy.is_some() {
            None
        } else {
            let mut buf = DensityBuffer::acquire(volume);
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.input_y_index],
                &mut buf,
                volume,
            );
            Some(buf)
        };
        let mut z_shifts = DensityBuffer::acquire(volume);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_z_index],
            &mut z_shifts,
            volume,
        );
        let mut index = 0;
        if self.data.y_scale == 0.0 && volume.size_y > 1 {
            for z in 0..volume.size_z {
                let base_noise_z = f64::from(volume.block_z(z)) * self.data.xz_scale;
                for x in 0..volume.size_x {
                    let base_noise_x = f64::from(volume.block_x(x)) * self.data.xz_scale;
                    let mut last_sx = f32::NAN;
                    let mut last_sy = f32::NAN;
                    let mut last_sz = f32::NAN;
                    let mut last_val = 0.0;
                    for _ in 0..volume.size_y {
                        let sx = buffer[index];
                        let sy = const_sy
                            .unwrap_or_else(|| y_shifts.as_ref().map_or(0.0, |ys| ys[index]));
                        let sz = z_shifts[index];
                        if sx.to_bits() != last_sx.to_bits()
                            || sy.to_bits() != last_sy.to_bits()
                            || sz.to_bits() != last_sz.to_bits()
                        {
                            last_sx = sx;
                            last_sy = sy;
                            last_sz = sz;
                            last_val = self.sampler.sample(
                                base_noise_x + f64::from(sx),
                                f64::from(sy),
                                base_noise_z + f64::from(sz),
                            );
                        }
                        buffer[index] = last_val;
                        index += 1;
                    }
                }
            }
            return;
        }
        for z in 0..volume.size_z {
            let base_noise_z = f64::from(volume.block_z(z)) * self.data.xz_scale;
            for x in 0..volume.size_x {
                let base_noise_x = f64::from(volume.block_x(x)) * self.data.xz_scale;
                for y in 0..volume.size_y {
                    let noise_x = base_noise_x + f64::from(buffer[index]);
                    let sy =
                        const_sy.unwrap_or_else(|| y_shifts.as_ref().map_or(0.0, |ys| ys[index]));
                    let noise_y = f64::from(volume.block_y(y)) * self.data.y_scale + f64::from(sy);
                    let noise_z = base_noise_z + f64::from(z_shifts[index]);
                    buffer[index] = self.sampler.sample(noise_x, noise_y, noise_z);
                    index += 1;
                }
            }
        }
    }
}

impl ShiftedNoise {
    fn sample_volume_2d(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
        const_sy: Option<f32>,
    ) {
        let volume_2d = DensityVolume::new(
            volume.size_x,
            1,
            volume.size_z,
            volume.min_block_x,
            volume.min_block_y,
            volume.min_block_z,
            volume.step_block_x,
            1,
            volume.step_block_z,
        );
        let cols = volume.size_x * volume.size_z;
        let mut stack_x = [0.0f32; 256];
        let mut heap_x;
        let x_shifts: &mut [f32] = if cols <= stack_x.len() {
            &mut stack_x[..cols]
        } else {
            heap_x = DensityBuffer::acquire(&volume_2d);
            &mut heap_x
        };
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_x_index],
            x_shifts,
            &volume_2d,
        );

        let mut stack_y = [0.0f32; 256];
        let mut heap_y;
        let y_shifts_2d: Option<&[f32]> = if const_sy.is_some() {
            None
        } else {
            let slice: &mut [f32] = if cols <= stack_y.len() {
                &mut stack_y[..cols]
            } else {
                heap_y = DensityBuffer::acquire(&volume_2d);
                &mut heap_y
            };
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.input_y_index],
                slice,
                &volume_2d,
            );
            Some(slice)
        };

        let mut stack_z = [0.0f32; 256];
        let mut heap_z;
        let z_shifts: &mut [f32] = if cols <= stack_z.len() {
            &mut stack_z[..cols]
        } else {
            heap_z = DensityBuffer::acquire(&volume_2d);
            &mut heap_z
        };
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_z_index],
            z_shifts,
            &volume_2d,
        );

        let mut col = 0;
        let mut index = 0;
        for z in 0..volume.size_z {
            let base_noise_z = f64::from(volume.block_z(z)) * self.data.xz_scale;
            for x in 0..volume.size_x {
                let base_noise_x = f64::from(volume.block_x(x)) * self.data.xz_scale;
                let sy = const_sy.unwrap_or_else(|| y_shifts_2d.map_or(0.0, |ys| ys[col]));
                let val = self.sampler.sample(
                    base_noise_x + f64::from(x_shifts[col]),
                    f64::from(sy),
                    base_noise_z + f64::from(z_shifts[col]),
                );
                buffer[index..index + volume.size_y].fill(val);
                col += 1;
                index += volume.size_y;
            }
        }
    }

    pub const fn new(
        input_x_index: usize,
        input_y_index: usize,
        input_z_index: usize,
        sampler: DoublePerlinNoiseSampler,
        data: &'static ShiftedNoiseData,
    ) -> Self {
        Self {
            input_x_index,
            input_y_index,
            input_z_index,
            sampler,
            data,
        }
    }
}

fn create_fbm(
    random: &mut impl RandomImpl,
    first_octave: i32,
    smear_scale_y: f64,
    value_factor: f64,
) -> NoiseStack<SmearedPerlinNoise> {
    let octaves = -first_octave + 1;
    let mut factor = 1.0;
    let mut value_factor = value_factor / (2f64.powi(octaves) - 1.0);
    let mut layers = Vec::with_capacity(octaves as usize);
    for _ in (0..octaves).rev() {
        layers.push(Layer {
            noise: SmearedPerlinNoise::new(random, smear_scale_y * factor),
            frequency: factor,
            amplitude: value_factor as f32,
        });
        factor /= 2.0;
        value_factor *= 2.0;
    }
    NoiseStack::new(layers)
}

fn fbm_range_max(first_octave: i32, smear_scale_y: f64, value_factor: f64) -> f32 {
    let octaves = -first_octave + 1;
    let mut factor = 1.0;
    let mut value_factor = value_factor / (2f64.powi(octaves) - 1.0);
    let mut range = 0.0f32;
    for _ in (0..octaves).rev() {
        let layer_range = ((smear_scale_y * factor).abs() + SMEARED_RANGE_BASE) as f32;
        range += layer_range * value_factor as f32;
        factor /= 2.0;
        value_factor *= 2.0;
    }
    range
}

pub struct InterpolatedNoiseSampler {
    min_limit_noise: NoiseStack<SmearedPerlinNoise>,
    max_limit_noise: NoiseStack<SmearedPerlinNoise>,
    main_noise: NoiseStack<SmearedPerlinNoise>,
    xz_multiplier: f64,
    y_multiplier: f64,
    main_xz_multiplier: f64,
    main_y_multiplier: f64,
    max_value: f32,
}

impl InterpolatedNoiseSampler {
    pub fn new(data: &'static InterpolatedNoiseSamplerData, random: &mut impl RandomImpl) -> Self {
        let xz_multiplier = BLENDED_BASE_SCALE * data.xz_scale;
        let y_multiplier = BLENDED_BASE_SCALE * data.y_scale;
        let limit_smear_scale_y = y_multiplier * data.smear_scale_multiplier;
        let main_smear_scale_y = limit_smear_scale_y / data.y_factor;
        let min_limit_noise = create_fbm(
            random,
            BLENDED_LIMIT_FIRST_OCTAVE,
            limit_smear_scale_y,
            BLENDED_LIMIT_FACTOR,
        );
        let max_limit_noise = create_fbm(
            random,
            BLENDED_LIMIT_FIRST_OCTAVE,
            limit_smear_scale_y,
            BLENDED_LIMIT_FACTOR,
        );
        let main_noise = create_fbm(
            random,
            BLENDED_MAIN_FIRST_OCTAVE,
            main_smear_scale_y,
            BLENDED_MAIN_FACTOR,
        );
        Self {
            min_limit_noise,
            max_limit_noise,
            main_noise,
            xz_multiplier,
            y_multiplier,
            main_xz_multiplier: xz_multiplier / data.xz_factor,
            main_y_multiplier: y_multiplier / data.y_factor,
            max_value: fbm_range_max(
                BLENDED_LIMIT_FIRST_OCTAVE,
                limit_smear_scale_y,
                BLENDED_LIMIT_FACTOR,
            ),
        }
    }

    #[inline]
    fn choice(main: f32) -> f32 {
        (main + 0.5).clamp(0.0, 1.0)
    }
}

impl NoiseFunctionComponentRange for InterpolatedNoiseSampler {
    #[inline]
    fn min(&self) -> f32 {
        -self.max()
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for InterpolatedNoiseSampler {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        let x = f64::from(pos.x);
        let y = f64::from(pos.y);
        let z = f64::from(pos.z);
        let alpha = Self::choice(self.main_noise.get(
            x * self.main_xz_multiplier,
            y * self.main_y_multiplier,
            z * self.main_xz_multiplier,
        ));
        if alpha == 0.0 {
            return self.min_limit_noise.get(
                x * self.xz_multiplier,
                y * self.y_multiplier,
                z * self.xz_multiplier,
            );
        }
        if alpha == 1.0 {
            return self.max_limit_noise.get(
                x * self.xz_multiplier,
                y * self.y_multiplier,
                z * self.xz_multiplier,
            );
        }
        lerp(
            alpha,
            self.min_limit_noise.get(
                x * self.xz_multiplier,
                y * self.y_multiplier,
                z * self.xz_multiplier,
            ),
            self.max_limit_noise.get(
                x * self.xz_multiplier,
                y * self.y_multiplier,
                z * self.xz_multiplier,
            ),
        )
    }

    fn sample_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        buffer.fill(0.0);
        self.main_noise.add_to_volume(
            buffer,
            volume,
            self.main_xz_multiplier,
            self.main_y_multiplier,
            1.0,
        );
        let size_y = volume.size_y;
        let columns = volume.size_x * volume.size_z;
        let mut need_first = 0usize;
        let mut min_first_y = usize::MAX;
        let mut max_first_y = 0usize;
        let mut need_second = 0usize;
        let mut min_second_y = usize::MAX;
        let mut max_second_y = 0usize;

        for col in 0..columns {
            let base = col * size_y;
            for y in 0..size_y {
                let alpha = Self::choice(buffer[base + y]);
                buffer[base + y] = alpha;
                if alpha < 1.0 {
                    need_first += 1;
                    min_first_y = min_first_y.min(y);
                    max_first_y = max_first_y.max(y);
                }
                if alpha > 0.0 {
                    need_second += 1;
                    min_second_y = min_second_y.min(y);
                    max_second_y = max_second_y.max(y);
                }
            }
        }

        if need_first == 0 {
            buffer.fill(0.0);
            self.max_limit_noise.add_to_volume(
                buffer,
                volume,
                self.xz_multiplier,
                self.y_multiplier,
                1.0,
            );
            return;
        }
        if need_second == 0 {
            buffer.fill(0.0);
            self.min_limit_noise.add_to_volume(
                buffer,
                volume,
                self.xz_multiplier,
                self.y_multiplier,
                1.0,
            );
            return;
        }

        let first = sample_limit_slab(
            &self.min_limit_noise,
            volume,
            self.xz_multiplier,
            self.y_multiplier,
            need_first,
            min_first_y,
            max_first_y,
        );
        let second = sample_limit_slab(
            &self.max_limit_noise,
            volume,
            self.xz_multiplier,
            self.y_multiplier,
            need_second,
            min_second_y,
            max_second_y,
        );

        self.blend_limit_slabs(buffer, volume, &first, &second);
    }
}

impl InterpolatedNoiseSampler {
    fn blend_limit_slabs(
        &self,
        buffer: &mut [f32],
        volume: &DensityVolume,
        first: &LimitSlab,
        second: &LimitSlab,
    ) {
        let size_y = volume.size_y;
        let mut col = 0usize;
        for z in 0..volume.size_z {
            let bz = f64::from(volume.block_z(z)) * self.xz_multiplier;
            for x in 0..volume.size_x {
                let bx = f64::from(volume.block_x(x)) * self.xz_multiplier;
                let base = col * size_y;
                for y in 0..size_y {
                    let alpha = buffer[base + y];
                    buffer[base + y] = if alpha == 0.0 {
                        first.sample(
                            &self.min_limit_noise,
                            col,
                            y,
                            bx,
                            volume,
                            self.y_multiplier,
                            bz,
                        )
                    } else if alpha == 1.0 {
                        second.sample(
                            &self.max_limit_noise,
                            col,
                            y,
                            bx,
                            volume,
                            self.y_multiplier,
                            bz,
                        )
                    } else {
                        let f = first.sample(
                            &self.min_limit_noise,
                            col,
                            y,
                            bx,
                            volume,
                            self.y_multiplier,
                            bz,
                        );
                        let s = second.sample(
                            &self.max_limit_noise,
                            col,
                            y,
                            bx,
                            volume,
                            self.y_multiplier,
                            bz,
                        );
                        lerp(alpha, f, s)
                    };
                }
                col += 1;
            }
        }
    }
}

enum LimitSlab {
    Sparse,
    Dense {
        buf: DensityBuffer,
        min_y: usize,
        y_len: usize,
    },
}

impl LimitSlab {
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn sample(
        &self,
        noise: &NoiseStack<SmearedPerlinNoise>,
        col: usize,
        y: usize,
        bx: f64,
        volume: &DensityVolume,
        y_multiplier: f64,
        bz: f64,
    ) -> f32 {
        match self {
            Self::Sparse => {
                let by = f64::from(volume.block_y(y)) * y_multiplier;
                noise.get(bx, by, bz)
            }
            Self::Dense { buf, min_y, y_len } => buf[col * *y_len + (y - *min_y)],
        }
    }
}

fn sample_limit_slab(
    noise: &NoiseStack<SmearedPerlinNoise>,
    volume: &DensityVolume,
    xz_multiplier: f64,
    y_multiplier: f64,
    needed: usize,
    min_y: usize,
    max_y: usize,
) -> LimitSlab {
    let y_len = max_y - min_y + 1;
    let slab_len = volume.size_x * volume.size_z * y_len;
    // When fewer than 1/3 of points in the active Y-slab need this 16-octave
    // noise, evaluating point-wise skips >66% of octave work and avoids a
    // DensityBuffer allocation.
    if needed.saturating_mul(3) < slab_len {
        return LimitSlab::Sparse;
    }
    let sub_vol = DensityVolume::new(
        volume.size_x,
        y_len,
        volume.size_z,
        volume.min_block_x,
        volume.block_y(min_y),
        volume.min_block_z,
        volume.step_block_x,
        volume.step_block_y,
        volume.step_block_z,
    );
    let mut buf = DensityBuffer::acquire(&sub_vol);
    buf.fill(0.0);
    noise.add_to_volume(&mut buf, &sub_vol, xz_multiplier, y_multiplier, 1.0);
    LimitSlab::Dense { buf, min_y, y_len }
}
