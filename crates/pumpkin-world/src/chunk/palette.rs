use std::{collections::HashMap, hash::Hash};

use pumpkin_data::{
    BlockState, BlockStateId,
    biome::Biome,
    block_properties::{is_air, is_liquid},
    block_state::has_random_ticks,
    fluid::Fluid,
};
use pumpkin_util::encompassing_bits;
use tracing::warn;

use super::format::{ChunkSectionBiomes, ChunkSectionBlockStates};

fn bedrock_palette_bits(palette_len: usize) -> u8 {
    match encompassing_bits(palette_len) {
        bits @ 0..=6 => bits,
        7..=8 => 8,
        _ => 16,
    }
}

/// 3d array indexed by y,z,x
type AbstractCube<T, const DIM: usize> = [[[T; DIM]; DIM]; DIM];

#[inline]
#[must_use]
pub fn has_random_ticking_fluid(id: BlockStateId) -> bool {
    Fluid::from_state_id(id).is_some_and(|fluid| Fluid::same_fluid_type(fluid.id, Fluid::LAVA.id))
}

/// Returns the block state for Bedrock's secondary water storage.
///
/// Java stores water inside waterlogged and aquatic block states, while Bedrock stores it in a
/// separate subchunk layer. Pure fluid blocks stay in the primary layer.
#[must_use]
pub fn bedrock_water_state(id: BlockStateId) -> BlockStateId {
    let state = BlockState::from_id(id);
    if state.is_waterlogged() || (state.is_liquid() && Fluid::from_state_id(id).is_none()) {
        pumpkin_data::Block::WATER.default_state.id
    } else {
        pumpkin_data::Block::AIR.default_state.id
    }
}

#[derive(Clone)]
pub struct HeterogeneousPaletteData<V: Hash + Eq + Copy, const DIM: usize> {
    storage: PaletteStorage<V, DIM>,
    palette: Vec<V>,
    counts: Vec<u16>,
}

#[derive(Clone)]
enum PaletteStorage<V, const DIM: usize> {
    Dense(Box<AbstractCube<V, DIM>>),
    Indexed(Box<AbstractCube<u8, DIM>>),
    /// 4-bit nibble-packed indices (`DIM^3 / 2` bytes) used whenever `palette.len() <= 16`.
    Packed4(Box<[u8]>),
    /// 2-bit packed indices (`DIM^3 / 4` bytes) used whenever `palette.len() <= 4`.
    Packed2(Box<[u8]>),
    /// 1-bit packed indices (`DIM^3 / 8` bytes) used whenever `palette.len() <= 2`.
    Packed1(Box<[u8]>),
}

impl<V: Hash + Eq + Copy + Default, const DIM: usize> HeterogeneousPaletteData<V, DIM> {
    #[inline]
    const fn flat_index(x: usize, y: usize, z: usize) -> usize {
        (y * DIM + z) * DIM + x
    }

    #[inline]
    const fn get_packed4(nibbles: &[u8], idx: usize) -> u8 {
        let byte = nibbles[idx >> 1];
        if idx & 1 == 0 { byte & 0x0F } else { byte >> 4 }
    }

    #[inline]
    const fn set_packed4(nibbles: &mut [u8], idx: usize, val: u8) {
        let slot = &mut nibbles[idx >> 1];
        if idx & 1 == 0 {
            *slot = (*slot & 0xF0) | (val & 0x0F);
        } else {
            *slot = (*slot & 0x0F) | ((val & 0x0F) << 4);
        }
    }

    #[inline]
    const fn get_packed2(crumbs: &[u8], idx: usize) -> u8 {
        (crumbs[idx >> 2] >> ((idx & 3) << 1)) & 0x03
    }

    #[inline]
    const fn set_packed2(crumbs: &mut [u8], idx: usize, val: u8) {
        let shift = (idx & 3) << 1;
        let slot = &mut crumbs[idx >> 2];
        *slot = (*slot & !(0x03 << shift)) | ((val & 0x03) << shift);
    }

    #[inline]
    const fn get_packed1(bits: &[u8], idx: usize) -> u8 {
        (bits[idx >> 3] >> (idx & 7)) & 0x01
    }

    #[inline]
    const fn set_packed1(bits: &mut [u8], idx: usize, val: u8) {
        let mask = 1u8 << (idx & 7);
        let slot = &mut bits[idx >> 3];
        if val & 1 != 0 {
            *slot |= mask;
        } else {
            *slot &= !mask;
        }
    }

    fn get(&self, x: usize, y: usize, z: usize) -> V {
        debug_assert!(x < DIM);
        debug_assert!(y < DIM);
        debug_assert!(z < DIM);

        match &self.storage {
            PaletteStorage::Dense(cube) => cube[y][z][x],
            PaletteStorage::Indexed(indices) => self.palette[indices[y][z][x] as usize],
            PaletteStorage::Packed4(nibbles) => {
                let idx = Self::get_packed4(nibbles, Self::flat_index(x, y, z)) as usize;
                self.palette[idx]
            }
            PaletteStorage::Packed2(crumbs) => {
                let idx = Self::get_packed2(crumbs, Self::flat_index(x, y, z)) as usize;
                self.palette[idx]
            }
            PaletteStorage::Packed1(bits) => {
                let idx = Self::get_packed1(bits, Self::flat_index(x, y, z)) as usize;
                self.palette[idx]
            }
        }
    }

    /// Returns the Original
    #[expect(clippy::too_many_lines)]
    fn set(&mut self, x: usize, y: usize, z: usize, value: V) -> V {
        debug_assert!(x < DIM);
        debug_assert!(y < DIM);
        debug_assert!(z < DIM);

        let original = self.get(x, y, z);
        if original == value {
            return original;
        }

        let original_index = self
            .palette
            .iter()
            .position(|v| v == &original)
            .unwrap_or(0);

        // Find or add the new value to the palette.
        let new_index = if let Some(new_index) = self.palette.iter().position(|v| v == &value) {
            self.counts[new_index] += 1;
            new_index
        } else {
            self.palette.push(value);
            self.counts.push(1);
            self.palette.len() - 1
        };

        // Handle storage upgrades or updates
        let mut upgraded = false;
        match &mut self.storage {
            PaletteStorage::Dense(cube) => {
                cube[y][z][x] = value;
            }
            PaletteStorage::Packed1(bits) => {
                if new_index <= 1 {
                    Self::set_packed1(bits, Self::flat_index(x, y, z), new_index as u8);
                } else {
                    let volume = DIM * DIM * DIM;
                    let mut crumbs = vec![0u8; volume.div_ceil(4)].into_boxed_slice();
                    for i in 0..volume {
                        Self::set_packed2(&mut crumbs, i, Self::get_packed1(bits, i));
                    }
                    Self::set_packed2(&mut crumbs, Self::flat_index(x, y, z), new_index as u8);
                    self.storage = PaletteStorage::Packed2(crumbs);
                }
            }
            PaletteStorage::Packed2(crumbs) => {
                if new_index <= 3 {
                    Self::set_packed2(crumbs, Self::flat_index(x, y, z), new_index as u8);
                } else {
                    let volume = DIM * DIM * DIM;
                    let mut nibbles = vec![0u8; volume.div_ceil(2)].into_boxed_slice();
                    for i in 0..volume {
                        Self::set_packed4(&mut nibbles, i, Self::get_packed2(crumbs, i));
                    }
                    Self::set_packed4(&mut nibbles, Self::flat_index(x, y, z), new_index as u8);
                    self.storage = PaletteStorage::Packed4(nibbles);
                }
            }
            PaletteStorage::Packed4(nibbles) => {
                if new_index <= 15 {
                    Self::set_packed4(nibbles, Self::flat_index(x, y, z), new_index as u8);
                } else {
                    let mut indices = Box::new([[[0u8; DIM]; DIM]; DIM]);
                    let flat = indices.as_flattened_mut().as_flattened_mut();
                    for (i, slot) in flat.iter_mut().enumerate() {
                        *slot = Self::get_packed4(nibbles, i);
                    }
                    indices[y][z][x] = new_index as u8;
                    self.storage = PaletteStorage::Indexed(indices);
                }
            }
            PaletteStorage::Indexed(indices) => {
                if new_index <= 255 {
                    indices[y][z][x] = new_index as u8;
                } else {
                    // Upgrade to Dense
                    let mut cube = Box::new([[[V::default(); DIM]; DIM]; DIM]);
                    for (i, v) in cube
                        .as_flattened_mut()
                        .as_flattened_mut()
                        .iter_mut()
                        .enumerate()
                    {
                        let y = i / (DIM * DIM);
                        let z = (i / DIM) % DIM;
                        let x = i % DIM;
                        *v = self.palette[indices[y][z][x] as usize];
                    }
                    cube[y][z][x] = value;
                    self.storage = PaletteStorage::Dense(cube);
                    upgraded = true;
                }
            }
        }

        self.counts[original_index] -= 1;

        if self.counts[original_index] == 0 {
            let last_index = self.palette.len() - 1;
            // Remove from palette and counts Vecs if the count hits zero.
            self.palette.swap_remove(original_index);
            self.counts.swap_remove(original_index);

            if self.palette.capacity() > 16 && self.palette.len() < self.palette.capacity() / 2 {
                self.palette.shrink_to_fit();
                self.counts.shrink_to_fit();
            }

            // If we are indexed or nibble-packed, update references to `last_index`.
            if !upgraded {
                match &mut self.storage {
                    PaletteStorage::Indexed(indices) => {
                        for row in indices.iter_mut() {
                            for col in row.iter_mut() {
                                for idx in col.iter_mut() {
                                    if *idx as usize == last_index {
                                        *idx = original_index as u8;
                                    }
                                }
                            }
                        }
                    }
                    PaletteStorage::Packed1(bits) => {
                        bits.fill(0);
                    }
                    PaletteStorage::Packed2(crumbs) => {
                        let last = last_index as u8;
                        let repl = original_index as u8;
                        for byte in crumbs.iter_mut() {
                            let mut v0 = *byte & 0x03;
                            let mut v1 = (*byte >> 2) & 0x03;
                            let mut v2 = (*byte >> 4) & 0x03;
                            let mut v3 = (*byte >> 6) & 0x03;
                            if v0 == last {
                                v0 = repl;
                            }
                            if v1 == last {
                                v1 = repl;
                            }
                            if v2 == last {
                                v2 = repl;
                            }
                            if v3 == last {
                                v3 = repl;
                            }
                            *byte = v0 | (v1 << 2) | (v2 << 4) | (v3 << 6);
                        }
                    }
                    PaletteStorage::Packed4(nibbles) => {
                        let last = last_index as u8;
                        let repl = original_index as u8;
                        for byte in nibbles.iter_mut() {
                            let mut lo = *byte & 0x0F;
                            let mut hi = *byte >> 4;
                            if lo == last {
                                lo = repl;
                            }
                            if hi == last {
                                hi = repl;
                            }
                            *byte = lo | (hi << 4);
                        }
                    }
                    PaletteStorage::Dense(_) => {}
                }
            }
        }

        original
    }
}

