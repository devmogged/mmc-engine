use pumpkin_data::noise_router::{Axis, SplinePoint, SplineRepr};
use pumpkin_util::math::vector3::Vector3;

use crate::generation::noise::router::{
    chunk_noise_router::{ChunkNoiseFunctionComponent, StaticChunkNoiseFunctionComponentImpl},
    density_volume::{DensityBuffer, DensityVolume},
    proto_noise_router::{
        DependentProtoNoiseFunctionComponent, IndependentProtoNoiseFunctionComponent,
        ProtoNoiseFunctionComponent,
    },
};

use super::NoiseFunctionComponentRange;

const fn sample_outside_range(
    point: &SplinePoint,
    sample_location: f32,
    last_known_sample: f32,
) -> f32 {
    if point.derivative == 0f32 {
        last_known_sample
    } else {
        point.derivative * (sample_location - point.location) + last_known_sample
    }
}

fn calculate_min_and_max(
    spline: &SplineRepr,
    component_stack: &[ProtoNoiseFunctionComponent],
) -> (f32, f32) {
    match spline {
        SplineRepr::Fixed { value } => (*value, *value),
        SplineRepr::Standard {
            location_function_index,
            points,
        } => {
            let mut min = f32::INFINITY;
            let mut max = f32::NEG_INFINITY;

            let input_function = &component_stack[*location_function_index];
            let input_max = input_function.max();
            let input_min = input_function.min();

            let Some(first_point) = points.first() else {
                return (0.0, 0.0);
            };
            if input_min < first_point.location {
                let (point_min, point_max) =
                    calculate_min_and_max(first_point.value, component_stack);
                let sample_min = sample_outside_range(first_point, input_min, point_min);
                let sample_max = sample_outside_range(first_point, input_min, point_max);

                min = min.min(sample_min.min(sample_max));
                max = max.max(sample_min.max(sample_max));
            }

            let Some(last_point) = points.last() else {
                return (min, max);
            };
            if input_max > last_point.location {
                let (point_min, point_max) =
                    calculate_min_and_max(last_point.value, component_stack);
                let sample_min = sample_outside_range(last_point, input_max, point_min);
                let sample_max = sample_outside_range(last_point, input_max, point_max);

                min = min.min(sample_min.min(sample_max));
                max = max.max(sample_min.max(sample_max));
            }

            for point in *points {
                let (point_min, point_max) = calculate_min_and_max(point.value, component_stack);
                min = min.min(point_min);
                max = max.max(point_max);
            }

            for window in points.windows(2) {
                let point_1 = &window[0];
                let point_2 = &window[1];

                if point_1.derivative != 0.0 || point_2.derivative != 0.0 {
                    let location_delta = point_2.location - point_1.location;

                    let (point_1_min, point_1_max) =
                        calculate_min_and_max(point_1.value, component_stack);
                    let (point_2_min, point_2_max) =
                        calculate_min_and_max(point_2.value, component_stack);

                    let point_1_partial = point_1.derivative * location_delta;
                    let point_2_partial = point_2.derivative * location_delta;

                    let points_min = point_1_min.min(point_2_min);
                    let points_max = point_1_max.max(point_2_max);

                    let z = point_1_partial - point_2_max + point_1_min;
                    let aa = point_1_partial - point_2_min + point_1_max;
                    let ab = -point_2_partial + point_2_min - point_1_max;
                    let ac = -point_2_partial + point_2_max - point_1_max;

                    let ad = z.min(ab);
                    let ae = aa.max(ac);

                    min = min.min(points_min + 0.25 * ad);
                    max = max.max(points_max + 0.25 * ae);
                }
            }

            (min, max)
        }
    }
}

#[inline]
fn first_greater_location(points: &[SplinePoint], location: f32) -> usize {
    // The datapack codec preserves file order. Match Mth.binarySearch even for unsorted points.
    let mut start = 0;
    let mut len = points.len();
    while len > 0 {
        let half = len / 2;
        let middle = start + half;
        if location < points[middle].location {
            len = half;
        } else {
            start = middle + 1;
            len -= half + 1;
        }
    }
    start
}

