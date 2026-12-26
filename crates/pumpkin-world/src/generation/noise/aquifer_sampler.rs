use pumpkin_data::{Block, BlockState, noise_settings::NoiseSettings};
use pumpkin_util::{
    math::{clamped_map, floor_div, vector3::Vector3},
    random::{RandomImpl, xoroshiro128::XoroshiroSplitter},
};

use crate::generation::{
    GlobalRandomConfig,
    noise::{
        LAVA_BLOCK, WATER_BLOCK,
        router::{
            chunk_noise_router::ChunkNoiseRouter,
            proto_noise_router::{ProtoNoiseRouter, ProtoNoiseRouters},
            surface_height_sampler::SurfaceHeightEstimateSampler,
        },
    },
    positions::{MIN_HEIGHT_CELL, chunk_pos},
    proto_chunk::StandardChunkFluidLevelSampler,
    section_coords,
};

#[derive(Clone, Copy)]
pub struct FluidLevel {
    max_y: i32,
    block: &'static Block,
}

impl FluidLevel {
    #[must_use]
    pub const fn new(max_y: i32, block: &'static Block) -> Self {
        Self { max_y, block }
    }

    #[must_use]
    pub const fn max_y_exclusive(&self) -> i32 {
        self.max_y
    }

    #[must_use]
    pub(crate) const fn get_block(&self, y: i32) -> &'static Block {
        if y < self.max_y {
            self.block
        } else {
            &Block::AIR
        }
    }
}

pub trait FluidLevelSamplerImpl {
    fn get_fluid_level(&self, x: i32, y: i32, z: i32) -> &FluidLevel;
}

pub enum AquiferSampler {
    SeaLevel(SeaLevelAquiferSampler),
    Aquifer(WorldAquiferSampler),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CarverAquiferResult {
    pub state: Option<&'static BlockState>,
    pub should_schedule_fluid_update: bool,
}

pub struct CarverAquiferSampler<'a> {
    aquifer: WorldAquiferSampler,
    base_router: &'a ProtoNoiseRouter,
    router: Option<ChunkNoiseRouter<'a>>,
    height_estimator: Option<SurfaceHeightEstimateSampler<'a>>,
}

impl<'a> CarverAquiferSampler<'a> {
    #[must_use]
    pub fn new(
        chunk_x: i32,
        chunk_z: i32,
        base_router: &'a ProtoNoiseRouters,
        random_config: &GlobalRandomConfig,
        settings: &NoiseSettings,
    ) -> Self {
        let shape = &settings.shape;
        let surface_config =
            super::router::surface_height_sampler::SurfaceHeightSamplerBuilderOptions::new(
                shape.min_y as i32,
                shape.max_y() as i32,
                shape.vertical_cell_block_count() as usize,
            );
        let fluid_level = StandardChunkFluidLevelSampler::new(
            FluidLevel::new(
                settings.sea_level,
                Block::from_state_id(settings.default_fluid.id),
            ),
            FluidLevel::new(-54, &Block::LAVA),
        );

        Self {
            aquifer: WorldAquiferSampler::new(
                chunk_x,
                chunk_z,
                &random_config.aquifer_random_deriver,
                shape.min_y,
                shape.height,
                fluid_level,
            ),
            base_router: &base_router.noise,
            router: None,
            height_estimator: Some(SurfaceHeightEstimateSampler::generate(
                &base_router.surface_estimator,
                &surface_config,
            )),
        }
    }

    #[must_use]
    pub fn new_for_carving(
        chunk_x: i32,
        chunk_z: i32,
        base_router: &'a ProtoNoiseRouters,
        random_config: &GlobalRandomConfig,
        settings: &NoiseSettings,
        existing_aquifer: Option<Box<WorldAquiferSampler>>,
    ) -> Self {
        let shape = &settings.shape;
        let aquifer = existing_aquifer.map_or_else(
            || {
                let fluid_level = StandardChunkFluidLevelSampler::new(
                    FluidLevel::new(
                        settings.sea_level,
                        Block::from_state_id(settings.default_fluid.id),
                    ),
                    FluidLevel::new(-54, &Block::LAVA),
                );
                WorldAquiferSampler::new(
                    chunk_x,
                    chunk_z,
                    &random_config.aquifer_random_deriver,
                    shape.min_y,
                    shape.height,
                    fluid_level,
                )
            },
            |boxed| *boxed,
        );

        Self {
            aquifer,
            base_router: &base_router.noise,
            router: None,
            height_estimator: None,
        }
    }

    pub fn compute(&mut self, pos: &Vector3<i32>, density: f32) -> CarverAquiferResult {
        let Some(height_estimator) = self.height_estimator.as_mut() else {
            return CarverAquiferResult {
                state: None,
                should_schedule_fluid_update: false,
            };
        };
        let router = self
            .router
            .get_or_insert_with(|| ChunkNoiseRouter::generate_aquifer(self.base_router));
        let (state, should_schedule_fluid_update) =
            self.aquifer
                .apply_internal(router, pos, height_estimator, density);

        CarverAquiferResult {
            state,
            should_schedule_fluid_update,
        }
    }

    pub fn compute_with_estimator(
        &mut self,
        pos: &Vector3<i32>,
        density: f32,
        height_estimator: &mut SurfaceHeightEstimateSampler<'a>,
    ) -> CarverAquiferResult {
        let router = self
            .router
            .get_or_insert_with(|| ChunkNoiseRouter::generate_aquifer(self.base_router));
        let (state, should_schedule_fluid_update) =
            self.aquifer
                .apply_internal(router, pos, height_estimator, density);

        CarverAquiferResult {
            state,
            should_schedule_fluid_update,
        }
    }
}