/// A paletted container is a cube of registry ids. It uses a custom compression scheme based on how
/// may distinct registry ids are in the cube.
#[derive(Clone)]
pub enum PalettedContainer<V: Hash + Eq + Copy + Default, const DIM: usize> {
    Homogeneous(V),
    Heterogeneous(Box<HeterogeneousPaletteData<V, DIM>>),
}

impl<V: Hash + Eq + Copy + Default, const DIM: usize> PalettedContainer<V, DIM> {
    pub const SIZE: usize = DIM;
    pub const VOLUME: usize = DIM * DIM * DIM;

    fn from_cube(cube: Box<AbstractCube<V, DIM>>) -> Self {
        let mut palette: Vec<V> = Vec::new();
        let mut counts: Vec<u16> = Vec::new();

        // Iterate over the flattened cube to populate the palette and counts
        for val in cube.as_flattened().as_flattened() {
            if let Some(index) = palette.iter().position(|v| v == val) {
                // Value already exists, increment its count
                counts[index] += 1;
            } else {
                // New value, add it to the palette and start its count
                palette.push(*val);
                counts.push(1);
            }
        }

        if palette.len() == 1 {
            // Fast path: the cube is homogeneous, so we can store just one value
            Self::Homogeneous(palette[0])
        } else {
            // Heterogeneous cube, store the full data
            if palette.len() <= 2 && std::mem::size_of::<V>() > 1 {
                let mut bits = vec![0u8; Self::VOLUME.div_ceil(8)].into_boxed_slice();
                for (i, v) in cube.as_flattened().as_flattened().iter().enumerate() {
                    if *v == palette[1] {
                        HeterogeneousPaletteData::<V, DIM>::set_packed1(&mut bits, i, 1);
                    }
                }
                Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Packed1(bits),
                    palette,
                    counts,
                }))
            } else if palette.len() <= 4 && std::mem::size_of::<V>() > 1 {
                let mut crumbs = vec![0u8; Self::VOLUME.div_ceil(4)].into_boxed_slice();
                for (i, v) in cube.as_flattened().as_flattened().iter().enumerate() {
                    let idx = palette.iter().position(|p| p == v).unwrap_or(0);
                    HeterogeneousPaletteData::<V, DIM>::set_packed2(&mut crumbs, i, idx as u8);
                }
                Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Packed2(crumbs),
                    palette,
                    counts,
                }))
            } else if palette.len() <= 16 && std::mem::size_of::<V>() > 1 {
                let mut nibbles = vec![0u8; Self::VOLUME.div_ceil(2)].into_boxed_slice();
                for (i, v) in cube.as_flattened().as_flattened().iter().enumerate() {
                    let idx = palette.iter().position(|p| p == v).unwrap_or(0);
                    HeterogeneousPaletteData::<V, DIM>::set_packed4(&mut nibbles, i, idx as u8);
                }
                Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Packed4(nibbles),
                    palette,
                    counts,
                }))
            } else if palette.len() <= 256 && std::mem::size_of::<V>() > 1 {
                let mut indices = Box::new([[[0u8; DIM]; DIM]; DIM]);
                for (i, v) in cube.as_flattened().as_flattened().iter().enumerate() {
                    let idx = palette.iter().position(|p| p == v).unwrap_or(0);
                    indices.as_flattened_mut().as_flattened_mut()[i] = idx as u8;
                }
                Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Indexed(indices),
                    palette,
                    counts,
                }))
            } else {
                Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Dense(cube),
                    palette,
                    counts,
                }))
            }
        }
    }

    /// Builds a complete palette without paying the bookkeeping cost of individual mutations.
    #[expect(clippy::too_many_lines)]
    pub(crate) fn from_fn(mut value_at: impl FnMut(usize, usize, usize) -> V) -> Self {
        let first = value_at(0, 0, 0);
        let mut first_count: u16 = 1;
        let mut first_diff = None;

        'homogeneous: for y in 0..DIM {
            for z in 0..DIM {
                let x_start = usize::from(y == 0 && z == 0);
                for x in x_start..DIM {
                    let value = value_at(x, y, z);
                    if value == first {
                        first_count += 1;
                    } else {
                        first_diff = Some((x, y, z, value));
                        break 'homogeneous;
                    }
                }
            }
        }

        let Some((diff_x, diff_y, diff_z, second)) = first_diff else {
            return Self::Homogeneous(first);
        };

        let mut palette = Vec::with_capacity(16);
        palette.push(first);
        palette.push(second);
        let mut counts = Vec::<u16>::with_capacity(16);
        counts.push(first_count);
        counts.push(1);

        if std::mem::size_of::<V>() <= 1 {
            let mut cube = Box::new([[[first; DIM]; DIM]; DIM]);
            cube[diff_y][diff_z][diff_x] = second;
            let mut last_val = second;
            let mut last_idx = 1usize;

            for (y, plane) in cube.iter_mut().enumerate().skip(diff_y) {
                let z_start = if y == diff_y { diff_z } else { 0 };
                for (z, row) in plane.iter_mut().enumerate().skip(z_start) {
                    let x_start = if y == diff_y && z == diff_z {
                        diff_x + 1
                    } else {
                        0
                    };
                    for (x, cell) in row.iter_mut().enumerate().skip(x_start) {
                        let value = value_at(x, y, z);
                        *cell = value;
                        let index = if value == last_val {
                            last_idx
                        } else if let Some(idx) = palette.iter().position(|&e| e == value) {
                            last_val = value;
                            last_idx = idx;
                            idx
                        } else {
                            palette.push(value);
                            counts.push(0);
                            last_val = value;
                            last_idx = palette.len() - 1;
                            last_idx
                        };
                        counts[index] += 1;
                    }
                }
            }

            return Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                storage: PaletteStorage::Dense(cube),
                palette,
                counts,
            }));
        }

        let mut indices = Box::new([[[0u8; DIM]; DIM]; DIM]);
        indices[diff_y][diff_z][diff_x] = 1;
        let mut dense_cube: Option<Box<[[[V; DIM]; DIM]; DIM]>> = None;
        let mut last_val = second;
        let mut last_idx = 1usize;

        for y in diff_y..DIM {
            let z_start = if y == diff_y { diff_z } else { 0 };
            for z in z_start..DIM {
                let x_start = if y == diff_y && z == diff_z {
                    diff_x + 1
                } else {
                    0
                };
                for x in x_start..DIM {
                    let value = value_at(x, y, z);
                    let index = if value == last_val {
                        counts[last_idx] += 1;
                        last_idx
                    } else if value == first {
                        counts[0] += 1;
                        last_val = first;
                        last_idx = 0;
                        0
                    } else if let Some(idx) = palette.iter().position(|&e| e == value) {
                        counts[idx] += 1;
                        last_val = value;
                        last_idx = idx;
                        idx
                    } else {
                        palette.push(value);
                        counts.push(1);
                        let idx = palette.len() - 1;
                        last_val = value;
                        last_idx = idx;
                        if idx == 256 {
                            let mut cube = Box::new([[[first; DIM]; DIM]; DIM]);
                            for cy in 0..=y {
                                let cz_end = if cy == y { z + 1 } else { DIM };
                                for cz in 0..cz_end {
                                    let cx_end = if cy == y && cz == z { x } else { DIM };
                                    for cx in 0..cx_end {
                                        cube[cy][cz][cx] = palette[indices[cy][cz][cx] as usize];
                                    }
                                }
                            }
                            dense_cube = Some(cube);
                        }
                        idx
                    };

                    if let Some(cube) = &mut dense_cube {
                        cube[y][z][x] = value;
                    } else {
                        indices[y][z][x] = index as u8;
                    }
                }
            }
        }

        let storage = dense_cube.map_or_else(
            || {
                if palette.len() <= 2 && Self::VOLUME.is_multiple_of(8) {
                    let flat = indices.as_flattened().as_flattened();
                    let mut bits = vec![0u8; Self::VOLUME / 8].into_boxed_slice();
                    for (bi, octet) in flat.as_chunks::<8>().0.iter().enumerate() {
                        bits[bi] = (octet[0] & 1)
                            | ((octet[1] & 1) << 1)
                            | ((octet[2] & 1) << 2)
                            | ((octet[3] & 1) << 3)
                            | ((octet[4] & 1) << 4)
                            | ((octet[5] & 1) << 5)
                            | ((octet[6] & 1) << 6)
                            | ((octet[7] & 1) << 7);
                    }
                    PaletteStorage::Packed1(bits)
                } else if palette.len() <= 4 && Self::VOLUME.is_multiple_of(4) {
                    let flat = indices.as_flattened().as_flattened();
                    let mut crumbs = vec![0u8; Self::VOLUME / 4].into_boxed_slice();
                    for (bi, quad) in flat.as_chunks::<4>().0.iter().enumerate() {
                        crumbs[bi] = (quad[0] & 0x03)
                            | ((quad[1] & 0x03) << 2)
                            | ((quad[2] & 0x03) << 4)
                            | ((quad[3] & 0x03) << 6);
                    }
                    PaletteStorage::Packed2(crumbs)
                } else if palette.len() <= 16 && Self::VOLUME.is_multiple_of(2) {
                    let flat = indices.as_flattened().as_flattened();
                    let mut nibbles = vec![0u8; Self::VOLUME / 2].into_boxed_slice();
                    for (bi, pair) in flat.as_chunks::<2>().0.iter().enumerate() {
                        nibbles[bi] = (pair[0] & 0x0F) | ((pair[1] & 0x0F) << 4);
                    }
                    PaletteStorage::Packed4(nibbles)
                } else {
                    PaletteStorage::Indexed(indices)
                }
            },
            PaletteStorage::Dense,
        );
        Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
            storage,
            palette,
            counts,
        }))
    }

    fn bits_per_entry(&self) -> u8 {
        match self {
            Self::Homogeneous(_) => 0,
            Self::Heterogeneous(data) => encompassing_bits(data.counts.len()),
        }
    }

    pub fn to_palette_and_packed_data(&self, bits_per_entry: u8) -> (Box<[V]>, Box<[i64]>) {
        match self {
            Self::Homogeneous(registry_id) => (Box::new([*registry_id]), Box::new([])),
            Self::Heterogeneous(data) => {
                debug_assert!(bits_per_entry >= encompassing_bits(data.counts.len()));
                debug_assert!(bits_per_entry <= 15);

                // Don't use HashMap's here, because its slow
                let blocks_per_i64 = 64 / bits_per_entry;

                let packed_indices: Box<[i64]> = match &data.storage {
                    PaletteStorage::Dense(cube) => cube
                        .as_flattened()
                        .as_flattened()
                        .chunks(blocks_per_i64 as usize)
                        .map(|chunk| {
                            chunk.iter().enumerate().fold(0, |acc, (index, key)| {
                                let key_index =
                                    data.palette.iter().position(|&x| x == *key).unwrap_or(0);
                                debug_assert!((1 << bits_per_entry) > key_index);

                                let packed_offset_index =
                                    (key_index as u64) << (bits_per_entry as u64 * index as u64);
                                acc | packed_offset_index as i64
                            })
                        })
                        .collect(),
                    PaletteStorage::Indexed(indices) => indices
                        .as_flattened()
                        .as_flattened()
                        .chunks(blocks_per_i64 as usize)
                        .map(|chunk| {
                            chunk.iter().enumerate().fold(0, |acc, (index, key_index)| {
                                let key_index = *key_index as usize;
                                debug_assert!((1 << bits_per_entry) > key_index);

                                let packed_offset_index =
                                    (key_index as u64) << (bits_per_entry as u64 * index as u64);
                                acc | packed_offset_index as i64
                            })
                        })
                        .collect(),
                    PaletteStorage::Packed4(nibbles)
                    | PaletteStorage::Packed2(nibbles)
                    | PaletteStorage::Packed1(nibbles) => {
                        let bpi = blocks_per_i64 as usize;
                        let n_longs = Self::VOLUME.div_ceil(bpi);
                        let mut longs = Vec::with_capacity(n_longs);
                        let mut idx = 0usize;
                        for _ in 0..n_longs {
                            let mut acc = 0i64;
                            for slot in 0..bpi {
                                if idx >= Self::VOLUME {
                                    break;
                                }
                                let key_index = match &data.storage {
                                    PaletteStorage::Packed1(_) => {
                                        HeterogeneousPaletteData::<V, DIM>::get_packed1(
                                            nibbles, idx,
                                        )
                                    }
                                    PaletteStorage::Packed2(_) => {
                                        HeterogeneousPaletteData::<V, DIM>::get_packed2(
                                            nibbles, idx,
                                        )
                                    }
                                    _ => HeterogeneousPaletteData::<V, DIM>::get_packed4(
                                        nibbles, idx,
                                    ),
                                } as u64;
                                acc |=
                                    (key_index << (u64::from(bits_per_entry) * slot as u64)) as i64;
                                idx += 1;
                            }
                            longs.push(acc);
                        }
                        longs.into_boxed_slice()
                    }
                };

                (data.palette.clone().into_boxed_slice(), packed_indices)
            }
        }
    }

    #[must_use]
    #[expect(clippy::too_many_lines)]
    pub fn from_palette_and_packed_data(
        palette: &[V],
        packed_data: &[i64],
        minimum_bits_per_entry: u8,
    ) -> Self {
        if palette.is_empty() {
            warn!("No palette data! Defaulting...");
            return Self::Homogeneous(V::default());
        }

        if palette.len() == 1 {
            return Self::Homogeneous(palette[0]);
        }

        let bits_per_key = encompassing_bits(palette.len()).max(minimum_bits_per_entry);
        let index_mask = (1 << bits_per_key) - 1;
        let keys_per_i64 = 64 / bits_per_key;

        // Optimized path for packed 1-bit, 2-bit, or 4-bit storage if palette is small enough
        if palette.len() <= 16 && std::mem::size_of::<V>() > 1 {
            let mut counts = vec![0u16; palette.len()];
            let mut storage = if palette.len() <= 2 {
                PaletteStorage::Packed1(vec![0u8; Self::VOLUME.div_ceil(8)].into_boxed_slice())
            } else if palette.len() <= 4 {
                PaletteStorage::Packed2(vec![0u8; Self::VOLUME.div_ceil(4)].into_boxed_slice())
            } else {
                PaletteStorage::Packed4(vec![0u8; Self::VOLUME.div_ceil(2)].into_boxed_slice())
            };

            let mut packed_data_iter = packed_data.iter();
            let mut current_packed_word = *packed_data_iter.next().unwrap_or(&0);

            for i in 0..Self::VOLUME {
                let bit_index_in_word = i % keys_per_i64 as usize;
                if bit_index_in_word == 0 && i > 0 {
                    current_packed_word = *packed_data_iter.next().unwrap_or(&0);
                }

                let lookup_index = ((current_packed_word as u64)
                    >> (bit_index_in_word as u64 * bits_per_key as u64))
                    & index_mask;

                let idx = lookup_index as usize;
                if idx < palette.len() {
                    match &mut storage {
                        PaletteStorage::Packed1(bits) => {
                            HeterogeneousPaletteData::<V, DIM>::set_packed1(bits, i, idx as u8);
                        }
                        PaletteStorage::Packed2(crumbs) => {
                            HeterogeneousPaletteData::<V, DIM>::set_packed2(crumbs, i, idx as u8);
                        }
                        PaletteStorage::Packed4(nibbles) => {
                            HeterogeneousPaletteData::<V, DIM>::set_packed4(nibbles, i, idx as u8);
                        }
                        PaletteStorage::Dense(_) | PaletteStorage::Indexed(_) => {}
                    }
                    counts[idx] += 1;
                } else {
                    warn!("Lookup index out of bounds! Defaulting...");
                    counts[0] += 1;
                }
            }

            return Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                storage,
                palette: palette.to_vec(),
                counts,
            }));
        }

        if palette.len() <= 256 && std::mem::size_of::<V>() > 1 {
            let mut indices = Box::new([[[0u8; DIM]; DIM]; DIM]);
            let mut counts = vec![0u16; palette.len()];
            let indices_flat = indices.as_flattened_mut().as_flattened_mut();

            let mut packed_data_iter = packed_data.iter();
            let mut current_packed_word = *packed_data_iter.next().unwrap_or(&0);

            for (i, index_out) in indices_flat.iter_mut().enumerate().take(Self::VOLUME) {
                let bit_index_in_word = i % keys_per_i64 as usize;
                if bit_index_in_word == 0 && i > 0 {
                    current_packed_word = *packed_data_iter.next().unwrap_or(&0);
                }

                let lookup_index = ((current_packed_word as u64)
                    >> (bit_index_in_word as u64 * bits_per_key as u64))
                    & index_mask;

                let idx = lookup_index as usize;
                if idx < palette.len() {
                    *index_out = idx as u8;
                    counts[idx] += 1;
                } else {
                    warn!("Lookup index out of bounds! Defaulting...");
                    counts[0] += 1;
                }
            }

            return Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                storage: PaletteStorage::Indexed(indices),
                palette: palette.to_vec(),
                counts,
            }));
        }

        let mut decompressed_values = Vec::with_capacity(Self::VOLUME);

        let mut packed_data_iter = packed_data.iter();
        let mut current_packed_word = *packed_data_iter.next().unwrap_or(&0);

        for i in 0..Self::VOLUME {
            let bit_index_in_word = i % keys_per_i64 as usize;

            if bit_index_in_word == 0 && i > 0 {
                current_packed_word = *packed_data_iter.next().unwrap_or(&0);
            }

            let lookup_index = (current_packed_word as u64
                >> (bit_index_in_word as u64 * bits_per_key as u64))
                & index_mask;

            let value = palette
                .get(lookup_index as usize)
                .copied()
                .unwrap_or_else(|| {
                    warn!("Lookup index out of bounds! Defaulting...");
                    V::default()
                });

            decompressed_values.push(value);
        }

        // Now, with all decompressed values, build the counts.
        let mut counts = vec![0; palette.len()];

        for &value in &decompressed_values {
            // This is the key optimization: find the index in the palette Vec
            // and increment the corresponding count.
            if let Some(index) = palette.iter().position(|v| v == &value) {
                counts[index] += 1;
            } else {
                // This case should ideally not happen if the palette is complete.
                warn!("Decompressed value not found in palette!");
            }
        }

        let mut cube = Box::new([[[V::default(); DIM]; DIM]; DIM]);
        cube.as_flattened_mut()
            .as_flattened_mut()
            .copy_from_slice(&decompressed_values);

        Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
            storage: PaletteStorage::Dense(cube),
            palette: palette.to_vec(),
            counts,
        }))
    }

    pub fn get(&self, x: usize, y: usize, z: usize) -> V {
        match self {
            Self::Homogeneous(value) => *value,
            Self::Heterogeneous(data) => data.get(x, y, z),
        }
    }

    pub fn set(&mut self, x: usize, y: usize, z: usize, value: V) -> V {
        debug_assert!(x < Self::SIZE);
        debug_assert!(y < Self::SIZE);
        debug_assert!(z < Self::SIZE);

        match self {
            Self::Homogeneous(original) => {
                let original = *original;
                if value != original {
                    if std::mem::size_of::<V>() > 1 {
                        let mut bits = vec![0u8; Self::VOLUME.div_ceil(8)].into_boxed_slice();
                        HeterogeneousPaletteData::<V, DIM>::set_packed1(
                            &mut bits,
                            HeterogeneousPaletteData::<V, DIM>::flat_index(x, y, z),
                            1,
                        );
                        *self = Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                            storage: PaletteStorage::Packed1(bits),
                            palette: vec![original, value],
                            counts: vec![(Self::VOLUME - 1) as u16, 1],
                        }));
                    } else {
                        let mut cube = Box::new([[[original; DIM]; DIM]; DIM]);
                        cube[y][z][x] = value;
                        *self = Self::from_cube(cube);
                    }
                }
                original
            }
            Self::Heterogeneous(data) => {
                let original = data.set(x, y, z, value);
                if data.counts.len() == 1 {
                    *self = Self::Homogeneous(data.palette[0]);
                }
                original
            }
        }
    }

    /// Returns whether any stored value matches the predicate.
    #[must_use]
    pub fn contains_matching(&self, mut predicate: impl FnMut(V) -> bool) -> bool {
        match self {
            Self::Homogeneous(value) => predicate(*value),
            Self::Heterogeneous(data) => data
                .palette
                .iter()
                .zip(&data.counts)
                .any(|(&value, &count)| count > 0 && predicate(value)),
        }
    }

    pub fn iter(&self) -> Box<dyn Iterator<Item = V> + '_> {
        match self {
            Self::Homogeneous(registry_id) => {
                Box::new(std::iter::repeat_n(*registry_id, Self::VOLUME))
            }
            Self::Heterogeneous(data) => match &data.storage {
                PaletteStorage::Dense(cube) => {
                    Box::new(cube.as_flattened().as_flattened().iter().copied())
                }
                PaletteStorage::Indexed(indices) => Box::new(
                    indices
                        .as_flattened()
                        .as_flattened()
                        .iter()
                        .map(|&idx| data.palette[idx as usize]),
                ),
                PaletteStorage::Packed4(nibbles) => Box::new((0..Self::VOLUME).map(|i| {
                    let idx = HeterogeneousPaletteData::<V, DIM>::get_packed4(nibbles, i) as usize;
                    data.palette[idx]
                })),
                PaletteStorage::Packed2(crumbs) => Box::new((0..Self::VOLUME).map(|i| {
                    let idx = HeterogeneousPaletteData::<V, DIM>::get_packed2(crumbs, i) as usize;
                    data.palette[idx]
                })),
                PaletteStorage::Packed1(bits) => Box::new((0..Self::VOLUME).map(|i| {
                    let idx = HeterogeneousPaletteData::<V, DIM>::get_packed1(bits, i) as usize;
                    data.palette[idx]
                })),
            },
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Homogeneous(value) => *value == V::default(),
            Self::Heterogeneous(_) => false,
        }
    }
}

