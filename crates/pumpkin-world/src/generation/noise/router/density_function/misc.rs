use std::sync::Arc;

use pumpkin_data::noise_router::{
    Axis, ClampedYGradientData, DistanceMetric, DistanceToPointData, GradientData, RangeChoiceData,
    Tiling,
};
use pumpkin_util::{
    math::{clamped_map, vector3::Vector3},
    noise::simplex::SimplexNoiseSampler,
    random::{RandomImpl, legacy_rand::LegacyRand},
};

use crate::generation::noise::router::{
    chunk_noise_router::{ChunkNoiseFunctionComponent, StaticChunkNoiseFunctionComponentImpl},
    density_volume::{DensityBuffer, DensityVolume},
};

use super::{NoiseFunctionComponentRange, StaticIndependentChunkNoiseFunctionComponentImpl};

pub struct EndIsland {
    sampler: Arc<SimplexNoiseSampler>,
}

impl EndIsland {
    pub fn new(seed: u64) -> Self {
        let mut rand = LegacyRand::from_seed(seed);
        rand.skip(17292);
        Self {
            sampler: Arc::new(SimplexNoiseSampler::new(&mut rand)),
        }
    }

    fn sample_2d(sampler: &SimplexNoiseSampler, x: i32, z: i32) -> f32 {
        let i = x / 2;
        let j = z / 2;
        let k = x % 2;
        let l = z % 2;

        let mut f = -100.0f32;

        for m in -12..=12 {
            for n in -12..=12 {
                let o = (i + m) as i64;
                let p = (j + n) as i64;

                if (o * o + p * p) > 4096 && (sampler.sample_2d(o as f64, p as f64) as f32) < -0.9 {
                    let island_size =
                        ((o as f32).abs() * 3439.0 + (p as f32).abs() * 147.0) % 13.0 + 9.0;
                    let xd = (k - m * 2) as f32;
                    let zd = (l - n * 2) as f32;
                    let new_doffs =
                        100.0 - (f64::from(xd * xd + zd * zd)).sqrt() as f32 * island_size;
                    let s = new_doffs.clamp(-100.0, 80.0);

                    f = f.max(s);
                }
            }
        }

        f
    }
}

// These values are hardcoded from java
impl NoiseFunctionComponentRange for EndIsland {
    #[inline]
    fn min(&self) -> f32 {
        -0.84375
    }

    #[inline]
    fn max(&self) -> f32 {
        0.5625
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for EndIsland {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        (Self::sample_2d(&self.sampler, pos.x / 8, pos.z / 8) - 8.0) / 128.0
    }

    fn sample_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        if volume.size_x == 0 || volume.size_y == 0 || volume.size_z == 0 {
            return;
        }
        let slab = volume.size_x * volume.size_y;
        let mut prev_cell_z: Option<i32> = None;
        for z in 0..volume.size_z {
            let cell_z = volume.block_z(z) / 8;
            if prev_cell_z == Some(cell_z) {
                let curr = volume.index_unchecked(0, 0, z);
                let prev = curr - slab;
                buffer.copy_within(prev..prev + slab, curr);
                continue;
            }
            let mut prev_cell_x: Option<i32> = None;
            let mut last_value = 0.0f32;
            for x in 0..volume.size_x {
                let cell_x = volume.block_x(x) / 8;
                let value = if prev_cell_x == Some(cell_x) {
                    last_value
                } else {
                    let sampled = (Self::sample_2d(&self.sampler, cell_x, cell_z) - 8.0) / 128.0;
                    prev_cell_x = Some(cell_x);
                    last_value = sampled;
                    sampled
                };
                let index = volume.index_unchecked(x, 0, z);
                buffer[index..index + volume.size_y].fill(value);
            }
            prev_cell_z = Some(cell_z);
        }
    }
}

pub struct IntervalSelect {
    pub input_index: usize,
    pub thresholds: &'static [f32],
    pub functions_indices: &'static [usize],
    min_value: f32,
    max_value: f32,
}

impl IntervalSelect {
    pub const fn new(
        input_index: usize,
        thresholds: &'static [f32],
        functions_indices: &'static [usize],
        min_value: f32,
        max_value: f32,
    ) -> Self {
        Self {
            input_index,
            thresholds,
            functions_indices,
            min_value,
            max_value,
        }
    }
}