macro_rules! packed_position_index {
    ($local_x:expr,$local_y:expr,$local_z:expr,$dim_y:expr,$dim_z:expr) => {
        ($local_x * $dim_z + $local_z) * $dim_y + $local_y
    };
}

macro_rules! local_xz {
    ($xz:expr) => {
        floor_div($xz, 16)
    };
}

macro_rules! local_y {
    ($y:expr) => {
        floor_div($y, 12)
    };
}

macro_rules! from_grid_xz {
    ($grid:expr, $offset:expr) => {
        ($grid << 4) + $offset
    };
}

macro_rules! from_grid_y {
    ($grid:expr, $offset:expr) => {
        $grid * 12 + $offset
    };
}

#[derive(Clone)]
#[repr(align(32))]
struct AquiferCellCache {
    px: [i32; 16],
    py: [i32; 16],
    pz: [i32; 16],
    xz_dist2: [i32; 16],
    indices: [usize; 12],
    cell: (i32, i32, i32),
    xz_pos: (i32, i32),
    valid: bool,
}

impl AquiferCellCache {
    const fn new() -> Self {
        Self {
            px: [0; 16],
            py: [0; 16],
            pz: [0; 16],
            xz_dist2: [0; 16],
            indices: [0; 12],
            cell: (i32::MIN, i32::MIN, i32::MIN),
            xz_pos: (i32::MIN, i32::MIN),
            valid: false,
        }
    }
}

struct AquiferScratch {
    levels: Vec<Option<FluidLevel>>,
    pos_x: Vec<i32>,
    pos_y: Vec<i32>,
    pos_z: Vec<i32>,
    cell_cache: Box<AquiferCellCache>,
}

thread_local! {
    static AQUIFER_SCRATCH: std::cell::RefCell<Option<AquiferScratch>> =
        const { std::cell::RefCell::new(None) };
}

/// Releases the pooled aquifer scratch buffers cached on the calling thread.
pub(crate) fn clear_thread_local_aquifer_scratch() {
    let _ = AQUIFER_SCRATCH.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = None;
        }
    });
}

#[derive(Clone)]
pub struct WorldAquiferSampler {
    fluid_level_sampler: StandardChunkFluidLevelSampler,
    start_x: i32,
    start_y: i32,
    start_z: i32,
    size_y: usize,
    size_z: usize,
    levels: Vec<Option<FluidLevel>>,
    pos_x: Vec<i32>,
    pos_y: Vec<i32>,
    pos_z: Vec<i32>,
    surface_level_sample_min_x: i32,
    surface_level_sample_min_z: i32,
    surface_level_sample_max_x: i32,
    surface_level_sample_max_z: i32,
    skip_sampling_above_y: Option<i32>,
    cell_cache: Box<AquiferCellCache>,
    #[cfg(target_arch = "x86_64")]
    has_avx2: bool,
}

impl Drop for WorldAquiferSampler {
    fn drop(&mut self) {
        let levels = std::mem::take(&mut self.levels);
        let pos_x = std::mem::take(&mut self.pos_x);
        let pos_y = std::mem::take(&mut self.pos_y);
        let pos_z = std::mem::take(&mut self.pos_z);
        if levels.capacity() == 0 {
            return;
        }
        let mut cell_cache =
            std::mem::replace(&mut self.cell_cache, Box::new(AquiferCellCache::new()));
        cell_cache.valid = false;
        let _ = AQUIFER_SCRATCH.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                *slot = Some(AquiferScratch {
                    levels,
                    pos_x,
                    pos_y,
                    pos_z,
                    cell_cache,
                });
            }
        });
    }
}

impl WorldAquiferSampler {
    const CHUNK_POS_OFFSETS: [(i8, i8); 13] = [
        (0, 0),
        (-2, -1),
        (-1, -1),
        (0, -1),
        (1, -1),
        (-3, 0),
        (-2, 0),
        (-1, 0),
        (1, 0),
        (-2, 1),
        (-1, 1),
        (0, 1),
        (1, 1),
    ];

