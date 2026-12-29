use crate::generation::structure::placement::StructureStartLookup;
use std::sync::{Arc, LazyLock, Mutex};

use pumpkin_data::block_properties::is_air;
use pumpkin_data::block_state::CompactBlockStateId;
use pumpkin_data::chunk::DoublePerlinNoiseParameters;
use pumpkin_data::fluid::{Fluid, FluidState};
use pumpkin_data::structures::{
    Structure, StructureKeys, StructurePlacementType, StructureSet, WeightedEntry,
};
use pumpkin_data::{Block, BlockState, block_properties::blocks_movement, chunk::Biome};
use pumpkin_data::{BlockId, BlockStateId, tag};
use pumpkin_util::random::xoroshiro128::XoroshiroSplitter;
use pumpkin_util::random::{RandomImpl, get_large_feature_seed, legacy_rand::LegacyRand};
use pumpkin_util::{
    HeightMap,
    math::{block_box::BlockBox, position::BlockPos, vector3::Vector3},
    random::{RandomGenerator, get_decorator_seed, worldgen_random::WorldgenRandom},
};
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    GlobalRandomConfig, biome_coords,
    blender::{Blender, BlenderImpl},
    feature::placed_features::PlacedFeature,
    feature_order::select_features_into,
    generator::VanillaGenerator,
    noise::router::{
        multi_noise_sampler::MultiNoiseSampler, proto_noise_router::DoublePerlinNoiseBuilder,
        surface_height_sampler::SurfaceHeightEstimateSampler,
    },
    positions::chunk_pos::{start_block_x, start_block_z},
    section_coords,
    surface::{
        MaterialRuleContext, VeinContext, estimate_surface_height, terrain::SurfaceTerrainBuilder,
    },
};
use crate::biome::BiomeSupplier;
use crate::chunk::format::LightContainer;
use crate::chunk::palette::BlockPalette;
use crate::chunk::{ChunkData, ChunkHeightmapType, ChunkHeightmaps, ChunkLight, ChunkSections};
use crate::chunk_system::{StagedChunkEnum, generation_cache::SurfaceBiomeNeighborhood};
use crate::generation::generator::StructureContext;
use crate::generation::height_limit::HeightLimitView;
use crate::generation::noise::aquifer_sampler::{FluidLevel, FluidLevelSamplerImpl};
use crate::generation::noise::perlin::DoublePerlinNoiseSampler;
use crate::generation::noise::router::{
    chunk_noise_router::ChunkVeinRouter,
    density_volume::{DensityBuffer, DensityVolume},
    surface_height_sampler::SurfaceHeightSamplerBuilderOptions,
};
use crate::generation::noise::{CHUNK_DIM, ChunkNoiseGenerator};
use crate::generation::section_coords::section_to_block;
use crate::generation::structure::height_sampler::NoiseHeightSampler;
use crate::generation::structure::placement::should_generate_structure;
use crate::generation::structure::structures::{
    HeightSampler, StructureGeneratorContext, StructureInstance, StructurePiecesCollector,
    create_chunk_random,
};
use crate::generation::structure::{
    lazily_generate_structure,
    native::{self, raw::RawTerrain},
};
use crate::generation::surface::rule::{BelowPrelimYAction, CompiledSurfaceRule};
use crate::{
    chunk::CHUNK_AREA,
    generation::{biome, positions::chunk_pos},
    world::{BlockAccessor, WorldPortalExt},
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;

use crate::generation::structure::template::BlockPlacer;
use crate::tick::{ScheduledTick, TickPriority};

pub trait GenerationCache: HeightLimitView + BlockAccessor {
    /// A single proto chunk masks world coordinates into its local block array.
    /// Regional caches already route accesses to the owning chunk.
    fn contains_feature_position(&self, _pos: BlockPos) -> bool {
        true
    }

    fn get_center_chunk_mut(&mut self) -> &mut ProtoChunk;
    fn get_center_chunk(&self) -> &ProtoChunk;

    fn get_chunk_mut(&mut self, chunk_x: i32, chunk_z: i32) -> Option<&mut ProtoChunk>;
    fn get_chunk(&self, chunk_x: i32, chunk_z: i32) -> Option<&ProtoChunk>;

    fn try_get_proto_chunk(&self, chunk_x: i32, chunk_z: i32) -> Option<&ProtoChunk>;

    fn get_block_state(&self, pos: &Vector3<i32>) -> BlockStateId;
    /// Unlike ordinary generation reads, distinguish unavailable terrain from air.
    fn native_feature_state(&self, pos: &Vector3<i32>) -> Option<BlockStateId> {
        let chunk = self.get_chunk(pos.x >> 4, pos.z >> 4)?;
        let bottom = i32::from(chunk.bottom_y());
        (chunk.stage >= StagedChunkEnum::Carvers
            && (bottom..bottom + i32::from(chunk.height())).contains(&pos.y))
        .then(|| chunk.get_block_state(pos))
    }
    /// Replace a validated state through the current decoration or live placement cache.
    fn native_feature_replace(
        &mut self,
        pos: &Vector3<i32>,
        current: BlockStateId,
        next: BlockStateId,
    ) -> bool {
        self.get_chunk_mut(pos.x >> 4, pos.z >> 4)
            .is_some_and(|chunk| {
                chunk.stage == StagedChunkEnum::Carvers
                    && super::native_features::replace_native_state(chunk, pos, current, next)
            })
    }

    /// Initialize one new block entity on the current owned placement cache.
    fn native_feature_replace_with_block_entity(
        &mut self,
        pos: Vector3<i32>,
        current: BlockStateId,
        next: BlockStateId,
        payload: NbtCompound,
    ) -> bool {
        self.get_chunk_mut(pos.x >> 4, pos.z >> 4)
            .is_some_and(|chunk| {
                chunk.stage == StagedChunkEnum::Carvers
                    && super::native_features::initialize_native_entity(
                        chunk, pos, current, next, payload,
                    )
            })
    }

    fn prepared_structure_floor(
        &self,
        _id: super::structure::native::prepared::PieceId,
    ) -> Option<&super::structure::native::prepared::PreparedInput> {
        None
    }
    fn native_feature_ocean_floor_height(&self, x: i32, z: i32) -> Option<i32> {
        let chunk = self.get_chunk(x >> 4, z >> 4)?;
        (chunk.stage >= StagedChunkEnum::Carvers)
            .then(|| chunk.ocean_floor_wg_height_exclusive(x, z))
    }
    fn get_fluid_and_fluid_state(&self, position: &Vector3<i32>) -> (&'static Fluid, FluidState);
    fn set_block_state(&mut self, pos: &Vector3<i32>, block_state: &BlockState);
    fn add_block_entity(&mut self, pos: &Vector3<i32>, nbt: NbtCompound);
    fn mark_above_for_post_processing(&mut self, pos: BlockPos) {
        let mut above = pos;
        for _ in 0..2 {
            above = above.up();
            if self.is_air(&above.0) {
                break;
            }
            self.mark_pos_for_post_processing(above);
        }
    }
    fn mark_pos_for_post_processing(&mut self, pos: BlockPos) {
        if let Some(chunk) = self.get_chunk_mut(pos.0.x >> 4, pos.0.z >> 4) {
            chunk.mark_pos_for_post_processing(pos);
        }
    }
    fn schedule_block_tick(&mut self, tick: ScheduledTick<&'static Block>) {
        if let Some(chunk) = self.get_chunk_mut(tick.position.0.x >> 4, tick.position.0.z >> 4) {
            chunk.block_ticks.push(tick);
        }
    }
    fn schedule_fluid_tick(&mut self, tick: ScheduledTick<&'static Fluid>) {
        if let Some(chunk) = self.get_chunk_mut(tick.position.0.x >> 4, tick.position.0.z >> 4) {
            chunk.fluid_ticks.push(tick);
        }
    }
    fn top_motion_blocking_block_height_exclusive(&self, x: i32, z: i32) -> i32;
    fn top_motion_blocking_block_no_leaves_height_exclusive(&self, x: i32, z: i32) -> i32;
    fn get_top_y(&self, heightmap: &HeightMap, x: i32, z: i32) -> i32;
    fn top_block_height_exclusive(&self, x: i32, z: i32) -> i32;
    fn ocean_floor_height_exclusive(&self, x: i32, z: i32) -> i32;
    fn top_block_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.get_top_y(&HeightMap::WorldSurfaceWg, x, z)
    }
    fn ocean_floor_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        self.get_top_y(&HeightMap::OceanFloorWg, x, z)
    }
    fn is_air(&self, local_pos: &Vector3<i32>) -> bool;
    fn get_biome_for_terrain_gen(&self, x: i32, y: i32, z: i32) -> &'static Biome;
    fn get_blending_data(
        &self,
        chunk_x: i32,
        chunk_z: i32,
    ) -> Option<&crate::generation::blender::blending_data::BlendingData>;
    fn get_sea_level(&self) -> i32 {
        self.get_center_chunk().get_sea_level()
    }
}

const AIR_BLOCK: Block = Block::AIR;

#[derive(Clone)]
pub struct StandardChunkFluidLevelSampler {
    top_fluid: FluidLevel,
    bottom_fluid: FluidLevel,
    bottom_y: i32,
}

impl StandardChunkFluidLevelSampler {
    #[must_use]
    pub fn new(top_fluid: FluidLevel, bottom_fluid: FluidLevel) -> Self {
        let bottom_y = top_fluid
            .max_y_exclusive()
            .min(bottom_fluid.max_y_exclusive());
        Self {
            top_fluid,
            bottom_fluid,
            bottom_y,
        }
    }
}

impl FluidLevelSamplerImpl for StandardChunkFluidLevelSampler {
    fn get_fluid_level(&self, _x: i32, y: i32, _z: i32) -> &FluidLevel {
        if y < self.bottom_y {
            &self.bottom_fluid
        } else {
            &self.top_fluid
        }
    }
}

/// Stores generation cells in sections so a wide custom ID promotes only its section.
#[derive(Clone)]
pub(crate) struct GenerationBlockMap {
    sections: Vec<GenerationSection>,
}

#[derive(Clone)]
pub(crate) struct Packed4Section {
    palette: [BlockStateId; 16],
    palette_len: u8,
    nibbles: [u8; BlockPalette::VOLUME / 2],
}

#[derive(Clone)]
pub(crate) enum GenerationSection {
    Air,
    Uniform(BlockStateId),
    Packed4(Box<Packed4Section>),
    Indexed8 {
        palette: Box<[BlockStateId]>,
        indices: Box<[u8; BlockPalette::VOLUME]>,
    },
    Compact(Box<[CompactBlockStateId; BlockPalette::VOLUME]>),
    Wide(Box<[BlockStateId; BlockPalette::VOLUME]>),
}

impl GenerationSection {
    #[inline]
    pub(crate) fn get(&self, local_x: usize, local_y: usize, local_z: usize) -> BlockStateId {
        let local = ((local_x & 15) << 8) | ((local_y & 15) << 4) | (local_z & 15);
        match self {
            Self::Air => BlockStateId::AIR,
            Self::Uniform(state) => *state,
            Self::Packed4(p) => {
                let idx = (p.nibbles[local >> 1] >> ((local & 1) << 2)) & 0x0F;
                p.palette[usize::from(idx)]
            }
            Self::Indexed8 { palette, indices } => palette[usize::from(indices[local])],
            Self::Compact(cells) => cells[local].widen(),
            Self::Wide(cells) => cells[local],
        }
    }
}

impl GenerationBlockMap {
    const fn new() -> Self {
        Self {
            sections: Vec::new(),
        }
    }

    #[inline]
    pub(crate) const fn len(&self) -> usize {
        self.sections.len() * BlockPalette::VOLUME
    }

    #[inline]
    pub(crate) fn section_has_luminance(&self, section_index: usize) -> bool {
        match self.sections.get(section_index) {
            None | Some(GenerationSection::Air) => false,
            Some(GenerationSection::Uniform(state)) => state.to_state().luminance > 0,
            Some(GenerationSection::Packed4(p)) => p.palette[..usize::from(p.palette_len)]
                .iter()
                .any(|state| state.to_state().luminance > 0),
            Some(GenerationSection::Indexed8 { palette, .. }) => {
                palette.iter().any(|state| state.to_state().luminance > 0)
            }
            Some(GenerationSection::Compact(_) | GenerationSection::Wide(_)) => true,
        }
    }

    #[inline]
    pub(crate) fn is_section_air(&self, section_index: usize) -> bool {
        matches!(
            self.sections.get(section_index),
            None | Some(GenerationSection::Air)
        )
    }

