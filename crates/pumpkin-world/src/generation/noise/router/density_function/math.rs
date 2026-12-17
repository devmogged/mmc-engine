use pumpkin_data::noise_router::{
    BinaryData, BinaryOperation, ClampData, LinearData, LinearOperation, RoundingData,
    RoundingOperation, UnaryData, UnaryOperation,
};
use pumpkin_util::math::vector3::Vector3;

use crate::generation::noise::router::{
    chunk_noise_router::{ChunkNoiseFunctionComponent, StaticChunkNoiseFunctionComponentImpl},
    density_volume::{DensityBuffer, DensityVolume},
};

use super::{NoiseFunctionComponentRange, StaticIndependentChunkNoiseFunctionComponentImpl};

pub struct Constant {
    value: f32,
}

impl Constant {
    pub const fn new(value: f32) -> Self {
        Self { value }
    }
}

impl NoiseFunctionComponentRange for Constant {
    #[inline]
    fn min(&self) -> f32 {
        self.value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.value
    }
}

impl StaticIndependentChunkNoiseFunctionComponentImpl for Constant {
    fn sample(&self, _pos: &Vector3<i32>) -> f32 {
        self.value
    }

    fn sample_volume(&self, buffer: &mut [f32], _volume: &DensityVolume) {
        buffer.fill(self.value);
    }
}

pub struct Linear {
    pub(crate) input_index: usize,
    min_value: f32,
    max_value: f32,
    pub(crate) data: &'static LinearData,
}

impl NoiseFunctionComponentRange for Linear {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Linear {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input_density = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );
        self.data.apply_density(input_density)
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
        let arg = self.data.argument;
        match self.data.operation {
            LinearOperation::Add => {
                for value in buffer.iter_mut() {
                    *value += arg;
                }
            }
            LinearOperation::Mul => {
                for value in buffer.iter_mut() {
                    *value *= arg;
                }
            }
        }
    }
}

impl Linear {
    pub const fn new(
        input_index: usize,
        min_value: f32,
        max_value: f32,
        data: &'static LinearData,
    ) -> Self {
        Self {
            input_index,
            min_value,
            max_value,
            data,
        }
    }
}

pub struct Binary {
    pub(crate) input1_index: usize,
    pub(crate) input2_index: usize,
    min_value: f32,
    max_value: f32,
    pub(crate) data: &'static BinaryData,
}