    #[must_use]
    pub fn new(
        chunk_x: i32,
        chunk_z: i32,
        random_deriver: &XoroshiroSplitter,
        minimum_y: i8,
        height: u16,
        fluid_level: StandardChunkFluidLevelSampler,
    ) -> Self {
        let start_x = local_xz!(chunk_pos::start_block_x(chunk_x)) - 1;
        let end_x = local_xz!(chunk_pos::end_block_x(chunk_x)) + 1;
        let size_x = (end_x - start_x) as usize + 1;

        let start_y = local_y!(minimum_y) - 1;
        let end_y = local_y!(minimum_y as i32 + height as i32) + 1;
        let size_y = (end_y - start_y as i32) as usize + 1;

        let start_z = local_xz!(chunk_pos::start_block_z(chunk_z)) - 1;
        let end_z = local_xz!(chunk_pos::end_block_z(chunk_z)) + 1;
        let size_z = (end_z - start_z) as usize + 1;

        let surface_level_sample_min_x = from_grid_xz!(start_x, 0);
        let surface_level_sample_min_z = from_grid_xz!(start_z, 0);
        let surface_level_sample_max_x = from_grid_xz!(end_x, 9);
        let surface_level_sample_max_z = from_grid_xz!(end_z, 9);

        let cache_size = size_x * size_y * size_z;

        let mut scratch = AQUIFER_SCRATCH
            .with(|cell| cell.borrow_mut().take())
            .unwrap_or_else(|| AquiferScratch {
                levels: Vec::with_capacity(cache_size),
                pos_x: Vec::with_capacity(cache_size),
                pos_y: Vec::with_capacity(cache_size),
                pos_z: Vec::with_capacity(cache_size),
                cell_cache: Box::new(AquiferCellCache::new()),
            });
        scratch.levels.clear();
        scratch.levels.resize(cache_size, None);
        scratch.pos_x.clear();
        scratch.pos_x.resize(cache_size, 0);
        scratch.pos_y.clear();
        scratch.pos_y.resize(cache_size, 0);
        scratch.pos_z.clear();
        scratch.pos_z.resize(cache_size, 0);
        scratch.cell_cache.valid = false;
        let mut pos_x = scratch.pos_x;
        let mut pos_y = scratch.pos_y;
        let mut pos_z = scratch.pos_z;

        for offset_x in 0..size_x {
            for offset_y in 0..size_y {
                for offset_z in 0..size_z {
                    let x = start_x + offset_x as i32;
                    let y = start_y as i32 + offset_y as i32;
                    let z = start_z + offset_z as i32;

                    let mut random = random_deriver.split_pos(x, y, z);
                    let rand_x = x * 16 + random.next_bounded_i32(10);
                    let rand_y = y * 12 + random.next_bounded_i32(9);
                    let rand_z = z * 16 + random.next_bounded_i32(10);

                    let index =
                        packed_position_index!(offset_x, offset_y, offset_z, size_y, size_z);
                    pos_x[index] = rand_x;
                    pos_y[index] = rand_y;
                    pos_z[index] = rand_z;
                }
            }
        }

        Self {
            fluid_level_sampler: fluid_level,
            start_x,
            start_y: start_y as i32,
            start_z,
            size_y,
            size_z,
            levels: scratch.levels,
            pos_x,
            pos_y,
            pos_z,
            surface_level_sample_min_x,
            surface_level_sample_min_z,
            surface_level_sample_max_x,
            surface_level_sample_max_z,
            skip_sampling_above_y: None,
            cell_cache: scratch.cell_cache,
            #[cfg(target_arch = "x86_64")]
            has_avx2: std::arch::is_x86_feature_detected!("avx2"),
        }
    }