#[inline]
fn sample_spline_with<const ORDERED: bool>(
    spline: &SplineRepr,
    location_of: &mut impl FnMut(usize) -> f32,
) -> f32 {
    match spline {
        SplineRepr::Fixed { value } => *value,
        SplineRepr::Standard {
            location_function_index,
            points,
        } => {
            let location = location_of(*location_function_index);

            let n = points.len();
            let index_greater_than_x = if ORDERED {
                points.partition_point(|point| location >= point.location)
            } else {
                first_greater_location(points, location)
            };

            if index_greater_than_x == 0 {
                let point = &points[0];
                let val = sample_spline_with::<ORDERED>(point.value, location_of);
                return sample_outside_range(point, location, val);
            }

            if index_greater_than_x == n {
                let point = &points[n - 1];
                let val = sample_spline_with::<ORDERED>(point.value, location_of);
                return sample_outside_range(point, location, val);
            }

            let previous = &points[index_greater_than_x - 1];
            let current = &points[index_greater_than_x];

            let start_x = previous.location;
            let end_x = current.location;

            let start_value = sample_spline_with::<ORDERED>(previous.value, location_of);
            let end_value = sample_spline_with::<ORDERED>(current.value, location_of);

            let start_derivative = previous.derivative;
            let end_derivative = current.derivative;

            let t = (location - start_x) / (end_x - start_x);

            let h00 = (1.0 + 2.0 * t) * (1.0 - t) * (1.0 - t);
            let h10 = t * (1.0 - t) * (1.0 - t);
            let h01 = t * t * (3.0 - 2.0 * t);
            let h11 = t * t * (t - 1.0);

            h00.mul_add(
                start_value,
                h10.mul_add(
                    start_derivative * (end_x - start_x),
                    h01.mul_add(end_value, h11 * (end_derivative * (end_x - start_x))),
                ),
            )
        }
    }
}

fn locations_are_ordered(spline: &SplineRepr) -> bool {
    match spline {
        SplineRepr::Fixed { .. } => true,
        SplineRepr::Standard { points, .. } => {
            points
                .windows(2)
                .all(|pair| pair[0].location <= pair[1].location)
                && points
                    .iter()
                    .all(|point| locations_are_ordered(point.value))
        }
    }
}

pub(crate) const fn proto_is_y_invariant(
    component_stack: &[ProtoNoiseFunctionComponent],
    index: usize,
) -> bool {
    match &component_stack[index] {
        ProtoNoiseFunctionComponent::Independent(ind) => match ind {
            IndependentProtoNoiseFunctionComponent::Constant(_)
            | IndependentProtoNoiseFunctionComponent::ShiftA(_)
            | IndependentProtoNoiseFunctionComponent::ShiftB(_)
            | IndependentProtoNoiseFunctionComponent::EndIsland(_) => true,
            IndependentProtoNoiseFunctionComponent::Noise(n) => n.is_y_invariant(),
            _ => false,
        },
        ProtoNoiseFunctionComponent::Wrapper(w) => {
            proto_is_y_invariant(component_stack, w.input_index)
        }
        ProtoNoiseFunctionComponent::PassThrough(pt) => {
            proto_is_y_invariant(component_stack, pt.input_index())
        }
        ProtoNoiseFunctionComponent::Dependent(dep) => match dep {
            DependentProtoNoiseFunctionComponent::Linear(l) => {
                proto_is_y_invariant(component_stack, l.input_index)
            }
            DependentProtoNoiseFunctionComponent::Unary(u) => {
                proto_is_y_invariant(component_stack, u.input_index)
            }
            DependentProtoNoiseFunctionComponent::Clamp(c) => {
                proto_is_y_invariant(component_stack, c.input_index)
            }
            DependentProtoNoiseFunctionComponent::Binary(b) => {
                proto_is_y_invariant(component_stack, b.input1_index)
                    && proto_is_y_invariant(component_stack, b.input2_index)
            }
            DependentProtoNoiseFunctionComponent::ShiftedNoise(s) => {
                s.y_scale_is_zero()
                    && proto_is_y_invariant(component_stack, s.input_x_index)
                    && proto_is_y_invariant(component_stack, s.input_y_index)
                    && proto_is_y_invariant(component_stack, s.input_z_index)
            }
            DependentProtoNoiseFunctionComponent::RangeChoice(r) => {
                proto_is_y_invariant(component_stack, r.input_index)
                    && proto_is_y_invariant(component_stack, r.when_in_index)
                    && proto_is_y_invariant(component_stack, r.when_out_index)
            }
            DependentProtoNoiseFunctionComponent::Spline(s) => s.is_y_invariant(),
            DependentProtoNoiseFunctionComponent::FindTopSurface(_) => true,
            DependentProtoNoiseFunctionComponent::Slice(slice) => {
                matches!(slice.axis, Axis::Y)
                    || proto_is_y_invariant(component_stack, slice.input_index)
            }
            DependentProtoNoiseFunctionComponent::Lerp(l) => {
                proto_is_y_invariant(component_stack, l.alpha_index)
                    && proto_is_y_invariant(component_stack, l.first_index)
                    && proto_is_y_invariant(component_stack, l.second_index)
            }
            DependentProtoNoiseFunctionComponent::Rounding(r) => {
                proto_is_y_invariant(component_stack, r.input_index)
                    && proto_is_y_invariant(component_stack, r.multiple_index)
            }
            DependentProtoNoiseFunctionComponent::IntervalSelect(i) => {
                if !proto_is_y_invariant(component_stack, i.input_index) {
                    return false;
                }
                let mut idx = 0;
                while idx < i.functions_indices.len() {
                    if !proto_is_y_invariant(component_stack, i.functions_indices[idx]) {
                        return false;
                    }
                    idx += 1;
                }
                true
            }
        },
        ProtoNoiseFunctionComponent::Beardifier(_) => false,
    }
}