impl IntervalSelect {
    #[inline]
    fn select_index(&self, input_val: f32) -> usize {
        for (i, &threshold) in self.thresholds.iter().enumerate() {
            if input_val < threshold {
                return i;
            }
        }
        self.thresholds.len()
    }
}

impl StaticChunkNoiseFunctionComponentImpl for IntervalSelect {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input_val = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );

        let selected_index = self.select_index(input_val);
        let func_index = self.functions_indices[selected_index];
        ChunkNoiseFunctionComponent::sample_from_stack(&mut component_stack[..=func_index], pos)
    }

    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        if buffer.is_empty() {
            return;
        }
        if self.thresholds.is_empty() {
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.functions_indices[0]],
                buffer,
                volume,
            );
            return;
        }

        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_index],
            buffer,
            volume,
        );

        let branch_count = self.functions_indices.len();
        if branch_count <= 64 {
            let mut used_mask = 0u64;
            for &value in buffer.iter() {
                used_mask |= 1u64 << self.select_index(value);
            }
            if used_mask.is_power_of_two() {
                let only_branch = used_mask.trailing_zeros() as usize;
                ChunkNoiseFunctionComponent::sample_volume_from_stack(
                    &mut component_stack[..=self.functions_indices[only_branch]],
                    buffer,
                    volume,
                );
                return;
            }

            let mut function_buffers: Vec<Option<DensityBuffer>> = Vec::with_capacity(branch_count);
            for (i, &function_index) in self.functions_indices.iter().enumerate() {
                if (used_mask & (1u64 << i)) != 0 {
                    let mut function_buffer = DensityBuffer::acquire(volume);
                    ChunkNoiseFunctionComponent::sample_volume_from_stack(
                        &mut component_stack[..=function_index],
                        &mut function_buffer,
                        volume,
                    );
                    function_buffers.push(Some(function_buffer));
                } else {
                    function_buffers.push(None);
                }
            }
            for (index, value) in buffer.iter_mut().enumerate() {
                let selected_index = self.select_index(*value);
                if let Some(function_buffer) = &function_buffers[selected_index] {
                    *value = function_buffer[index];
                }
            }
            return;
        }

        let mut used = vec![false; branch_count];
        let mut first_branch = None;
        let mut multi_branch = false;
        for &value in buffer.iter() {
            let selected = self.select_index(value);
            used[selected] = true;
            match first_branch {
                None => first_branch = Some(selected),
                Some(prev) if prev != selected => multi_branch = true,
                _ => {}
            }
        }
        if !multi_branch {
            if let Some(only_branch) = first_branch {
                ChunkNoiseFunctionComponent::sample_volume_from_stack(
                    &mut component_stack[..=self.functions_indices[only_branch]],
                    buffer,
                    volume,
                );
            }
            return;
        }

        let mut function_buffers: Vec<Option<DensityBuffer>> = Vec::with_capacity(branch_count);
        for (i, &function_index) in self.functions_indices.iter().enumerate() {
            if used[i] {
                let mut function_buffer = DensityBuffer::acquire(volume);
                ChunkNoiseFunctionComponent::sample_volume_from_stack(
                    &mut component_stack[..=function_index],
                    &mut function_buffer,
                    volume,
                );
                function_buffers.push(Some(function_buffer));
            } else {
                function_buffers.push(None);
            }
        }
        for (index, value) in buffer.iter_mut().enumerate() {
            let selected_index = self.select_index(*value);
            if let Some(function_buffer) = &function_buffers[selected_index] {
                *value = function_buffer[index];
            }
        }
    }
}

impl NoiseFunctionComponentRange for IntervalSelect {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

pub struct ClampedYGradient {
    data: &'static ClampedYGradientData,
}

impl ClampedYGradient {
    pub const fn new(data: &'static ClampedYGradientData) -> Self {
        Self { data }
    }
}

impl NoiseFunctionComponentRange for ClampedYGradient {
    #[inline]
    fn min(&self) -> f32 {
        self.data.from_value.min(self.data.to_value)
    }