impl<'a, V: Hash + Eq + Copy + Default, const DIM: usize> IntoIterator
    for &'a PalettedContainer<V, DIM>
{
    type Item = V;
    type IntoIter = Box<dyn Iterator<Item = Self::Item> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            PalettedContainer::Homogeneous(registry_id) => Box::new(std::iter::repeat_n(
                *registry_id,
                PalettedContainer::<V, DIM>::VOLUME,
            )),
            PalettedContainer::Heterogeneous(data) => match &data.storage {
                PaletteStorage::Dense(cube) => {
                    Box::new(cube.as_flattened().as_flattened().iter().copied())
                }
                PaletteStorage::Indexed(indices) => Box::new(
                    indices
                        .as_flattened()
                        .as_flattened()
                        .iter()
                        .map(|&idx| data.palette[idx as usize]),
                ),
                PaletteStorage::Packed4(nibbles) => {
                    Box::new((0..PalettedContainer::<V, DIM>::VOLUME).map(|i| {
                        let idx =
                            HeterogeneousPaletteData::<V, DIM>::get_packed4(nibbles, i) as usize;
                        data.palette[idx]
                    }))
                }
                PaletteStorage::Packed2(crumbs) => {
                    Box::new((0..PalettedContainer::<V, DIM>::VOLUME).map(|i| {
                        let idx =
                            HeterogeneousPaletteData::<V, DIM>::get_packed2(crumbs, i) as usize;
                        data.palette[idx]
                    }))
                }
                PaletteStorage::Packed1(bits) => {
                    Box::new((0..PalettedContainer::<V, DIM>::VOLUME).map(|i| {
                        let idx = HeterogeneousPaletteData::<V, DIM>::get_packed1(bits, i) as usize;
                        data.palette[idx]
                    }))
                }
            },
        }
    }
}