fn spline_is_y_invariant(
    spline: &SplineRepr,
    component_stack: &[ProtoNoiseFunctionComponent],
) -> bool {
    match spline {
        SplineRepr::Fixed { .. } => true,
        SplineRepr::Standard {
            location_function_index,
            points,
        } => {
            proto_is_y_invariant(component_stack, *location_function_index)
                && points
                    .iter()
                    .all(|point| spline_is_y_invariant(point.value, component_stack))
        }
    }
}

#[derive(Clone, Copy)]
pub struct SplineFunction {
    spline: &'static SplineRepr,
    min_value: f32,
    max_value: f32,
    ordered: bool,
    y_invariant: bool,
}

impl SplineFunction {
    pub fn new(
        spline: &'static SplineRepr,
        component_stack: &[ProtoNoiseFunctionComponent],
    ) -> Self {
        let (min_value, max_value) = calculate_min_and_max(spline, component_stack);
        Self {
            spline,
            min_value,
            max_value,
            ordered: locations_are_ordered(spline),
            y_invariant: spline_is_y_invariant(spline, component_stack),
        }
    }

    #[inline]
    pub(crate) const fn is_y_invariant(&self) -> bool {
        self.y_invariant
    }
}

impl StaticChunkNoiseFunctionComponentImpl for SplineFunction {
    #[inline]
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let mut location_of = |index| {
            ChunkNoiseFunctionComponent::sample_from_stack(&mut component_stack[..=index], pos)
        };
        if self.ordered {
            sample_spline_with::<true>(self.spline, &mut location_of)
        } else {
            sample_spline_with::<false>(self.spline, &mut location_of)
        }
    }

    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        if self.ordered {
            self.sample_volume_with::<true>(component_stack, buffer, volume);
        } else {
            self.sample_volume_with::<false>(component_stack, buffer, volume);
        }
    }
}

impl SplineFunction {
    fn sample_volume_2d_with<const ORDERED: bool>(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        let volume_2d = DensityVolume::new(
            volume.size_x,
            1,
            volume.size_z,
            volume.min_block_x,
            volume.min_block_y,
            volume.min_block_z,
            volume.step_block_x,
            volume.step_block_y,
            volume.step_block_z,
        );
        let size_y = volume.size_y;
        let columns = volume.size_x * volume.size_z;
        let mut coordinates: Vec<(usize, DensityBuffer)> = Vec::with_capacity(4);
        for col in 0..columns {
            let value = sample_spline_with::<ORDERED>(self.spline, &mut |location_index| {
                let position = coordinates
                    .iter()
                    .position(|(coordinate_index, _)| *coordinate_index == location_index)
                    .unwrap_or_else(|| {
                        let mut coordinate = DensityBuffer::acquire(&volume_2d);
                        ChunkNoiseFunctionComponent::sample_volume_from_stack(
                            &mut component_stack[..=location_index],
                            &mut coordinate,
                            &volume_2d,
                        );
                        coordinates.push((location_index, coordinate));
                        coordinates.len() - 1
                    });
                coordinates[position].1[col]
            });
            let start = col * size_y;
            buffer[start..start + size_y].fill(value);
        }
    }

    fn sample_volume_with<const ORDERED: bool>(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        if self.y_invariant && volume.size_y > 1 {
            self.sample_volume_2d_with::<ORDERED>(component_stack, buffer, volume);
            return;
        }
        let mut coordinates: Vec<(usize, DensityBuffer)> = Vec::with_capacity(4);
        let mut last_value = 0.0f32;
        for (index, value) in buffer.iter_mut().enumerate() {
            if index > 0
                && coordinates
                    .iter()
                    .all(|(_, coord)| coord[index].to_bits() == coord[index - 1].to_bits())
            {
                *value = last_value;
                continue;
            }
            last_value = sample_spline_with::<ORDERED>(self.spline, &mut |location_index| {
                let position = coordinates
                    .iter()
                    .position(|(coordinate_index, _)| *coordinate_index == location_index)
                    .unwrap_or_else(|| {
                        let mut coordinate = DensityBuffer::acquire(volume);
                        ChunkNoiseFunctionComponent::sample_volume_from_stack(
                            &mut component_stack[..=location_index],
                            &mut coordinate,
                            volume,
                        );
                        coordinates.push((location_index, coordinate));
                        coordinates.len() - 1
                    });
                coordinates[position].1[index]
            });
            *value = last_value;
        }
    }
}

impl NoiseFunctionComponentRange for SplineFunction {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}