    #[inline]
    pub(crate) fn section_uniform(&self, section_index: usize) -> Option<BlockStateId> {
        match self.sections.get(section_index) {
            None | Some(GenerationSection::Air) => Some(BlockStateId::AIR),
            Some(GenerationSection::Uniform(state)) => Some(*state),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn section_ref(&self, section_index: usize) -> Option<&GenerationSection> {
        self.sections.get(section_index)
    }

    #[inline]
    pub(crate) fn get_in_section(
        &self,
        section_index: usize,
        local_x: usize,
        local_y: usize,
        local_z: usize,
    ) -> BlockStateId {
        let Some(section) = self.sections.get(section_index) else {
            return BlockStateId::AIR;
        };
        section.get(local_x, local_y, local_z)
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(crate) fn for_each_luminous_in_section(
        &self,
        section_index: usize,
        x_lo: i32,
        x_hi: i32,
        z_lo: i32,
        z_hi: i32,
        sec_y0: i32,
        sec_y1: i32,
        mut col_top_fn: impl FnMut(usize, usize) -> i32,
        mut emit: impl FnMut(i32, i32, i32, u8),
    ) {
        let Some(section) = self.sections.get(section_index) else {
            return;
        };
        match section {
            GenerationSection::Air => {}
            GenerationSection::Uniform(state) => {
                let emission = state.to_state().luminance;
                if emission == 0 {
                    return;
                }
                for z in z_lo..z_hi {
                    let local_z = (z & 15) as usize;
                    for x in x_lo..x_hi {
                        let local_x = (x & 15) as usize;
                        let col_top = col_top_fn(local_x, local_z).min(sec_y1);
                        for y in sec_y0..col_top {
                            emit(x, y, z, emission);
                        }
                    }
                }
            }
            GenerationSection::Packed4(p) => {
                let mut lum = [0u8; 16];
                let mut any = false;
                for (i, state) in p.palette[..usize::from(p.palette_len)].iter().enumerate() {
                    let e = state.to_state().luminance;
                    lum[i] = e;
                    any |= e > 0;
                }
                if !any {
                    return;
                }
                for z in z_lo..z_hi {
                    let local_z = (z & 15) as usize;
                    for x in x_lo..x_hi {
                        let local_x = (x & 15) as usize;
                        let col_top = col_top_fn(local_x, local_z).min(sec_y1);
                        let base_xz = (local_x << 8) | local_z;
                        for y in sec_y0..col_top {
                            let local = base_xz | (((y & 15) as usize) << 4);
                            let idx = (p.nibbles[local >> 1] >> ((local & 1) << 2)) & 0x0F;
                            let emission = lum[usize::from(idx)];
                            if emission > 0 {
                                emit(x, y, z, emission);
                            }
                        }
                    }
                }
            }
            GenerationSection::Indexed8 { palette, indices } => {
                let mut lum = [0u8; 256];
                let mut any = false;
                for (i, state) in palette.iter().enumerate() {
                    let e = state.to_state().luminance;
                    lum[i] = e;
                    any |= e > 0;
                }
                if !any {
                    return;
                }
                for z in z_lo..z_hi {
                    let local_z = (z & 15) as usize;
                    for x in x_lo..x_hi {
                        let local_x = (x & 15) as usize;
                        let col_top = col_top_fn(local_x, local_z).min(sec_y1);
                        let base_xz = (local_x << 8) | local_z;
                        for y in sec_y0..col_top {
                            let local = base_xz | (((y & 15) as usize) << 4);
                            let emission = lum[usize::from(indices[local])];
                            if emission > 0 {
                                emit(x, y, z, emission);
                            }
                        }
                    }
                }
            }
            GenerationSection::Compact(cells) => {
                let mut last_zero = CompactBlockStateId::AIR;
                for z in z_lo..z_hi {
                    let local_z = (z & 15) as usize;
                    for x in x_lo..x_hi {
                        let local_x = (x & 15) as usize;
                        let col_top = col_top_fn(local_x, local_z).min(sec_y1);
                        let base_xz = (local_x << 8) | local_z;
                        for y in sec_y0..col_top {
                            let local = base_xz | (((y & 15) as usize) << 4);
                            let compact = cells[local];
                            if compact == CompactBlockStateId::AIR || compact == last_zero {
                                continue;
                            }
                            let emission = compact.widen().to_state().luminance;
                            if emission == 0 {
                                last_zero = compact;
                                continue;
                            }
                            emit(x, y, z, emission);
                        }
                    }
                }
            }
            GenerationSection::Wide(cells) => {
                let mut last_zero = BlockStateId::AIR;
                for z in z_lo..z_hi {
                    let local_z = (z & 15) as usize;
                    for x in x_lo..x_hi {
                        let local_x = (x & 15) as usize;
                        let col_top = col_top_fn(local_x, local_z).min(sec_y1);
                        let base_xz = (local_x << 8) | local_z;
                        for y in sec_y0..col_top {
                            let local = base_xz | (((y & 15) as usize) << 4);
                            let state_id = cells[local];
                            if state_id == BlockStateId::AIR || state_id == last_zero {
                                continue;
                            }
                            let emission = state_id.to_state().luminance;
                            if emission == 0 {
                                last_zero = state_id;
                                continue;
                            }
                            emit(x, y, z, emission);
                        }
                    }
                }
            }
        }
    }

    #[inline]
    fn get(&self, index: usize) -> Option<BlockStateId> {
        let section = self.sections.get(index / BlockPalette::VOLUME)?;
        let local = index % BlockPalette::VOLUME;
        Some(match section {
            GenerationSection::Air => BlockStateId::AIR,
            GenerationSection::Uniform(state) => *state,
            GenerationSection::Packed4(p) => {
                let idx = (p.nibbles[local >> 1] >> ((local & 1) << 2)) & 0x0F;
                p.palette[usize::from(idx)]
            }
            GenerationSection::Indexed8 { palette, indices } => {
                palette[usize::from(indices[local])]
            }
            GenerationSection::Compact(cells) => cells[local].widen(),
            GenerationSection::Wide(cells) => cells[local],
        })
    }

    #[inline]
    fn set_if_changed(&mut self, index: usize, state: BlockStateId) -> bool {
        let section = &mut self.sections[index / BlockPalette::VOLUME];
        let local = index % BlockPalette::VOLUME;
        match section {
            GenerationSection::Compact(cells) => {
                if let Some(compact) = CompactBlockStateId::try_from_state(state) {
                    if cells[local] == compact {
                        return false;
                    }
                    cells[local] = compact;
                    return true;
                }
            }
            GenerationSection::Air if state == BlockStateId::AIR => return false,
            GenerationSection::Uniform(fill) if *fill == state => return false,
            GenerationSection::Wide(cells) => {
                if cells[local] == state {
                    return false;
                }
                cells[local] = state;
                return true;
            }
            _ => {}
        }
        Self::set_slow(section, local, state)
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_lines)]
    fn set_slow(section: &mut GenerationSection, local: usize, state: BlockStateId) -> bool {
        match section {
            GenerationSection::Air => {
                if let Some(compact) = CompactBlockStateId::try_from_state(state) {
                    let mut cells = Box::new([CompactBlockStateId::AIR; BlockPalette::VOLUME]);
                    cells[local] = compact;
                    *section = GenerationSection::Compact(cells);
                } else {
                    let mut wide = Box::new([BlockStateId::AIR; BlockPalette::VOLUME]);
                    wide[local] = state;
                    *section = GenerationSection::Wide(wide);
                }
            }
            GenerationSection::Uniform(fill) => {
                let fill = *fill;
                if let (Some(c_fill), Some(c_state)) = (
                    CompactBlockStateId::try_from_state(fill),
                    CompactBlockStateId::try_from_state(state),
                ) {
                    let mut cells = Box::new([c_fill; BlockPalette::VOLUME]);
                    cells[local] = c_state;
                    *section = GenerationSection::Compact(cells);
                } else {
                    let mut wide = Box::new([fill; BlockPalette::VOLUME]);
                    wide[local] = state;
                    *section = GenerationSection::Wide(wide);
                }
            }
            GenerationSection::Packed4(p) => {
                let byte = p.nibbles[local >> 1];
                let shift = (local & 1) << 2;
                let cur_idx = (byte >> shift) & 0x0F;
                if p.palette[usize::from(cur_idx)] == state {
                    return false;
                }
                let plen = usize::from(p.palette_len);
                if let Some(pos) = p.palette[..plen].iter().position(|&id| id == state) {
                    p.nibbles[local >> 1] = (byte & !(0x0F << shift)) | ((pos as u8) << shift);
                    return true;
                }
                if plen < 16 {
                    p.palette[plen] = state;
                    p.palette_len = (plen + 1) as u8;
                    p.nibbles[local >> 1] = (byte & !(0x0F << shift)) | ((plen as u8) << shift);
                    return true;
                }
                let pal_slice = &p.palette[..plen];
                let can_compact = CompactBlockStateId::try_from_state(state).is_some()
                    && pal_slice
                        .iter()
                        .all(|&id| CompactBlockStateId::try_from_state(id).is_some());
                if can_compact {
                    let mut cells = Box::new([CompactBlockStateId::AIR; BlockPalette::VOLUME]);
                    for (i, cell) in cells.iter_mut().enumerate() {
                        let idx = (p.nibbles[i >> 1] >> ((i & 1) << 2)) & 0x0F;
                        *cell = CompactBlockStateId::try_from_state(pal_slice[usize::from(idx)])
                            .unwrap_or(CompactBlockStateId::AIR);
                    }
                    cells[local] = CompactBlockStateId::try_from_state(state)
                        .unwrap_or(CompactBlockStateId::AIR);
                    *section = GenerationSection::Compact(cells);
                } else {
                    let mut wide = Box::new([BlockStateId::AIR; BlockPalette::VOLUME]);
                    for (i, cell) in wide.iter_mut().enumerate() {
                        let idx = (p.nibbles[i >> 1] >> ((i & 1) << 2)) & 0x0F;
                        *cell = pal_slice[usize::from(idx)];
                    }
                    wide[local] = state;
                    *section = GenerationSection::Wide(wide);
                }
            }
            GenerationSection::Indexed8 { palette, indices } => {
                if palette[usize::from(indices[local])] == state {
                    return false;
                }
                if let Some(pos) = palette.iter().position(|&p| p == state) {
                    indices[local] = pos as u8;
                    return true;
                }
                let can_compact = CompactBlockStateId::try_from_state(state).is_some()
                    && palette
                        .iter()
                        .all(|&p| CompactBlockStateId::try_from_state(p).is_some());
                if can_compact {
                    let mut cells = Box::new([CompactBlockStateId::AIR; BlockPalette::VOLUME]);
                    for (cell, &idx) in cells.iter_mut().zip(indices.iter()) {
                        *cell = CompactBlockStateId::try_from_state(palette[usize::from(idx)])
                            .unwrap_or(CompactBlockStateId::AIR);
                    }
                    cells[local] = CompactBlockStateId::try_from_state(state)
                        .unwrap_or(CompactBlockStateId::AIR);
                    *section = GenerationSection::Compact(cells);
                } else {
                    let mut wide = Box::new([BlockStateId::AIR; BlockPalette::VOLUME]);
                    for (cell, &idx) in wide.iter_mut().zip(indices.iter()) {
                        *cell = palette[usize::from(idx)];
                    }
                    wide[local] = state;
                    *section = GenerationSection::Wide(wide);
                }
            }
            GenerationSection::Compact(cells) => {
                let mut wide = Box::new(std::array::from_fn(|index| cells[index].widen()));
                wide[local] = state;
                *section = GenerationSection::Wide(wide);
            }
            GenerationSection::Wide(cells) => {
                cells[local] = state;
            }
        }
        true
    }

    #[inline]
    fn set(&mut self, index: usize, state: BlockStateId) {
        self.set_if_changed(index, state);
    }

    /// Compacts flat `Compact`/`Wide` sections into 0-byte `Uniform` or 2 KiB `Packed4`
    /// storage in a single run-length-cached pass so idle border `ProtoChunk`s don't hold
    /// 8–16 KiB per section.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn compact(&mut self) {
        let mut indices = [0u8; BlockPalette::VOLUME];
        for section in &mut self.sections {
            match section {
                GenerationSection::Air
                | GenerationSection::Uniform(_)
                | GenerationSection::Packed4(_)
                | GenerationSection::Indexed8 { .. } => {}
                GenerationSection::Compact(cells) => {
                    let mut pal = [CompactBlockStateId::AIR; 256];
                    let first = cells[0];
                    pal[0] = first;
                    let mut plen = 1usize;
                    let mut last_c = first;
                    let mut last_idx = 0u8;
                    let mut fits = true;
                    for (dst, &c) in indices.iter_mut().zip(cells.iter()) {
                        if c == last_c {
                            *dst = last_idx;
                            continue;
                        }
                        if let Some(pos) = pal[..plen].iter().position(|&p| p == c) {
                            last_c = c;
                            last_idx = pos as u8;
                            *dst = last_idx;
                        } else if plen < 256 {
                            let idx = plen as u8;
                            pal[plen] = c;
                            plen += 1;
                            last_c = c;
                            last_idx = idx;
                            *dst = idx;
                        } else {
                            fits = false;
                            break;
                        }
                    }
                    if !fits {
                        continue;
                    }
                    if plen == 1 {
                        let id = first.widen();
                        *section = if id == BlockStateId::AIR {
                            GenerationSection::Air
                        } else {
                            GenerationSection::Uniform(id)
                        };
                    } else if plen <= 16 {
                        let mut packed = Box::new(Packed4Section {
                            palette: [BlockStateId::AIR; 16],
                            palette_len: plen as u8,
                            nibbles: [0u8; BlockPalette::VOLUME / 2],
                        });
                        for (dst, &c) in packed.palette[..plen].iter_mut().zip(&pal[..plen]) {
                            *dst = c.widen();
                        }
                        for (i, byte) in packed.nibbles.iter_mut().enumerate() {
                            *byte = indices[i * 2] | (indices[i * 2 + 1] << 4);
                        }
                        *section = GenerationSection::Packed4(packed);
                    } else {
                        let palette: Box<[BlockStateId]> =
                            pal[..plen].iter().map(|c| c.widen()).collect();
                        *section = GenerationSection::Indexed8 {
                            palette,
                            indices: Box::new(indices),
                        };
                    }
                }
                GenerationSection::Wide(cells) => {
                    let mut pal = [BlockStateId::AIR; 256];
                    let first = cells[0];
                    pal[0] = first;
                    let mut plen = 1usize;
                    let mut last_c = first;
                    let mut last_idx = 0u8;
                    let mut fits = true;
                    for (dst, &c) in indices.iter_mut().zip(cells.iter()) {
                        if c == last_c {
                            *dst = last_idx;
                            continue;
                        }
                        if let Some(pos) = pal[..plen].iter().position(|&p| p == c) {
                            last_c = c;
                            last_idx = pos as u8;
                            *dst = last_idx;
                        } else if plen < 256 {
                            let idx = plen as u8;
                            pal[plen] = c;
                            plen += 1;
                            last_c = c;
                            last_idx = idx;
                            *dst = idx;
                        } else {
                            fits = false;
                            break;
                        }
                    }
                    if !fits {
                        continue;
                    }
                    if plen == 1 {
                        *section = if first == BlockStateId::AIR {
                            GenerationSection::Air
                        } else {
                            GenerationSection::Uniform(first)
                        };
                    } else if plen <= 16 {
                        let mut packed = Box::new(Packed4Section {
                            palette: [BlockStateId::AIR; 16],
                            palette_len: plen as u8,
                            nibbles: [0u8; BlockPalette::VOLUME / 2],
                        });
                        packed.palette[..plen].copy_from_slice(&pal[..plen]);
                        for (i, byte) in packed.nibbles.iter_mut().enumerate() {
                            *byte = indices[i * 2] | (indices[i * 2 + 1] << 4);
                        }
                        *section = GenerationSection::Packed4(packed);
                    } else {
                        let palette: Box<[BlockStateId]> = pal[..plen].into();
                        *section = GenerationSection::Indexed8 {
                            palette,
                            indices: Box::new(indices),
                        };
                    }
                }
            }
        }
    }

    pub(crate) fn section_as_block_palette(&self, section_index: usize) -> Option<BlockPalette> {
        let Some(slot) = self.sections.get(section_index) else {
            return Some(BlockPalette::Homogeneous(BlockStateId::AIR));
        };
        match slot {
            GenerationSection::Air => Some(BlockPalette::Homogeneous(BlockStateId::AIR)),
            GenerationSection::Uniform(state) => Some(BlockPalette::Homogeneous(*state)),
            GenerationSection::Packed4(p) => {
                let mut flat_yzx = [0u8; BlockPalette::VOLUME];
                for (i, &byte) in p.nibbles.iter().enumerate() {
                    let xzy0 = i << 1;
                    let yzx0 = ((xzy0 & 0xFF) << 4) | (xzy0 >> 8);
                    flat_yzx[yzx0] = byte & 0x0F;
                    flat_yzx[yzx0 + 16] = byte >> 4;
                }
                Some(BlockPalette::from_flat_yzx_and_palette(
                    &p.palette[..usize::from(p.palette_len)],
                    &mut flat_yzx,
                ))
            }
            GenerationSection::Indexed8 { palette, indices } => {
                let mut flat_yzx = [0u8; BlockPalette::VOLUME];
                for (xzy, &idx) in indices.iter().enumerate() {
                    flat_yzx[((xzy & 0xFF) << 4) | (xzy >> 8)] = idx;
                }
                Some(BlockPalette::from_flat_yzx_and_palette(
                    palette,
                    &mut flat_yzx,
                ))
            }
            GenerationSection::Compact(_) | GenerationSection::Wide(_) => None,
        }
    }

    fn grow_with_air(&mut self, len: usize) {
        debug_assert!(len >= self.len() && len.is_multiple_of(BlockPalette::VOLUME));
        self.sections
            .resize_with(len / BlockPalette::VOLUME, || GenerationSection::Air);
    }

    #[cfg(test)]
    pub(crate) fn into_states(self) -> Vec<BlockStateId> {
        let mut blocks = Vec::with_capacity(self.len());
        for section in self.sections {
            match section {
                GenerationSection::Air => {
                    blocks.extend(std::iter::repeat_n(BlockStateId::AIR, BlockPalette::VOLUME));
                }
                GenerationSection::Uniform(state) => {
                    blocks.extend(std::iter::repeat_n(state, BlockPalette::VOLUME));
                }
                GenerationSection::Packed4(p) => {
                    for i in 0..BlockPalette::VOLUME {
                        let idx = (p.nibbles[i >> 1] >> ((i & 1) << 2)) & 0x0F;
                        blocks.push(p.palette[usize::from(idx)]);
                    }
                }
                GenerationSection::Indexed8 { palette, indices } => {
                    blocks.extend(indices.iter().map(|&idx| palette[usize::from(idx)]));
                }
                GenerationSection::Compact(cells) => {
                    blocks.extend(cells.iter().copied().map(CompactBlockStateId::widen));
                }
                GenerationSection::Wide(cells) => blocks.extend_from_slice(cells.as_ref()),
            }
        }
        blocks
    }

    #[cfg(test)]
    pub(crate) fn verify_wide_promotion(wide: BlockStateId) {
        let volume = BlockPalette::VOLUME;
        let mut map = Self::new();
        map.grow_with_air(2 * volume);
        let stone = Block::STONE.default_state.id;
        map.set(volume - 1, stone);
        map.set(volume, wide);
        assert!(matches!(map.sections[0], GenerationSection::Compact(_)));
        assert!(matches!(map.sections[1], GenerationSection::Wide(_)));
        assert_eq!(map.get(volume - 1), Some(stone));
        assert_eq!(map.get(volume), Some(wide));

        map.grow_with_air(3 * volume);
        assert!(matches!(map.sections[2], GenerationSection::Air));
        assert_eq!(map.get(3 * volume - 1), Some(BlockStateId::AIR));
        assert_eq!(map.get(3 * volume), None);
        map.set(volume + 1, stone);
        assert_eq!(map.get(volume + 1), Some(stone));

        let blocks = map.into_states();
        assert_eq!(blocks.len(), 3 * volume);
        assert_eq!(&blocks[volume - 1..=volume + 1], &[stone, wide, stone]);
    }
}

/// Lazily allocated per-column heightmaps for a [`ProtoChunk`] (3 KiB).
///
/// Kept out of inline `ProtoChunk` storage so border chunks parked at early stages
/// (`Empty`, `StructureStart`, `StructureReferences`, `Biomes`) pay zero heightmap RAM.
#[derive(Clone)]
pub struct ProtoHeightmaps {
    pub surface: [i16; CHUNK_AREA],
    pub ocean_floor: [i16; CHUNK_AREA],
    pub surface_wg: [i16; CHUNK_AREA],
    pub ocean_floor_wg: [i16; CHUNK_AREA],
    pub motion_blocking: [i16; CHUNK_AREA],
    pub motion_blocking_no_leaves: [i16; CHUNK_AREA],
}

impl ProtoHeightmaps {
    #[must_use]
    pub fn new(bottom_y: i8) -> Self {
        let default_heightmap = [(i16::from(bottom_y)) - 1; CHUNK_AREA];
        let unprimed_wg_heightmap = [i16::MIN; CHUNK_AREA];
        Self {
            surface: default_heightmap,
            ocean_floor: default_heightmap,
            surface_wg: unprimed_wg_heightmap,
            ocean_floor_wg: unprimed_wg_heightmap,
            motion_blocking: default_heightmap,
            motion_blocking_no_leaves: default_heightmap,
        }
    }
}

pub struct ProtoChunk {
    pub x: i32,
    pub z: i32,
    pub default_block: &'static BlockState,
    pub(crate) world_seed: u64,
    biome_mixer_seed: i64,
    pub(crate) flat_block_map: GenerationBlockMap,
    pub flat_biome_map: Box<[u8]>,
    pub heightmaps: Option<Box<ProtoHeightmaps>>,
    /// Vanilla writes recorded while a hybrid generator decorates a guest-edited chunk.
    feature_writes: Option<VanillaFeatureWrites>,

    pub(crate) structure_starts: FxHashMap<StructureKeys, StructureInstance>,
    pub(crate) structure_references: Vec<(StructureKeys, Arc<Mutex<StructurePiecesCollector>>)>,
    pub(crate) prepared_terrain: Option<Box<super::structure::native::prepared::PreparedChunk>>,
    pub(crate) prepared_decisions: Vec<native::prepared::Decision>,
    pub(crate) early_raw_terrain: Option<Box<RawTerrain>>,
    // Set only while the named structure writes into this fresh center chunk.
    structure_replacements: Option<&'static super::structure::replacement::StateReplacements>,
    // Native storage entities created by a replacement, reconciled after decoration.
    structure_entities: FxHashMap<Vector3<i32>, &'static str>,

    height: u16,
    bottom_y: i8,
    generation_height: u16,
    generation_bottom_y: i8,
    sea_level: i32,
    pub stage: StagedChunkEnum,
    pub light: ChunkLight,
    pub blending_data: Option<Box<crate::generation::blender::blending_data::BlendingData>>,
    pub pending_block_entities: Vec<NbtCompound>,
    pending_structure_entities: Vec<NbtCompound>,
    pub block_ticks: Vec<ScheduledTick<&'static Block>>,
    pending_template_entities: Vec<(NbtCompound, bool)>,
    pub fluid_ticks: Vec<ScheduledTick<&'static Fluid>>,
    pub(crate) post_processing: crate::chunk::post_processing::PostProcessing,
    pub sky_light_height: u32,
    /// `PumpkinCustomData` carried through generation so a chunk that is loaded, demoted
    /// to a proto chunk and rebuilt does not silently lose it. Plugins own most of what
    /// lives in here; dropping it is data loss, not a recomputable cache miss.
    pub custom_data: NbtCompound,
    /// Root tags Pumpkin does not model, carried for the same reason as `custom_data`.
    pub preserved_tags: NbtCompound,
    pub(crate) surface_height_cache: FxHashMap<u64, i32>,
    pub(crate) aquifer_sampler:
        Option<Box<crate::generation::noise::aquifer_sampler::WorldAquiferSampler>>,
}

/// The chunk state a Wasm phase can change, including any vanilla work it delegates to.
pub struct WorldgenPhaseSnapshot {
    // shortcut: clones the whole block map instead of copying sections on first edit; fine for
    // Wasm hybrid worldgen, revisit if guest generation shows up in profiles.
    blocks: GenerationBlockMap,
    biomes: Box<[u8]>,
    heightmaps: Option<Box<ProtoHeightmaps>>,
    stage: StagedChunkEnum,
    block_entity_count: usize,
    entity_count: usize,
    fluid_tick_count: usize,
    vanilla_cache: Option<VanillaPhaseCache>,
}

struct VanillaPhaseCache {
    surface_height_cache: FxHashMap<u64, i32>,
    aquifer_sampler: Option<Box<crate::generation::noise::aquifer_sampler::WorldAquiferSampler>>,
}

/// The effects of completed vanilla decoration on a chunk the guest had already edited.
pub struct VanillaFeatureEdits {
    blocks: Vec<((i32, i32, i32), BlockStateId)>,
    block_entities: Vec<NbtCompound>,
    entities: Vec<NbtCompound>,
    fluid_ticks: Vec<ScheduledTick<&'static Fluid>>,
    stage: StagedChunkEnum,
}

impl WorldgenPhaseSnapshot {
    /// Makes a checkpoint before a guest first writes to a chunk.
    #[must_use]
    pub fn new(chunk: &ProtoChunk) -> Self {
        Self {
            blocks: chunk.flat_block_map.clone(),
            biomes: chunk.flat_biome_map.clone(),
            heightmaps: chunk.heightmaps.clone(),
            stage: chunk.stage,
            block_entity_count: chunk.pending_block_entities.len(),
            entity_count: chunk.pending_structure_entities.len(),
            fluid_tick_count: chunk.fluid_ticks.len(),
            vanilla_cache: None,
        }
    }