impl<V: Default + Hash + Eq + Copy, const DIM: usize> Default for PalettedContainer<V, DIM> {
    fn default() -> Self {
        Self::Homogeneous(V::default())
    }
}

impl BiomePalette {
    #[must_use]
    pub fn convert_network(&self) -> NetworkSerialization<u8> {
        match self {
            Self::Homogeneous(registry_id) => NetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(*registry_id),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let raw_bits_per_entry = encompassing_bits(data.counts.len());
                if raw_bits_per_entry > BIOME_NETWORK_MAX_MAP_BITS {
                    let bits_per_entry = encompassing_bits(Biome::registry_size());
                    let values_per_i64 = 64 / bits_per_entry;
                    let mut packed_data =
                        Vec::with_capacity(Self::VOLUME.div_ceil(values_per_i64 as usize));
                    let mut current_idx = 0;
                    while current_idx < Self::VOLUME {
                        let mut acc = 0u64;
                        for i in 0..values_per_i64 as usize {
                            if current_idx + i < Self::VOLUME {
                                let y = (current_idx + i) / (Self::SIZE * Self::SIZE);
                                let z = ((current_idx + i) / Self::SIZE) % Self::SIZE;
                                let x = (current_idx + i) % Self::SIZE;
                                let value = data.get(x, y, z);
                                debug_assert!((1 << bits_per_entry) > value);
                                acc |= (value as u64) << (bits_per_entry as u64 * i as u64);
                            }
                        }
                        packed_data.push(acc as i64);
                        current_idx += values_per_i64 as usize;
                    }

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Direct,
                        packed_data: packed_data.into_boxed_slice(),
                    }
                } else {
                    let bits_per_entry = raw_bits_per_entry.max(BIOME_NETWORK_MIN_MAP_BITS);
                    let (palette, packed) = self.to_palette_and_packed_data(bits_per_entry);

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Indirect(palette),
                        packed_data: packed,
                    }
                }
            }
        }
    }

    #[must_use]
    pub fn convert_be_network(&self) -> BeNetworkSerialization<u8> {
        match self {
            Self::Homogeneous(registry_id) => BeNetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(
                    pumpkin_data::biome::Biome::from_id(*registry_id)
                        .map_or(1, |b| b.be_network_id),
                ),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let bits_per_entry = bedrock_palette_bits(data.palette.len());

                let key_to_index_map: HashMap<_, usize> = data
                    .palette
                    .iter()
                    .enumerate()
                    .map(|(index, key)| (*key, index))
                    .collect();

                let biomes_per_word = 32 / bits_per_entry;
                let volume: usize = 4096;
                let expected_word_count = volume.div_ceil(biomes_per_word as usize);
                let mut packed_data = Vec::with_capacity(expected_word_count);

                let mut current_word: u32 = 0;
                let mut current_index_in_word = 0;

                for x in 0..16 {
                    for y in 0..16 {
                        for z in 0..16 {
                            let key = self.get(x / 4, z / 4, y / 4);
                            let key_index = key_to_index_map.get(&key).unwrap_or(&0);
                            debug_assert!((1 << bits_per_entry) > *key_index);

                            current_word |= (*key_index as u32)
                                << (bits_per_entry as u32 * current_index_in_word);
                            current_index_in_word += 1;

                            if current_index_in_word == biomes_per_word as u32 {
                                packed_data.push(current_word);
                                current_word = 0;
                                current_index_in_word = 0;
                            }
                        }
                    }
                }

                // Push any remaining bits if the volume isn't a multiple of biomes_per_word
                if current_index_in_word > 0 {
                    packed_data.push(current_word);
                }

                BeNetworkSerialization {
                    bits_per_entry,
                    palette: NetworkPalette::Indirect(
                        data.palette
                            .iter()
                            .map(|&id| {
                                pumpkin_data::biome::Biome::from_id(id)
                                    .map_or(1, |b| b.be_network_id)
                            })
                            .collect::<Vec<_>>()
                            .into_boxed_slice(),
                    ),
                    packed_data: packed_data.into_boxed_slice(),
                }
            }
        }
    }

    #[must_use]
    pub fn from_disk_nbt(nbt: ChunkSectionBiomes) -> Self {
        let palette = nbt.palette;

        Self::from_palette_and_packed_data(
            &palette,
            nbt.data.as_ref().unwrap_or(&Box::default()),
            BIOME_DISK_MIN_BITS,
        )
    }

    #[must_use]
    pub fn to_disk_nbt(&self) -> ChunkSectionBiomes {
        #[expect(clippy::unnecessary_min_or_max)]
        let bits_per_entry = self.bits_per_entry().max(BIOME_DISK_MIN_BITS);
        let (palette, packed_data) = self.to_palette_and_packed_data(bits_per_entry);
        ChunkSectionBiomes {
            data: if packed_data.is_empty() {
                None
            } else {
                Some(packed_data)
            },
            palette,
        }
    }
}

