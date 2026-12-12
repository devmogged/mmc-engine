use pumpkin_data::noise_router::FindTopSurfaceData;
use pumpkin_util::math::vector3::Vector3;

use crate::generation::noise::router::{
    chunk_noise_router::{ChunkNoiseFunctionComponent, StaticChunkNoiseFunctionComponentImpl},
    density_function::NoiseFunctionComponentRange,
    density_volume::{DensityBuffer, DensityVolume},
};

pub struct FindTopSurface {
    density_index: usize,
    upper_bound_index: usize,
    min_value: f32,
    max_value: f32,
    data: &'static FindTopSurfaceData,
}

impl FindTopSurface {
    #[must_use]
    pub const fn new(
        density_index: usize,
        upper_bound_index: usize,
        min_value: f32,
        max_value: f32,
        data: &'static FindTopSurfaceData,
    ) -> Self {
        Self {
            density_index,
            upper_bound_index,
            min_value,
            max_value,
            data,
        }
    }

    #[must_use]
    pub const fn density_index(&self) -> usize {
        self.density_index
    }

    #[must_use]
    pub const fn upper_bound_index(&self) -> usize {
        self.upper_bound_index
    }

    #[must_use]
    pub const fn cell_height(&self) -> i32 {
        self.data.cell_height
    }

    #[must_use]
    pub const fn lower_bound(&self) -> i32 {
        self.data.lower_bound
    }
}

impl NoiseFunctionComponentRange for FindTopSurface {
    #[inline]
    fn min(&self) -> f32 {
        self.min_value
    }

    #[inline]
    fn max(&self) -> f32 {
        self.max_value
    }
}

impl StaticChunkNoiseFunctionComponentImpl for FindTopSurface {
    fn sample(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        pos: &Vector3<i32>,
    ) -> f32 {
        let upper = ChunkNoiseFunctionComponent::sample_from_stack(
            &mut component_stack[..=self.upper_bound_index],
            &Vector3::new(pos.x, 0, pos.z),
        );
        self.find_surface_from(component_stack, pos.x, pos.z, upper)
    }

    fn sample_volume(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        if volume.size_y != 1 || volume.min_block_y != 0 {
            let column_volume = DensityVolume::new(
                volume.size_x,
                1,
                volume.size_z,
                volume.min_block_x,
                0,
                volume.min_block_z,
                volume.step_block_x,
                volume.step_block_y,
                volume.step_block_z,
            );
            let cols = volume.size_x * volume.size_z;
            let mut stack_cols = [0.0f32; 256];
            let mut heap_cols;
            let columns: &mut [f32] = if cols <= stack_cols.len() {
                &mut stack_cols[..cols]
            } else {
                heap_cols = DensityBuffer::acquire(&column_volume);
                &mut heap_cols
            };
            self.sample_volume(component_stack, columns, &column_volume);
            let size_y = volume.size_y;
            for (col, &value) in columns.iter().enumerate() {
                let start = col * size_y;
                buffer[start..start + size_y].fill(value);
            }
            return;
        }
        ChunkNoiseFunctionComponent::sample_volume_from_stack(
            &mut component_stack[..=self.upper_bound_index],
            buffer,
            volume,
        );
        let cols = volume.size_x * volume.size_z;
        if cols <= 1 || self.data.cell_height <= 0 {
            let mut index = 0;
            for z in 0..volume.size_z {
                let block_z = volume.block_z(z);
                for x in 0..volume.size_x {
                    let block_x = volume.block_x(x);
                    buffer[index] =
                        self.find_surface_from(component_stack, block_x, block_z, buffer[index]);
                    index += 1;
                }
            }
            return;
        }
        self.sample_columns_banded(component_stack, buffer, volume);
    }
}