    pub fn set_block_state(
        &mut self,
        chunk: &mut ProtoChunk,
        x: i32,
        y: i32,
        z: i32,
        state: &BlockState,
    ) {
        chunk.set_block_state(x, y, z, state);
    }

    /// A delegated vanilla phase can edit any section and consumes the generation caches.
    pub fn before_vanilla(&mut self, chunk: &ProtoChunk) {
        self.vanilla_cache = Some(VanillaPhaseCache {
            surface_height_cache: chunk.surface_height_cache.clone(),
            aquifer_sampler: chunk.aquifer_sampler.clone(),
        });
    }

    /// Records vanilla writes so a trap can discard guest edits without repeating decoration.
    #[must_use]
    pub fn begin_vanilla_features(&self, chunk: &mut ProtoChunk) -> VanillaFeatureCheckpoint {
        let block_entity_count = chunk.pending_block_entities.len();
        chunk.feature_writes = Some(VanillaFeatureWrites {
            guest_block_entities: self.block_entity_count..block_entity_count,
            ..VanillaFeatureWrites::default()
        });
        VanillaFeatureCheckpoint {
            block_entities: block_entity_count,
            entities: chunk.pending_structure_entities.len(),
            fluid_ticks: chunk.fluid_ticks.len(),
        }
    }

    /// Restores the checkpoint and retains any already completed vanilla decoration.
    pub fn restore(self, chunk: &mut ProtoChunk, vanilla: Option<VanillaFeatureEdits>) {
        chunk.flat_block_map = self.blocks;
        chunk.flat_biome_map = self.biomes;
        chunk.heightmaps = self.heightmaps;
        chunk.stage = self.stage;
        chunk
            .pending_block_entities
            .truncate(self.block_entity_count);
        chunk.pending_structure_entities.truncate(self.entity_count);
        chunk.fluid_ticks.truncate(self.fluid_tick_count);
        if let Some(cache) = self.vanilla_cache {
            chunk.surface_height_cache = cache.surface_height_cache;
            chunk.aquifer_sampler = cache.aquifer_sampler;
        }

        if let Some(vanilla) = vanilla {
            if chunk.heightmaps.is_none() {
                chunk.prime_heightmaps();
                chunk.snapshot_wg_heightmaps();
            }
            for ((x, y, z), state) in vanilla.blocks {
                chunk.set_block_state(x, y, z, state.to_state());
            }
            chunk.pending_block_entities.extend(vanilla.block_entities);
            chunk.pending_structure_entities.extend(vanilla.entities);
            chunk.fluid_ticks.extend(vanilla.fluid_ticks);
            chunk.stage = vanilla.stage;
        }
    }
}

#[derive(Default)]
struct VanillaFeatureWrites {
    blocks: FxHashSet<(i32, i32, i32)>,
    guest_block_entities: std::ops::Range<usize>,
    // A loot marker can update a block entity the guest had queued before vanilla ran.
    loot_nbt: Vec<(usize, NbtCompound)>,
}

/// Marks the start of vanilla decoration on a chunk that already has uncommitted guest edits.
pub struct VanillaFeatureCheckpoint {
    block_entities: usize,
    entities: usize,
    fluid_ticks: usize,
}

impl VanillaFeatureCheckpoint {
    /// Retains writes made by vanilla, including writes equal to a preceding guest write.
    #[must_use]
    pub fn finish(self, chunk: &mut ProtoChunk) -> VanillaFeatureEdits {
        let writes = chunk.feature_writes.take().unwrap_or_default();
        let mut block_entities = chunk.pending_block_entities[self.block_entities..].to_vec();
        for (offset, (index, nbt)) in writes.loot_nbt.into_iter().enumerate() {
            block_entities.insert(index - self.block_entities + offset, nbt);
        }
        VanillaFeatureEdits {
            blocks: writes
                .blocks
                .into_iter()
                .map(|(x, y, z)| {
                    let state = chunk.get_block_state_raw(x, y - chunk.bottom_y() as i32, z);
                    ((x, y, z), state)
                })
                .collect(),
            block_entities,
            entities: chunk.pending_structure_entities[self.entities..].to_vec(),
            fluid_ticks: chunk.fluid_ticks[self.fluid_ticks..].to_vec(),
            stage: chunk.stage,
        }
    }
}

pub struct TerrainCache {
    pub terrain_builder: SurfaceTerrainBuilder,
    pub surface_noise: DoublePerlinNoiseSampler,
    pub secondary_noise: DoublePerlinNoiseSampler,
}

impl TerrainCache {
    #[must_use]
    pub fn from_random(random_config: &GlobalRandomConfig) -> Self {
        let random = &random_config.base_random_deriver;
        let terrain_builder = SurfaceTerrainBuilder::new(random);
        let surface_noise = DoublePerlinNoiseBuilder::get_noise_sampler(
            &random_config.base_random_deriver,
            random_config.legacy_random_source,
            random_config.seed,
            &DoublePerlinNoiseParameters::SURFACE,
        );
        let secondary_noise = DoublePerlinNoiseBuilder::get_noise_sampler(
            &random_config.base_random_deriver,
            random_config.legacy_random_source,
            random_config.seed,
            &DoublePerlinNoiseParameters::SURFACE_SECONDARY,
        );
        Self {
            terrain_builder,
            surface_noise,
            secondary_noise,
        }
    }
}

impl ProtoChunk {
    #[must_use]
    pub const fn get_sea_level(&self) -> i32 {
        self.sea_level
    }

    /// The piece boxes of the `key` structure that starts in this chunk, after
    /// [`Self::set_structure_starts`].
    #[must_use]
    pub fn structure_start_boxes(
        &self,
        key: StructureKeys,
    ) -> Option<Vec<pumpkin_util::math::block_box::BlockBox>> {
        let StructureInstance::Start(start) = self.structure_starts.get(&key)? else {
            return None;
        };
        let collector = start
            .collector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(
            collector
                .pieces
                .iter()
                .map(|piece| piece.bounding_box())
                .collect(),
        )
    }

    #[cfg(test)]
    pub(crate) fn has_structure(&self, key: StructureKeys) -> bool {
        self.structure_starts.contains_key(&key)
            || self.structure_references.iter().any(|(k, _)| *k == key)
    }

    #[must_use]
    pub fn new(x: i32, z: i32, generator: &super::generator::WorldGenerator) -> Self {
        let dimension = generator.dimension();
        let height = dimension.height as u16;
        let bottom_y = dimension.min_y as i8;
        let (generation_height, generation_bottom_y, sea_level) = match generator {
            super::generator::WorldGenerator::Noise(noise_gen) => {
                let shape = noise_gen
                    .settings
                    .shape
                    .trim_height(bottom_y, (dimension.min_y + dimension.height) as u16);
                (shape.height, shape.min_y, noise_gen.settings.sea_level)
            }
            super::generator::WorldGenerator::Hybrid(hybrid) => {
                hybrid.vanilla.as_deref().map_or_else(
                    || {
                        let sea_level =
                            pumpkin_data::noise_settings::NoiseSettings::from_dimension(dimension)
                                .sea_level;
                        (height, bottom_y, sea_level)
                    },
                    |noise_gen| {
                        let shape = noise_gen
                            .settings
                            .shape
                            .trim_height(bottom_y, (dimension.min_y + dimension.height) as u16);
                        (shape.height, shape.min_y, noise_gen.settings.sea_level)
                    },
                )
            }
            super::generator::WorldGenerator::Flat(_)
            | super::generator::WorldGenerator::Custom(_) => (height, bottom_y, 63),
        };

        let default_block = match generator {
            super::generator::WorldGenerator::Noise(noise_gen) => noise_gen.default_block,
            super::generator::WorldGenerator::Flat(_) => Block::AIR.default_state,
            super::generator::WorldGenerator::Custom(custom_gen) => custom_gen.default_block(),
            super::generator::WorldGenerator::Hybrid(hybrid) => hybrid.default_block(),
        };
        let biome_mixer_seed = generator.biome_mixer_seed();

        Self {
            x,
            z,
            default_block,
            world_seed: generator.seed(),
            biome_mixer_seed,
            flat_block_map: GenerationBlockMap::new(),
            flat_biome_map: Box::new([]),
            heightmaps: None,
            feature_writes: None,
            structure_starts: FxHashMap::default(),
            structure_references: Vec::new(),
            prepared_terrain: None,
            prepared_decisions: Vec::new(),
            early_raw_terrain: None,
            structure_replacements: None,
            structure_entities: FxHashMap::default(),
            height,
            bottom_y,
            generation_height,
            generation_bottom_y,
            sea_level,
            stage: StagedChunkEnum::Empty,
            light: ChunkLight::default(),

            blending_data: None,
            pending_block_entities: Vec::new(),
            pending_structure_entities: Vec::new(),
            block_ticks: Vec::new(),
            pending_template_entities: Vec::new(),
            fluid_ticks: Vec::new(),
            post_processing: crate::chunk::post_processing::PostProcessing::default(),
            sky_light_height: 0,
            custom_data: NbtCompound::new(),
            preserved_tags: NbtCompound::new(),
            surface_height_cache: FxHashMap::default(),
            aquifer_sampler: None,
        }
    }

    /// Allocates `flat_biome_map` on demand if still empty.
    pub fn ensure_biome_map(&mut self) -> &mut [u8] {
        if self.flat_biome_map.is_empty() {
            let len = biome_coords::from_block(CHUNK_DIM as i32) as usize
                * biome_coords::from_block(CHUNK_DIM as i32) as usize
                * biome_coords::from_block(self.height as i32) as usize;
            self.flat_biome_map = vec![Biome::PLAINS.id; len].into_boxed_slice();
        }
        &mut self.flat_biome_map
    }

    /// Allocates `light` section arrays on demand if still empty.
    pub(crate) fn ensure_light_initialized(&mut self) {
        if self.light.sky_light.is_empty() {
            let section_count = (self.height as usize) / 16;
            self.light.sky_light = (0..section_count)
                .map(|_| LightContainer::new_empty(0))
                .collect();
            self.light.block_light = (0..section_count)
                .map(|_| LightContainer::new_empty(0))
                .collect();
        }
    }

    /// Allocates `heightmaps` on demand and returns a mutable reference.
    #[inline]
    pub fn heightmaps_mut(&mut self) -> &mut ProtoHeightmaps {
        let bottom_y = self.bottom_y;
        self.heightmaps
            .get_or_insert_with(|| Box::new(ProtoHeightmaps::new(bottom_y)))
    }

    #[inline]
    const fn default_height_y(&self) -> i16 {
        (self.bottom_y as i16) - 1
    }

    pub(crate) fn store_generation_metadata(&mut self) {
        // Vanilla groups these stages under Terrain. Both disk formats retain extra root tags.
        let stage = match self.stage {
            StagedChunkEnum::Surface => Some("surface"),
            StagedChunkEnum::Carvers => Some("carvers"),
            _ => None,
        };
        if let Some(stage) = stage {
            self.preserved_tags
                .put_string("PumpkinTerrainStage", stage.into());
        }
        let entities = self.take_pending_structure_entities();
        if !entities.is_empty() {
            self.preserved_tags.put_list(
                "entities",
                entities.into_iter().map(NbtTag::Compound).collect(),
            );
        }
    }

    #[must_use]
    pub fn from_chunk_data(
        chunk_data: &ChunkData,
        generator: &super::generator::WorldGenerator,
    ) -> Self {
        let mut proto_chunk = Self::new(chunk_data.x, chunk_data.z, generator);
        proto_chunk.prepared_decisions = super::structure::native::prepared::read_decisions(
            &chunk_data
                .preserved_tags
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );

        proto_chunk.light = chunk_data
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        proto_chunk
            .blending_data
            .clone_from(&chunk_data.blending_data);
        proto_chunk.custom_data = chunk_data
            .custom_data()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        proto_chunk.preserved_tags = chunk_data
            .preserved_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        // Chunks loaded from disk carry their block entities in the chunk data.
        // Keep them so the world can create the block entities when the chunk
        // becomes active, and so saving the chunk again does not drop them.
        proto_chunk.block_ticks = chunk_data.block_ticks.to_vec();
        proto_chunk.fluid_ticks = chunk_data.fluid_ticks.to_vec();
        proto_chunk.post_processing = chunk_data
            .post_processing_if_init()
            .map(|pp| {
                pp.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            })
            .unwrap_or_default();
        proto_chunk.pending_block_entities = chunk_data
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();

        proto_chunk.copy_sections_from(&chunk_data.section);

        let mut saved_stage = StagedChunkEnum::from(chunk_data.status);
        if saved_stage == StagedChunkEnum::Noise {
            saved_stage = match proto_chunk.preserved_tags.get_string("PumpkinTerrainStage") {
                Some("surface") => StagedChunkEnum::Surface,
                Some("carvers") => StagedChunkEnum::Carvers,
                _ => saved_stage,
            };
            proto_chunk
                .preserved_tags
                .child_tags
                .remove("PumpkinTerrainStage");
        }
        if saved_stage < StagedChunkEnum::Spawn
            && let Some(NbtTag::List(entities)) =
                proto_chunk.preserved_tags.child_tags.remove("entities")
        {
            proto_chunk.pending_structure_entities = entities
                .into_iter()
                .filter_map(|tag| match tag {
                    NbtTag::Compound(entity) => Some(entity),
                    _ => None,
                })
                .collect();
        }
        let early_raw = proto_chunk.saved_early_raw(saved_stage);
        if early_raw.is_some() {
            saved_stage = StagedChunkEnum::Carvers;
        }
        // From the carvers on the heightmaps follow the blocks. Stored ones can be stale
        // (older builds wrote them transposed), and the light pass reads them as column tops.
        if saved_stage >= StagedChunkEnum::Carvers {
            proto_chunk.heightmaps = None;
            proto_chunk.prime_heightmaps();
            proto_chunk.snapshot_wg_heightmaps();
        } else {
            proto_chunk.copy_heightmaps_from(&chunk_data.heightmap, chunk_data.section.min_y);
        }
        if let Some((raw, surface, ocean_floor)) = early_raw {
            let hm = proto_chunk.heightmaps_mut();
            hm.surface_wg = surface;
            hm.ocean_floor_wg = ocean_floor;
            proto_chunk.early_raw_terrain = Some(Box::new(raw));
        }
        proto_chunk.stage = saved_stage;
        if (StagedChunkEnum::StructureStart..StagedChunkEnum::Features).contains(&saved_stage) {
            // Structure starts and references are currently transient proto-chunk data.
            // Rebuild them when resuming a partially generated chunk so structures that
            // cross chunk boundaries are not truncated at the unload boundary.
            proto_chunk.stage = StagedChunkEnum::Biomes;
            generator.with_structure_context(|ctx| proto_chunk.set_structure_starts_in(ctx));
            if saved_stage >= StagedChunkEnum::StructureReferences {
                generator
                    .with_structure_context(|ctx| proto_chunk.set_structure_references_in(ctx));
            }
            proto_chunk.stage = saved_stage;
            if saved_stage == StagedChunkEnum::Carvers {
                let footprints = native::required_footprints(&proto_chunk);
                native::capture_floor_inputs(&mut proto_chunk, footprints);
            }
        }
        proto_chunk
    }

    /// Native saves share one Terrain status for Noise through Carvers.
    /// Only our exact completion marker restores a previously applied RAW chunk.
    fn saved_early_raw(
        &self,
        saved_stage: StagedChunkEnum,
    ) -> Option<(RawTerrain, [i16; CHUNK_AREA], [i16; CHUNK_AREA])> {
        if !matches!(
            saved_stage,
            StagedChunkEnum::Noise | StagedChunkEnum::Carvers
        ) {
            return None;
        }
        RawTerrain::decode(
            self.preserved_tags.get_compound(native::raw::TAG)?,
            i32::from(self.bottom_y()),
            self.height(),
        )
    }

    /// Copies block states and biomes of every section below `height`.
    fn copy_sections_from(&mut self, section_data: &ChunkSections) {
        let block_sections_guard = section_data
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let biome_sections_guard = section_data
            .biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let height = i32::from(self.height());
        let y_offset = section_data.min_y - i32::from(self.bottom_y());
        for (section_idx, block_palette) in block_sections_guard.iter().enumerate() {
            let section_base_y = section_idx as i32 * 16;

            if section_base_y >= height {
                continue;
            }

            // A new proto chunk is all air, so only other blocks need copying. The heightmaps
            // are restored from the saved ones instead of being updated block by block.
            if !matches!(block_palette, BlockPalette::Homogeneous(id) if *id == BlockStateId::AIR) {
                // Writes bypass set_block_state, so mark emitters here. Over-marking only costs
                // the light pass a scan.
                for x in 0..16 {
                    for y in 0..16 {
                        let local_y = section_base_y + y as i32 + y_offset;
                        if !(0..height).contains(&local_y) {
                            continue;
                        }
                        for z in 0..16 {
                            let block_state_id = block_palette.get(x, y, z);
                            if block_state_id != BlockStateId::AIR {
                                let index =
                                    Self::local_pos_to_block_index(x as i32, local_y, z as i32);
                                if index >= self.flat_block_map.len() {
                                    self.reserve_block_section(local_y);
                                }
                                self.flat_block_map.set(index, block_state_id);
                            }
                        }
                    }
                }
            }

            if let Some(biome_palette) = biome_sections_guard.get(section_idx) {
                for x in 0..4 {
                    for y in 0..4 {
                        for z in 0..4 {
                            let biome_id = biome_palette.get(x, y, z);
                            let biome_y_idx = (section_idx * 4) + y;
                            let index = self.local_biome_pos_to_biome_index(
                                x as i32,
                                biome_y_idx as i32,
                                z as i32,
                            );
                            self.ensure_biome_map()[index] = biome_id;
                        }
                    }
                }
            }
        }
    }