impl BlockPalette {
    /// Builds Bedrock's secondary water storage for blocks whose Java state also contains water.
    ///
    /// Bedrock expects mixed secondary storages to use a one-bit, air-first palette. The first
    /// entry is the default for every position not occupied by water.
    #[must_use]
    pub fn convert_be_water_network(&self) -> Option<BeNetworkSerialization<u32>> {
        let air = pumpkin_data::Block::AIR.default_state.id;
        let water = pumpkin_data::Block::WATER.default_state.id;
        match self {
            Self::Homogeneous(id) => {
                (bedrock_water_state(*id) != air).then_some(BeNetworkSerialization {
                    bits_per_entry: 0,
                    palette: NetworkPalette::Single(BlockState::to_be_network_id(water)),
                    packed_data: Box::new([]),
                })
            }
            Self::Heterogeneous(data) => {
                let water_states = data
                    .palette
                    .iter()
                    .map(|&id| bedrock_water_state(id) != air)
                    .collect::<Vec<_>>();
                if !water_states.iter().any(|&waterlogged| waterlogged) {
                    return None;
                }

                let key_to_index = data
                    .palette
                    .iter()
                    .enumerate()
                    .map(|(index, &id)| (id, index))
                    .collect::<HashMap<_, _>>();
                let mut packed_data = vec![0u32; Self::VOLUME / u32::BITS as usize];
                let mut output_index = 0;
                for x in 0..Self::SIZE {
                    for y in 0..Self::SIZE {
                        for z in 0..Self::SIZE {
                            let palette_index = key_to_index[&data.get(x, z, y)];
                            if water_states[palette_index] {
                                packed_data[output_index / u32::BITS as usize] |=
                                    1 << (output_index % u32::BITS as usize);
                            }
                            output_index += 1;
                        }
                    }
                }

                Some(BeNetworkSerialization {
                    bits_per_entry: 1,
                    palette: NetworkPalette::Indirect(Box::new([
                        BlockState::to_be_network_id(air),
                        BlockState::to_be_network_id(water),
                    ])),
                    packed_data: packed_data.into_boxed_slice(),
                })
            }
        }
    }