impl NoiseFunctionComponentRange for Binary {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Binary {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input1_density = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input1_index],
            pos,
        );

        match self.data.operation {
            BinaryOperation::Add => {
                let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                    &mut component_stack[..=self.input2_index],
                    pos,
                );
                input1_density + input2_density
            }
            BinaryOperation::Mul => {
                if input1_density == 0.0 {
                    0.0
                } else {
                    let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                        &mut component_stack[..=self.input2_index],
                        pos,
                    );
                    input1_density * input2_density
                }
            }
            BinaryOperation::Min => {
                let input2_min = component_stack[self.input2_index].min();

                if input1_density < input2_min {
                    input1_density
                } else {
                    let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                        &mut component_stack[..=self.input2_index],
                        pos,
                    );

                    input1_density.min(input2_density)
                }
            }
            BinaryOperation::Max => {
                let input2_max = component_stack[self.input2_index].max();

                if input1_density > input2_max {
                    input1_density
                } else {
                    let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                        &mut component_stack[..=self.input2_index],
                        pos,
                    );

                    input1_density.max(input2_density)
                }
            }
            BinaryOperation::Sub => {
                let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                    &mut component_stack[..=self.input2_index],
                    pos,
                );
                input1_density - input2_density
            }
            BinaryOperation::Div => {
                if input1_density == 0.0 {
                    0.0
                } else {
                    let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                        &mut component_stack[..=self.input2_index],
                        pos,
                    );
                    input1_density / input2_density
                }
            }
            BinaryOperation::Pow => {
                let input2_density = ChunkNoiseFunctionComponent::sample_from_stack(
                    &mut component_stack[..=self.input2_index],
                    pos,
                );
                f64::from(input1_density).powf(f64::from(input2_density)) as f32
            }
        }
    }

    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        if let Some(c1) = constant_input_value(component_stack, self.input1_index) {
            if matches!(self.data.operation, BinaryOperation::Mul) && c1 == 0.0 {
                buffer.fill(0.0);
                return;
            }
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.input2_index],
                buffer,
                volume,
            );
            apply_binary_const_lhs(self.data.operation, c1, buffer);
            return;
        }

        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input1_index],
            buffer,
            volume,
        );

        if let Some(c2) = constant_input_value(component_stack, self.input2_index) {
            apply_binary_const_rhs(self.data.operation, buffer, c2);
            return;
        }

        match self.data.operation {
            BinaryOperation::Mul => {
                if buffer.iter().all(|&v| v == 0.0) {
                    buffer.fill(0.0);
                    return;
                }
            }
            BinaryOperation::Min => {
                let input2_min = component_stack[self.input2_index].min();
                if buffer.iter().all(|&v| v < input2_min) {
                    return;
                }
            }
            BinaryOperation::Max => {
                let input2_max = component_stack[self.input2_index].max();
                if buffer.iter().all(|&v| v > input2_max) {
                    return;
                }
            }
            _ => {}
        }
        let mut input2 = DensityBuffer::acquire(volume);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.input2_index],
            &mut input2,
            volume,
        );
        match self.data.operation {
            BinaryOperation::Add => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value += input2;
                }
            }
            BinaryOperation::Sub => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value -= input2;
                }
            }
            BinaryOperation::Mul => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value *= input2;
                }
            }
            BinaryOperation::Div => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value /= input2;
                }
            }
            BinaryOperation::Min => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value = value.min(input2);
                }
            }
            BinaryOperation::Max => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value = value.max(input2);
                }
            }
            BinaryOperation::Pow => {
                for (value, &input2) in buffer.iter_mut().zip(input2.iter()) {
                    *value = f64::from(*value).powf(f64::from(input2)) as f32;
                }
            }
        }
    }
}

impl Binary {
    pub const fn new(
        input1_index: usize,
        input2_index: usize,
        min_value: f32,
        max_value: f32,
        data: &'static BinaryData,
    ) -> Self {
        Self {
            input1_index,
            input2_index,
            min_value,
            max_value,
            data,
        }
    }
}

pub struct Unary {
    pub(crate) input_index: usize,
    min_value: f32,
    max_value: f32,
    pub(crate) data: &'static UnaryData,
}

impl NoiseFunctionComponentRange for Unary {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Unary {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input_density = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );
        self.data.apply_density(input_density)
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
        match self.data.operation {
            UnaryOperation::Abs => {
                for value in buffer.iter_mut() {
                    *value = value.abs();
                }
            }
            UnaryOperation::Square => {
                for value in buffer.iter_mut() {
                    let d = *value;
                    *value = d * d;
                }
            }
            UnaryOperation::Cube => {
                for value in buffer.iter_mut() {
                    let d = *value;
                    *value = d * d * d;
                }
            }
            UnaryOperation::HalfNegative => {
                for value in buffer.iter_mut() {
                    let d = *value;
                    *value = if d > 0.0 { d } else { d * 0.5 };
                }
            }
            UnaryOperation::QuarterNegative => {
                for value in buffer.iter_mut() {
                    let d = *value;
                    *value = if d > 0.0 { d } else { d * 0.25 };
                }
            }
            UnaryOperation::Squeeze => {
                for value in buffer.iter_mut() {
                    let clamped = value.clamp(-1.0, 1.0);
                    *value = clamped / 2.0 - clamped * clamped * clamped / 24.0;
                }
            }
            UnaryOperation::Invert => {
                for value in buffer.iter_mut() {
                    let d = *value;
                    *value = if d == 0.0 { f32::INFINITY } else { 1.0 / d };
                }
            }
            UnaryOperation::Negate => {
                for value in buffer.iter_mut() {
                    *value = -*value;
                }
            }
            UnaryOperation::Sqrt => {
                for value in buffer.iter_mut() {
                    *value = value.sqrt();
                }
            }
            UnaryOperation::Log => {
                for value in buffer.iter_mut() {
                    *value = value.ln();
                }
            }
            UnaryOperation::Sign => {
                for value in buffer.iter_mut() {
                    let d = *value;
                    *value = if d > 0.0 {
                        1.0
                    } else if d < 0.0 {
                        -1.0
                    } else {
                        0.0
                    };
                }
            }
        }
    }
}