    /// Restores the saved heightmaps; the ocean floor is not saved, so it is rebuilt.
    fn copy_heightmaps_from(&mut self, heightmaps: &std::sync::Mutex<ChunkHeightmaps>, min_y: i32) {
        let heightmap_data = heightmaps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let populated_height = (self.flat_block_map.len() / CHUNK_AREA) as i32;
        let bottom_y = i32::from(self.bottom_y());
        let mut hm = Box::new(ProtoHeightmaps::new(self.bottom_y));
        for z in 0..16 {
            for x in 0..16 {
                let index = Self::local_position_to_height_map_index(x, z);

                hm.motion_blocking[index] =
                    heightmap_data.get(ChunkHeightmapType::MotionBlocking, x, z, min_y) as i16;

                hm.motion_blocking_no_leaves[index] =
                    heightmap_data.get(ChunkHeightmapType::MotionBlockingNoLeaves, x, z, min_y)
                        as i16;

                let surface_height =
                    heightmap_data.get(ChunkHeightmapType::WorldSurface, x, z, min_y) as i16;
                hm.surface[index] = surface_height;
                hm.surface_wg[index] = surface_height;

                // The ocean floor heightmap is not saved, so take the highest block that
                // blocks movement.
                let ocean_floor = (0..populated_height).rev().find(|&local_y| {
                    let Some(state_id) = self
                        .flat_block_map
                        .get(Self::local_pos_to_block_index(x, local_y, z))
                    else {
                        return false;
                    };
                    if state_id == BlockStateId::AIR {
                        return false;
                    }
                    let state = state_id.to_state();
                    !state.is_air() && blocks_movement(state, BlockId::from_state_id(state_id))
                });
                if let Some(local_y) = ocean_floor {
                    hm.ocean_floor[index] = (bottom_y + local_y) as i16;
                }
                hm.ocean_floor_wg[index] = hm.ocean_floor[index];
            }
        }
        self.heightmaps = Some(hm);
    }

    #[inline]
    #[must_use]
    pub const fn stage_id(&self) -> u8 {
        self.stage as u8
    }

    #[must_use]
    pub const fn height(&self) -> u16 {
        self.height
    }

    #[must_use]
    pub const fn bottom_y(&self) -> i8 {
        self.bottom_y
    }

    #[must_use]
    pub const fn generation_height(&self) -> u16 {
        self.generation_height
    }

    #[must_use]
    pub const fn generation_bottom_y(&self) -> i8 {
        self.generation_bottom_y
    }

    pub fn add_block_entity(&mut self, nbt: NbtCompound) {
        self.pending_block_entities.push(nbt);
    }

    pub(super) fn ensure_sculk_block_entity(&mut self, pos: BlockPos, state: &BlockState) {
        let Some(id) =
            crate::generation::structure::template::get_block_entity_id(state.id.to_block().name)
        else {
            return;
        };
        let mut found = false;
        self.pending_block_entities.retain(|nbt| {
            if !Self::entity_at(nbt, pos) {
                return true;
            }
            let keep = !found && nbt.get_string("id") == Some(id);
            found |= keep;
            keep
        });
        if !found {
            let mut nbt = NbtCompound::new();
            nbt.put_string("id", id.to_owned());
            nbt.put_int("x", pos.0.x);
            nbt.put_int("y", pos.0.y);
            nbt.put_int("z", pos.0.z);
            self.add_block_entity(nbt);
        }
    }

    fn entity_at(nbt: &NbtCompound, pos: BlockPos) -> bool {
        nbt.get_int("x") == Some(pos.0.x)
            && nbt.get_int("y") == Some(pos.0.y)
            && nbt.get_int("z") == Some(pos.0.z)
    }

    /// Sets a generated chest's loot, retaining a vanilla-owned entry if a guest's NBT is undone.
    pub fn set_structure_chest_loot(&mut self, pos: Vector3<i32>, loot: &str, seed: i64) {
        let block_entity_count = self.pending_block_entities.len();
        let chest_nbt = || {
            let mut nbt = NbtCompound::new();
            nbt.put_string("id", "minecraft:chest".to_string());
            nbt.put_int("x", pos.x);
            nbt.put_int("y", pos.y);
            nbt.put_int("z", pos.z);
            nbt.put_string("LootTable", loot.to_string());
            nbt.put_long("LootTableSeed", seed);
            nbt
        };

        if let Some((index, existing)) =
            self.pending_block_entities
                .iter_mut()
                .enumerate()
                .find(|(_, nbt)| {
                    nbt.get_int("x") == Some(pos.x)
                        && nbt.get_int("y") == Some(pos.y)
                        && nbt.get_int("z") == Some(pos.z)
                })
        {
            existing.put_string("LootTable", loot.to_string());
            existing.put_long("LootTableSeed", seed);
            if let Some(writes) = self.feature_writes.as_mut()
                && writes.guest_block_entities.contains(&index)
            {
                writes.loot_nbt.push((block_entity_count, chest_nbt()));
            }
        } else {
            self.add_block_entity(chest_nbt());
        }
    }

    pub fn take_pending_block_entities(&mut self) -> Vec<NbtCompound> {
        std::mem::take(&mut self.pending_block_entities)
    }

    pub fn add_structure_entity(&mut self, nbt: NbtCompound) {
        self.pending_structure_entities.push(nbt);
    }

    pub fn add_template_entity(&mut self, nbt: NbtCompound, finalize: bool) {
        self.pending_template_entities.push((nbt, finalize));
    }

    pub fn take_pending_structure_entities(&mut self) -> Vec<NbtCompound> {
        std::mem::take(&mut self.pending_structure_entities)
    }

    pub(crate) fn set_generation_block_state(&mut self, pos: &Vector3<i32>, state: &BlockState) {
        let state = self.structure_replacement(pos, state);
        self.set_resolved_generation_block_state(pos, state);
    }