    #[must_use]
    pub fn convert_network(&self) -> NetworkSerialization<u16> {
        match self {
            Self::Homogeneous(registry_id) => NetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(registry_id.vanilla_view().as_u16()),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let raw_bits_per_entry = encompassing_bits(data.counts.len());
                if raw_bits_per_entry > BLOCK_NETWORK_MAX_MAP_BITS {
                    let bits_per_entry = BLOCK_NETWORK_MAX_BITS;
                    let values_per_i64 = 64 / bits_per_entry;
                    let mut packed_data =
                        Vec::with_capacity(Self::VOLUME.div_ceil(values_per_i64 as usize));
                    let translate = data.palette.iter().any(|&id| id != id.vanilla_view());
                    let mut current_idx = 0;
                    while current_idx < Self::VOLUME {
                        let mut acc = 0u64;
                        for i in 0..values_per_i64 as usize {
                            if current_idx + i < Self::VOLUME {
                                let y = (current_idx + i) / (Self::SIZE * Self::SIZE);
                                let z = ((current_idx + i) / Self::SIZE) % Self::SIZE;
                                let x = (current_idx + i) % Self::SIZE;
                                let state = data.get(x, y, z);
                                let value = if translate {
                                    state.vanilla_view()
                                } else {
                                    state
                                }
                                .as_u16();
                                debug_assert!((1u32 << bits_per_entry) > u32::from(value));
                                acc |= (value as u64) << (bits_per_entry as u64 * i as u64);
                            }
                        }
                        packed_data.push(acc as i64);
                        current_idx += values_per_i64 as usize;
                    }

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Direct,
                        packed_data: packed_data.into_boxed_slice(),
                    }
                } else {
                    let bits_per_entry = raw_bits_per_entry.max(BLOCK_NETWORK_MIN_MAP_BITS);
                    let (palette, packed) = self.to_palette_and_packed_data(bits_per_entry);

                    NetworkSerialization {
                        bits_per_entry,
                        palette: NetworkPalette::Indirect(
                            palette.iter().map(|v| v.vanilla_view().as_u16()).collect(),
                        ),
                        packed_data: packed,
                    }
                }
            }
        }
    }

    #[must_use]
    pub fn convert_be_network(&self) -> BeNetworkSerialization<u32> {
        match self {
            Self::Homogeneous(registry_id) => BeNetworkSerialization {
                bits_per_entry: 0,
                palette: NetworkPalette::Single(BlockState::to_be_network_id(*registry_id)),
                packed_data: Box::new([]),
            },
            Self::Heterogeneous(data) => {
                let bits_per_entry = bedrock_palette_bits(data.palette.len());

                let key_to_index_map: HashMap<_, usize> = data
                    .palette
                    .iter()
                    .enumerate()
                    .map(|(index, key)| (*key, index))
                    .collect();

                let blocks_per_word = 32 / bits_per_entry;
                let expected_word_count = Self::VOLUME.div_ceil(blocks_per_word as usize);
                let mut packed_data = Vec::with_capacity(expected_word_count);

                let mut current_word: u32 = 0;
                let mut current_index_in_word = 0;

                for x in 0..16 {
                    for y in 0..16 {
                        for z in 0..16 {
                            // Java has it in y, z, x order, so we need to convert it back to x, y, z
                            // Please test your code on bedrock before merging
                            let key = data.get(x, z, y);
                            let key_index = key_to_index_map.get(&key).unwrap_or(&0);
                            debug_assert!((1 << bits_per_entry) > *key_index);

                            current_word |= (*key_index as u32)
                                << (bits_per_entry as u32 * current_index_in_word);
                            current_index_in_word += 1;

                            if current_index_in_word == blocks_per_word as u32 {
                                packed_data.push(current_word);
                                current_word = 0;
                                current_index_in_word = 0;
                            }
                        }
                    }
                }

                // Push any remaining bits if the volume isn't a multiple of blocks_per_word
                if current_index_in_word > 0 {
                    packed_data.push(current_word);
                }

                BeNetworkSerialization {
                    bits_per_entry,
                    palette: NetworkPalette::Indirect(
                        data.palette
                            .iter()
                            .map(|&id| BlockState::to_be_network_id(id))
                            .collect(),
                    ),
                    packed_data: packed_data.into_boxed_slice(),
                }
            }
        }
    }

    /// Check if the entire chunk is filled with only air
    #[must_use]
    pub fn has_only_air(&self) -> bool {
        match self {
            Self::Homogeneous(id) => is_air(*id),
            Self::Heterogeneous(data) => data.palette.iter().all(|&id| is_air(id)),
        }
    }

    #[must_use]
    pub fn random_ticking_counts(&self) -> (u16, u16) {
        match self {
            Self::Homogeneous(registry_id) => {
                let block_count = if has_random_ticks(*registry_id) {
                    Self::VOLUME as u16
                } else {
                    0
                };
                let fluid_count = if has_random_ticking_fluid(*registry_id) {
                    Self::VOLUME as u16
                } else {
                    0
                };
                (block_count, fluid_count)
            }
            Self::Heterogeneous(data) => data.palette.iter().zip(data.counts.iter()).fold(
                (0, 0),
                |(block_count, fluid_count), (registry_id, count)| {
                    let block_count = if has_random_ticks(*registry_id) {
                        block_count.saturating_add(*count)
                    } else {
                        block_count
                    };
                    let fluid_count = if has_random_ticking_fluid(*registry_id) {
                        fluid_count.saturating_add(*count)
                    } else {
                        fluid_count
                    };
                    (block_count, fluid_count)
                },
            ),
        }
    }

    #[must_use]
    pub fn non_air_block_count(&self) -> u16 {
        match self {
            Self::Homogeneous(registry_id) => {
                if is_air(*registry_id) {
                    0
                } else {
                    Self::VOLUME as u16
                }
            }
            Self::Heterogeneous(data) => data
                .palette
                .iter()
                .zip(data.counts.iter())
                .filter_map(|(registry_id, count)| (!is_air(*registry_id)).then_some(*count))
                .sum(),
        }
    }

    #[must_use]
    pub fn liquid_block_count(&self) -> u16 {
        match self {
            Self::Homogeneous(registry_id) => {
                if is_liquid(*registry_id) {
                    Self::VOLUME as u16
                } else {
                    0
                }
            }
            Self::Heterogeneous(data) => data
                .palette
                .iter()
                .zip(data.counts.iter())
                .filter_map(|(registry_id, count)| is_liquid(*registry_id).then_some(*count))
                .sum(),
        }
    }

    #[must_use]
    pub fn from_disk_nbt(nbt: ChunkSectionBlockStates) -> Self {
        let palette = nbt.palette;

        Self::from_palette_and_packed_data(
            &palette,
            nbt.data.as_ref().unwrap_or(&Box::default()),
            BLOCK_DISK_MIN_BITS,
        )
    }

    #[must_use]
    pub fn to_disk_nbt(&self) -> ChunkSectionBlockStates {
        let bits_per_entry = self.bits_per_entry().max(BLOCK_DISK_MIN_BITS);
        let (palette, packed_data) = self.to_palette_and_packed_data(bits_per_entry);
        ChunkSectionBlockStates {
            data: if packed_data.is_empty() {
                None
            } else {
                Some(packed_data)
            },
            palette,
        }
    }

    pub(crate) fn write_pump_binary(&self, out: &mut Vec<u8>) {
        use bytes::BufMut;

        match self {
            Self::Homogeneous(id) => {
                if let Ok(narrow) = u16::try_from(id.as_u32()) {
                    out.put_u8(0);
                    out.put_u16(narrow);
                } else {
                    out.put_u8(3);
                    out.put_u32(id.as_u32());
                }
            }
            Self::Heterogeneous(data) => match &data.storage {
                PaletteStorage::Indexed(indices) => {
                    let wide = data
                        .palette
                        .iter()
                        .any(|id| id.as_u32() > u32::from(u16::MAX));
                    out.put_u8(if wide { 4 } else { 1 });
                    out.put_u16(data.palette.len() as u16);
                    for (&id, &count) in data.palette.iter().zip(&data.counts) {
                        if wide {
                            out.put_u32(id.as_u32());
                        } else {
                            out.put_u16(id.as_u16());
                        }
                        out.put_u16(count);
                    }
                    out.extend_from_slice(indices.as_flattened().as_flattened());
                }
                PaletteStorage::Packed4(packed)
                | PaletteStorage::Packed2(packed)
                | PaletteStorage::Packed1(packed) => {
                    let wide = data
                        .palette
                        .iter()
                        .any(|id| id.as_u32() > u32::from(u16::MAX));
                    out.put_u8(if wide { 4 } else { 1 });
                    out.put_u16(data.palette.len() as u16);
                    for (&id, &count) in data.palette.iter().zip(&data.counts) {
                        if wide {
                            out.put_u32(id.as_u32());
                        } else {
                            out.put_u16(id.as_u16());
                        }
                        out.put_u16(count);
                    }
                    out.reserve(Self::VOLUME);
                    match &data.storage {
                        PaletteStorage::Packed1(_) => {
                            for i in 0..Self::VOLUME {
                                out.put_u8(
                                    HeterogeneousPaletteData::<BlockStateId, 16>::get_packed1(
                                        packed, i,
                                    ),
                                );
                            }
                        }
                        PaletteStorage::Packed2(_) => {
                            for i in 0..Self::VOLUME {
                                out.put_u8(
                                    HeterogeneousPaletteData::<BlockStateId, 16>::get_packed2(
                                        packed, i,
                                    ),
                                );
                            }
                        }
                        _ => {
                            for i in 0..Self::VOLUME {
                                out.put_u8(
                                    HeterogeneousPaletteData::<BlockStateId, 16>::get_packed4(
                                        packed, i,
                                    ),
                                );
                            }
                        }
                    }
                }
                PaletteStorage::Dense(cube) => {
                    let wide = data
                        .palette
                        .iter()
                        .any(|id| id.as_u32() > u32::from(u16::MAX));
                    out.put_u8(if wide { 5 } else { 2 });
                    for &id in cube.as_flattened().as_flattened() {
                        if wide {
                            out.put_u32(id.as_u32());
                        } else {
                            out.put_u16(id.as_u16());
                        }
                    }
                }
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn read_pump_binary(
        buf: &mut &[u8],
        removed: &mut bool,
    ) -> Result<Self, super::ChunkParsingError> {
        Self::read_pump_binary_checked(buf, removed, false)
    }

    #[expect(clippy::too_many_lines)]
    pub(crate) fn read_pump_binary_checked(
        buf: &mut &[u8],
        removed: &mut bool,
        exact: bool,
    ) -> Result<Self, super::ChunkParsingError> {
        use bytes::Buf;

        if !buf.has_remaining() {
            return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading block palette mode".into(),
            ));
        }
        let mut missing = false;
        let mut read_id = |raw| saved_block_state(raw, &mut missing);
        let mode = buf.get_u8();
        let wide = matches!(mode, 3..=5);
        let width = if wide { 4 } else { 2 };
        let raw_id = |buf: &mut &[u8]| {
            if wide {
                buf.get_u32()
            } else {
                u32::from(buf.get_u16())
            }
        };
        let palette = match mode {
            0 | 3 => {
                if buf.remaining() < width {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading homogeneous block palette".into(),
                    ));
                }
                Ok(Self::Homogeneous(read_id(raw_id(buf))))
            }
            1 | 4 => {
                if buf.remaining() < 2 {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading indexed block palette length".into(),
                    ));
                }
                let palette_len = buf.get_u16() as usize;
                if !(1..=256).contains(&palette_len)
                    || buf.remaining() < palette_len * (width + 2) + Self::VOLUME
                {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Invalid indexed block palette length".into(),
                    ));
                }
                let mut palette = Vec::with_capacity(palette_len);
                for _ in 0..palette_len {
                    palette.push(read_id(raw_id(buf)));
                    buf.advance(2);
                }
                if exact
                    && buf[..Self::VOLUME]
                        .iter()
                        .any(|&i| i as usize >= palette_len)
                {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "invalid saved palette index".into(),
                    ));
                }
                if palette_len == 1 {
                    buf.advance(Self::VOLUME);
                    *removed |= missing;
                    return Ok(Self::Homogeneous(palette[0]));
                }
                if palette_len <= 16 {
                    let mut counts = vec![0u16; palette_len];
                    let mut storage = if palette_len <= 2 {
                        PaletteStorage::Packed1(
                            vec![0u8; Self::VOLUME.div_ceil(8)].into_boxed_slice(),
                        )
                    } else if palette_len <= 4 {
                        PaletteStorage::Packed2(
                            vec![0u8; Self::VOLUME.div_ceil(4)].into_boxed_slice(),
                        )
                    } else {
                        PaletteStorage::Packed4(
                            vec![0u8; Self::VOLUME.div_ceil(2)].into_boxed_slice(),
                        )
                    };
                    for (i, &raw_idx) in buf[..Self::VOLUME].iter().enumerate() {
                        let idx = if (raw_idx as usize) < palette_len {
                            raw_idx
                        } else {
                            0
                        };
                        match &mut storage {
                            PaletteStorage::Packed1(bits) => {
                                HeterogeneousPaletteData::<BlockStateId, 16>::set_packed1(
                                    bits, i, idx,
                                );
                            }
                            PaletteStorage::Packed2(crumbs) => {
                                HeterogeneousPaletteData::<BlockStateId, 16>::set_packed2(
                                    crumbs, i, idx,
                                );
                            }
                            PaletteStorage::Packed4(nibbles) => {
                                HeterogeneousPaletteData::<BlockStateId, 16>::set_packed4(
                                    nibbles, i, idx,
                                );
                            }
                            PaletteStorage::Dense(_) | PaletteStorage::Indexed(_) => {}
                        }
                        counts[idx as usize] += 1;
                    }
                    buf.advance(Self::VOLUME);
                    Ok(Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                        storage,
                        palette,
                        counts,
                    })))
                } else {
                    let mut indices = Box::new([[[0u8; Self::SIZE]; Self::SIZE]; Self::SIZE]);
                    let flat = indices.as_flattened_mut().as_flattened_mut();
                    flat.copy_from_slice(&buf[..Self::VOLUME]);
                    buf.advance(Self::VOLUME);

                    let mut counts = vec![0; palette_len];
                    for idx in flat.iter_mut() {
                        if *idx as usize >= palette_len {
                            *idx = 0;
                        }
                        counts[*idx as usize] += 1;
                    }
                    Ok(Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                        storage: PaletteStorage::Indexed(indices),
                        palette,
                        counts,
                    })))
                }
            }
            2 | 5 => {
                if buf.remaining() < Self::VOLUME * width {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading dense block palette".into(),
                    ));
                }
                let mut cube =
                    Box::new([[[BlockStateId::AIR; Self::SIZE]; Self::SIZE]; Self::SIZE]);
                for slot in cube.as_flattened_mut().as_flattened_mut() {
                    *slot = read_id(raw_id(buf));
                }
                Ok(Self::from_cube(cube))
            }
            mode => Err(super::ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unknown block palette mode {mode}"
            ))),
        }?;
        *removed |= missing;
        if missing && matches!(palette, Self::Heterogeneous(_)) {
            Ok(Self::from_fn(|x, y, z| palette.get(x, y, z)))
        } else {
            Ok(palette)
        }
    }
}

pub(super) fn saved_block_state(raw: u32, removed: &mut bool) -> BlockStateId {
    BlockStateId::from_runtime_id(raw).unwrap_or_else(|| {
        *removed = true;
        BlockStateId::AIR
    })
}