impl Unary {
    pub const fn new(
        input_index: usize,
        min_value: f32,
        max_value: f32,
        data: &'static UnaryData,
    ) -> Self {
        Self {
            input_index,
            min_value,
            max_value,
            data,
        }
    }
}

pub struct Clamp {
    pub(crate) input_index: usize,
    pub(crate) data: &'static ClampData,
}

impl Clamp {
    pub const fn new(input_index: usize, data: &'static ClampData) -> Self {
        Self { input_index, data }
    }
}

impl NoiseFunctionComponentRange for Clamp {
    #[inline]
    fn min(&self) -> f32 {
        self.data.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.data.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Clamp {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input_density = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );
        self.data.apply_density(input_density)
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
        let min = self.data.min_value;
        let max = self.data.max_value;
        for value in buffer.iter_mut() {
            *value = value.clamp(min, max);
        }
    }
}

pub struct Lerp {
    pub(crate) alpha_index: usize,
    pub(crate) first_index: usize,
    pub(crate) second_index: usize,
    min_value: f32,
    max_value: f32,
}

impl Lerp {
    pub const fn new(
        alpha_index: usize,
        first_index: usize,
        second_index: usize,
        min_value: f32,
        max_value: f32,
    ) -> Self {
        Self {
            alpha_index,
            first_index,
            second_index,
            min_value,
            max_value,
        }
    }
}

impl NoiseFunctionComponentRange for Lerp {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Lerp {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let alpha = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.alpha_index],
            pos,
        );
        if alpha == 0.0 {
            return ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=self.first_index],
                pos,
            );
        }
        if alpha == 1.0 {
            return ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=self.second_index],
                pos,
            );
        }
        let first = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.first_index],
            pos,
        );
        let second = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.second_index],
            pos,
        );
        first + alpha * (second - first)
    }

    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.alpha_index],
            buffer,
            volume,
        );
        let mut all_zero = true;
        let mut all_one = true;
        for &alpha in buffer.iter() {
            if alpha != 0.0 {
                all_zero = false;
            }
            if alpha != 1.0 {
                all_one = false;
            }
            if !all_zero && !all_one {
                break;
            }
        }
        if all_zero {
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.first_index],
                buffer,
                volume,
            );
            return;
        }
        if all_one {
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.second_index],
                buffer,
                volume,
            );
            return;
        }
        let first = sample_lerp_operand(component_stack, self.first_index, volume);
        let second = sample_lerp_operand(component_stack, self.second_index, volume);
        for (i, value) in buffer.iter_mut().enumerate() {
            let alpha = *value;
            let f = first.get(i);
            let s = second.get(i);
            *value = if alpha == 0.0 {
                f
            } else if alpha == 1.0 {
                s
            } else {
                f + alpha * (s - f)
            };
        }
    }
}

pub struct Rounding {
    pub(crate) input_index: usize,
    pub(crate) multiple_index: usize,
    min_value: f32,
    max_value: f32,
    pub(crate) data: &'static RoundingData,
}

impl Rounding {
    pub const fn new(
        input_index: usize,
        multiple_index: usize,
        min_value: f32,
        max_value: f32,
        data: &'static RoundingData,
    ) -> Self {
        Self {
            input_index,
            multiple_index,
            min_value,
            max_value,
            data,
        }
    }
}