    #[inline]
    pub(crate) fn structure_replacement<'a>(
        &mut self,
        pos: &Vector3<i32>,
        state: &'a BlockState,
    ) -> &'a BlockState {
        use super::structure::replacement;
        let resolved = replacement::resolve(self.structure_replacements, state);
        if resolved.id != state.id
            && !pumpkin_data::content::is_lazy_entity(resolved.id)
            && let Some(entity) = replacement::native_entity(resolved.id)
        {
            let pos = Vector3::new(
                start_block_x(self.x) + (pos.x & 15),
                pos.y,
                start_block_z(self.z) + (pos.z & 15),
            );
            self.structure_entities.insert(pos, entity);
        }
        resolved
    }

    fn finish_structure_entities(&mut self) {
        use super::structure::replacement;
        let mut entities = std::mem::take(&mut self.structure_entities);
        if entities.is_empty() {
            return;
        }
        // A later structure or feature may have overwritten the replacement.
        entities.retain(|pos, entity| {
            replacement::native_entity(self.get_block_state(pos)) == Some(*entity)
        });
        replacement::initialize_entities(entities, &mut self.pending_block_entities);
    }

    pub(crate) fn set_resolved_generation_block_state(
        &mut self,
        pos: &Vector3<i32>,
        state: &BlockState,
    ) {
        self.set_resolved_block_state(pos.x, pos.y, pos.z, state);
        if let Some(pos) = crate::chunk::post_processing::post_process_pos(state, BlockPos(*pos)) {
            self.mark_pos_for_post_processing(pos);
        }
    }

    pub fn mark_pos_for_post_processing(&mut self, pos: BlockPos) {
        self.post_processing
            .mark(pos, i32::from(self.bottom_y), self.height);
    }

    pub fn take_pending_template_entities(&mut self) -> Vec<(NbtCompound, bool)> {
        std::mem::take(&mut self.pending_template_entities)
    }

    pub fn schedule_fluid_tick(&mut self, x: i32, y: i32, z: i32, fluid: &'static Fluid) {
        self.fluid_ticks.push(ScheduledTick {
            delay: 0,
            priority: TickPriority::Normal,
            position: BlockPos::new(x, y, z),
            value: fluid,
        });
    }

    fn update_height_map_column(
        &mut self,
        hm_index: usize,
        local_x: i32,
        local_y: i32,
        local_z: i32,
        y: i16,
        block_state: &BlockState,
    ) {
        let is_not_air = !block_state.is_air();
        if !is_not_air && self.heightmaps.is_none() {
            return;
        }
        let bottom_y = self.bottom_y;
        let hm = self
            .heightmaps
            .get_or_insert_with(|| Box::new(ProtoHeightmaps::new(bottom_y)));
        if y < hm.ocean_floor[hm_index].min(hm.motion_blocking_no_leaves[hm_index]) {
            return;
        }
        let (is_ocean_floor, is_liquid, is_leaves) = if is_not_air {
            let block = BlockId::from_state_id(block_state.id);
            (
                blocks_movement(block_state, block),
                block_state.is_liquid(),
                block.has_tag(tag::Block::MINECRAFT_LEAVES),
            )
        } else {
            (false, false, false)
        };
        let motion_blocking = is_ocean_floor || is_liquid;
        let motion_blocking_no_leaves = motion_blocking && !is_leaves;

        if is_not_air && y > hm.surface[hm_index] {
            hm.surface[hm_index] = y;
        }
        if is_ocean_floor && y > hm.ocean_floor[hm_index] {
            hm.ocean_floor[hm_index] = y;
        }
        if motion_blocking && y > hm.motion_blocking[hm_index] {
            hm.motion_blocking[hm_index] = y;
        }
        if motion_blocking_no_leaves && y > hm.motion_blocking_no_leaves[hm_index] {
            hm.motion_blocking_no_leaves[hm_index] = y;
        }

        let mut lower_surface = !is_not_air && y == hm.surface[hm_index];
        let mut lower_ocean = !is_ocean_floor && y == hm.ocean_floor[hm_index];
        let mut lower_mb = !motion_blocking && y == hm.motion_blocking[hm_index];
        let mut lower_mb_no_leaves =
            !motion_blocking_no_leaves && y == hm.motion_blocking_no_leaves[hm_index];

        if lower_surface || lower_ocean || lower_mb || lower_mb_no_leaves {
            let bottom_y_i32 = i32::from(bottom_y);
            let default_y = (bottom_y_i32 - 1) as i16;
            if lower_surface {
                hm.surface[hm_index] = default_y;
            }
            if lower_ocean {
                hm.ocean_floor[hm_index] = default_y;
            }
            if lower_mb {
                hm.motion_blocking[hm_index] = default_y;
            }
            if lower_mb_no_leaves {
                hm.motion_blocking_no_leaves[hm_index] = default_y;
            }

            for scan_local_y in (0..local_y).rev() {
                let idx = Self::local_pos_to_block_index(local_x, scan_local_y, local_z);
                let Some(state_id) = self.flat_block_map.get(idx) else {
                    continue;
                };
                if state_id == BlockStateId::AIR {
                    continue;
                }
                let state = state_id.to_state();
                if state.is_air() {
                    continue;
                }
                let scan_y = (bottom_y_i32 + scan_local_y) as i16;
                if lower_surface {
                    hm.surface[hm_index] = scan_y;
                    lower_surface = false;
                }
                let block = BlockId::from_state_id(state_id);
                let bm = blocks_movement(state, block);
                if lower_ocean && bm {
                    hm.ocean_floor[hm_index] = scan_y;
                    lower_ocean = false;
                }
                let mb = bm || state.is_liquid();
                if lower_mb && mb {
                    hm.motion_blocking[hm_index] = scan_y;
                    lower_mb = false;
                }
                if lower_mb_no_leaves && mb && !block.has_tag(tag::Block::MINECRAFT_LEAVES) {
                    hm.motion_blocking_no_leaves[hm_index] = scan_y;
                    lower_mb_no_leaves = false;
                }
                if !(lower_surface || lower_ocean || lower_mb || lower_mb_no_leaves) {
                    break;
                }
            }
        }
    }

    #[must_use]
    pub fn get_top_y(&self, heightmap: &HeightMap, x: i32, z: i32) -> i32 {
        match heightmap {
            HeightMap::WorldSurfaceWg => self.top_block_wg_height_exclusive(x, z),
            HeightMap::WorldSurface => self.top_block_height_exclusive(x, z),
            HeightMap::OceanFloorWg => self.ocean_floor_wg_height_exclusive(x, z),
            HeightMap::OceanFloor => self.ocean_floor_height_exclusive(x, z),
            HeightMap::MotionBlocking => self.top_motion_blocking_block_height_exclusive(x, z),
            HeightMap::MotionBlockingNoLeaves => {
                self.top_motion_blocking_block_no_leaves_height_exclusive(x, z)
            }
        }
    }

    pub fn prime_heightmaps(&mut self) {
        let bottom_y = self.bottom_y() as i32;
        let max_populated_y = bottom_y + (self.flat_block_map.len() / CHUNK_AREA) as i32 - 1;
        let top_y = (bottom_y + self.generation_height() as i32 - 1).min(max_populated_y);
        let default_y = (self.bottom_y() as i32 - 1) as i16;
        let raw_bottom_y = self.bottom_y;
        // Only a map kept up to date by block writes bounds the scan. A new one is empty.
        let bounded = self.heightmaps.is_some();
        let hm = self
            .heightmaps
            .get_or_insert_with(|| Box::new(ProtoHeightmaps::new(raw_bottom_y)));

        for lx in 0..16 {
            for lz in 0..16 {
                let index = Self::local_position_to_height_map_index(lx, lz);
                let prev_surface = hm.surface[index];
                let col_top_y = if bounded && prev_surface != i16::MIN {
                    (prev_surface as i32).min(top_y)
                } else {
                    top_y
                };
                let mut surface_found = false;
                let mut ocean_floor_found = false;
                let mut motion_blocking_found = false;
                let mut motion_blocking_no_leaves_found = false;

                hm.surface[index] = default_y;
                hm.ocean_floor[index] = default_y;
                hm.motion_blocking[index] = default_y;
                hm.motion_blocking_no_leaves[index] = default_y;

                for y in (bottom_y..=col_top_y).rev() {
                    let block_index = Self::local_pos_to_block_index(lx, y - bottom_y, lz);
                    let Some(state_id) = self.flat_block_map.get(block_index) else {
                        continue;
                    };
                    if state_id == BlockStateId::AIR {
                        continue;
                    }
                    let state = state_id.to_state();
                    if !state.is_air() {
                        if !surface_found {
                            hm.surface[index] = y as i16;
                            surface_found = true;
                        }
                        let block = BlockId::from_state_id(state_id);
                        let blocks_movement = blocks_movement(state, block);
                        if blocks_movement && !ocean_floor_found {
                            hm.ocean_floor[index] = y as i16;
                            ocean_floor_found = true;
                        }
                        let is_liquid = state.is_liquid();
                        if (blocks_movement || is_liquid) && !motion_blocking_found {
                            hm.motion_blocking[index] = y as i16;
                            motion_blocking_found = true;
                        }
                        if (blocks_movement || is_liquid)
                            && !block.has_tag(tag::Block::MINECRAFT_LEAVES)
                            && !motion_blocking_no_leaves_found
                        {
                            hm.motion_blocking_no_leaves[index] = y as i16;
                            motion_blocking_no_leaves_found = true;
                        }
                    }
                    if surface_found
                        && ocean_floor_found
                        && motion_blocking_found
                        && motion_blocking_no_leaves_found
                    {
                        break;
                    }
                }
            }
        }
    }

    /// Whether `state` of `block` raises heightmap `kind` to its height.
    #[must_use]
    pub fn counts_for_heightmap(kind: HeightMap, state: &BlockState, block: BlockId) -> bool {
        if state.is_air() {
            return false;
        }
        match kind {
            HeightMap::WorldSurfaceWg | HeightMap::WorldSurface => true,
            HeightMap::OceanFloorWg | HeightMap::OceanFloor => blocks_movement(state, block),
            HeightMap::MotionBlocking => blocks_movement(state, block) || state.is_liquid(),
            HeightMap::MotionBlockingNoLeaves => {
                (blocks_movement(state, block) || state.is_liquid())
                    && !block.has_tag(tag::Block::MINECRAFT_LEAVES)
            }
        }
    }

    #[inline]
    /// Sets the four non-WG heightmaps to a uniform `height` across all 256 columns.
    pub fn fill_heightmaps(&mut self, height: i16) {
        let hm = self.heightmaps_mut();
        hm.surface = [height; CHUNK_AREA];
        hm.ocean_floor = [height; CHUNK_AREA];
        hm.motion_blocking = [height; CHUNK_AREA];
        hm.motion_blocking_no_leaves = [height; CHUNK_AREA];
    }

    pub fn snapshot_wg_heightmaps(&mut self) {
        let hm = self.heightmaps_mut();
        hm.surface_wg = hm.surface;
        hm.ocean_floor_wg = hm.ocean_floor;
    }

    #[must_use]
    pub fn top_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        let h = self
            .heightmaps
            .as_deref()
            .map_or(self.default_height_y(), |hm| hm.surface[index]);
        i32::from(h) + 1
    }

    #[must_use]
    pub fn top_block_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        let h = self
            .heightmaps
            .as_deref()
            .map_or(i16::MIN, |hm| hm.surface_wg[index]);
        i32::from(h) + 1
    }

    #[must_use]
    pub fn ocean_floor_height_exclusive(&self, x: i32, z: i32) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        let h = self
            .heightmaps
            .as_deref()
            .map_or(self.default_height_y(), |hm| hm.ocean_floor[index]);
        i32::from(h) + 1
    }

    #[must_use]
    pub fn ocean_floor_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        let h = self
            .heightmaps
            .as_deref()
            .map_or(i16::MIN, |hm| hm.ocean_floor_wg[index]);
        i32::from(h) + 1
    }

    #[must_use]
    pub fn top_motion_blocking_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        let h = self
            .heightmaps
            .as_deref()
            .map_or(self.default_height_y(), |hm| hm.motion_blocking[index]);
        i32::from(h) + 1
    }

    #[must_use]
    pub fn top_motion_blocking_block_no_leaves_height_exclusive(&self, x: i32, z: i32) -> i32 {
        let index = Self::local_position_to_height_map_index(x & 15, z & 15);
        let h = self
            .heightmaps
            .as_deref()
            .map_or(self.default_height_y(), |hm| {
                hm.motion_blocking_no_leaves[index]
            });
        i32::from(h) + 1
    }

    #[inline]
    pub(crate) const fn local_position_to_height_map_index(x: i32, z: i32) -> usize {
        x as usize * CHUNK_DIM as usize + z as usize
    }

    #[inline]
    const fn local_pos_to_block_index(x: i32, y: i32, z: i32) -> usize {
        ((y as usize) >> 4) * BlockPalette::VOLUME
            + (x as usize) * CHUNK_AREA
            + ((y as usize) & 15) * CHUNK_DIM as usize
            + z as usize
    }

    #[inline]
    #[must_use]
    pub const fn local_biome_pos_to_biome_index(&self, x: i32, y: i32, z: i32) -> usize {
        let biome_height = self.height() as usize >> 2;
        biome_height * biome_coords::from_block(CHUNK_DIM as i32) as usize * x as usize
            + biome_coords::from_block(CHUNK_DIM as i32) as usize * y as usize
            + z as usize
    }

    #[inline]
    #[must_use]
    pub fn is_air(&self, local_pos: &Vector3<i32>) -> bool {
        is_air(self.get_block_state(local_pos))
    }

    #[inline]
    pub(crate) fn section_has_luminance(&self, section_index: usize) -> bool {
        self.flat_block_map.section_has_luminance(section_index)
    }

    #[inline]
    pub(crate) const fn num_sections(&self) -> usize {
        self.flat_block_map.sections.len()
    }

    #[inline]
    #[must_use]
    pub fn is_section_air(&self, section_index: usize) -> bool {
        self.flat_block_map.is_section_air(section_index)
    }

    #[inline]
    #[must_use]
    pub fn get_block_state_in_section(
        &self,
        section_index: usize,
        local_x: usize,
        local_y: usize,
        local_z: usize,
    ) -> BlockStateId {
        self.flat_block_map
            .get_in_section(section_index, local_x, local_y, local_z)
    }

    #[inline]
    #[must_use]
    pub fn get_block_state_raw(&self, x: i32, y: i32, z: i32) -> BlockStateId {
        debug_assert!((0..i32::from(self.height())).contains(&y));
        self.flat_block_map
            .get(Self::local_pos_to_block_index(x, y, z))
            .unwrap_or(BlockStateId::AIR)
    }

    #[inline]
    #[must_use]
    pub fn get_block_state(&self, local_pos: &Vector3<i32>) -> BlockStateId {
        let local_y = local_pos.y - self.bottom_y() as i32;
        if local_y < 0 || local_y >= self.height() as i32 {
            return Block::VOID_AIR.default_state.id;
        }
        self.get_block_state_raw(local_pos.x & 15, local_y, local_pos.z & 15)
    }

    /// Grows `flat_block_map` with air up to the end of the section holding `local_y`. This
    /// happens once per section, so keep it out of the per-block paths.
    #[cold]
    #[inline(never)]
    fn reserve_block_section(&mut self, local_y: i32) {
        let section_end = ((local_y as usize >> 4) + 1) * BlockPalette::VOLUME;
        if section_end > self.flat_block_map.len() {
            self.flat_block_map.grow_with_air(section_end);
        }
    }

    #[inline]
    pub fn set_block_state(&mut self, x: i32, y: i32, z: i32, block_state: &BlockState) {
        let block_state = self.structure_replacement(&Vector3::new(x, y, z), block_state);
        self.set_resolved_block_state(x, y, z, block_state);
    }

    fn set_resolved_block_state(&mut self, x: i32, y: i32, z: i32, block_state: &BlockState) {
        let local_x = x & 15;
        let local_y = y - self.bottom_y() as i32;
        let local_z = z & 15;

        if local_y < 0 || local_y >= self.height() as i32 {
            return;
        }

        let index = Self::local_pos_to_block_index(local_x, local_y, local_z);
        if let Some(writes) = self.feature_writes.as_mut() {
            writes.blocks.insert((local_x, y, local_z));
        }
        if index >= self.flat_block_map.len() {
            if block_state.id == BlockStateId::AIR {
                return;
            }
            self.reserve_block_section(local_y);
        }
        let previous = self.flat_block_map.get(index);
        if !self.flat_block_map.set_if_changed(index, block_state.id) {
            return;
        }
        // A later feature or template can replace a generated sculk growth.
        if !self.pending_block_entities.is_empty()
            && let Some(previous) = previous.map(BlockStateId::to_block_id)
            && matches!(
                previous,
                BlockId::SCULK_SENSOR | BlockId::SCULK_SHRIEKER | BlockId::SCULK_CATALYST
            )
            && previous != block_state.id.to_block_id()
        {
            let pos = BlockPos::new((self.x << 4) + local_x, y, (self.z << 4) + local_z);
            self.pending_block_entities
                .retain(|nbt| !Self::entity_at(nbt, pos));
        }

        let hm_index = Self::local_position_to_height_map_index(local_x, local_z);
        self.update_height_map_column(hm_index, local_x, local_y, local_z, y as i16, block_state);
    }

    #[inline]
    fn set_noise_block_no_hm(
        &mut self,
        local_x: i32,
        local_y: i32,
        local_z: i32,
        state_id: BlockStateId,
    ) {
        let index = Self::local_pos_to_block_index(local_x, local_y, local_z);
        if index >= self.flat_block_map.len() {
            self.reserve_block_section(local_y);
        }
        self.flat_block_map.set_if_changed(index, state_id);
    }

    #[inline]
    #[must_use]
    pub fn get_biome(&self, x: i32, y: i32, z: i32) -> &'static Biome {
        Biome::from_id(self.get_biome_id(x, y, z)).unwrap_or(&Biome::PLAINS)
    }

    #[inline]
    #[must_use]
    pub fn get_biome_id(&self, x: i32, y: i32, z: i32) -> u8 {
        let index = self.local_biome_pos_to_biome_index(
            x & 3,
            y - biome_coords::from_block(self.bottom_y() as i32),
            z & 3,
        );
        self.flat_biome_map
            .get(index)
            .copied()
            .unwrap_or(Biome::PLAINS.id)
    }

    pub fn step_to_biomes(&mut self, generator: &super::generator::VanillaGenerator) {
        debug_assert_eq!(self.stage, StagedChunkEnum::Empty);
        let mut multi_noise_sampler =
            MultiNoiseSampler::generate(&generator.base_router.multi_noise);
        self.populate_biomes(generator, &mut multi_noise_sampler);
        self.stage = StagedChunkEnum::Biomes;
    }

    #[expect(clippy::too_many_lines)]
    pub fn step_to_noise(&mut self, generator: &super::generator::VanillaGenerator) {
        debug_assert_eq!(self.stage, StagedChunkEnum::StructureReferences);
        let settings = generator.settings;
        let generation_shape = &settings.shape;
        let start_x = start_block_x(self.x);
        let start_z = start_block_z(self.z);

        let sampler = StandardChunkFluidLevelSampler::new(
            FluidLevel::new(
                settings.sea_level,
                Block::from_state_id(settings.default_fluid.id),
            ),
            FluidLevel::new(-54, &Block::LAVA),
        );

        let mut beardifier_structures = Vec::new();
        let mut beardifier_junctions = Vec::new();
        let mut any_piece_bounding_box: Option<BlockBox> = None;

        let chunk_start_x = self.start_block_x();
        let chunk_start_z = self.start_block_z();
        let mut seen_collectors: Vec<&Arc<Mutex<StructurePiecesCollector>>> = Vec::new();

        for (key, collector) in self
            .structure_starts
            .iter()
            .map(|(k, inst)| {
                let col = match inst {
                    StructureInstance::Start(pos) => &pos.collector,
                    StructureInstance::Reference(collector) => collector,
                };
                (k, col)
            })
            .chain(self.structure_references.iter().map(|(k, col)| (k, col)))
        {
            if seen_collectors
                .iter()
                .any(|seen| Arc::ptr_eq(seen, collector))
            {
                continue;
            }
            seen_collectors.push(collector);
            let structure = pumpkin_data::structures::Structure::get(key);
            let terrain_adaptation = structure.terrain_adaptation;

            // Vanilla strictly skips filtering Beardifier parts if adaptation is None early-on
            if terrain_adaptation == pumpkin_data::structures::TerrainAdaptation::None {
                continue;
            }

            let collector = collector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for piece in &collector.pieces {
                let bounding_box = piece.get_structure_piece().bounding_box;

                // Match `piece.isCloseToChunk(chunkPos, 12)`
                // Validates if an expansion 12 blocks out covers the chunk borders
                if !bounding_box.intersects_raw_xz(
                    chunk_start_x - 12,
                    chunk_start_z - 12,
                    chunk_start_x + 15 + 12,
                    chunk_start_z + 15 + 12,
                ) {
                    continue;
                }

                let mut ground_level_delta = 0;

                if let Some(jigsaw_piece) = piece.as_any().downcast_ref::<crate::generation::structure::structures::jigsaw::PoolElementStructurePiece>() {
                    // Java only adds to rigids if projection is RIGID
                    if jigsaw_piece.projection == crate::generation::structure::structures::jigsaw::JigsawProjection::Rigid {
                        ground_level_delta = jigsaw_piece.ground_level_delta;
                        any_piece_bounding_box = any_piece_bounding_box.map_or(Some(bounding_box), |mut b| {
                            b.encompass(&bounding_box);
                            Some(b)
                        });

                        beardifier_structures.push(
                            crate::generation::noise::router::density_function::beardifier::BeardifierStructure {
                                bounding_box,
                                terrain_adaptation,
                                ground_level_delta,
                            },
                        );
                    }

                    for j in &jigsaw_piece.junctions {
                        let j_x = j.source_x;
                        let j_z = j.source_z;
                        // Junction bounds filter (match vanilla proximity checks)
                        if j_x > chunk_start_x - 12
                            && j_z > chunk_start_z - 12
                            && j_x < chunk_start_x + 15 + 12
                            && j_z < chunk_start_z + 15 + 12
                        {
                            beardifier_junctions.push(
                                crate::generation::noise::router::density_function::beardifier::BeardifierJunction {
                                    x: j_x,
                                    ground_y: j.source_ground_y,
                                    z: j_z,
                                },
                            );
                            let junction_box = BlockBox::from_pos(BlockPos::new(j_x, j.source_ground_y, j_z));
                            any_piece_bounding_box = any_piece_bounding_box.map_or(Some(junction_box), |mut b| {
                                b.encompass(&junction_box);
                                Some(b)
                            });
                        }
                    }
                } else {
                    any_piece_bounding_box = any_piece_bounding_box.map_or(Some(bounding_box), |mut b| {
                        b.encompass(&bounding_box);
                        Some(b)
                    });

                    beardifier_structures.push(
                        crate::generation::noise::router::density_function::beardifier::BeardifierStructure {
                            bounding_box,
                            terrain_adaptation,
                            ground_level_delta,
                        },
                    );
                }
            }
        }

        let affected_box = any_piece_bounding_box.map(|b| b.expand(24, 24, 24));

        // Passed the newly mapped beardifier structures & junctions arrays independently!
        let mut noise_sampler = ChunkNoiseGenerator::new(
            &generator.base_router.noise,
            &generator.random_config,
            DensityVolume::with_block_step(
                CHUNK_DIM as usize,
                generation_shape.height as usize,
                CHUNK_DIM as usize,
                start_x,
                i32::from(generation_shape.min_y),
                start_z,
            ),
            generation_shape,
            sampler,
            settings.aquifers_enabled,
            false,
            beardifier_structures,
            beardifier_junctions,
            affected_box,
        );

        let surface_config = SurfaceHeightSamplerBuilderOptions::new(
            generation_shape.min_y as i32,
            generation_shape.max_y() as i32,
            generation_shape.vertical_cell_block_count() as usize,
        );
        let mut surface_height_estimate_sampler = SurfaceHeightEstimateSampler::generate_with_cache(
            &generator.base_router.surface_estimator,
            &surface_config,
            std::mem::take(&mut self.surface_height_cache),
        );
        self.populate_noise(
            generator,
            &mut noise_sampler,
            &generator.random_config.ore_random_deriver,
            &mut surface_height_estimate_sampler,
        );
        self.surface_height_cache = surface_height_estimate_sampler.into_cache();
        self.aquifer_sampler = noise_sampler.into_aquifer();

        self.stage = StagedChunkEnum::Noise;
    }

    pub(crate) fn step_to_surface(
        &mut self,
        generator: &super::generator::VanillaGenerator,
        surface_biomes: &SurfaceBiomeNeighborhood,
    ) {
        debug_assert_eq!(self.stage, StagedChunkEnum::Noise);
        let generation_shape = &generator.settings.shape;
        let surface_config = SurfaceHeightSamplerBuilderOptions::new(
            generation_shape.min_y as i32,
            generation_shape.max_y() as i32,
            generation_shape.vertical_cell_block_count() as usize,
        );
        let mut surface_height_estimate_sampler = SurfaceHeightEstimateSampler::generate_with_cache(
            &generator.base_router.surface_estimator,
            &surface_config,
            std::mem::take(&mut self.surface_height_cache),
        );

        self.build_surface(
            generator,
            surface_biomes,
            &mut surface_height_estimate_sampler,
        );
        // Surface estimation cache is never read again after `step_to_surface`.
        drop(surface_height_estimate_sampler);
        self.surface_height_cache = FxHashMap::default();
        self.stage = StagedChunkEnum::Surface;
    }

    pub fn step_to_carvers(&mut self, generator: &super::generator::VanillaGenerator) {
        debug_assert_eq!(self.stage, StagedChunkEnum::Surface);
        super::carver::carve(self, generator);
        // Aquifer sampler is only consumed by `carver::carve`.
        self.aquifer_sampler = None;

        self.prime_heightmaps();
        self.snapshot_wg_heightmaps();
        self.stage = StagedChunkEnum::Carvers;
    }

    pub(crate) fn save_early_raw(&self) -> Option<NbtCompound> {
        if self.stage != StagedChunkEnum::Carvers {
            return None;
        }
        let heights = self.heightmaps.as_deref()?;
        self.early_raw_terrain.as_deref()?.encode(
            i32::from(self.bottom_y),
            self.height,
            &heights.surface_wg,
            &heights.ocean_floor_wg,
        )
    }

    pub(crate) fn native_biome_paint(&mut self, first: i32, last: i32, biome: &'static Biome) {
        let bottom = i32::from(self.bottom_y);
        let height = i32::from(self.height);
        if first < bottom || last >= bottom + height || first > last {
            return;
        }
        let first_section = (first - bottom) / 16;
        let last_section = (last - bottom) / 16;
        if let Some(raw) = self.early_raw_terrain.as_deref_mut()
            && let Some(key) = raw.active
        {
            // Early execution has already admitted this dimension's whole-section count.
            raw.paint(
                key,
                first_section as usize..=last_section as usize,
                biome,
                usize::from(self.height) / 16,
            );
            return;
        }
        let first_quart = first_section * 4;
        let last_quart = (last_section + 1) * 4;
        // Each X slice stores four contiguous Z cells per quart Y.
        for column in self.ensure_biome_map().chunks_exact_mut(height as usize) {
            column[first_quart as usize * 4..last_quart as usize * 4].fill(biome.id);
        }
    }

    fn apply_early_raw_biomes(&mut self, key: StructureKeys) -> bool {
        let Some(raw) = self.early_raw_terrain.as_deref_mut() else {
            return false;
        };
        if !raw.complete.contains(&key) {
            return false;
        }
        if let Some(sections) = raw.take_sections(key) {
            // The ordinary decorator calls this in STRUCTURES_PER_STEP[0] order, never in
            // footprint discovery order. Keep later producers' paints for their own callback.
            for (first, biome) in (i32::from(self.bottom_y)..).step_by(16).zip(sections) {
                if let Some(biome) = biome {
                    self.native_biome_paint(first, first + 15, biome);
                }
            }
        }
        true
    }

    pub(crate) fn prepare_native_structure_reads<T: GenerationCache>(
        cache: &mut T,
        block_registry: &dyn WorldPortalExt,
        generator: &VanillaGenerator,
    ) {
        let center = cache.get_center_chunk();
        let footprints = native::required_footprints(center);
        if footprints.is_empty() {
            return;
        }
        let raw: rustc_hash::FxHashSet<_> = footprints
            .iter()
            .filter_map(|f| f.raw_terrain)
            .filter(|key| {
                !center
                    .early_raw_terrain
                    .as_deref()
                    .is_some_and(|raw| raw.complete.contains(key))
            })
            .collect();
        if !raw.is_empty() && RawTerrain::section_count(center.height()).is_some() {
            let seed = generator.random_config.seed;
            let population_seed = WorldgenRandom::get_population_seed(
                seed,
                center.start_block_x(),
                center.start_block_z(),
            );
            Self::generate_structure_step(
                cache,
                block_registry,
                0,
                population_seed,
                seed as i64,
                Some(&raw),
            );
        }
        native::capture_floor_inputs(cache.get_center_chunk_mut(), footprints);
    }

    pub fn populate_biomes(
        &mut self,
        generator: &super::generator::VanillaGenerator,
        multi_noise_sampler: &mut MultiNoiseSampler,
    ) {
        crate::biome::reset_last_biome_leaf();
        let start_block_x = start_block_x(self.x);
        let start_block_z = start_block_z(self.z);

        let start_biome_x = biome_coords::from_block(start_block_x);
        let start_biome_z = biome_coords::from_block(start_block_z);

        match generator.biome_supplier {
            crate::biome::ActiveBiomeSupplier::Fixed(fixed) => {
                self.ensure_biome_map().fill(fixed.biome.id);
            }
            crate::biome::ActiveBiomeSupplier::End(end) => {
                let biome = end.biome(start_biome_x, 0, start_biome_z, multi_noise_sampler);
                self.ensure_biome_map().fill(biome.id);
            }
            crate::biome::ActiveBiomeSupplier::MultiNoise(multi) => {
                self.populate_biome_volume(&multi, multi_noise_sampler, true);
            }
            supplier @ (crate::biome::ActiveBiomeSupplier::DirectMultiNoise(_)
            | crate::biome::ActiveBiomeSupplier::NativeMultiNoise(_)) => {
                self.populate_biome_volume(&supplier, multi_noise_sampler, true);
            }
            supplier @ crate::biome::ActiveBiomeSupplier::Checkerboard { .. } => {
                self.populate_biome_volume(&supplier, multi_noise_sampler, false);
            }
        }
    }

    fn populate_biome_volume(
        &mut self,
        supplier: &impl BiomeSupplier,
        multi_noise_sampler: &mut MultiNoiseSampler,
        sample_volume: bool,
    ) {
        let start_block_x = start_block_x(self.x);
        let start_block_z = start_block_z(self.z);
        let start_biome_x = biome_coords::from_block(start_block_x);
        let start_biome_z = biome_coords::from_block(start_block_z);
        let min_y = self.bottom_y();
        let bottom_section = section_coords::block_to_section(min_y as i32);
        let top_section = section_coords::block_to_section(min_y as i32 + self.height() as i32 - 1);
        let min_biome_y = biome_coords::from_block(min_y as i32);

        if sample_volume {
            let biome_step = biome_coords::to_block(1);
            multi_noise_sampler.fill_volume(DensityVolume::new(
                biome_coords::from_block(CHUNK_DIM as i32) as usize,
                biome_coords::from_block(self.height() as i32) as usize,
                biome_coords::from_block(CHUNK_DIM as i32) as usize,
                start_block_x,
                min_y as i32,
                start_block_z,
                biome_step,
                biome_step,
                biome_step,
            ));
        }

        self.ensure_biome_map();
        let biomes_per_section = biome_coords::from_block(CHUNK_DIM as i32);
        supplier.fill_chunk_biomes(
            start_biome_x,
            start_biome_z,
            bottom_section,
            top_section,
            min_biome_y,
            biomes_per_section,
            multi_noise_sampler,
            |x, rel_y, z, biome_id| {
                let index = self.local_biome_pos_to_biome_index(x, rel_y, z);
                self.flat_biome_map[index] = biome_id;
            },
        );
    }

    #[expect(clippy::too_many_lines)]
    pub fn populate_noise(
        &mut self,
        generator: &super::generator::VanillaGenerator,
        noise_sampler: &mut ChunkNoiseGenerator,
        ore_random_deriver: &XoroshiroSplitter,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) {
        let full_volume = *noise_sampler.volume();
        let cell_y = (noise_sampler.vertical_cell_block_count() as usize).max(1);
        let slab_height = 32usize.max(cell_y).next_multiple_of(cell_y);

        let default_block = generator.default_block;
        let sea_level = generator.settings.sea_level;
        let skip_sampling_above_y =
            noise_sampler.skip_sampling_above_y(surface_height_estimate_sampler);
        let no_structure_replacements = self.structure_replacements.is_none();
        let default_block_sets_all_hm = {
            let block = BlockId::from_state_id(default_block.id);
            !default_block.is_air()
                && !default_block.is_liquid()
                && blocks_movement(default_block, block)
                && !block.has_tag(tag::Block::MINECRAFT_LEAVES)
        };
        let bottom_y = self.bottom_y() as i32;
        let chunk_height = self.height() as i32;
        let mut col_hm_done = [false; CHUNK_AREA];

        let mut y_end = full_volume.size_y;
        while y_end > 0 {
            let rem = y_end % slab_height;
            let slab_len = if rem == 0 { slab_height } else { rem };
            let y_start = y_end - slab_len;
            y_end = y_start;

            let slab_min_y = full_volume.min_block_y + y_start as i32 * full_volume.step_block_y;
            let volume = crate::generation::noise::router::density_volume::DensityVolume::new(
                full_volume.size_x,
                slab_len,
                full_volume.size_z,
                full_volume.min_block_x,
                slab_min_y,
                full_volume.min_block_z,
                full_volume.step_block_x,
                full_volume.step_block_y,
                full_volume.step_block_z,
            );
            let densities = noise_sampler.sample_density_volume(&volume);

            if slab_min_y > skip_sampling_above_y
                && slab_min_y >= sea_level
                && densities.density.iter().all(|&d| d <= 0.0)
            {
                continue;
            }

            let veins_ref = densities.veins.as_ref();

            for z in 0..volume.size_z {
                let block_z = volume.block_z(z);
                let local_z = block_z & 15;
                for x in 0..volume.size_x {
                    let block_x = volume.block_x(x);
                    let local_x = block_x & 15;
                    let hm_index = Self::local_position_to_height_map_index(local_x, local_z);
                    for y in (0..volume.size_y).rev() {
                        let block_y = volume.block_y(y);
                        let index = volume.index_unchecked(x, y, z);
                        let density = densities.density[index];

                        let (block_state, mark_fluid) = if density > 0.0 {
                            if let Some([toggle, ridged]) = veins_ref {
                                let t = toggle[index];
                                let r = ridged[index];
                                if t.abs() >= 0.4 && r < 0.0 {
                                    let vein = crate::generation::noise::VeinSample {
                                        toggle: t,
                                        ridged: r,
                                    };
                                    let (sampled, mark) = noise_sampler.sample_block_state(
                                        ore_random_deriver,
                                        &Vector3::new(block_x, block_y, block_z),
                                        density,
                                        Some(&vein),
                                        surface_height_estimate_sampler,
                                    );
                                    (sampled.unwrap_or(default_block), mark)
                                } else {
                                    (default_block, false)
                                }
                            } else {
                                (default_block, false)
                            }
                        } else if block_y > skip_sampling_above_y && block_y >= sea_level {
                            continue;
                        } else {
                            let (sampled, mark) = noise_sampler.sample_block_state(
                                ore_random_deriver,
                                &Vector3::new(block_x, block_y, block_z),
                                density,
                                None,
                                surface_height_estimate_sampler,
                            );
                            (sampled.unwrap_or(default_block), mark)
                        };

                        if block_state.id != BlockStateId::AIR {
                            if no_structure_replacements && col_hm_done[hm_index] {
                                let local_y = block_y - bottom_y;
                                if (0..chunk_height).contains(&local_y) {
                                    self.set_noise_block_no_hm(
                                        local_x,
                                        local_y,
                                        local_z,
                                        block_state.id,
                                    );
                                }
                            } else {
                                self.set_block_state(block_x, block_y, block_z, block_state);
                                if no_structure_replacements
                                    && default_block_sets_all_hm
                                    && block_state.id == default_block.id
                                {
                                    col_hm_done[hm_index] = true;
                                }
                            }
                            if mark_fluid && block_state.is_liquid() {
                                self.mark_pos_for_post_processing(BlockPos::new(
                                    block_x, block_y, block_z,
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn spawn_mobs<T: GenerationCache>(cache: &mut T, block_registry: &dyn WorldPortalExt) {
        let chunk = cache.get_center_chunk();
        if chunk.stage >= StagedChunkEnum::Spawn {
            return;
        }
        debug_assert_eq!(chunk.stage, StagedChunkEnum::Lighting);

        let biome = cache.get_biome_for_terrain_gen(
            section_to_block(chunk.x),
            chunk.bottom_y() as i32 + chunk.height() as i32 - 1,
            section_to_block(chunk.z),
        );
        let x = chunk.x;
        let z = chunk.z;

        block_registry.spawn_mobs_for_chunk_generation(cache, biome, x, z);

        let center = cache.get_center_chunk_mut();
        let piece_entities = center
            .take_pending_structure_entities()
            .into_iter()
            .map(|nbt| (nbt, true));
        let template_entities = center.take_pending_template_entities().into_iter();
        let entities = piece_entities
            .chain(template_entities)
            .map(|(nbt, finalize)| {
                let entity_biome = structure_entity_position(&nbt)
                    .map_or(biome, |(x, y, z)| center.get_terrain_gen_biome(x, y, z));
                (nbt, entity_biome, finalize)
            })
            .collect();
        block_registry.spawn_structure_entities(entities);

        cache.get_center_chunk_mut().stage = StagedChunkEnum::Spawn;
    }

    #[must_use]
    pub fn get_terrain_gen_biome_id(&self, x: i32, y: i32, z: i32) -> u8 {
        let biome_pos = self.get_terrain_gen_biome_pos(x, y, z);

        self.get_biome_id(biome_pos.x, biome_pos.y, biome_pos.z)
    }

    #[must_use]
    pub(crate) fn get_terrain_gen_biome_pos(&self, x: i32, y: i32, z: i32) -> Vector3<i32> {
        biome::get_biome_blend(
            self.bottom_y(),
            self.height(),
            self.biome_mixer_seed,
            x,
            y,
            z,
        )
    }

    pub(crate) fn get_terrain_gen_biome_id_from_neighborhood(
        &self,
        surface_biomes: &SurfaceBiomeNeighborhood,
        x: i32,
        y: i32,
        z: i32,
    ) -> Option<u8> {
        let biome_pos = self.get_terrain_gen_biome_pos(x, y, z);

        if biome_pos.x >> 2 == self.x && biome_pos.z >> 2 == self.z {
            return Some(self.get_biome_id(biome_pos.x, biome_pos.y, biome_pos.z));
        }

        surface_biomes.get_biome_id(biome_pos.x, biome_pos.y, biome_pos.z)
    }

    #[must_use]
    pub fn get_terrain_gen_biome(&self, x: i32, y: i32, z: i32) -> &'static Biome {
        Biome::from_id(self.get_terrain_gen_biome_id(x, y, z)).unwrap_or(&Biome::PLAINS)
    }

    #[expect(clippy::too_many_lines)]
    #[expect(
        clippy::panic,
        reason = "surface scheduling guarantees a complete 3x3 biome neighborhood"
    )]
    pub(crate) fn build_surface(
        &mut self,
        generator: &super::generator::VanillaGenerator,
        surface_biomes: &SurfaceBiomeNeighborhood,
        surface_height_estimate_sampler: &mut SurfaceHeightEstimateSampler,
    ) {
        let start_x = chunk_pos::start_block_x(self.x);
        let start_z = chunk_pos::start_block_z(self.z);
        let min_y = self.bottom_y();

        let settings = generator.settings;
        let random_config = &generator.random_config;
        let terrain_cache = &generator.terrain_cache;

        let random = &random_config.base_random_deriver;
        let mut context = MaterialRuleContext::new(
            self.generation_bottom_y(),
            self.generation_height(),
            random,
            random_config.legacy_random_source,
            random_config.seed,
            &terrain_cache.terrain_builder,
            &terrain_cache.surface_noise,
            &terrain_cache.secondary_noise,
            settings.sea_level,
        );
        context.surface_biomes = Some(surface_biomes);
        let mut vein_context = if settings.ore_veins_enabled {
            let chunk_min_y = i32::from(min_y);
            let chunk_max_y = chunk_min_y + i32::from(self.height());
            let vein_min_y = (-60).max(chunk_min_y);
            let vein_max_y = 52.min(chunk_max_y);
            let vein_height = (vein_max_y - vein_min_y).max(0) as usize;
            let volume =
                DensityVolume::with_block_step(16, vein_height, 16, start_x, vein_min_y, start_z);
            let mut router = ChunkVeinRouter::generate(&generator.base_router.vein);
            let mut vein_toggle = DensityBuffer::acquire(&volume);
            router.vein_toggle_volume(&mut vein_toggle, &volume);
            // Precompute exact per-column bitmasks of `y` offsets where `vein_toggle` passes
            // the copper (`0..50`) or iron (`-60..-8`) threshold in `VeinContext::get_density`.
            let mut col_vein_mask = [0u128; 256];
            let mut any_vein = false;
            if vein_height > 0 && vein_height <= 128 {
                let mut iron_min_toggle = [f32::INFINITY; 128];
                let mut copper_min_toggle = [f32::INFINITY; 128];
                for y_off in 0..vein_height {
                    let y = vein_min_y + y_off as i32;
                    if (-60..-8).contains(&y) {
                        let closest = (-8 - y).min(y - -60) as f32;
                        let edge = (closest.clamp(0.0, 20.0) * 0.01) - 0.2;
                        iron_min_toggle[y_off] = 0.4 - edge;
                    } else if (0..50).contains(&y) {
                        let closest = (50 - y).min(y) as f32;
                        let edge = (closest.clamp(0.0, 20.0) * 0.01) - 0.2;
                        copper_min_toggle[y_off] = 0.4 - edge;
                    }
                }
                for lz in 0..16usize {
                    for lx in 0..16usize {
                        let col = lx + lz * 16;
                        let base = col * vein_height;
                        let slice = &vein_toggle[base..base + vein_height];
                        let mut mask = 0u128;
                        for (y_off, &toggle) in slice.iter().enumerate() {
                            if toggle >= copper_min_toggle[y_off]
                                || -toggle >= iron_min_toggle[y_off]
                            {
                                mask |= 1u128 << y_off;
                            }
                        }
                        if mask != 0 {
                            col_vein_mask[col] = mask;
                            any_vein = true;
                        }
                    }
                }
            }
            any_vein.then(|| VeinContext {
                volume,
                vein_toggle,
                vein_ridged: None,
                router,
                ore_random_deriver: &random_config.ore_random_deriver,
                col_vein_mask,
            })
        } else {
            None
        };
        context.vein_context = vein_context.as_mut();
        let compiled_rule = CompiledSurfaceRule::compile(
            generator.surface_rule,
            surface_biomes,
            context.vein_context.is_some(),
            &context,
        );
        let native_surface_rules = generator
            .native_surface_rules
            .as_ref()
            .filter(|rules| rules.may_apply_in_neighborhood(surface_biomes.present_biomes()));
        let default_block_id = generator.default_block.id;
        let default_is_solid =
            !generator.default_block.is_air() && !generator.default_block.is_liquid();
        context.default_block_id = default_block_id;
        context.default_is_solid = default_is_solid;
        let min_y_i32 = i32::from(min_y);
        let max_y_inclusive = min_y_i32 + i32::from(self.height()) - 1;
        let has_eroded_badlands = surface_biomes.contains_biome(Biome::ERODED_BADLANDS.id);
        let has_frozen_ocean = surface_biomes.contains_biome(Biome::FROZEN_OCEAN.id)
            || surface_biomes.contains_biome(Biome::DEEP_FROZEN_OCEAN.id);
        let check_column_biome = has_eroded_badlands || has_frozen_ocean;

        for local_x in 0..16 {
            for local_z in 0..16 {
                let x = start_x + local_x;
                let z = start_z + local_z;

                let top_block = self.top_block_height_exclusive(local_x, local_z);

                let biome_y = if settings.legacy_random_source {
                    0
                } else {
                    top_block
                };

                let mut top_block = top_block;
                let this_biome = check_column_biome.then(|| {
                    let Some(id) = self.get_terrain_gen_biome_id_from_neighborhood(
                        surface_biomes,
                        x,
                        biome_y,
                        z,
                    ) else {
                        panic!("surface biome neighborhood must cover fuzzy biome lookup");
                    };
                    if id == Biome::ERODED_BADLANDS {
                        terrain_cache
                            .terrain_builder
                            .place_badlands_pillar(self, x, z, top_block);
                        top_block = self.top_block_height_exclusive(local_x, local_z);
                    }
                    id
                });

                context.init_horizontal(x, z);

                let uses_prelim = compiled_rule.uses_preliminary_surface();
                // Once `y < prelim_y`, the strictly-decreasing loop never returns above
                // `prelim_y`, so `uses_ceiling` above `prelim_y` does not block the fast path
                // when `below_prelim_root` uses no column state (Floor or Ceiling).
                let fast_below_prelim = uses_prelim
                    && native_surface_rules.is_none()
                    && !compiled_rule.below_prelim_uses_column_state();
                let (below_min_y, below_max_y) = compiled_rule.below_prelim_bounds();
                let (below_no_vein_min_y, below_no_vein_max_y) =
                    compiled_rule.below_prelim_no_vein_bounds();
                let mut prelim_y: Option<i32> = None;
                let mut below_prelim_start: Option<i32> = None;
                let hm_index = Self::local_position_to_height_map_index(local_x, local_z);
                let mut min_hm = self.heightmaps.as_ref().map_or(i16::MIN, |hm| {
                    hm.ocean_floor[hm_index].min(hm.motion_blocking_no_leaves[hm_index])
                });
                let mut stone_depth_above = 0;
                let mut fluid_height = i32::MIN;
                let y_start = top_block.min(max_y_inclusive);
                for y in (min_y_i32..=y_start).rev() {
                    if fast_below_prelim
                        && let Some(py) = prelim_y
                        && y < py
                    {
                        below_prelim_start = Some(y);
                        break;
                    }
                    let state_id = self.get_block_state_raw(local_x, y - min_y_i32, local_z);
                    if state_id == BlockStateId::AIR {
                        stone_depth_above = 0;
                        fluid_height = i32::MIN;
                        continue;
                    }
                    if !(default_is_solid && state_id == default_block_id) {
                        let state = state_id.to_state();
                        if state.is_air() {
                            stone_depth_above = 0;
                            fluid_height = i32::MIN;
                            continue;
                        }
                        if state.is_liquid() {
                            if fluid_height == i32::MIN {
                                fluid_height = y + 1;
                            }
                            continue;
                        }
                    }
                    if fast_below_prelim {
                        let py = *prelim_y.get_or_insert_with(|| {
                            estimate_surface_height(&mut context, surface_height_estimate_sampler)
                        });
                        if y < py {
                            below_prelim_start = Some(y);
                            break;
                        }
                    }

                    stone_depth_above += 1;
                    context.init_vertical_lazy_ceiling(stone_depth_above, y, fluid_height);

                    let pos = Vector3::new(x, y, z);
                    let new_state = if uses_prelim {
                        let py = *prelim_y.get_or_insert_with(|| {
                            estimate_surface_height(&mut context, surface_height_estimate_sampler)
                        });
                        compiled_rule.try_apply_with_prelim(
                            y >= py,
                            self,
                            &mut context,
                            surface_height_estimate_sampler,
                        )
                    } else {
                        compiled_rule.try_apply(self, &mut context, surface_height_estimate_sampler)
                    };

                    if let Some(rules) = native_surface_rules
                        && state_id == generator.default_block.id
                        && new_state.is_none_or(|state| state.id.to_block_id() != Block::BEDROCK.id)
                    {
                        let biome = context.get_biome(self);
                        if rules.replaces_biome(biome) {
                            let stone_depth_below = context.stone_depth_below(self);
                            let preliminary_surface = *prelim_y.get_or_insert_with(|| {
                                estimate_surface_height(
                                    &mut context,
                                    surface_height_estimate_sampler,
                                )
                            });
                            let sample = super::native_biomes::SurfaceSample {
                                seed: context.world_seed,
                                dimension: generator.dimension.minecraft_name,
                                biome,
                                position: [x, y, z],
                                original: new_state.map_or(state_id, |state| state.id),
                                minimum_y: i32::from(context.min_y),
                                maximum_y_exclusive: i32::from(context.min_y)
                                    + i32::from(context.height),
                                sea_level: context.sea_level,
                                stone_depth_above,
                                stone_depth_below,
                                surface_depth: context.run_depth,
                                fluid_height: (fluid_height != i32::MIN).then_some(fluid_height),
                                preliminary_surface,
                            };
                            if let Some(replacement) = rules.replace(sample)
                                && (replacement == state_id
                                    || super::native_features::replace_native_state(
                                        self,
                                        &pos,
                                        state_id,
                                        replacement,
                                    ))
                            {
                                continue;
                            }
                        }
                    }

                    if let Some(state) = new_state {
                        if (y as i16) < min_hm {
                            let idx =
                                Self::local_pos_to_block_index(local_x, y - min_y_i32, local_z);
                            if idx < self.flat_block_map.len() {
                                self.flat_block_map.set_if_changed(idx, state.id);
                            } else {
                                self.set_block_state(x, y, z, state);
                            }
                        } else {
                            self.set_block_state(x, y, z, state);
                            if let Some(hm) = &self.heightmaps {
                                min_hm = hm.ocean_floor[hm_index]
                                    .min(hm.motion_blocking_no_leaves[hm_index]);
                            }
                        }
                        if state.is_liquid() || state.is_waterlogged() {
                            self.mark_pos_for_post_processing(BlockPos::new(x, y, z));
                        }
                    }
                }
                if let Some(start_y) = below_prelim_start {
                    let (col_vein_mask, vein_min_y, vein_max_y) =
                        context.vein_context.as_deref().map_or((0u128, 0, 0), |vc| {
                            (
                                vc.col_mask(local_x, local_z),
                                vc.volume.min_block_y,
                                vc.volume.min_block_y + vc.volume.size_y as i32,
                            )
                        });
                    let (hi, lo) = if col_vein_mask == 0 {
                        (
                            start_y.min(below_no_vein_max_y),
                            min_y_i32.max(below_no_vein_min_y),
                        )
                    } else {
                        (start_y.min(below_max_y), min_y_i32.max(below_min_y))
                    };
                    for by in (lo..=hi).rev() {
                        let vein_active = col_vein_mask != 0
                            && by >= vein_min_y
                            && by < vein_max_y
                            && ((col_vein_mask >> (by - vein_min_y) as u32) & 1) != 0;
                        let action = if vein_active {
                            compiled_rule.below_prelim_action(by)
                        } else {
                            compiled_rule.below_prelim_no_vein_action(by)
                        };
                        if matches!(action, BelowPrelimYAction::None) {
                            continue;
                        }
                        let state_id = self.get_block_state_raw(local_x, by - min_y_i32, local_z);
                        if state_id == BlockStateId::AIR {
                            continue;
                        }
                        if !(default_is_solid && state_id == default_block_id) {
                            let state = state_id.to_state();
                            if state.is_air() || state.is_liquid() {
                                continue;
                            }
                        }
                        let new_state = match action {
                            BelowPrelimYAction::None => continue,
                            BelowPrelimYAction::Const(state) => Some(state),
                            BelowPrelimYAction::Dynamic => {
                                context.init_vertical(1, 1, by, i32::MIN);
                                if vein_active {
                                    compiled_rule.eval_below_prelim(
                                        self,
                                        &mut context,
                                        surface_height_estimate_sampler,
                                    )
                                } else {
                                    compiled_rule.eval_below_prelim_no_vein(
                                        self,
                                        &mut context,
                                        surface_height_estimate_sampler,
                                    )
                                }
                            }
                        };
                        if let Some(state) = new_state {
                            if (by as i16) < min_hm {
                                let idx = Self::local_pos_to_block_index(
                                    local_x,
                                    by - min_y_i32,
                                    local_z,
                                );
                                if idx < self.flat_block_map.len() {
                                    self.flat_block_map.set_if_changed(idx, state.id);
                                } else {
                                    self.set_block_state(x, by, z, state);
                                }
                            } else {
                                self.set_block_state(x, by, z, state);
                                if let Some(hm) = &self.heightmaps {
                                    min_hm = hm.ocean_floor[hm_index]
                                        .min(hm.motion_blocking_no_leaves[hm_index]);
                                }
                            }
                            if state.is_liquid() || state.is_waterlogged() {
                                self.mark_pos_for_post_processing(BlockPos::new(x, by, z));
                            }
                        }
                    }
                }
                if let Some(this_biome) = this_biome
                    && (this_biome == Biome::FROZEN_OCEAN || this_biome == Biome::DEEP_FROZEN_OCEAN)
                {
                    let surface_estimate =
                        estimate_surface_height(&mut context, surface_height_estimate_sampler);

                    terrain_cache.terrain_builder.place_iceberg(
                        self,
                        Biome::from_id(this_biome).unwrap_or(&Biome::PLAINS),
                        x,
                        z,
                        surface_estimate,
                        top_block,
                        settings.sea_level,
                        &random_config.base_random_deriver,
                    );
                }
            }
        }
    }

    /// Places the structure pieces that reach into the center chunk, without decorating it.
    pub fn generate_structures<T: GenerationCache>(
        cache: &mut T,
        block_registry: &dyn WorldPortalExt,
        random_config: &GlobalRandomConfig,
    ) {
        let (center_x, center_z) = {
            let chunk = cache.get_center_chunk();
            (chunk.x, chunk.z)
        };
        let start_block_x = chunk_pos::start_block_x(center_x);
        let start_block_z = chunk_pos::start_block_z(center_z);
        let population_seed =
            WorldgenRandom::get_population_seed(random_config.seed, start_block_x, start_block_z);
        for step in 0..11 {
            Self::generate_structure_step(
                cache,
                block_registry,
                step,
                population_seed,
                random_config.seed as i64,
                None,
            );
        }
    }

    pub fn generate_features_and_structure<T: GenerationCache>(
        cache: &mut T,
        block_registry: &dyn WorldPortalExt,
        generator: &VanillaGenerator,
    ) {
        let random_config = &generator.random_config;
        let (center_x, center_z, min_y, generation_min_y, generation_height) = {
            let chunk = cache.get_center_chunk();
            (
                chunk.x,
                chunk.z,
                chunk.bottom_y() as i32,
                chunk.generation_bottom_y(),
                chunk.generation_height(),
            )
        };

        // Vanilla gathers every biome stored in the 3x3 chunk neighborhood before selecting the
        // globally ordered feature set.
        let mut possible_biomes = Vec::new();
        let mut seen_biomes = [false; 256];
        for chunk_x in center_x - 1..=center_x + 1 {
            for chunk_z in center_z - 1..=center_z + 1 {
                if let Some(chunk) = cache.get_chunk(chunk_x, chunk_z) {
                    for &biome_id in &chunk.flat_biome_map {
                        let slot = &mut seen_biomes[usize::from(biome_id)];
                        if !*slot {
                            *slot = true;
                            possible_biomes.push(biome_id);
                        }
                    }
                }
            }
        }

        let start_block_x = chunk_pos::start_block_x(center_x);
        let start_block_z = chunk_pos::start_block_z(center_z);
        let origin_pos = BlockPos::new(start_block_x, min_y, start_block_z);

        let population_seed =
            WorldgenRandom::get_population_seed(random_config.seed, start_block_x, start_block_z);

        for chunk_x in center_x - 1..=center_x + 1 {
            for chunk_z in center_z - 1..=center_z + 1 {
                if let Some(chunk) = cache.get_chunk_mut(chunk_x, chunk_z)
                    && chunk
                        .heightmaps
                        .as_deref()
                        .is_none_or(|hm| hm.surface_wg[0] == i16::MIN)
                {
                    chunk.prime_heightmaps();
                    chunk.snapshot_wg_heightmaps();
                }
            }
        }

        let mut selected = Vec::new();
        let mut native_step_ctx = super::native_features::StepContext::new();
        for step in 0..11 {
            Self::generate_structure_step(
                cache,
                block_registry,
                step,
                population_seed,
                random_config.seed as i64,
                None,
            );

            if let Some(order) = generator.feature_order.as_ref() {
                order.select_into(&possible_biomes, step, &mut selected);
            } else {
                select_features_into(&possible_biomes, step, &mut selected);
            }

            for &(global_index, feature_enum) in &selected {
                if let Some(feature) = PlacedFeature::lookup(&feature_enum) {
                    let decorator_seed =
                        get_decorator_seed(population_seed, global_index as u64, step as u64);
                    let mut random =
                        RandomGenerator::Worldgen(WorldgenRandom::from_seed(decorator_seed));

                    feature.generate(
                        cache,
                        block_registry,
                        generation_min_y,
                        generation_height,
                        feature_enum,
                        &mut random,
                        origin_pos,
                    );
                }
            }
            super::native_features::run_step(cache, generator, step, &mut native_step_ctx);
        }

        let center = cache.get_center_chunk_mut();
        center.early_raw_terrain = None;
        center.finish_structure_entities();
        center.stage = StagedChunkEnum::Features;
    }

    fn generate_structure_step<T: GenerationCache>(
        cache: &mut T,
        block_registry: &dyn WorldPortalExt,
        step: usize,
        population_seed: u64,
        world_seed: i64,
        early_raw: Option<&rustc_hash::FxHashSet<StructureKeys>>,
    ) {
        static STRUCTURES_PER_STEP: LazyLock<[Vec<StructureKeys>; 11]> = LazyLock::new(|| {
            let mut steps: [Vec<StructureKeys>; 11] = Default::default();
            for name in StructureKeys::all_names() {
                if let Some(key) = StructureKeys::from_name(name) {
                    let s = Structure::get(&key);
                    steps[s.step.ordinal()].push(key);
                }
            }
            steps
        });

        let (center_x, center_z) = {
            let center_chunk = cache.get_center_chunk();
            (center_chunk.x, center_chunk.z)
        };

        let structures = &STRUCTURES_PER_STEP[step];
        for (index, &structure_key) in structures.iter().enumerate() {
            if let Some(keys) = early_raw {
                if !keys.contains(&structure_key)
                    || cache
                        .get_center_chunk()
                        .early_raw_terrain
                        .as_deref()
                        .is_some_and(|raw| !raw.can_admit())
                {
                    continue;
                }
            } else if step == 0
                && cache
                    .get_center_chunk_mut()
                    .apply_early_raw_biomes(structure_key)
            {
                // Already ran this exact writer once, with the same seed and clip.
                continue;
            }
            let tasks = Self::structure_collectors(cache, structure_key, center_x, center_z);

            if tasks.is_empty() {
                if early_raw.is_some() {
                    cache
                        .get_center_chunk_mut()
                        .early_raw_terrain
                        .get_or_insert_with(Default::default)
                        .complete
                        .push(structure_key);
                }
                continue;
            }
            if early_raw.is_some() {
                cache
                    .get_center_chunk_mut()
                    .early_raw_terrain
                    .get_or_insert_with(Default::default)
                    .active = Some(structure_key);
            }

            let decorator_seed = get_decorator_seed(population_seed, index as u64, step as u64);
            let mut random = RandomGenerator::Worldgen(WorldgenRandom::from_seed(decorator_seed));

            cache.get_center_chunk_mut().structure_replacements =
                super::structure::replacement::for_structure(structure_key);
            for collector_arc in tasks {
                let mut collector = collector_arc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                collector.generate_in_chunk(cache, block_registry, &mut random, world_seed);
            }
            let center = cache.get_center_chunk_mut();
            center.structure_replacements = None;
            if let Some(raw) = center.early_raw_terrain.as_deref_mut()
                && let Some(executed) = raw.active.take()
            {
                raw.complete.push(executed);
            }
        }
    }

    fn structure_collectors<T: GenerationCache>(
        cache: &T,
        structure_key: StructureKeys,
        center_x: i32,
        center_z: i32,
    ) -> Vec<Arc<Mutex<StructurePiecesCollector>>> {
        let mut tasks = Vec::new();
        {
            let center_chunk = cache.get_center_chunk();

            for (id, instance) in &center_chunk.structure_starts {
                if *id == structure_key {
                    match instance {
                        StructureInstance::Start(pos) => tasks.push(pos.collector.clone()),
                        StructureInstance::Reference(collector) => {
                            let collector_arc = collector.clone();
                            if !tasks.iter().any(|t| Arc::ptr_eq(t, &collector_arc)) {
                                tasks.push(collector_arc);
                            }
                        }
                    }
                }
            }

            for (id, collector_arc) in &center_chunk.structure_references {
                if *id == structure_key && !tasks.iter().any(|t| Arc::ptr_eq(t, collector_arc)) {
                    tasks.push(collector_arc.clone());
                }
            }

            let start_x = chunk_pos::start_block_x(center_x);
            let start_z = chunk_pos::start_block_z(center_z);
            let end_x = start_x + 15;
            let end_z = start_z + 15;

            let radius = 8;
            for dx in -radius..=radius {
                for dz in -radius..=radius {
                    if dx == 0 && dz == 0 {
                        continue;
                    }

                    let neighbor_x = center_x + dx;
                    let neighbor_z = center_z + dz;

                    if let Some(neighbor) = cache.try_get_proto_chunk(neighbor_x, neighbor_z) {
                        for (id, instance) in &neighbor.structure_starts {
                            if *id == structure_key
                                && let StructureInstance::Start(pos) = instance
                                && pos
                                    .get_bounding_box()
                                    .intersects_raw_xz(start_x, start_z, end_x, end_z)
                            {
                                let collector_arc = pos.collector.clone();
                                if !tasks.iter().any(|t| Arc::ptr_eq(t, &collector_arc)) {
                                    tasks.push(collector_arc);
                                }
                            }
                        }
                    }
                }
            }
        }
        tasks
    }

    /// Returns every biome allowed by at least one structure in the set.
    #[must_use]
    pub fn get_allowed_biomes(set: &StructureSet) -> Vec<u16> {
        let mut allowed_biomes = Vec::new();
        for entry in set.structures {
            allowed_biomes.extend_from_slice(Self::structure_biomes(entry.structure));
        }
        allowed_biomes
    }

    /// The biomes a structure may start in (vanilla `Structure.biomes()`).
    #[must_use]
    pub fn structure_biomes(key: StructureKeys) -> &'static [u16] {
        crate::generation::structure::structure_biome_ids(key, Structure::get(&key))
            .unwrap_or_default()
    }

    /// Returns the deterministic weighted fallback order for structures in a set.
    pub(crate) fn weighted_structure_order(
        entries: &[WeightedEntry],
        seed: u64,
        chunk_x: i32,
        chunk_z: i32,
    ) -> Vec<WeightedEntry> {
        let mut candidates = entries.to_vec();
        let large_feature_seed = get_large_feature_seed(seed, chunk_x, chunk_z);
        let mut random = LegacyRand::from_seed(large_feature_seed);
        let mut total_weight: u32 = candidates.iter().map(|entry| entry.weight).sum();
        let mut ordered = Vec::with_capacity(candidates.len());

        while !candidates.is_empty() {
            let mut roll = random.next_bounded_i32(total_weight as i32);
            let mut selected_idx = 0;

            for (index, entry) in candidates.iter().enumerate() {
                roll -= entry.weight as i32;
                if roll < 0 {
                    selected_idx = index;
                    break;
                }
            }

            let selected = candidates.remove(selected_idx);
            total_weight -= selected.weight;
            ordered.push(selected);
        }

        ordered
    }

    /// Creates the structure starts owned by this chunk.
    pub fn set_structure_starts(&mut self, generator: &super::generator::VanillaGenerator) {
        self.set_structure_starts_in(StructureContext {
            generator,
            starts: generator
                .global_structure_cache
                .structure_starts()
                .lookup(&std::cell::Cell::new(false)),
            enabled_sets: &generator.enabled_structure_sets,
            height_sampler: &mut NoiseHeightSampler::new(generator),
            biome_supplier: &generator.biome_supplier,
        });
    }

    /// Creates the structure starts owned by this chunk in `ctx`'s terrain and biomes.
    pub fn set_structure_starts_in(&mut self, ctx: StructureContext<'_>) {
        debug_assert_eq!(self.stage, StagedChunkEnum::Biomes);
        let StructureContext {
            generator,
            starts,
            enabled_sets: _,
            height_sampler,
            biome_supplier,
        } = ctx;
        let random_config = &generator.random_config;
        let global_cache = &generator.global_structure_cache;
        let calculator = &generator.structure_calculator;

        let seed = random_config.seed;

        let mut multi_noise_sampler: Option<MultiNoiseSampler<'_>> = None;

        for (i, set) in StructureSet::all().iter().enumerate() {
            if !generator.enabled_structure_sets.contains(&i) {
                continue;
            }

            if !should_generate_structure(&set.placement, calculator, self.x, self.z, global_cache)
            {
                continue;
            }

            if set.structures.len() == 1 {
                if let Some(entry) = set.structures.first() {
                    self.try_set_structure_start(
                        starts,
                        entry,
                        generator,
                        height_sampler,
                        biome_supplier,
                        &mut multi_noise_sampler,
                    );
                }
                continue;
            }

            for entry in Self::weighted_structure_order(set.structures, seed, self.x, self.z) {
                if self.try_set_structure_start(
                    starts,
                    &entry,
                    generator,
                    height_sampler,
                    biome_supplier,
                    &mut multi_noise_sampler,
                ) {
                    break;
                }
            }
        }
        self.stage = StagedChunkEnum::StructureStart;
    }

    /// Attempts to create and store the selected structure start in this chunk.
    fn try_set_structure_start<'a>(
        &mut self,
        starts: StructureStartLookup<'_>,
        entry: &WeightedEntry,
        generator: &'a super::generator::VanillaGenerator,
        height_sampler: &mut dyn HeightSampler,
        biome_supplier: &dyn BiomeSupplier,
        multi_noise_sampler: &mut Option<MultiNoiseSampler<'a>>,
    ) -> bool {
        let chunk_x = self.x;
        let chunk_z = self.z;
        let min_y = (self.generation_bottom_y() as i32).max(self.bottom_y() as i32);
        let height = self.generation_height().min(self.height());
        let position = starts.get_or_compute(entry.structure, chunk_x, chunk_z, || {
            let mns = multi_noise_sampler.get_or_insert_with(|| {
                MultiNoiseSampler::generate(&generator.base_router.multi_noise)
            });
            let structure = Structure::get(&entry.structure);
            let context = StructureGeneratorContext {
                seed: generator.random_config.seed as i64,
                chunk_x,
                chunk_z,
                random: create_chunk_random(generator.random_config.seed as i64, chunk_x, chunk_z),
                sea_level: generator.settings.sea_level,
                min_y,
                height,
                height_sampler: Some(height_sampler),
                structure_key: Some(entry.structure),
            };
            lazily_generate_structure(&entry.structure, structure, context, biome_supplier, mns)
        });

        if let Some(pos) = position {
            self.structure_starts
                .insert(entry.structure, StructureInstance::Start(pos));
            return true;
        }
        false
    }

    /// Every `wanted` structure start, from this chunk or up to 8 chunks away, that reaches
    /// into the chunk at `chunk_x`, `chunk_z`.
    #[expect(clippy::too_many_lines)]
    pub(crate) fn structure_references_in_chunk(
        ctx: StructureContext<'_>,
        chunk_x: i32,
        chunk_z: i32,
        chunk_min_y: i32,
        chunk_height: u16,
        wanted: impl Fn(StructureKeys) -> bool,
    ) -> Vec<(StructureKeys, Arc<Mutex<StructurePiecesCollector>>)> {
        let StructureContext {
            generator,
            starts,
            enabled_sets: _,
            height_sampler,
            biome_supplier,
        } = ctx;
        let random_config = &generator.random_config;
        let settings = generator.settings;
        let noise_router = &generator.base_router;
        let global_cache = &generator.global_structure_cache;
        let calculator = &generator.structure_calculator;

        let start_x = chunk_pos::start_block_x(chunk_x);
        let start_z = chunk_pos::start_block_z(chunk_z);
        let end_x = start_x + 15;
        let end_z = start_z + 15;

        let seed = random_config.seed as i64;

        let blender = Blender::empty();
        let biome_supplier = blender.get_biome_supplier(biome_supplier);
        let mut multi_noise_sampler = None;

        let mut references = Vec::new();
        let mut candidate_chunks = Vec::with_capacity(4);

        for (set_index, set) in StructureSet::all().iter().enumerate() {
            if !generator.enabled_structure_sets.contains(&set_index)
                || !set.structures.iter().any(|entry| wanted(entry.structure))
            {
                continue;
            }

            candidate_chunks.clear();

            match &set.placement.placement_type {
                StructurePlacementType::RandomSpread(spread) => {
                    let min_rx = pumpkin_util::math::floor_div(chunk_x - 8, spread.spacing);
                    let max_rx = pumpkin_util::math::floor_div(chunk_x + 8, spread.spacing);
                    let min_rz = pumpkin_util::math::floor_div(chunk_z - 8, spread.spacing);
                    let max_rz = pumpkin_util::math::floor_div(chunk_z + 8, spread.spacing);

                    for rx in min_rx..=max_rx {
                        for rz in min_rz..=max_rz {
                            let (cx, cz) =
                                crate::generation::structure::placement::get_structure_chunk_in_region(
                                    spread,
                                    seed,
                                    rx,
                                    rz,
                                    set.placement.salt,
                                );
                            if (cx - chunk_x).abs() <= 8 && (cz - chunk_z).abs() <= 8 {
                                candidate_chunks.push((cx, cz));
                            }
                        }
                    }
                }
                StructurePlacementType::ConcentricRings(placement) => {
                    global_cache.collect_strongholds_in_range(
                        seed,
                        placement,
                        chunk_x,
                        chunk_z,
                        8,
                        &mut candidate_chunks,
                    );
                }
            }

            for &(candidate_chunk_x, candidate_chunk_z) in &candidate_chunks {
                if !should_generate_structure(
                    &set.placement,
                    calculator,
                    candidate_chunk_x,
                    candidate_chunk_z,
                    global_cache,
                ) {
                    continue;
                }

                let entries = if set.structures.len() == 1 {
                    set.structures.to_vec()
                } else {
                    Self::weighted_structure_order(
                        set.structures,
                        random_config.seed,
                        candidate_chunk_x,
                        candidate_chunk_z,
                    )
                };

                for entry in entries {
                    let structure = Structure::get(&entry.structure);

                    // A structure's placement depends only on its start chunk and the
                    // world seed, so cache it: otherwise every surrounding chunk whose
                    // references overlap it would re-run the (expensive) jigsaw
                    // expansion. `context` is only built on a cache miss.
                    let start_data = starts.get_or_compute(
                        entry.structure,
                        candidate_chunk_x,
                        candidate_chunk_z,
                        || {
                            let mns = multi_noise_sampler.get_or_insert_with(|| {
                                MultiNoiseSampler::generate(&noise_router.multi_noise)
                            });
                            let context = StructureGeneratorContext {
                                seed,
                                chunk_x: candidate_chunk_x,
                                chunk_z: candidate_chunk_z,
                                random: create_chunk_random(
                                    seed,
                                    candidate_chunk_x,
                                    candidate_chunk_z,
                                ),
                                sea_level: settings.sea_level,
                                min_y: chunk_min_y,
                                height: chunk_height,
                                height_sampler: Some(&mut *height_sampler),
                                structure_key: Some(entry.structure),
                            };
                            lazily_generate_structure(
                                &entry.structure,
                                structure,
                                context,
                                &biome_supplier,
                                mns,
                            )
                        },
                    );

                    if let Some(start_data) = start_data {
                        if wanted(entry.structure)
                            && start_data
                                .get_adjusted_bounding_box(&entry.structure)
                                .intersects_raw_xz(start_x, start_z, end_x, end_z)
                        {
                            references.push((entry.structure, start_data.collector));
                        }
                        break;
                    }
                }
            }
        }

        references
    }

    /// Adds references to nearby structure starts that intersect this chunk.
    pub fn set_structure_references(&mut self, generator: &super::generator::VanillaGenerator) {
        self.set_structure_references_in(StructureContext {
            generator,
            starts: generator
                .global_structure_cache
                .structure_starts()
                .lookup(&std::cell::Cell::new(false)),
            enabled_sets: &generator.enabled_structure_sets,
            height_sampler: &mut NoiseHeightSampler::new(generator),
            biome_supplier: &generator.biome_supplier,
        });
    }

    /// Adds references to nearby structure starts in `ctx` that intersect this chunk.
    pub fn set_structure_references_in(&mut self, ctx: StructureContext<'_>) {
        debug_assert_eq!(self.stage, StagedChunkEnum::StructureStart);
        // Matches vanilla WorldGenerationContext:
        // minY = Math.max(heightAccessor.getMinY(), generator.getMinY())
        // height = Math.min(heightAccessor.getHeight(), generator.getGenDepth())
        let chunk_min_y = (self.generation_bottom_y() as i32).max(self.bottom_y() as i32);
        let chunk_height = self.generation_height().min(self.height());
        let references = Self::structure_references_in_chunk(
            ctx,
            self.x,
            self.z,
            chunk_min_y,
            chunk_height,
            |_| true,
        );

        for (key, pos) in references {
            self.structure_starts
                .entry(key)
                .or_insert_with(|| StructureInstance::Reference(pos.clone()));
            self.structure_references.push((key, pos));
        }

        self.stage = StagedChunkEnum::StructureReferences;
    }

    const fn start_cell_x(&self, horizontal_cell_block_count: i32) -> i32 {
        self.start_block_x() / horizontal_cell_block_count
    }

    const fn start_cell_z(&self, horizontal_cell_block_count: i32) -> i32 {
        self.start_block_z() / horizontal_cell_block_count
    }

    const fn start_block_x(&self) -> i32 {
        start_block_x(self.x)
    }

    const fn start_block_z(&self) -> i32 {
        start_block_z(self.z)
    }
}

impl BlockAccessor for ProtoChunk {
    fn get_block(&self, position: &BlockPos) -> &'static Block {
        self.get_block_state(&position.0).to_block()
    }

    fn get_block_state(&self, position: &BlockPos) -> &'static BlockState {
        self.get_block_state(&position.0).to_state()
    }

    fn get_block_state_id(&self, position: &BlockPos) -> BlockStateId {
        self.get_block_state(&position.0)
    }

    fn get_block_and_state(&self, position: &BlockPos) -> (&'static Block, &'static BlockState) {
        let id = self.get_block_state(&position.0);
        BlockState::from_id_with_block(id)
    }
}

impl BlockPlacer for ProtoChunk {
    fn get_block_state(&self, pos: &Vector3<i32>) -> BlockStateId {
        self.get_block_state(pos)
    }

    fn set_block_state(&mut self, pos: &Vector3<i32>, state: &BlockState) {
        Self::set_block_state(self, pos.x, pos.y, pos.z, state);
    }

    fn add_block_entity(&mut self, nbt: NbtCompound) {
        self.add_block_entity(nbt);
    }

    fn add_template_entity(&mut self, nbt: NbtCompound, finalize: bool) {
        self.add_template_entity(nbt, finalize);
    }

    fn get_height(&self, heightmap: HeightMap, x: i32, z: i32) -> Option<i32> {
        Some(self.get_top_y(&heightmap, x, z))
    }
}

impl GenerationCache for ProtoChunk {
    fn contains_feature_position(&self, pos: BlockPos) -> bool {
        pos.0.x >> 4 == self.x
            && pos.0.z >> 4 == self.z
            && (0..i32::from(self.height())).contains(&(pos.0.y - i32::from(self.bottom_y())))
    }

    fn get_center_chunk_mut(&mut self) -> &mut ProtoChunk {
        self
    }
    fn get_center_chunk(&self) -> &ProtoChunk {
        self
    }
    fn get_chunk_mut(&mut self, cx: i32, cz: i32) -> Option<&mut ProtoChunk> {
        (cx == self.x && cz == self.z).then_some(self)
    }
    fn get_chunk(&self, cx: i32, cz: i32) -> Option<&ProtoChunk> {
        (cx == self.x && cz == self.z).then_some(self)
    }
    fn try_get_proto_chunk(&self, cx: i32, cz: i32) -> Option<&ProtoChunk> {
        self.get_chunk(cx, cz)
    }
    // Like `Cache`, other chunks read as air and ignore writes; the inherent accessors would
    // wrap the position back into this chunk.
    fn get_block_state(&self, pos: &Vector3<i32>) -> BlockStateId {
        if pos.x >> 4 != self.x || pos.z >> 4 != self.z {
            return BlockStateId::AIR;
        }
        Self::get_block_state(self, pos)
    }
    fn get_fluid_and_fluid_state(&self, pos: &Vector3<i32>) -> (&'static Fluid, FluidState) {
        Fluid::fluid_state_of(GenerationCache::get_block_state(self, pos))
    }
    fn set_block_state(&mut self, pos: &Vector3<i32>, block_state: &BlockState) {
        if pos.x >> 4 == self.x && pos.z >> 4 == self.z {
            self.set_generation_block_state(pos, block_state);
        }
    }
    fn add_block_entity(&mut self, pos: &Vector3<i32>, nbt: NbtCompound) {
        if pos.x >> 4 == self.x && pos.z >> 4 == self.z {
            self.add_block_entity(nbt);
        }
    }
    fn top_motion_blocking_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::top_motion_blocking_block_height_exclusive(self, x, z)
    }
    fn top_motion_blocking_block_no_leaves_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::top_motion_blocking_block_no_leaves_height_exclusive(self, x, z)
    }
    fn get_top_y(&self, heightmap: &HeightMap, x: i32, z: i32) -> i32 {
        Self::get_top_y(self, heightmap, x, z)
    }
    fn top_block_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::top_block_height_exclusive(self, x, z)
    }
    fn top_block_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::top_block_wg_height_exclusive(self, x, z)
    }
    fn ocean_floor_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::ocean_floor_height_exclusive(self, x, z)
    }
    fn ocean_floor_wg_height_exclusive(&self, x: i32, z: i32) -> i32 {
        Self::ocean_floor_wg_height_exclusive(self, x, z)
    }
    fn is_air(&self, local_pos: &Vector3<i32>) -> bool {
        is_air(GenerationCache::get_block_state(self, local_pos))
    }
    fn get_biome_for_terrain_gen(&self, x: i32, y: i32, z: i32) -> &'static Biome {
        let biome_pos = self.get_terrain_gen_biome_pos(x, y, z);
        Self::get_biome(self, biome_pos.x, biome_pos.y, biome_pos.z)
    }
    fn get_blending_data(
        &self,
        _cx: i32,
        _cz: i32,
    ) -> Option<&crate::generation::blender::blending_data::BlendingData> {
        None
    }
    fn get_sea_level(&self) -> i32 {
        Self::get_sea_level(self)
    }
}