impl BiomePalette {
    pub(crate) fn write_pump_binary(&self, out: &mut Vec<u8>) {
        use bytes::BufMut;

        let custom = |id: u8| usize::from(id) >= Biome::ALL.len();
        let has_custom = match self {
            Self::Homogeneous(id) => custom(*id),
            Self::Heterogeneous(data) => data.palette.iter().copied().any(custom),
        };
        if has_custom {
            // Datapack ordering can change the numeric IDs between server starts.
            let disk = self.to_disk_nbt();
            out.put_u8(2);
            out.put_u8(disk.palette.len() as u8);
            for &id in &disk.palette {
                let name = Biome::from_id(id).map_or("plains", |biome| biome.registry_id);
                out.put_u32(name.len() as u32);
                out.extend_from_slice(name.as_bytes());
            }
            let data = disk.data.as_deref().unwrap_or_default();
            out.put_u8(data.len() as u8);
            for &long in data {
                out.put_i64(long);
            }
            return;
        }

        match self {
            Self::Homogeneous(id) => {
                out.put_u8(0);
                out.put_u8(*id);
            }
            Self::Heterogeneous(data) => {
                out.put_u8(1);
                out.put_u8(data.palette.len() as u8);
                for (&id, &count) in data.palette.iter().zip(&data.counts) {
                    out.put_u8(id);
                    out.put_u16(count);
                }
                match &data.storage {
                    PaletteStorage::Dense(cube) => {
                        out.extend_from_slice(cube.as_flattened().as_flattened());
                    }
                    PaletteStorage::Indexed(indices) => {
                        for &idx in indices.as_flattened().as_flattened() {
                            out.put_u8(data.palette.get(idx as usize).copied().unwrap_or(0));
                        }
                    }
                    PaletteStorage::Packed4(nibbles) => {
                        for i in 0..Self::VOLUME {
                            let idx =
                                HeterogeneousPaletteData::<u8, 4>::get_packed4(nibbles, i) as usize;
                            out.put_u8(data.palette.get(idx).copied().unwrap_or(0));
                        }
                    }
                    PaletteStorage::Packed2(crumbs) => {
                        for i in 0..Self::VOLUME {
                            let idx =
                                HeterogeneousPaletteData::<u8, 4>::get_packed2(crumbs, i) as usize;
                            out.put_u8(data.palette.get(idx).copied().unwrap_or(0));
                        }
                    }
                    PaletteStorage::Packed1(bits) => {
                        for i in 0..Self::VOLUME {
                            let idx =
                                HeterogeneousPaletteData::<u8, 4>::get_packed1(bits, i) as usize;
                            out.put_u8(data.palette.get(idx).copied().unwrap_or(0));
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn read_pump_binary(buf: &mut &[u8]) -> Result<Self, super::ChunkParsingError> {
        use bytes::Buf;

        if !buf.has_remaining() {
            return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading biome palette mode".into(),
            ));
        }
        match buf.get_u8() {
            0 => {
                if !buf.has_remaining() {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading homogeneous biome palette".into(),
                    ));
                }
                Ok(Self::Homogeneous(buf.get_u8()))
            }
            1 => {
                if !buf.has_remaining() {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading heterogeneous biome palette length".into(),
                    ));
                }
                let palette_len = buf.get_u8() as usize;
                if !(1..=Self::VOLUME).contains(&palette_len)
                    || buf.remaining() < palette_len * 3 + Self::VOLUME
                {
                    return Err(super::ChunkParsingError::ErrorDeserializingChunk(
                        "Invalid heterogeneous biome palette length".into(),
                    ));
                }
                let mut palette = Vec::with_capacity(palette_len);
                let mut counts = Vec::with_capacity(palette_len);
                let mut count_sum = 0u32;
                for _ in 0..palette_len {
                    palette.push(buf.get_u8());
                    let c = buf.get_u16();
                    counts.push(c);
                    count_sum += u32::from(c);
                }
                let mut cube = Box::new([[[0u8; Self::SIZE]; Self::SIZE]; Self::SIZE]);
                cube.as_flattened_mut()
                    .as_flattened_mut()
                    .copy_from_slice(&buf[..Self::VOLUME]);
                buf.advance(Self::VOLUME);
                if palette_len == 1 {
                    return Ok(Self::Homogeneous(palette[0]));
                }
                if count_sum != Self::VOLUME as u32 {
                    return Ok(Self::from_cube(cube));
                }
                Ok(Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Dense(cube),
                    palette,
                    counts,
                })))
            }
            2 => Self::read_named_pump_palette(buf),
            mode => Err(super::ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unknown biome palette mode {mode}"
            ))),
        }
    }

    fn read_named_pump_palette(buf: &mut &[u8]) -> Result<Self, super::ChunkParsingError> {
        use bytes::Buf;

        let invalid = || {
            super::ChunkParsingError::ErrorDeserializingChunk("Invalid named biome palette".into())
        };
        let len = buf.try_get_u8().map_err(|_| invalid())? as usize;
        if !(1..=Self::VOLUME).contains(&len) {
            return Err(invalid());
        }
        let mut palette = Vec::with_capacity(len);
        for _ in 0..len {
            let length = buf.try_get_u32().map_err(|_| invalid())? as usize;
            let name = std::str::from_utf8(buf.get(..length).ok_or_else(invalid)?)
                .map_err(|_| invalid())?;
            palette.push(Biome::from_name(name).map_or(Biome::PLAINS.id, |biome| biome.id));
            buf.advance(length);
        }
        let count = buf.try_get_u8().map_err(|_| invalid())? as usize;
        let expected = if len == 1 {
            0
        } else {
            Self::VOLUME.div_ceil(64 / usize::from(encompassing_bits(len)))
        };
        if count != expected || buf.remaining() < count * 8 {
            return Err(invalid());
        }
        let data = (0..count).map(|_| buf.get_i64()).collect();
        Ok(Self::from_disk_nbt(ChunkSectionBiomes {
            data: Some(data),
            palette: palette.into_boxed_slice(),
        }))
    }
}

/// Represents the different types of data encoding used in Minecraft's bit-packed chunk sections.
///
/// Minecraft uses a "Palette" system to compress chunk data. Instead of sending a full
/// 15-bit `BlockState` ID for every block, it sends a smaller index (e.g., 4 bits) that
/// points to a value in these palettes.
pub enum NetworkPalette<V> {
    /// **Single Value Palette (Bits per entry: 0)**
    ///
    /// Used when an entire chunk section (16x16x16) consists of only one type of block or biome.
    /// No data array follows this palette in the network buffer.
    Single(V),
    /// **Indirect Palette (Bits per entry: 1-8 for blocks, 1-3 for biomes)**
    ///
    /// A list of unique values present in the section. The data array contains indices
    /// pointing into this list.
    Indirect(Box<[V]>),
    /// **Direct Palette (Bits per entry: 15+ for blocks, 6+ for biomes)**
    ///
    /// Used when the section is too complex for a small palette. The data array
    /// contains global Registry IDs directly. No palette list is sent.
    Direct,
}

pub struct NetworkSerialization<V> {
    pub bits_per_entry: u8,
    pub palette: NetworkPalette<V>,
    pub packed_data: Box<[i64]>,
}

pub struct BeNetworkSerialization<V> {
    pub bits_per_entry: u8,
    pub palette: NetworkPalette<V>,
    pub packed_data: Box<[u32]>,
}

// According to the wiki, palette serialization for disk and network is different. Disk
// serialization always uses a palette if greater than one entry. Network serialization packs ids
// directly instead of using a palette above a certain bits-per-entry

// TODO: Do our own testing; do we really need to handle network and disk serialization differently?
pub type BlockPalette = PalettedContainer<BlockStateId, 16>;
const BLOCK_DISK_MIN_BITS: u8 = 4;
const BLOCK_NETWORK_MIN_MAP_BITS: u8 = 4;
const BLOCK_NETWORK_MAX_MAP_BITS: u8 = 8;
pub(crate) const BLOCK_NETWORK_MAX_BITS: u8 = 16;

pub type BiomePalette = PalettedContainer<u8, 4>;
const BIOME_DISK_MIN_BITS: u8 = 0;
const BIOME_NETWORK_MIN_MAP_BITS: u8 = 1;
const BIOME_NETWORK_MAX_MAP_BITS: u8 = 3;

#[cfg(test)]
mod tests {
    use super::{BiomePalette, BlockPalette, NetworkPalette, PalettedContainer};

    #[test]
    fn named_pump_palette_resolves_registry_names() {
        use bytes::BufMut;
        let mut data = Vec::new();
        data.extend_from_slice(&[2, 1]);
        data.put_u32(16);
        data.extend_from_slice(b"minecraft:desert");
        data.put_u8(0);
        let mut input = &data[..];
        let palette = BiomePalette::read_pump_binary(&mut input).unwrap();
        assert!(matches!(
            palette,
            PalettedContainer::Homogeneous(id) if id == pumpkin_data::biome::Biome::DESERT.id
        ));
        assert!(input.is_empty());
        assert!(BiomePalette::read_pump_binary(&mut &data[..data.len() - 1]).is_err());
    }

    use pumpkin_data::{Block, BlockStateId};

    #[test]
    fn wide_states_roundtrip_all_palette_modes_and_project_to_vanilla()
    -> Result<(), Box<dyn std::error::Error>> {
        use pumpkin_data::{
            content::{BlockDefinition, Registry, StateDefinition},
            item::Item,
        };
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("registry.dat");
        std::fs::write(
            &file,
            r#"{"blocks":{},"states":{"test:removed{}":425981},"items":{}}"#,
        )?;
        let carrier = Block::STONE.default_state.id;
        let mut registry = Registry::open(
            &file,
            &[BlockDefinition {
                name: "test:wide_palette".into(),
                display_name: "Wide Palette".into(),
                entity: None,
                item_carrier: &Item::PAPER,
                item_alias: None,
                item_components: Vec::new(),
                material: None,
                fire: None,
                experience: None,
                states: vec![StateDefinition {
                    random_ticks: false,
                    properties: std::sync::Arc::default(),
                    physical: Block::STONE.default_state,
                    luminance: None,
                    face_support: None,
                    connections: None,
                    predicates: pumpkin_data::content::StatePredicates::default(),
                    water_fill: None,
                    carrier,
                    carrier_replacement: None,
                    shape: Vec::new(),
                }],
            }],
            &[],
        )?;
        assert!(registry.state(425981).is_none());
        let wide = registry
            .state(425982)
            .ok_or("wide registry state missing")?
            .state
            .id;
        registry.set_state_map_color(wide, 17)?;
        registry.install()?;
        assert_eq!(pumpkin_data::content::state_map_color(wide), Some(17));
        crate::generation::proto_chunk::GenerationBlockMap::verify_wide_promotion(wide);
        assert_eq!(wide.vanilla_view(), carrier);
        let homogeneous = BlockPalette::Homogeneous(wide);
        let indexed = BlockPalette::from_fn(|x, _, _| if x == 0 { wide } else { carrier });
        let dense = BlockPalette::from_fn(|x, y, z| {
            let i = x + z * 16 + y * 256;
            if i == 0 {
                wide
            } else {
                BlockStateId::new_or_air((i % 300) as u16)
            }
        });
        for (mode, palette) in [(3, homogeneous), (4, indexed), (5, dense)] {
            let mut encoded = Vec::new();
            palette.write_pump_binary(&mut encoded);
            assert_eq!(encoded[0], mode);
            let mut input = encoded.as_slice();
            let mut removed = false;
            let decoded = BlockPalette::read_pump_binary(&mut input, &mut removed)?;
            assert!(input.is_empty());
            assert!(!removed);
            assert!(decoded.iter().eq(palette.iter()));
            let disk = BlockPalette::from_disk_nbt(palette.to_disk_nbt());
            assert!(disk.iter().eq(palette.iter()));
            let network = palette.convert_network();
            if let Some(values) = network_palette_values(network.palette) {
                assert!(values.iter().all(|&id| id < BlockStateId::COUNT));
                assert!(values.contains(&carrier.as_u16()));
            } else {
                let bits = network.bits_per_entry;
                let per_word = usize::from(64 / bits);
                let mask = (1u64 << bits) - 1;
                for (i, expected) in palette.iter().enumerate() {
                    let raw = ((network.packed_data[i / per_word] as u64)
                        >> (i % per_word * usize::from(bits)))
                        & mask;
                    assert_eq!(raw, u64::from(expected.vanilla_view().as_u16()));
                }
            }
            assert!(
                BlockPalette::read_pump_binary(&mut &encoded[..encoded.len() - 1], &mut false)
                    .is_err()
            );
        }
        let mut old = Vec::new();
        BlockPalette::Homogeneous(carrier).write_pump_binary(&mut old);
        assert_eq!(
            old,
            [vec![0], carrier.as_u16().to_be_bytes().to_vec()].concat()
        );

        verify_wide_chunk_codecs(wide)
    }