    fn skip_sampling_above_y(
        cache: &mut Option<i32>,
        surface_level_sample_min_x: i32,
        surface_level_sample_min_z: i32,
        surface_level_sample_max_x: i32,
        surface_level_sample_max_z: i32,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> i32 {
        if let Some(y) = *cache {
            return y;
        }

        let max_surface_level = height_estimator.estimate_max_height_in_grid(
            surface_level_sample_min_x,
            surface_level_sample_min_z,
            surface_level_sample_max_x,
            surface_level_sample_max_z,
        );

        let adjusted_surface_level = max_surface_level + 8;
        let skip_sampling_above_grid_y = local_y!(adjusted_surface_level + 12) + 1;
        let y = from_grid_y!(skip_sampling_above_grid_y, 11) - 1;

        *cache = Some(y);
        y
    }

    fn checked_packed_position_index(&self, x: i32, y: i32, z: i32) -> Option<usize> {
        let local_x = usize::try_from(x - self.start_x).ok()?;
        let local_y = usize::try_from(y - self.start_y).ok()?;
        let local_z = usize::try_from(z - self.start_z).ok()?;

        if local_y >= self.size_y || local_z >= self.size_z {
            return None;
        }

        let index = packed_position_index!(local_x, local_y, local_z, self.size_y, self.size_z);
        (index < self.pos_x.len()).then_some(index)
    }

    #[inline]
    fn random_indices_for_pos(&self, x: i32, y: i32, z: i32) -> Option<[usize; 12]> {
        let sy = self.size_y;
        let syz = self.size_y * self.size_z;

        let i00 = self.checked_packed_position_index(x, y - 1, z)?;
        let i01 = i00 + sy;
        let i10 = i00 + syz;
        let i11 = i10 + sy;

        if i11 + 2 >= self.pos_x.len() {
            return None;
        }

        // Java visits x, then y, then z, preferring the last candidate on ties.
        // Reverse that traversal for the strict comparisons in the insertion loop.
        Some([
            i11 + 2,
            i10 + 2,
            i11 + 1,
            i10 + 1,
            i11,
            i10,
            i01 + 2,
            i00 + 2,
            i01 + 1,
            i00 + 1,
            i01,
            i00,
        ])
    }

    #[inline]
    fn find_nearest_scalar(
        indices: &[usize; 12],
        px: &[i32; 16],
        py: &[i32; 16],
        pz: &[i32; 16],
        sample_x: i32,
        sample_y: i32,
        sample_z: i32,
    ) -> [(usize, i32); 4] {
        let mut nearest = [(0usize, i32::MAX); 4];
        // Reverse Java traversal plus strict comparisons preserves its tie ordering.
        for lane in 0..12 {
            let dx = px[lane] - sample_x;
            let dy = py[lane] - sample_y;
            let dz = pz[lane] - sample_z;
            let h = dx * dx + dy * dy + dz * dz;

            if nearest[3].1 > h {
                let idx = indices[lane];
                nearest[3] = (idx, h);
                if nearest[2].1 > h {
                    nearest[3] = nearest[2];
                    nearest[2] = (idx, h);
                }
                if nearest[1].1 > h {
                    nearest[2] = nearest[1];
                    nearest[1] = (idx, h);
                }
                if nearest[0].1 > h {
                    nearest[1] = nearest[0];
                    nearest[0] = (idx, h);
                }
            }
        }
        nearest
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn compute_xz_dist2_avx2(
        px: &[i32; 16],
        pz: &[i32; 16],
        sx: i32,
        sz: i32,
        out: &mut [i32; 16],
    ) {
        use std::arch::x86_64::{
            __m256i, _mm256_add_epi32, _mm256_loadu_si256, _mm256_mullo_epi32, _mm256_set1_epi32,
            _mm256_storeu_si256, _mm256_sub_epi32,
        };
        let vsx = _mm256_set1_epi32(sx);
        let vsz = _mm256_set1_epi32(sz);
        // SAFETY: px/pz/out are [i32; 16] (64 bytes); unaligned 32-byte loads/stores at 0 and 8 are in bounds.
        #[expect(clippy::cast_ptr_alignment)]
        unsafe {
            let px0 = _mm256_loadu_si256(px.as_ptr().cast::<__m256i>());
            let pz0 = _mm256_loadu_si256(pz.as_ptr().cast::<__m256i>());
            let px1 = _mm256_loadu_si256(px.as_ptr().add(8).cast::<__m256i>());
            let pz1 = _mm256_loadu_si256(pz.as_ptr().add(8).cast::<__m256i>());
            let dx0 = _mm256_sub_epi32(px0, vsx);
            let dz0 = _mm256_sub_epi32(pz0, vsz);
            let dx1 = _mm256_sub_epi32(px1, vsx);
            let dz1 = _mm256_sub_epi32(pz1, vsz);
            let xz0 = _mm256_add_epi32(_mm256_mullo_epi32(dx0, dx0), _mm256_mullo_epi32(dz0, dz0));
            let xz1 = _mm256_add_epi32(_mm256_mullo_epi32(dx1, dx1), _mm256_mullo_epi32(dz1, dz1));
            _mm256_storeu_si256(out.as_mut_ptr().cast::<__m256i>(), xz0);
            _mm256_storeu_si256(out.as_mut_ptr().add(8).cast::<__m256i>(), xz1);
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn find_nearest_avx2_xz(py: &[i32; 16], xz: &[i32; 16], sy_val: i32) -> [i32; 4] {
        use std::arch::x86_64::{
            __m256i, _mm_cvtsi128_si32, _mm_min_epi32, _mm_shuffle_epi32, _mm256_add_epi32,
            _mm256_blend_epi32, _mm256_blendv_epi8, _mm256_castsi256_si128, _mm256_cmpeq_epi32,
            _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_min_epi32, _mm256_mullo_epi32,
            _mm256_or_si256, _mm256_set1_epi32, _mm256_setr_epi32, _mm256_slli_epi32,
            _mm256_sub_epi32,
        };
        #[inline]
        #[target_feature(enable = "avx2")]
        fn hmin8(v: __m256i) -> i32 {
            let hi = _mm256_extracti128_si256::<1>(v);
            let lo = _mm256_castsi256_si128(v);
            let m4 = _mm_min_epi32(lo, hi);
            let m2 = _mm_min_epi32(m4, _mm_shuffle_epi32::<0b01_00_11_10>(m4));
            let m1 = _mm_min_epi32(m2, _mm_shuffle_epi32::<0b10_11_00_01>(m2));
            _mm_cvtsi128_si32(m1)
        }
        let sy = _mm256_set1_epi32(sy_val);
        // SAFETY: py/xz are [i32; 16] (64 bytes); unaligned 32-byte loads at 0 and 8 are in bounds.
        #[expect(clippy::cast_ptr_alignment)]
        let (py0, xz0, py1, xz1) = unsafe {
            (
                _mm256_loadu_si256(py.as_ptr().cast::<__m256i>()),
                _mm256_loadu_si256(xz.as_ptr().cast::<__m256i>()),
                _mm256_loadu_si256(py.as_ptr().add(8).cast::<__m256i>()),
                _mm256_loadu_si256(xz.as_ptr().add(8).cast::<__m256i>()),
            )
        };
        let dy0 = _mm256_sub_epi32(py0, sy);
        let h0 = _mm256_add_epi32(xz0, _mm256_mullo_epi32(dy0, dy0));
        let dy1 = _mm256_sub_epi32(py1, sy);
        let h1 = _mm256_add_epi32(xz1, _mm256_mullo_epi32(dy1, dy1));

        let lanes0 = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
        let lanes1 = _mm256_setr_epi32(8, 9, 10, 11, 0, 0, 0, 0);
        let max_v = _mm256_set1_epi32(i32::MAX);
        let mut k0 = _mm256_or_si256(_mm256_slli_epi32::<4>(h0), lanes0);
        let mut k1 =
            _mm256_blend_epi32::<0xF0>(_mm256_or_si256(_mm256_slli_epi32::<4>(h1), lanes1), max_v);

        let best0 = hmin8(_mm256_min_epi32(k0, k1));
        let b0 = _mm256_set1_epi32(best0);
        k0 = _mm256_blendv_epi8(k0, max_v, _mm256_cmpeq_epi32(k0, b0));
        k1 = _mm256_blendv_epi8(k1, max_v, _mm256_cmpeq_epi32(k1, b0));
        let best1 = hmin8(_mm256_min_epi32(k0, k1));
        if (best1 >> 4) - (best0 >> 4) >= 25 {
            return [best0, best1, 0, 0];
        }
        let b1 = _mm256_set1_epi32(best1);
        k0 = _mm256_blendv_epi8(k0, max_v, _mm256_cmpeq_epi32(k0, b1));
        k1 = _mm256_blendv_epi8(k1, max_v, _mm256_cmpeq_epi32(k1, b1));
        let best2 = hmin8(_mm256_min_epi32(k0, k1));
        let b2 = _mm256_set1_epi32(best2);
        k0 = _mm256_blendv_epi8(k0, max_v, _mm256_cmpeq_epi32(k0, b2));
        k1 = _mm256_blendv_epi8(k1, max_v, _mm256_cmpeq_epi32(k1, b2));
        let best3 = hmin8(_mm256_min_epi32(k0, k1));
        [best0, best1, best2, best3]
    }

    fn compute_xz_dist2_scalar(
        px: &[i32; 16],
        pz: &[i32; 16],
        sx: i32,
        sz: i32,
        out: &mut [i32; 16],
    ) {
        for i in 0..12 {
            let dx = px[i] - sx;
            let dz = pz[i] - sz;
            out[i] = dx * dx + dz * dz;
        }
    }

    fn find_nearest_scalar_xz(
        indices: &[usize; 12],
        py: &[i32; 16],
        xz: &[i32; 16],
        sy: i32,
    ) -> [(usize, i32); 4] {
        let mut best = [(0usize, i32::MAX); 4];
        for i in 0..12 {
            let dy = py[i] - sy;
            let h = xz[i] + dy * dy;
            let idx = indices[i];
            if h < best[0].1 {
                best[3] = best[2];
                best[2] = best[1];
                best[1] = best[0];
                best[0] = (idx, h);
            } else if h < best[1].1 {
                best[3] = best[2];
                best[2] = best[1];
                best[1] = (idx, h);
            } else if h < best[2].1 {
                best[3] = best[2];
                best[2] = (idx, h);
            } else if h < best[3].1 {
                best[3] = (idx, h);
            }
        }
        best
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn find_nearest_avx2(
        px: &[i32; 16],
        py: &[i32; 16],
        pz: &[i32; 16],
        sample_x: i32,
        sample_y: i32,
        sample_z: i32,
    ) -> [i32; 4] {
        use std::arch::x86_64::{
            __m256i, _mm_cvtsi128_si32, _mm_min_epi32, _mm_shuffle_epi32, _mm256_add_epi32,
            _mm256_blend_epi32, _mm256_blendv_epi8, _mm256_castsi256_si128, _mm256_cmpeq_epi32,
            _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_min_epi32, _mm256_mullo_epi32,
            _mm256_or_si256, _mm256_set1_epi32, _mm256_setr_epi32, _mm256_slli_epi32,
            _mm256_sub_epi32,
        };

        #[inline]
        #[target_feature(enable = "avx2")]
        fn hmin8(v: __m256i) -> i32 {
            let hi = _mm256_extracti128_si256::<1>(v);
            let lo = _mm256_castsi256_si128(v);
            let m4 = _mm_min_epi32(lo, hi);
            let m2 = _mm_min_epi32(m4, _mm_shuffle_epi32::<0b01_00_11_10>(m4));
            let m1 = _mm_min_epi32(m2, _mm_shuffle_epi32::<0b10_11_00_01>(m2));
            _mm_cvtsi128_si32(m1)
        }

        let sx = _mm256_set1_epi32(sample_x);
        let sy = _mm256_set1_epi32(sample_y);
        let sz = _mm256_set1_epi32(sample_z);

        // SAFETY: px/py/pz are [i32; 16] (64 bytes); unaligned 32-byte loads at 0 and 8 are in bounds.
        #[expect(clippy::cast_ptr_alignment)]
        let (px0, py0, pz0, px1, py1, pz1) = unsafe {
            (
                _mm256_loadu_si256(px.as_ptr().cast::<__m256i>()),
                _mm256_loadu_si256(py.as_ptr().cast::<__m256i>()),
                _mm256_loadu_si256(pz.as_ptr().cast::<__m256i>()),
                _mm256_loadu_si256(px.as_ptr().add(8).cast::<__m256i>()),
                _mm256_loadu_si256(py.as_ptr().add(8).cast::<__m256i>()),
                _mm256_loadu_si256(pz.as_ptr().add(8).cast::<__m256i>()),
            )
        };

        let dx0 = _mm256_sub_epi32(px0, sx);
        let dy0 = _mm256_sub_epi32(py0, sy);
        let dz0 = _mm256_sub_epi32(pz0, sz);
        let h0 = _mm256_add_epi32(
            _mm256_add_epi32(_mm256_mullo_epi32(dx0, dx0), _mm256_mullo_epi32(dy0, dy0)),
            _mm256_mullo_epi32(dz0, dz0),
        );

        let dx1 = _mm256_sub_epi32(px1, sx);
        let dy1 = _mm256_sub_epi32(py1, sy);
        let dz1 = _mm256_sub_epi32(pz1, sz);
        let h1 = _mm256_add_epi32(
            _mm256_add_epi32(_mm256_mullo_epi32(dx1, dx1), _mm256_mullo_epi32(dy1, dy1)),
            _mm256_mullo_epi32(dz1, dz1),
        );

        // Pack (h << 4) | lane so ascending order breaks ties in favor of earlier lanes,
        // matching the scalar reverse-Java strict comparison order. Max h <= 1284.
        let lanes0 = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
        let lanes1 = _mm256_setr_epi32(8, 9, 10, 11, 0, 0, 0, 0);
        let max_v = _mm256_set1_epi32(i32::MAX);

        let mut k0 = _mm256_or_si256(_mm256_slli_epi32::<4>(h0), lanes0);
        let mut k1 =
            _mm256_blend_epi32::<0xF0>(_mm256_or_si256(_mm256_slli_epi32::<4>(h1), lanes1), max_v);

        let best0 = hmin8(_mm256_min_epi32(k0, k1));
        let b0 = _mm256_set1_epi32(best0);
        k0 = _mm256_blendv_epi8(k0, max_v, _mm256_cmpeq_epi32(k0, b0));
        k1 = _mm256_blendv_epi8(k1, max_v, _mm256_cmpeq_epi32(k1, b0));

        let best1 = hmin8(_mm256_min_epi32(k0, k1));

        // Fast path: when sim12 <= 0.0 (i.e. h1 - h0 >= 25), nearest[2] and nearest[3] are unused.
        if (best1 >> 4) - (best0 >> 4) >= 25 {
            return [best0, best1, 0, 0];
        }

        let b1 = _mm256_set1_epi32(best1);
        k0 = _mm256_blendv_epi8(k0, max_v, _mm256_cmpeq_epi32(k0, b1));
        k1 = _mm256_blendv_epi8(k1, max_v, _mm256_cmpeq_epi32(k1, b1));
        let best2 = hmin8(_mm256_min_epi32(k0, k1));

        let b2 = _mm256_set1_epi32(best2);
        k0 = _mm256_blendv_epi8(k0, max_v, _mm256_cmpeq_epi32(k0, b2));
        k1 = _mm256_blendv_epi8(k1, max_v, _mm256_cmpeq_epi32(k1, b2));
        let best3 = hmin8(_mm256_min_epi32(k0, k1));

        [best0, best1, best2, best3]
    }

    #[inline]
    fn max_distance(i: i32, a: i32) -> f32 {
        1.0 - ((a - i).abs() as f32) / 25.0
    }

    fn calculate_density(
        barrier_sample: &mut Option<f32>,
        pos: &Vector3<i32>,
        router: &mut ChunkNoiseRouter,
        level_1: &FluidLevel,
        level_2: &FluidLevel,
    ) -> f32 {
        let y = pos.y;
        let block_state1 = level_1.get_block(y);
        let block_state2 = level_2.get_block(y);

        if (block_state1 != &LAVA_BLOCK || block_state2 != &WATER_BLOCK)
            && (block_state1 != &WATER_BLOCK || block_state2 != &LAVA_BLOCK)
        {
            let level_diff = (level_1.max_y - level_2.max_y).abs();
            if level_diff == 0 {
                0.0
            } else {
                let avg_level = 0.5 * (level_1.max_y + level_2.max_y) as f32;
                let scaled_level = y as f32 + 0.5 - avg_level;
                let halved_diff = level_diff as f32 / 2.0;

                let o = halved_diff - scaled_level.abs();
                let q = if scaled_level > 0.0 {
                    if o > 0.0 { o / 1.5 } else { o / 2.5 }
                } else {
                    let p = 3.0 + o;
                    if p > 0.0 { p / 3.0 } else { p / 10.0 }
                };

                let r = if (-2.0..=2.0).contains(&q) {
                    *barrier_sample.get_or_insert_with(|| router.barrier_noise(pos))
                } else {
                    0.0
                };

                2.0 * (r + q)
            }
        } else {
            2.0
        }
    }

    #[inline]
    fn get_water_level(
        &mut self,
        index: usize,
        router: &mut ChunkNoiseRouter,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> FluidLevel {
        if let Some(level) = self.levels[index] {
            return level;
        }

        let x = self.pos_x[index];
        let y = self.pos_y[index];
        let z = self.pos_z[index];
        let sampled =
            Self::get_fluid_level(&self.fluid_level_sampler, x, y, z, router, height_estimator);

        self.levels[index] = Some(sampled);
        sampled
    }

    fn get_fluid_level(
        fluid_level_sampler: &StandardChunkFluidLevelSampler,
        block_x: i32,
        block_y: i32,
        block_z: i32,
        router: &mut ChunkNoiseRouter,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> FluidLevel {
        let fluid_level = fluid_level_sampler.get_fluid_level(block_x, block_y, block_z);
        let j = block_y + 12;
        let k = block_y - 12;
        let mut bl = false;
        let mut min_surface_estimate = i32::MAX;

        for (offset_x, offset_z) in Self::CHUNK_POS_OFFSETS {
            let x = block_x + section_coords::section_to_block(offset_x as i32);
            let z = block_z + section_coords::section_to_block(offset_z as i32);

            let n = height_estimator.estimate_height(x, z);
            let o = n + 8;
            let bl2 = offset_x == 0 && offset_z == 0;

            if bl2 && k > o {
                return *fluid_level;
            }

            let bl3 = j > o;
            if bl3 || bl2 {
                let fluid_level = fluid_level_sampler.get_fluid_level(x, o, z);
                if !fluid_level.get_block(o).default_state.is_air() {
                    if bl2 {
                        bl = true;
                    }

                    if bl3 {
                        return *fluid_level;
                    }
                }
            }

            min_surface_estimate = min_surface_estimate.min(n);
        }

        let p = Self::get_fluid_block_y(
            block_x,
            block_y,
            block_z,
            fluid_level,
            min_surface_estimate,
            bl,
            router,
        );
        FluidLevel::new(
            p,
            Self::get_fluid_block_state(block_x, block_y, block_z, fluid_level, p, router),
        )
    }

    fn get_fluid_block_y(
        block_x: i32,
        block_y: i32,
        block_z: i32,
        default_level: &FluidLevel,
        surface_height_estimate: i32,
        map_y: bool,
        router: &mut ChunkNoiseRouter,
    ) -> i32 {
        let pos = Vector3::new(block_x, block_y, block_z);

        let is_deep_dark = router.erosion(&pos) < -0.225 && router.depth(&pos) > 0.9;

        let (d, e) = if is_deep_dark {
            (-1.0, -1.0)
        } else {
            let top_y = surface_height_estimate + 8 - block_y;
            let f = if map_y {
                clamped_map(top_y as f32, 0.0, 64.0, 1.0, 0.0)
            } else {
                0.0
            };

            let g = router.fluid_level_floodedness_noise(&pos).clamp(-1.0, 1.0);
            let h = pumpkin_util::math::map(f, 1.0, 0.0, -0.3, 0.8);
            let k = pumpkin_util::math::map(f, 1.0, 0.0, -0.8, 0.4);

            (g - k, g - h)
        };

        if e > 0.0 {
            default_level.max_y
        } else if d > 0.0 {
            Self::get_noise_based_fluid_level(
                block_x,
                block_y,
                block_z,
                surface_height_estimate,
                router,
            )
        } else {
            MIN_HEIGHT_CELL
        }
    }

    fn get_noise_based_fluid_level(
        block_x: i32,
        block_y: i32,
        block_z: i32,
        surface_height_estimate: i32,
        router: &mut ChunkNoiseRouter,
    ) -> i32 {
        let x = floor_div(block_x, 16);
        let y = floor_div(block_y, 40);
        let z = floor_div(block_z, 16);

        let local_y = y * 40 + 20;

        let sample = router.fluid_level_spread_noise(&Vector3::new(x, y, z)) * 10.0;
        let to_nearest_multiple_of_three = (sample / 3.0).floor() as i32 * 3;
        let local_height = to_nearest_multiple_of_three + local_y;

        surface_height_estimate.min(local_height)
    }

    fn get_fluid_block_state(
        block_x: i32,
        block_y: i32,
        block_z: i32,
        default_level: &FluidLevel,
        level: i32,
        router: &mut ChunkNoiseRouter,
    ) -> &'static Block {
        if level <= -10 && level != MIN_HEIGHT_CELL && default_level.block != &LAVA_BLOCK {
            let x = floor_div(block_x, 64);
            let y = floor_div(block_y, 40);
            let z = floor_div(block_z, 64);

            let sample = router.lava_noise(&Vector3::new(x, y, z));

            if sample.abs() > 0.3 {
                return &LAVA_BLOCK;
            }
        }

        default_level.block
    }

    #[expect(clippy::too_many_lines)]
    fn apply_internal(
        &mut self,
        router: &mut ChunkNoiseRouter,
        pos: &Vector3<i32>,
        height_estimator: &mut SurfaceHeightEstimateSampler,
        density: f32,
    ) -> (Option<&'static BlockState>, bool) {
        if density > 0.0 {
            return (None, false);
        }

        let sample_x = pos.x;
        let sample_y = pos.y;
        let sample_z = pos.z;

        let fluid_level = self
            .fluid_level_sampler
            .get_fluid_level(sample_x, sample_y, sample_z);
        let skip_sampling_above_y = Self::skip_sampling_above_y(
            &mut self.skip_sampling_above_y,
            self.surface_level_sample_min_x,
            self.surface_level_sample_min_z,
            self.surface_level_sample_max_x,
            self.surface_level_sample_max_z,
            height_estimator,
        );

        if sample_y > skip_sampling_above_y {
            return (Some(fluid_level.get_block(sample_y).default_state), false);
        }

        if fluid_level.get_block(sample_y) == &LAVA_BLOCK {
            return (Some(LAVA_BLOCK.default_state), false);
        }

        let scaled_x = local_xz!(sample_x - 5);
        let scaled_y = local_y!(sample_y + 1);
        let scaled_z = local_xz!(sample_z - 5);

        let cell = (scaled_x, scaled_y, scaled_z);
        if self.cell_cache.cell != cell {
            self.cell_cache.cell = cell;
            self.cell_cache.xz_pos = (i32::MIN, i32::MIN);
            if let Some(indices) = self.random_indices_for_pos(scaled_x, scaled_y, scaled_z) {
                let cache = &mut *self.cell_cache;
                cache.valid = true;
                cache.indices = indices;
                for (lane, &idx) in indices.iter().enumerate() {
                    cache.px[lane] = self.pos_x[idx];
                    cache.py[lane] = self.pos_y[idx];
                    cache.pz[lane] = self.pos_z[idx];
                }
            } else {
                self.cell_cache.valid = false;
            }
        }
        if !self.cell_cache.valid {
            return (Some(fluid_level.get_block(sample_y).default_state), false);
        }

        let xz_pos = (sample_x, sample_z);
        if self.cell_cache.xz_pos != xz_pos {
            let cache = &mut *self.cell_cache;
            cache.xz_pos = xz_pos;
            #[cfg(target_arch = "x86_64")]
            if self.has_avx2 {
                // SAFETY: self.has_avx2 guarantees AVX2 is supported on this CPU.
                unsafe {
                    Self::compute_xz_dist2_avx2(
                        &cache.px,
                        &cache.pz,
                        sample_x,
                        sample_z,
                        &mut cache.xz_dist2,
                    );
                }
            } else {
                Self::compute_xz_dist2_scalar(
                    &cache.px,
                    &cache.pz,
                    sample_x,
                    sample_z,
                    &mut cache.xz_dist2,
                );
            }
            #[cfg(not(target_arch = "x86_64"))]
            Self::compute_xz_dist2_scalar(
                &cache.px,
                &cache.pz,
                sample_x,
                sample_z,
                &mut cache.xz_dist2,
            );
        }

        let cache = &*self.cell_cache;
        #[cfg(target_arch = "x86_64")]
        let nearest = if self.has_avx2 {
            // SAFETY: self.has_avx2 guarantees AVX2 is supported on this CPU.
            let keys = unsafe { Self::find_nearest_avx2_xz(&cache.py, &cache.xz_dist2, sample_y) };
            [
                (cache.indices[(keys[0] & 15) as usize], keys[0] >> 4),
                (cache.indices[(keys[1] & 15) as usize], keys[1] >> 4),
                (cache.indices[(keys[2] & 15) as usize], keys[2] >> 4),
                (cache.indices[(keys[3] & 15) as usize], keys[3] >> 4),
            ]
        } else {
            Self::find_nearest_scalar_xz(&cache.indices, &cache.py, &cache.xz_dist2, sample_y)
        };
        #[cfg(not(target_arch = "x86_64"))]
        let nearest =
            Self::find_nearest_scalar_xz(&cache.indices, &cache.py, &cache.xz_dist2, sample_y);

        let fluid_level2 = self.get_water_level(nearest[0].0, router, height_estimator);
        let block_state = fluid_level2.get_block(sample_y);
        let sim12 = Self::max_distance(nearest[0].1, nearest[1].1);

        if sim12 <= 0.0 {
            let should_schedule = if sim12 >= -0.12 {
                // FLOWING_UPDATE_SIMILARITY
                let fluid_level3 = self.get_water_level(nearest[1].0, router, height_estimator);
                fluid_level2.block != fluid_level3.block || fluid_level2.max_y != fluid_level3.max_y
            } else {
                false
            };
            return (Some(block_state.default_state), should_schedule);
        }

        if block_state == &WATER_BLOCK
            && self
                .fluid_level_sampler
                .get_fluid_level(sample_x, sample_y - 1, sample_z)
                .get_block(sample_y - 1)
                == &LAVA_BLOCK
        {
            return (Some(block_state.default_state), true);
        }

        let mut barrier_sample = None;
        let fluid_level3 = self.get_water_level(nearest[1].0, router, height_estimator);
        let barrier12 = sim12
            * Self::calculate_density(
                &mut barrier_sample,
                pos,
                router,
                &fluid_level2,
                &fluid_level3,
            );

        if density + barrier12 > 0.0 {
            return (None, false);
        }

        let fluid_level4 = self.get_water_level(nearest[2].0, router, height_estimator);
        let sim13 = Self::max_distance(nearest[0].1, nearest[2].1);
        if sim13 > 0.0 {
            let barrier13 = sim12
                * sim13
                * Self::calculate_density(
                    &mut barrier_sample,
                    pos,
                    router,
                    &fluid_level2,
                    &fluid_level4,
                );
            if density + barrier13 > 0.0 {
                return (None, false);
            }
        }

        let sim23 = Self::max_distance(nearest[1].1, nearest[2].1);
        if sim23 > 0.0 {
            let barrier23 = sim12
                * sim23
                * Self::calculate_density(
                    &mut barrier_sample,
                    pos,
                    router,
                    &fluid_level3,
                    &fluid_level4,
                );
            if density + barrier23 > 0.0 {
                return (None, false);
            }
        }

        let may_flow12 =
            fluid_level2.block != fluid_level3.block || fluid_level2.max_y != fluid_level3.max_y;
        let may_flow23 = sim23 >= -0.12
            && (fluid_level3.block != fluid_level4.block
                || fluid_level3.max_y != fluid_level4.max_y);
        let may_flow13 = sim13 >= -0.12
            && (fluid_level2.block != fluid_level4.block
                || fluid_level2.max_y != fluid_level4.max_y);

        let should_schedule = if may_flow12 || may_flow23 || may_flow13 {
            true
        } else {
            let fluid_level5 = self.get_water_level(nearest[3].0, router, height_estimator);
            sim13 >= -0.12
                && Self::max_distance(nearest[0].1, nearest[3].1) >= -0.12
                && (fluid_level2.block != fluid_level5.block
                    || fluid_level2.max_y != fluid_level5.max_y)
        };

        (Some(block_state.default_state), should_schedule)
    }

    pub(crate) fn skip_sampling_above_y_cached(
        &mut self,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> i32 {
        Self::skip_sampling_above_y(
            &mut self.skip_sampling_above_y,
            self.surface_level_sample_min_x,
            self.surface_level_sample_min_z,
            self.surface_level_sample_max_x,
            self.surface_level_sample_max_z,
            height_estimator,
        )
    }
}

impl AquiferSampler {
    pub(crate) fn skip_sampling_above_y_cached(
        &mut self,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> i32 {
        match self {
            Self::SeaLevel(_) => i32::MIN,
            Self::Aquifer(aquifer) => aquifer.skip_sampling_above_y_cached(height_estimator),
        }
    }
}

impl AquiferSamplerImpl for WorldAquiferSampler {
    #[inline]
    fn apply(
        &mut self,
        router: &mut ChunkNoiseRouter,
        pos: &Vector3<i32>,
        density: f32,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> (Option<&'static BlockState>, bool) {
        self.apply_internal(router, pos, height_estimator, density)
    }
}

pub struct SeaLevelAquiferSampler {
    level_sampler: StandardChunkFluidLevelSampler,
}

impl SeaLevelAquiferSampler {
    #[must_use]
    pub const fn new(level_sampler: StandardChunkFluidLevelSampler) -> Self {
        Self { level_sampler }
    }
}

impl AquiferSamplerImpl for SeaLevelAquiferSampler {
    fn apply(
        &mut self,
        _router: &mut ChunkNoiseRouter,
        pos: &Vector3<i32>,
        density: f32,
        _height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> (Option<&'static BlockState>, bool) {
        if density > 0.0 {
            (None, false)
        } else {
            (
                Some(
                    self.level_sampler
                        .get_fluid_level(pos.x, pos.y, pos.z)
                        .get_block(pos.y)
                        .default_state,
                ),
                false,
            )
        }
    }
}

pub trait AquiferSamplerImpl {
    fn apply(
        &mut self,
        router: &mut ChunkNoiseRouter,
        pos: &Vector3<i32>,
        density: f32,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> (Option<&'static BlockState>, bool);
}

impl AquiferSamplerImpl for AquiferSampler {
    #[inline]
    fn apply(
        &mut self,
        router: &mut ChunkNoiseRouter,
        pos: &Vector3<i32>,
        density: f32,
        height_estimator: &mut SurfaceHeightEstimateSampler,
    ) -> (Option<&'static BlockState>, bool) {
        match self {
            Self::SeaLevel(s) => s.apply(router, pos, density, height_estimator),
            Self::Aquifer(a) => a.apply(router, pos, density, height_estimator),
        }
    }
}