fn structure_entity_position(nbt: &NbtCompound) -> Option<(i32, i32, i32)> {
    let pos = nbt.get_list("Pos")?;
    let coordinate = |index: usize| {
        pos.get(index)?
            .extract_double()
            .map(|value| value.floor() as i32)
    };
    Some((coordinate(0)?, coordinate(1)?, coordinate(2)?))
}

#[cfg(test)]
mod noise_slab_tests {
    use super::*;
    use crate::generation::{
        generator::{GeneratorInit, VanillaGenerator, WorldGenerator},
        noise::{
            CHUNK_DIM, ChunkNoiseGenerator,
            router::{
                density_volume::DensityVolume,
                surface_height_sampler::{
                    SurfaceHeightEstimateSampler, SurfaceHeightSamplerBuilderOptions,
                },
            },
        },
        positions::chunk_pos,
        proto_chunk::StandardChunkFluidLevelSampler,
    };
    use pumpkin_data::{Block, dimension::Dimension};
    use pumpkin_util::{math::vector3::Vector3, world_seed::Seed};

    #[test]
    #[expect(clippy::too_many_lines)]
    fn populate_noise_slabs_match_full_volume() {
        let world_gen = WorldGenerator::Noise(std::sync::Arc::new(VanillaGenerator::new(
            Seed(20261126),
            Dimension::OVERWORLD,
        )));
        let WorldGenerator::Noise(generator) = &world_gen else {
            unreachable!()
        };
        let settings = generator.settings;
        let shape = &settings.shape;
        let surface_config = SurfaceHeightSamplerBuilderOptions::new(
            i32::from(shape.min_y),
            i32::from(shape.max_y()),
            shape.vertical_cell_block_count() as usize,
        );

        for (cx, cz) in [(0, 0), (1, -2), (-5, 7), (12, 13)] {
            let mut chunk_slab = ProtoChunk::new(cx, cz, &world_gen);
            let mut chunk_full = ProtoChunk::new(cx, cz, &world_gen);

            let start_x = chunk_pos::start_block_x(cx);
            let start_z = chunk_pos::start_block_z(cz);
            let volume = DensityVolume::with_block_step(
                CHUNK_DIM as usize,
                shape.height as usize,
                CHUNK_DIM as usize,
                start_x,
                i32::from(shape.min_y),
                start_z,
            );

            let make_fluid = || {
                StandardChunkFluidLevelSampler::new(
                    FluidLevel::new(
                        settings.sea_level,
                        Block::from_state_id(settings.default_fluid.id),
                    ),
                    FluidLevel::new(-54, &Block::LAVA),
                )
            };

            let mut sampler_slab = ChunkNoiseGenerator::new(
                &generator.base_router.noise,
                &generator.random_config,
                volume,
                shape,
                make_fluid(),
                settings.aquifers_enabled,
                settings.ore_veins_enabled,
                Vec::new(),
                Vec::new(),
                None,
            );
            let mut height_slab = SurfaceHeightEstimateSampler::generate(
                &generator.base_router.surface_estimator,
                &surface_config,
            );
            chunk_slab.populate_noise(
                generator,
                &mut sampler_slab,
                &generator.random_config.ore_random_deriver,
                &mut height_slab,
            );

            let mut sampler_full = ChunkNoiseGenerator::new(
                &generator.base_router.noise,
                &generator.random_config,
                volume,
                shape,
                make_fluid(),
                settings.aquifers_enabled,
                settings.ore_veins_enabled,
                Vec::new(),
                Vec::new(),
                None,
            );
            let mut height_full = SurfaceHeightEstimateSampler::generate(
                &generator.base_router.surface_estimator,
                &surface_config,
            );
            let densities = sampler_full.sample_density();
            for z in 0..volume.size_z {
                let block_z = volume.block_z(z);
                for x in 0..volume.size_x {
                    let block_x = volume.block_x(x);
                    for y in (0..volume.size_y).rev() {
                        let block_y = volume.block_y(y);
                        let index = volume.index_unchecked(x, y, z);
                        let (block_state, mark_fluid) = sampler_full.sample_block_state(
                            &generator.random_config.ore_random_deriver,
                            &Vector3::new(block_x, block_y, block_z),
                            densities.density[index],
                            densities.vein_sample(index).as_ref(),
                            &mut height_full,
                        );
                        let block_state = block_state.unwrap_or(generator.default_block);
                        if block_state.id != BlockStateId::AIR {
                            chunk_full.set_block_state(block_x, block_y, block_z, block_state);
                            if mark_fluid && block_state.is_liquid() {
                                chunk_full.mark_pos_for_post_processing(BlockPos::new(
                                    block_x, block_y, block_z,
                                ));
                            }
                        }
                    }
                }
            }

            let min_y = i32::from(shape.min_y);
            let max_y = min_y + i32::from(shape.height);
            for z in 0..16 {
                for x in 0..16 {
                    for y in min_y..max_y {
                        let pos = Vector3::new(x, y, z);
                        assert_eq!(
                            chunk_slab.get_block_state(&pos),
                            chunk_full.get_block_state(&pos),
                            "mismatch at chunk ({cx}, {cz}) local ({x}, {y}, {z})"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod raw_terrain_resume {
    use super::*;
    use crate::chunk_system::chunk_state::Chunk;
    use crate::generation::generator::{GeneratorInit, VanillaGenerator, WorldGenerator};
    use pumpkin_config::lighting::LightingEngineConfig;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::math::vector2::Vector2;
    use pumpkin_util::world_seed::Seed;

    #[test]
    fn carvers_pump_save_resumes_602_overlapping_raw_writes_in_release_order() {
        let generator = WorldGenerator::Noise(std::sync::Arc::new(VanillaGenerator::new(
            Seed(42),
            Dimension::OVERWORLD,
        )));
        let make = || ProtoChunk::new(2, -1, &generator);
        let mut early = make();
        let mut direct = make();
        direct.ensure_biome_map().fill(Biome::OCEAN.id);
        early.ensure_biome_map().fill(Biome::OCEAN.id);
        early.stage = StagedChunkEnum::Carvers;
        early.prime_heightmaps();
        early.snapshot_wg_heightmaps();
        early.early_raw_terrain = Some(Box::default());
        let phases = [StructureKeys::Mineshaft, StructureKeys::Stronghold];
        let mut calls = [Vec::new(), Vec::new()];
        for write in 0..301 {
            for (index, key) in phases.into_iter().enumerate().rev() {
                let k = i32::try_from(index).expect("two writers");
                let first = -61 + ((write * 7 + k * 5) % 20 + k * 3) * 16;
                let last = (first + write % 4 * 16).min(319);
                let biome = if write % 3 == 0 {
                    &Biome::PLAINS
                } else if index == 0 {
                    &Biome::DESERT
                } else {
                    &Biome::FOREST
                };
                early
                    .early_raw_terrain
                    .as_deref_mut()
                    .expect("active RAW map")
                    .active = Some(key);
                early.native_biome_paint(first, last, biome);
                calls[index].push((first, last, biome));
            }
        }
        let raw = early
            .early_raw_terrain
            .as_deref_mut()
            .expect("two early writers");
        raw.active = None;
        raw.complete.extend(phases);
        let mut swapped = make();
        swapped.ensure_biome_map().fill(Biome::OCEAN.id);
        for phase in calls.iter().rev() {
            for &(first, last, biome) in phase {
                swapped.native_biome_paint(first, last, biome);
            }
        }
        for phase in calls {
            for (first, last, biome) in phase {
                direct.native_biome_paint(first, last, biome);
            }
        }
        assert_ne!(direct.ensure_biome_map(), swapped.ensure_biome_map());
        let mut staged = Chunk::Proto(Box::new(early));
        staged.upgrade_to_level_chunk(&Dimension::OVERWORLD, &LightingEngineConfig::Default);
        let Chunk::Level(data) = staged else {
            unreachable!()
        };
        let bytes = data.internal_to_pump_bytes();
        let loaded = ChunkData::internal_from_pump_bytes(&bytes, Vector2::new(2, -1))
            .expect("load serialized partial chunk");
        let mut resumed = ProtoChunk::from_chunk_data(&loaded, &generator);
        assert_eq!(resumed.stage, StagedChunkEnum::Carvers);
        for key in phases {
            assert!(resumed.apply_early_raw_biomes(key));
        }
        assert_eq!(resumed.ensure_biome_map(), direct.ensure_biome_map());
    }
}