    #[inline]
    fn max(&self) -> f32 {
        self.data.from_value.max(self.data.to_value)
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for ClampedYGradient {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        clamped_map(
            pos.y as f32,
            self.data.from_y,
            self.data.to_y,
            self.data.from_value,
            self.data.to_value,
        )
    }

    fn sample_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        if volume.size_x == 0 || volume.size_y == 0 || volume.size_z == 0 {
            return;
        }
        let col_len = volume.size_y;
        for (y, slot) in buffer[..col_len].iter_mut().enumerate() {
            *slot = clamped_map(
                volume.block_y(y) as f32,
                self.data.from_y,
                self.data.to_y,
                self.data.from_value,
                self.data.to_value,
            );
        }
        let total = volume.size_x * col_len * volume.size_z;
        for col_start in (col_len..total).step_by(col_len) {
            buffer.copy_within(0..col_len, col_start);
        }
    }
}

pub struct Gradient {
    data: &'static GradientData,
}

impl Gradient {
    pub const fn new(data: &'static GradientData) -> Self {
        Self { data }
    }
}

impl NoiseFunctionComponentRange for Gradient {
    #[inline]
    fn min(&self) -> f32 {
        self.data.from_value.min(self.data.to_value)
    }

    #[inline]
    fn max(&self) -> f32 {
        self.data.from_value.max(self.data.to_value)
    }
}

impl Gradient {
    fn compute(&self, coordinate: i32) -> f32 {
        let coordinate_range = self.data.to_coordinate - self.data.from_coordinate;
        let coordinate_factor =
            (self.data.to_value - self.data.from_value) / (coordinate_range as f32);
        match self.data.tiling {
            Tiling::ClampToEdge => {
                let min_coordinate = self.data.from_coordinate.min(self.data.to_coordinate);
                let max_coordinate = self.data.from_coordinate.max(self.data.to_coordinate);
                let relative_coordinate =
                    coordinate.clamp(min_coordinate, max_coordinate) - self.data.from_coordinate;
                self.data.from_value + relative_coordinate as f32 * coordinate_factor
            }
            Tiling::Repeat => {
                let relative_coordinate = coordinate - self.data.from_coordinate;
                self.data.from_value
                    + relative_coordinate.rem_euclid(coordinate_range) as f32 * coordinate_factor
            }
            Tiling::MirroredRepeat => {
                let relative_coordinate = coordinate - self.data.from_coordinate;
                let tile_index = relative_coordinate.div_euclid(coordinate_range);
                let local_coordinate = relative_coordinate - tile_index * coordinate_range;
                if (tile_index & 1) == 0 {
                    self.data.from_value + local_coordinate as f32 * coordinate_factor
                } else {
                    self.data.from_value
                        + (coordinate_range - local_coordinate) as f32 * coordinate_factor
                }
            }
        }
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for Gradient {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        self.compute(match self.data.axis {
            Axis::X => pos.x,
            Axis::Y => pos.y,
            Axis::Z => pos.z,
        })
    }

    fn sample_volume(&self, buffer: &mut [f32], volume: &DensityVolume) {
        match self.data.axis {
            Axis::X => {
                for x in 0..volume.size_x {
                    let value = self.compute(volume.block_x(x));
                    for z in 0..volume.size_z {
                        let index = volume.index_unchecked(x, 0, z);
                        buffer[index..index + volume.size_y].fill(value);
                    }
                }
            }
            Axis::Y => {
                if volume.size_x == 0 || volume.size_y == 0 || volume.size_z == 0 {
                    return;
                }
                let col_len = volume.size_y;
                for (y, slot) in buffer[..col_len].iter_mut().enumerate() {
                    *slot = self.compute(volume.block_y(y));
                }
                let total = volume.size_x * col_len * volume.size_z;
                for col_start in (col_len..total).step_by(col_len) {
                    buffer.copy_within(0..col_len, col_start);
                }
            }
            Axis::Z => {
                let slab = volume.size_x * volume.size_y;
                for z in 0..volume.size_z {
                    let value = self.compute(volume.block_z(z));
                    let index = volume.index_unchecked(0, 0, z);
                    buffer[index..index + slab].fill(value);
                }
            }
        }
    }
}

pub struct DistanceToPoint {
    data: &'static DistanceToPointData,
}

impl DistanceToPoint {
    pub const fn new(data: &'static DistanceToPointData) -> Self {
        Self { data }
    }
}

impl NoiseFunctionComponentRange for DistanceToPoint {
    #[inline]
    fn min(&self) -> f32 {
        0.0
    }