impl FindTopSurface {
    fn sample_columns_banded(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        buffer: &mut [f32],
        volume: &DensityVolume,
    ) {
        const BAND_STEPS: i32 = 8;

        let cell_height = self.data.cell_height;
        let lower_bound = self.data.lower_bound;
        let lower_f32 = lower_bound as f32;
        let rem = lower_bound.rem_euclid(cell_height);
        let min_checked_y = if rem == 0 {
            lower_bound
        } else {
            lower_bound + (cell_height - rem)
        };

        let cols = volume.size_x * volume.size_z;
        let mut stack_top_ys = [i32::MIN; 256];
        let mut heap_top_ys = Vec::new();
        let top_ys: &mut [i32] = if cols <= stack_top_ys.len() {
            &mut stack_top_ys[..cols]
        } else {
            heap_top_ys.resize(cols, i32::MIN);
            &mut heap_top_ys
        };

        let mut remaining = 0usize;
        let mut band_max_y = i32::MIN;
        for col in 0..cols {
            let top_y = (buffer[col] / cell_height as f32).floor() as i32 * cell_height;
            if top_y <= lower_bound {
                buffer[col] = lower_f32;
                top_ys[col] = i32::MIN;
            } else {
                top_ys[col] = top_y;
                remaining += 1;
                if top_y > band_max_y {
                    band_max_y = top_y;
                }
            }
        }

        while remaining > 0 && band_max_y >= min_checked_y {
            let max_steps = (band_max_y - min_checked_y) / cell_height + 1;
            let steps = max_steps.min(BAND_STEPS);
            let band_min_y = band_max_y - (steps - 1) * cell_height;
            let size_y = steps as usize;
            let band_volume = DensityVolume::new(
                volume.size_x,
                size_y,
                volume.size_z,
                volume.min_block_x,
                band_min_y,
                volume.min_block_z,
                volume.step_block_x,
                cell_height,
                volume.step_block_z,
            );
            let mut band_buf = DensityBuffer::acquire(&band_volume);
            ChunkNoiseFunctionComponent::sample_volume_from_stack(
                &mut component_stack[..=self.density_index],
                &mut band_buf,
                &band_volume,
            );

            let mut next_max_y = i32::MIN;
            for (col, top_y) in top_ys.iter_mut().enumerate() {
                if *top_y == i32::MIN {
                    continue;
                }
                if *top_y >= band_min_y {
                    let start_y_idx = ((*top_y).min(band_max_y) - band_min_y) / cell_height;
                    let base = col * size_y;
                    let mut found = false;
                    for y_idx in (0..=start_y_idx as usize).rev() {
                        if band_buf[base + y_idx] > 0.0 {
                            buffer[col] = (band_min_y + y_idx as i32 * cell_height) as f32;
                            *top_y = i32::MIN;
                            remaining -= 1;
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        let next_y = band_min_y - cell_height;
                        if next_y < min_checked_y {
                            buffer[col] = lower_f32;
                            *top_y = i32::MIN;
                            remaining -= 1;
                        } else {
                            *top_y = next_y;
                            if next_y > next_max_y {
                                next_max_y = next_y;
                            }
                        }
                    }
                } else if *top_y > next_max_y {
                    next_max_y = *top_y;
                }
            }
            band_max_y = next_max_y;
        }

        if remaining > 0 {
            for (col, &top_y) in top_ys.iter().enumerate() {
                if top_y != i32::MIN {
                    buffer[col] = lower_f32;
                }
            }
        }
    }
}

impl FindTopSurface {
    fn find_surface_from(
        &self,
        component_stack: &mut [ChunkNoiseFunctionComponent],
        x: i32,
        z: i32,
        upper: f32,
    ) -> f32 {
        let cell_height = self.data.cell_height;
        let lower_bound = self.data.lower_bound;

        let top_y = (upper / cell_height as f32).floor() as i32 * cell_height;

        if top_y <= lower_bound {
            return lower_bound as f32;
        }

        let mut y = top_y;
        while y >= lower_bound {
            let sample_pos = Vector3::new(x, y, z);
            let density = ChunkNoiseFunctionComponent::sample_from_stack(
                &mut component_stack[..=self.density_index],
                &sample_pos,
            );
            if density > 0.0 {
                return y as f32;
            }
            y -= cell_height;
        }

        lower_bound as f32
    }
}