    // Exercise the actual chunk codecs as well as the palette representation.
    fn verify_wide_chunk_codecs(wide: BlockStateId) -> Result<(), Box<dyn std::error::Error>> {
        use crate::chunk::ChunkData;
        use pumpkin_nbt::{Nbt, compound::NbtCompound, tag::NbtTag};
        use pumpkin_util::math::vector2::Vector2;
        let mut states = NbtCompound::new();
        states.put(
            "palette",
            NbtTag::List(vec![NbtTag::Compound(
                crate::block::BlockStateCodec::state_to_nbt(wide),
            )]),
        );
        let mut section = NbtCompound::new();
        section.put_int("Y", 0);
        section.put_compound("block_states", states);
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", 5023);
        root.put_int("xPos", 0);
        root.put_int("zPos", 0);
        root.put_int("yPos", 0);
        root.put_string("Status", "minecraft:full".into());
        root.put("sections", NbtTag::List(vec![NbtTag::Compound(section)]));
        let pos = Vector2::new(0, 0);
        let chunk = ChunkData::internal_from_bytes(&Nbt::new(String::new(), root).write(), pos)?;
        let anvil = ChunkData::internal_from_bytes(&chunk.internal_to_bytes(), pos)?;
        let pump = ChunkData::internal_from_pump_bytes(&chunk.internal_to_pump_bytes(), pos)?;
        for decoded in [chunk, anvil, pump] {
            assert_eq!(decoded.section.get_block_absolute_y(0, 0, 0), Some(wide));
        }
        Ok(())
    }

    #[test]
    fn matching_visits_distinct_values_after_mutations() {
        let mut palette = BlockPalette::default();
        let plate = Block::STONE_PRESSURE_PLATE.default_state.id;
        assert!(!palette.contains_matching(|state| state == plate));
        palette.set(1, 2, 3, plate);
        assert!(palette.contains_matching(|state| state == plate));
        let mut visited = Vec::new();
        assert!(!palette.contains_matching(|state| {
            visited.push(state);
            false
        }));
        assert_eq!(visited.len(), 2);
        palette.set(1, 2, 3, Block::AIR.default_state.id);
        assert!(!palette.contains_matching(|state| state == plate));
    }

    #[test]
    fn matching_ignores_unused_entries_in_packed_palettes() {
        let indexed =
            PalettedContainer::<u16, 2>::from_palette_and_packed_data(&[10, 20, 30], &[2], 2);
        assert!(indexed.contains_matching(|value| value == 10));
        assert!(indexed.contains_matching(|value| value == 30));
        assert!(!indexed.contains_matching(|value| value == 20));

        let dense =
            PalettedContainer::<u8, 2>::from_palette_and_packed_data(&[10, 20, 30], &[2], 2);
        assert!(dense.contains_matching(|value| value == 10));
        assert!(dense.contains_matching(|value| value == 30));
        assert!(!dense.contains_matching(|value| value == 20));
    }

    #[test]
    fn matching_includes_fallback_for_invalid_packed_indices() {
        let palette =
            PalettedContainer::<u16, 2>::from_palette_and_packed_data(&[10, 20, 30], &[0xffff], 2);
        assert!(palette.iter().all(|value| value == 10));
        assert!(palette.contains_matching(|value| value == 10));
        assert!(!palette.contains_matching(|value| value == 20 || value == 30));
    }

    #[test]
    fn matching_uses_stored_indices_when_binary_counts_are_incorrect()
    -> Result<(), Box<dyn std::error::Error>> {
        use bytes::BufMut;

        let plate = Block::STONE_PRESSURE_PLATE.default_state.id;
        let air = Block::AIR.default_state.id;
        let mut encoded = vec![1, 0, 2];
        encoded.put_u16(plate.as_u16());
        encoded.put_u16(0);
        encoded.put_u16(air.as_u16());
        encoded.put_u16(BlockPalette::VOLUME as u16);
        encoded.resize(encoded.len() + BlockPalette::VOLUME, 0);
        let palette = BlockPalette::read_pump_binary(&mut encoded.as_slice(), &mut false)?;
        assert!(palette.iter().all(|value| value == plate));
        assert!(palette.contains_matching(|value| value == plate));
        assert!(!palette.contains_matching(|value| value == air));
        Ok(())
    }

    #[test]
    fn loading_a_removed_state_clears_its_palette_slot()
    -> Result<(), crate::chunk::ChunkParsingError> {
        let mut input = [0, 0xff, 0xff].as_slice();
        let mut removed = false;
        let palette = BlockPalette::read_pump_binary(&mut input, &mut removed)?;
        assert!(removed);
        assert_eq!(palette.get(0, 0, 0), BlockStateId::AIR);
        assert!(input.is_empty());
        Ok(())
    }

    fn network_palette_values(palette: NetworkPalette<u16>) -> Option<Box<[u16]>> {
        match palette {
            NetworkPalette::Single(value) => Some(Box::new([value])),
            NetworkPalette::Indirect(values) => Some(values),
            NetworkPalette::Direct => None,
        }
    }

    fn assert_bulk_matches_mutations(value_at: impl Fn(usize, usize, usize) -> BlockStateId) {
        let mut mutated = BlockPalette::default();
        for y in 0..BlockPalette::SIZE {
            for z in 0..BlockPalette::SIZE {
                for x in 0..BlockPalette::SIZE {
                    mutated.set(x, y, z, value_at(x, y, z));
                }
            }
        }
        let bulk = BlockPalette::from_fn(value_at);

        assert_eq!(
            mutated.iter().collect::<Vec<_>>(),
            bulk.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            mutated.random_ticking_counts(),
            bulk.random_ticking_counts()
        );
        assert_eq!(mutated.non_air_block_count(), bulk.non_air_block_count());
        assert_eq!(mutated.liquid_block_count(), bulk.liquid_block_count());

        let mutated_network = mutated.convert_network();
        let bulk_network = bulk.convert_network();
        assert_eq!(mutated_network.bits_per_entry, bulk_network.bits_per_entry);
        assert_eq!(mutated_network.packed_data, bulk_network.packed_data);
        assert_eq!(
            network_palette_values(mutated_network.palette),
            network_palette_values(bulk_network.palette)
        );
    }

    #[test]
    fn bulk_palette_matches_individual_mutations() {
        let states = [
            Block::AIR.default_state.id,
            Block::STONE.default_state.id,
            Block::WATER.default_state.id,
            Block::LAVA.default_state.id,
        ];
        assert_bulk_matches_mutations(|x, y, z| states[(x + y + z) % states.len()]);
    }

    #[test]
    fn bulk_palette_handles_homogeneous_sections() {
        assert_bulk_matches_mutations(|_, _, _| Block::STONE.default_state.id);
    }

    #[test]
    fn bulk_palette_handles_direct_network_palettes() {
        assert_bulk_matches_mutations(|x, y, z| {
            BlockStateId::runtime_or_air(((y * 256 + z * 16 + x) % 300) as u32)
        });
    }

    #[test]
    fn bedrock_palette_uses_supported_bit_widths() {
        let palette = BlockPalette::from_fn(|x, y, z| {
            BlockStateId::new(((y * 256 + z * 16 + x) % 65) as u16).unwrap()
        });
        let network = palette.convert_be_network();

        assert_eq!(network.bits_per_entry, 8);
        assert_eq!(network.packed_data.len(), 1024);
        assert!(matches!(network.palette, NetworkPalette::Indirect(values) if values.len() == 65));
    }

    #[test]
    fn bedrock_water_palette_uses_bedrock_block_order() {
        let mut palette = BlockPalette::default();
        palette.set(1, 2, 3, Block::SEAGRASS.default_state.id);

        let network = palette.convert_be_water_network().unwrap();
        let (x, y, z) = (1, 2, 3);
        let bedrock_index = x * 256 + z * 16 + y;

        assert_eq!(network.bits_per_entry, 1);
        assert_eq!(
            network.packed_data[bedrock_index / 32],
            1 << (bedrock_index % 32)
        );
        assert_eq!(
            network
                .packed_data
                .iter()
                .filter(|&&word| word != 0)
                .count(),
            1
        );
    }
}