    #[inline]
    fn max(&self) -> f32 {
        f32::INFINITY
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for DistanceToPoint {
    fn sample(&self, pos: &Vector3<i32>) -> f32 {
        let dx = (pos.x - self.data.point[0]) as f32;
        let dy = (pos.y - self.data.point[1]) as f32;
        let dz = (pos.z - self.data.point[2]) as f32;
        match self.data.metric {
            DistanceMetric::Euclidean => (dx * dx + dy * dy + dz * dz).sqrt(),
            DistanceMetric::EuclideanSquared => dx * dx + dy * dy + dz * dz,
            DistanceMetric::Manhattan => dx.abs() + dy.abs() + dz.abs(),
            DistanceMetric::Chebyshev => dx.abs().max(dy.abs()).max(dz.abs()),
        }
    }
}

pub struct Slice {
    pub(crate) input_index: usize,
    pub(crate) axis: Axis,
    pub(crate) coordinate: i32,
    min_value: f32,
    max_value: f32,
}

impl Slice {
    pub const fn new(
        input_index: usize,
        axis: Axis,
        coordinate: i32,
        min_value: f32,
        max_value: f32,
    ) -> Self {
        Self {
            input_index,
            axis,
            coordinate,
            min_value,
            max_value,
        }
    }
}

impl NoiseFunctionComponentRange for Slice {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Slice {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let slice_pos = match self.axis {
            Axis::X => Vector3::new(self.coordinate, pos.y, pos.z),
            Axis::Y => Vector3::new(pos.x, self.coordinate, pos.z),
            Axis::Z => Vector3::new(pos.x, pos.y, self.coordinate),
        };
        ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            &slice_pos,
        )
    }

    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        let (input_volume, is_single_slice) = match self.axis {
            Axis::X => (
                DensityVolume::new(
                    1,
                    volume.size_y,
                    volume.size_z,
                    self.coordinate,
                    volume.min_block_y,
                    volume.min_block_z,
                    1,
                    volume.step_block_y,
                    volume.step_block_z,
                ),
                volume.size_x == 1,
            ),
            Axis::Y => (
                DensityVolume::new(
                    volume.size_x,
                    1,
                    volume.size_z,
                    volume.min_block_x,
                    self.coordinate,
                    volume.min_block_z,
                    volume.step_block_x,
                    1,
                    volume.step_block_z,
                ),
                volume.size_y == 1,
            ),
            Axis::Z => (
                DensityVolume::new(
                    volume.size_x,
                    volume.size_y,
                    1,
                    volume.min_block_x,
                    volume.min_block_y,
                    self.coordinate,
                    volume.step_block_x,
                    volume.step_block_y,
                    1,
                ),
                volume.size_z == 1,
            ),
        };
        if is_single_slice {
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.input_index],
                buffer,
                &input_volume,
            );
            return;
        }
        let mut input = DensityBuffer::acquire(&input_volume);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_index],
            &mut input,
            &input_volume,
        );
        match self.axis {
            Axis::X => {
                let mut index = 0;
                for z in 0..volume.size_z {
                    for _ in 0..volume.size_x {
                        for y in 0..volume.size_y {
                            buffer[index] = input[input_volume.index_unchecked(0, y, z)];
                            index += 1;
                        }
                    }
                }
            }
            Axis::Y => {
                for z in 0..volume.size_z {
                    for x in 0..volume.size_x {
                        let value = input[input_volume.index_unchecked(x, 0, z)];
                        let index = volume.index_unchecked(x, 0, z);
                        buffer[index..index + volume.size_y].fill(value);
                    }
                }
            }
            Axis::Z => {
                let slab = volume.size_x * volume.size_y;
                for z in 0..volume.size_z {
                    let index = volume.index_unchecked(0, 0, z);
                    buffer[index..index + slab].copy_from_slice(&input[..slab]);
                }
            }
        }
    }
}

pub struct RangeChoice {
    pub(crate) input_index: usize,
    pub(crate) when_in_index: usize,
    pub(crate) when_out_index: usize,
    pub(crate) data: &'static RangeChoiceData,
    min_value: f32,
    max_value: f32,
}