impl NoiseFunctionComponentRange for Rounding {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

#[inline]
#[must_use]
pub fn round_to_integer(input: f32, op: RoundingOperation) -> f32 {
    match op {
        RoundingOperation::Floor => input.floor(),
        RoundingOperation::Round => (input + 0.5).floor(),
        RoundingOperation::Ceil => input.ceil(),
        RoundingOperation::Truncate => {
            if input > 0.0 {
                input.floor()
            } else {
                input.ceil()
            }
        }
    }
}

impl StaticChunkNoiseFunctionComponentImpl for Rounding {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let input = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.input_index],
            pos,
        );
        let multiple = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.multiple_index],
            pos,
        );
        if multiple == 0.0 {
            input
        } else {
            round_to_integer(input / multiple, self.data.operation) * multiple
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
        if let Some(m) = constant_input_value(component_stack, self.multiple_index) {
            if m != 0.0 {
                let inv = 1.0 / m;
                for value in buffer.iter_mut() {
                    *value = round_to_integer(*value * inv, self.data.operation) * m;
                }
            }
            return;
        }
        let mut multiple = DensityBuffer::acquire(volume);
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.multiple_index],
            &mut multiple,
            volume,
        );
        for (value, multiple) in buffer.iter_mut().zip(multiple.iter()) {
            if *multiple != 0.0 {
                *value = round_to_integer(*value / multiple, self.data.operation) * multiple;
            }
        }
    }
}

#[inline]
fn constant_input_value(stack: &[ChunkNoiseFunctionComponent], mut idx: usize) -> Option<f32> {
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

enum LerpOperand {
    Const(f32),
    Buf(DensityBuffer),
}

impl LerpOperand {
    #[inline]
    fn get(&self, index: usize) -> f32 {
        match self {
            Self::Const(c) => *c,
            Self::Buf(buf) => buf[index],
        }
    }
}

fn sample_lerp_operand(
    component_stack: &mut [ChunkNoiseFunctionComponent],
    index: usize,
    volume: &DensityVolume,
) -> LerpOperand {
    if let Some(c) = constant_input_value(component_stack, index) {
        return LerpOperand::Const(c);
    }
    let mut buf = DensityBuffer::acquire(volume);
    ChunkNoiseFunctionComponent::sample_volume_from_stack(
        &mut component_stack[..=index],
        &mut buf,
        volume,
    );
    LerpOperand::Buf(buf)
}

fn apply_binary_const_lhs(op: BinaryOperation, c1: f32, buffer: &mut [f32]) {
    match op {
        BinaryOperation::Add => {
            if c1 != 0.0 {
                for value in buffer.iter_mut() {
                    *value += c1;
                }
            }
        }
        BinaryOperation::Sub => {
            for value in buffer.iter_mut() {
                *value = c1 - *value;
            }
        }
        BinaryOperation::Mul => {
            if c1 != 1.0 {
                for value in buffer.iter_mut() {
                    *value *= c1;
                }
            }
        }
        BinaryOperation::Div => {
            for value in buffer.iter_mut() {
                *value = c1 / *value;
            }
        }
        BinaryOperation::Min => {
            for value in buffer.iter_mut() {
                *value = c1.min(*value);
            }
        }
        BinaryOperation::Max => {
            for value in buffer.iter_mut() {
                *value = c1.max(*value);
            }
        }
        BinaryOperation::Pow => {
            let c1_f64 = f64::from(c1);
            for value in buffer.iter_mut() {
                *value = c1_f64.powf(f64::from(*value)) as f32;
            }
        }
    }
}

fn apply_binary_const_rhs(op: BinaryOperation, buffer: &mut [f32], c2: f32) {
    match op {
        BinaryOperation::Add => {
            if c2 != 0.0 {
                for value in buffer.iter_mut() {
                    *value += c2;
                }
            }
        }
        BinaryOperation::Sub => {
            if c2 != 0.0 {
                for value in buffer.iter_mut() {
                    *value -= c2;
                }
            }
        }
        BinaryOperation::Mul => {
            if c2 == 0.0 {
                buffer.fill(0.0);
            } else if c2 != 1.0 {
                for value in buffer.iter_mut() {
                    *value *= c2;
                }
            }
        }
        BinaryOperation::Div => {
            if c2 != 1.0 {
                for value in buffer.iter_mut() {
                    *value /= c2;
                }
            }
        }
        BinaryOperation::Min => {
            for value in buffer.iter_mut() {
                *value = value.min(c2);
            }
        }
        BinaryOperation::Max => {
            for value in buffer.iter_mut() {
                *value = value.max(c2);
            }
        }
        BinaryOperation::Pow => {
            if c2 != 1.0 {
                let c2_f64 = f64::from(c2);
                for value in buffer.iter_mut() {
                    *value = f64::from(*value).powf(c2_f64) as f32;
                }
            }
        }
    }
}