impl RangeChoice {
    pub const fn new(
        input_index: usize,
        when_in_index: usize,
        when_out_index: usize,
        min_value: f32,
        max_value: f32,
        data: &'static RangeChoiceData,
    ) -> Self {
        Self {
            input_index,
            when_in_index,
            when_out_index,
            data,
            min_value,
            max_value,
        }
    }
}

impl NoiseFunctionComponentRange for RangeChoice {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for RangeChoice {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input_sample = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );

        if self.data.min_inclusive <= input_sample && input_sample < self.data.max_exclusive {
            ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=self.when_in_index],
                pos,
            )
        } else {
            ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=self.when_out_index],
                pos,
            )
        }
    }

    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input_index],
            buffer,
            volume,
        );
        let min_inc = self.data.min_inclusive;
        let max_exc = self.data.max_exclusive;
        let size_y = volume.size_y;
        let columns = volume.size_x * volume.size_z;
        let mut min_in_y = usize::MAX;
        let mut max_in_y = 0usize;
        let mut min_out_y = usize::MAX;
        let mut max_out_y = 0usize;
        for col in 0..columns {
            let base = col * size_y;
            for y in 0..size_y {
                let v = buffer[base + y];
                if min_inc <= v && v < max_exc {
                    if y < min_in_y {
                        min_in_y = y;
                    }
                    if y > max_in_y {
                        max_in_y = y;
                    }
                } else {
                    if y < min_out_y {
                        min_out_y = y;
                    }
                    if y > max_out_y {
                        max_out_y = y;
                    }
                }
            }
        }
        if min_out_y == usize::MAX {
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.when_in_index],
                buffer,
                volume,
            );
            return;
        }
        if min_in_y == usize::MAX {
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.when_out_index],
                buffer,
                volume,
            );
            return;
        }

        let in_const = constant_branch_value(component_stack, self.when_in_index);
        let out_const = constant_branch_value(component_stack, self.when_out_index);

        let in_y_len = max_in_y - min_in_y + 1;
        let out_y_len = max_out_y - min_out_y + 1;

        let when_in = in_const.is_none().then(|| {
            let sub_vol = DensityVolume::new(
                volume.size_x,
                in_y_len,
                volume.size_z,
                volume.min_block_x,
                volume.block_y(min_in_y),
                volume.min_block_z,
                volume.step_block_x,
                volume.step_block_y,
                volume.step_block_z,
            );
            let mut buf = DensityBuffer::acquire(&sub_vol);
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.when_in_index],
                &mut buf,
                &sub_vol,
            );
            buf
        });

        let when_out = out_const.is_none().then(|| {
            let sub_vol = DensityVolume::new(
                volume.size_x,
                out_y_len,
                volume.size_z,
                volume.min_block_x,
                volume.block_y(min_out_y),
                volume.min_block_z,
                volume.step_block_x,
                volume.step_block_y,
                volume.step_block_z,
            );
            let mut buf = DensityBuffer::acquire(&sub_vol);
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.when_out_index],
                &mut buf,
                &sub_vol,
            );
            buf
        });

        for col in 0..columns {
            let base = col * size_y;
            let in_base = col * in_y_len;
            let out_base = col * out_y_len;
            for y in 0..size_y {
                let input = buffer[base + y];
                buffer[base + y] = if min_inc <= input && input < max_exc {
                    match in_const {
                        Some(c) => c,
                        None => when_in.as_ref().unwrap()[in_base + (y - min_in_y)],
                    }
                } else {
                    match out_const {
                        Some(c) => c,
                        None => when_out.as_ref().unwrap()[out_base + (y - min_out_y)],
                    }
                };
            }
        }
    }
}

#[inline]
fn constant_branch_value(stack: &[ChunkNoiseFunctionComponent], mut idx: usize) -> Option<f32> {
    loop {
        match &stack[idx] {
            ChunkNoiseFunctionComponent::Independent(
                crate::generation::noise::router::proto_noise_router::IndependentProtoNoiseFunctionComponent::Constant(c),
            ) => return Some(c.min()),
            ChunkNoiseFunctionComponent::PassThrough(pt) => idx = pt.input_index(),
            _ => return None,
        }
    }
}
