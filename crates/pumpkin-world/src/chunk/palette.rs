use std::{collections::HashMap, hash::Hash};

use pumpkin_data::{
    BlockState, BlockStateId,
    biome::Biome,
    block_properties::{is_air, is_liquid},
    block_state::has_random_ticks,
    fluid::Fluid,
};
use pumpkin_util::encompassing_bits;
use rustc_hash::FxHashMap;
use tracing::warn;

use super::format::{ChunkSectionBiomes, ChunkSectionBlockStates};

const EXPAND_1_TO_4: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut b = 0usize;
    while b < 256 {
        let mut out = 0u32;
        let mut i = 0usize;
        while i < 8 {
            out |= (((b >> i) & 1) as u32) << (i * 4);
            i += 1;
        }
        table[b] = out;
        b += 1;
    }
    table
};

const EXPAND_2_TO_4: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut b = 0usize;
    while b < 256 {
        let mut out = 0u16;
        let mut i = 0usize;
        while i < 4 {
            out |= (((b >> (i * 2)) & 0x03) as u16) << (i * 4);
            i += 1;
        }
        table[b] = out;
        b += 1;
    }
    table
};

/// Borrowed palette header passed to streaming network encoders.
pub enum NetworkPaletteEntries<'a, V> {
    Single(V),
    Indirect(&'a [(V, u16)]),
    Direct,
}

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
    if id.is_vanilla() {
        // In vanilla, Block::LAVA's 16 contiguous state IDs are the only random-ticking fluid
        // states (verified exhaustively by `vanilla_random_ticking_fluid_matches_fluid_table`).
        const LAVA_START: u16 = pumpkin_data::Block::LAVA.default_state.id.as_u16();
        const LAVA_LEN: u16 = pumpkin_data::Block::LAVA.states.len() as u16;
        return id.as_u16().wrapping_sub(LAVA_START) < LAVA_LEN;
    }
    if !id.to_state().is_liquid() {
        return false;
    }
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
    entries: Vec<(V, u16)>,
}

#[derive(Clone)]
enum PaletteStorage<V, const DIM: usize> {
    Dense(Box<AbstractCube<V, DIM>>),
    Indexed(Box<AbstractCube<u8, DIM>>),
    /// 1-bit packed indices (`DIM^3 / 8` bytes = 512 B for 16^3) when `palette.len() <= 2`.
    Packed1(Box<[u8]>),
    /// 2-bit packed indices (`DIM^3 / 4` bytes = 1,024 B for 16^3) when `palette.len() <= 4`.
    Packed2(Box<[u8]>),
    /// 4-bit nibble-packed indices (`DIM^3 / 2` bytes = 2,048 B for 16^3) when `palette.len() <= 16`.
    Packed4(Box<[u8]>),
    Layered(Box<[u8]>),
}

impl<V: Hash + Eq + Copy + Default, const DIM: usize> HeterogeneousPaletteData<V, DIM> {
    #[inline]
    const fn flat_index(x: usize, y: usize, z: usize) -> usize {
        (y * DIM + z) * DIM + x
    }

    #[inline]
    const fn get_packed1(bits: &[u8], idx: usize) -> u8 {
        (bits[idx >> 3] >> (idx & 7)) & 1
    }

    #[inline]
    const fn set_packed1(bits: &mut [u8], idx: usize, val: u8) {
        let mask = 1u8 << (idx & 7);
        if val & 1 != 0 {
            bits[idx >> 3] |= mask;
        } else {
            bits[idx >> 3] &= !mask;
        }
    }

    #[inline]
    const fn get_packed2(crumbs: &[u8], idx: usize) -> u8 {
        (crumbs[idx >> 2] >> ((idx & 3) * 2)) & 0x03
    }

    #[inline]
    const fn set_packed2(crumbs: &mut [u8], idx: usize, val: u8) {
        let shift = (idx & 3) * 2;
        let slot = &mut crumbs[idx >> 2];
        *slot = (*slot & !(0x03 << shift)) | ((val & 0x03) << shift);
    }

    #[inline]
    const fn get_packed4(nibbles: &[u8], idx: usize) -> u8 {
        (nibbles[idx >> 1] >> ((idx & 1) << 2)) & 0x0F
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
    fn get(&self, x: usize, y: usize, z: usize) -> V {
        debug_assert!(x < DIM);
        debug_assert!(y < DIM);
        debug_assert!(z < DIM);
        // DIM is always a power of 2 (16 for blocks, 4 for biomes); masking lets LLVM elide
        // all three bounds checks on Dense/Indexed cubes in release builds.
        let (x, y, z) = if DIM.is_power_of_two() {
            let mask = DIM - 1;
            (x & mask, y & mask, z & mask)
        } else {
            (x, y, z)
        };

        match &self.storage {
            PaletteStorage::Dense(cube) => cube[y][z][x],
            PaletteStorage::Indexed(indices) => self.entries[indices[y][z][x] as usize].0,
            PaletteStorage::Packed1(bits) => {
                let idx = Self::get_packed1(bits, Self::flat_index(x, y, z)) as usize;
                self.entries[idx].0
            }
            PaletteStorage::Packed2(crumbs) => {
                let idx = Self::get_packed2(crumbs, Self::flat_index(x, y, z)) as usize;
                self.entries[idx].0
            }
            PaletteStorage::Packed4(nibbles) => {
                let idx = Self::get_packed4(nibbles, Self::flat_index(x, y, z)) as usize;
                self.entries[idx].0
            }
            PaletteStorage::Layered(layered) => {
                let idx = super::layered_palette::get(layered, Self::flat_index(x, y, z)) as usize;
                self.entries[idx].0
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
            .entries
            .iter()
            .position(|(v, _)| v == &original)
            .unwrap_or(0);

        // Find or add the new value to the palette.
        let new_index = if let Some(new_index) = self.entries.iter().position(|(v, _)| v == &value)
        {
            self.entries[new_index].1 += 1;
            new_index
        } else {
            self.entries.push((value, 1));
            self.entries.len() - 1
        };

        // Handle storage upgrades or updates
        let mut upgraded = false;
        let volume = DIM * DIM * DIM;
        match &mut self.storage {
            PaletteStorage::Dense(cube) => {
                cube[y][z][x] = value;
            }
            PaletteStorage::Packed1(bits) => {
                let flat_idx = Self::flat_index(x, y, z);
                if new_index <= 1 {
                    Self::set_packed1(bits, flat_idx, new_index as u8);
                } else {
                    let mut crumbs = vec![0u8; volume.div_ceil(4)].into_boxed_slice();
                    for i in 0..volume {
                        Self::set_packed2(&mut crumbs, i, Self::get_packed1(bits, i));
                    }
                    Self::set_packed2(&mut crumbs, flat_idx, new_index as u8);
                    self.storage = PaletteStorage::Packed2(crumbs);
                }
            }
            PaletteStorage::Packed2(crumbs) => {
                let flat_idx = Self::flat_index(x, y, z);
                if new_index <= 3 {
                    Self::set_packed2(crumbs, flat_idx, new_index as u8);
                } else {
                    let mut nibbles = vec![0u8; volume.div_ceil(2)].into_boxed_slice();
                    for i in 0..volume {
                        Self::set_packed4(&mut nibbles, i, Self::get_packed2(crumbs, i));
                    }
                    Self::set_packed4(&mut nibbles, flat_idx, new_index as u8);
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
            PaletteStorage::Layered(layered) => {
                let mut flat = [0u8; 4096];
                super::layered_palette::decode(layered, &mut flat);
                let flat_idx = Self::flat_index(x, y, z);
                if new_index <= 255 {
                    flat[flat_idx] = new_index as u8;
                    self.storage = PalettedContainer::<V, DIM>::flat_storage_from_indices(
                        &flat[..volume],
                        self.entries.len(),
                    );
                } else {
                    let mut cube = Box::new([[[V::default(); DIM]; DIM]; DIM]);
                    for (dst, &idx) in cube
                        .as_flattened_mut()
                        .as_flattened_mut()
                        .iter_mut()
                        .zip(flat[..volume].iter())
                    {
                        *dst = self.entries[idx as usize].0;
                    }
                    cube[y][z][x] = value;
                    self.storage = PaletteStorage::Dense(cube);
                    upgraded = true;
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
                        *v = self.entries[indices[y][z][x] as usize].0;
                    }
                    cube[y][z][x] = value;
                    self.storage = PaletteStorage::Dense(cube);
                    upgraded = true;
                }
            }
        }

        self.entries[original_index].1 -= 1;

        if self.entries[original_index].1 == 0 {
            let last_index = self.entries.len() - 1;
            // Remove from entries Vec if the count hits zero.
            self.entries.swap_remove(original_index);

            if self.entries.capacity() > 16 && self.entries.len() < self.entries.capacity() / 2 {
                self.entries.shrink_to_fit();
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
                        let last = last_index as u8;
                        let repl = original_index as u8;
                        if last != repl {
                            for byte in bits.iter_mut() {
                                *byte = if repl == 0 { 0x00 } else { 0xFF };
                            }
                        }
                    }
                    PaletteStorage::Packed2(crumbs) => {
                        let last = last_index as u8;
                        let repl = original_index as u8;
                        for byte in crumbs.iter_mut() {
                            let mut out = 0u8;
                            for s in 0..4 {
                                let shift = s * 2;
                                let mut v = (*byte >> shift) & 0x03;
                                if v == last {
                                    v = repl;
                                }
                                out |= v << shift;
                            }
                            *byte = out;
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
                    PaletteStorage::Dense(_) | PaletteStorage::Layered(_) => {}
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
    #[inline]
    pub fn any_palette_entry(&self, mut f: impl FnMut(V) -> bool) -> bool {
        match self {
            Self::Homogeneous(v) => f(*v),
            Self::Heterogeneous(data) => data.entries.iter().any(|&(v, _)| f(v)),
        }
    }

    /// PCHK v4 uses chunk-local table indices even for wide modded block IDs.
    pub(super) fn collect_pump_entries(
        &self,
        table: &mut Vec<V>,
        indices: &mut rustc_hash::FxHashMap<V, u16>,
    ) {
        let mut insert = |id| {
            indices.entry(id).or_insert_with(|| {
                table.push(id);
                (table.len() - 1) as u16
            });
        };
        match self {
            Self::Homogeneous(id) => insert(*id),
            Self::Heterogeneous(data) => {
                for &(id, _) in &data.entries {
                    insert(id);
                }
            }
        }
    }

    pub(super) fn write_pump_binary_v4(
        &self,
        out: &mut Vec<u8>,
        indices: &rustc_hash::FxHashMap<V, u16>,
    ) {
        use bytes::BufMut;
        match self {
            Self::Homogeneous(id) => {
                out.put_u8(0);
                out.put_u16(indices[id]);
            }
            Self::Heterogeneous(data) if data.entries.len() > 256 => {
                out.put_u8(2);
                for id in self {
                    out.put_u16(indices[&id]);
                }
            }
            Self::Heterogeneous(data) => {
                out.put_u8(1);
                if DIM == 4 {
                    out.put_u8(data.entries.len() as u8);
                } else {
                    out.put_u16(data.entries.len() as u16);
                }
                for (id, _) in &data.entries {
                    out.put_u16(indices[id]);
                }
                if let PaletteStorage::Indexed(values) = &data.storage {
                    out.extend_from_slice(values.as_flattened().as_flattened());
                } else {
                    let local: rustc_hash::FxHashMap<_, _> = data
                        .entries
                        .iter()
                        .enumerate()
                        .map(|(i, &(id, _))| (id, i as u8))
                        .collect();
                    out.extend(self.iter().map(|id| local[&id]));
                }
            }
        }
    }

    pub(super) fn read_pump_binary_v4(
        buf: &mut &[u8],
        table: &[V],
    ) -> Result<Self, super::ChunkParsingError> {
        use bytes::Buf;
        let invalid =
            || super::ChunkParsingError::ErrorDeserializingChunk("Invalid PCHK v4 palette".into());
        let value = |buf: &mut &[u8]| {
            let index = buf.try_get_u16().map_err(|_| invalid())?;
            table.get(usize::from(index)).copied().ok_or_else(invalid)
        };
        let mode = buf.try_get_u8().map_err(|_| invalid())?;
        if mode == 0 {
            return Ok(Self::Homogeneous(value(buf)?));
        }
        let mut cube = Box::new([[[V::default(); DIM]; DIM]; DIM]);
        let flat = cube.as_flattened_mut().as_flattened_mut();
        match mode {
            1 => {
                let len = if DIM == 4 {
                    usize::from(buf.try_get_u8().map_err(|_| invalid())?)
                } else {
                    usize::from(buf.try_get_u16().map_err(|_| invalid())?)
                };
                if !(1..=Self::VOLUME.min(256)).contains(&len)
                    || buf.remaining() < 2 * len + Self::VOLUME
                {
                    return Err(invalid());
                }
                let entries = (0..len)
                    .map(|_| value(buf))
                    .collect::<Result<Vec<_>, _>>()?;
                for slot in flat {
                    *slot = *entries.get(usize::from(buf.get_u8())).ok_or_else(invalid)?;
                }
            }
            2 if DIM == 16 => {
                for slot in flat {
                    *slot = value(buf)?;
                }
            }
            _ => return Err(invalid()),
        }
        Ok(Self::from_cube(cube))
    }

    /// Visits every `(x, y, z, value)` matching `pred`, evaluating `pred` once per distinct
    /// palette entry for paletted storage modes.
    #[expect(clippy::too_many_lines)]
    pub fn for_each_matching(
        &self,
        mut pred: impl FnMut(V) -> bool,
        mut on_match: impl FnMut(usize, usize, usize, V),
    ) {
        match self {
            Self::Homogeneous(v) => {
                let v = *v;
                if !pred(v) {
                    return;
                }
                for y in 0..DIM {
                    for z in 0..DIM {
                        for x in 0..DIM {
                            on_match(x, y, z, v);
                        }
                    }
                }
            }
            Self::Heterogeneous(data) => {
                let entries = &data.entries;
                let dim_sq = DIM * DIM;
                match &data.storage {
                    PaletteStorage::Dense(cube) => {
                        for (y, layer) in cube.iter().enumerate() {
                            for (z, row) in layer.iter().enumerate() {
                                for (x, &v) in row.iter().enumerate() {
                                    if pred(v) {
                                        on_match(x, y, z, v);
                                    }
                                }
                            }
                        }
                    }
                    PaletteStorage::Layered(layered) => {
                        let mut matched = [false; 256];
                        let mut any = false;
                        for (idx, &(v, _)) in entries.iter().enumerate().take(256) {
                            if pred(v) {
                                matched[idx] = true;
                                any = true;
                            }
                        }
                        if !any {
                            return;
                        }
                        super::layered_palette::for_each_matching(
                            layered,
                            &matched,
                            |x, y, z, pidx| on_match(x, y, z, entries[usize::from(pidx)].0),
                        );
                    }
                    PaletteStorage::Indexed(indices) => {
                        let mut matched = [false; 256];
                        let mut any = false;
                        for (idx, &(v, _)) in entries.iter().enumerate().take(256) {
                            if pred(v) {
                                matched[idx] = true;
                                any = true;
                            }
                        }
                        if !any {
                            return;
                        }
                        for (y, layer) in indices.iter().enumerate() {
                            for (z, row) in layer.iter().enumerate() {
                                for (x, &pidx) in row.iter().enumerate() {
                                    let pidx = pidx as usize;
                                    if matched[pidx] {
                                        on_match(x, y, z, entries[pidx].0);
                                    }
                                }
                            }
                        }
                    }
                    PaletteStorage::Packed1(bits) => {
                        let m0 = entries.first().is_some_and(|&(v, _)| pred(v));
                        let m1 = entries.get(1).is_some_and(|&(v, _)| pred(v));
                        if !m0 && !m1 {
                            return;
                        }
                        let v0 = entries.first().map(|&(v, _)| v).unwrap_or_default();
                        let v1 = entries.get(1).map(|&(v, _)| v).unwrap_or_default();
                        for (byte_idx, &byte) in bits.iter().enumerate() {
                            let active = match (m0, m1) {
                                (true, true) => 0xFFu8,
                                (false, true) => byte,
                                (true, false) => !byte,
                                (false, false) => unreachable!(),
                            };
                            if active == 0 {
                                continue;
                            }
                            let base = byte_idx << 3;
                            let mut rem = active;
                            while rem != 0 {
                                let bit = rem.trailing_zeros() as usize;
                                rem &= rem - 1;
                                let flat = base + bit;
                                if flat >= Self::VOLUME {
                                    break;
                                }
                                let y = flat / dim_sq;
                                let yz = flat - y * dim_sq;
                                on_match(
                                    yz % DIM,
                                    y,
                                    yz / DIM,
                                    if (byte >> bit) & 1 == 0 { v0 } else { v1 },
                                );
                            }
                        }
                    }
                    PaletteStorage::Packed2(crumbs) => {
                        let mut mask = 0u8;
                        for (idx, &(v, _)) in entries.iter().enumerate().take(4) {
                            if pred(v) {
                                mask |= 1u8 << idx;
                            }
                        }
                        if mask == 0 {
                            return;
                        }
                        let skip_zero = (mask & 1) == 0;
                        for (byte_idx, &byte) in crumbs.iter().enumerate() {
                            if skip_zero && byte == 0 {
                                continue;
                            }
                            let base = byte_idx << 2;
                            for lane in 0..4usize {
                                let flat = base + lane;
                                if flat >= Self::VOLUME {
                                    break;
                                }
                                let pidx = ((byte >> (lane * 2)) & 0x03) as usize;
                                if ((mask >> pidx) & 1) != 0 {
                                    let y = flat / dim_sq;
                                    let yz = flat - y * dim_sq;
                                    on_match(yz % DIM, y, yz / DIM, entries[pidx].0);
                                }
                            }
                        }
                    }
                    PaletteStorage::Packed4(nibbles) => {
                        let mut mask = 0u16;
                        for (idx, &(v, _)) in entries.iter().enumerate().take(16) {
                            if pred(v) {
                                mask |= 1u16 << idx;
                            }
                        }
                        if mask == 0 {
                            return;
                        }
                        let skip_zero = (mask & 1) == 0;
                        for (byte_idx, &byte) in nibbles.iter().enumerate() {
                            if skip_zero && byte == 0 {
                                continue;
                            }
                            let base = byte_idx << 1;
                            let lo = (byte & 0x0F) as usize;
                            if ((mask >> lo) & 1) != 0 && base < Self::VOLUME {
                                let y = base / dim_sq;
                                let yz = base - y * dim_sq;
                                on_match(yz % DIM, y, yz / DIM, entries[lo].0);
                            }
                            let hi = (byte >> 4) as usize;
                            let flat_hi = base + 1;
                            if ((mask >> hi) & 1) != 0 && flat_hi < Self::VOLUME {
                                let y = flat_hi / dim_sq;
                                let yz = flat_hi - y * dim_sq;
                                on_match(yz % DIM, y, yz / DIM, entries[hi].0);
                            }
                        }
                    }
                }
            }
        }
    }

    pub const SIZE: usize = DIM;
    pub const VOLUME: usize = DIM * DIM * DIM;

    fn from_cube(cube: Box<AbstractCube<V, DIM>>) -> Self {
        let mut entries: Vec<(V, u16)> = Vec::new();

        // Iterate over the flattened cube to populate the palette entries
        for val in cube.as_flattened().as_flattened() {
            if let Some(entry) = entries.iter_mut().find(|(v, _)| v == val) {
                // Value already exists, increment its count
                entry.1 += 1;
            } else {
                // New value, add it to the palette and start its count
                entries.push((*val, 1));
            }
        }

        if entries.len() == 1 {
            // Fast path: the cube is homogeneous, so we can store just one value
            Self::Homogeneous(entries[0].0)
        } else if entries.len() <= 256 && std::mem::size_of::<V>() > 1 {
            let mut indices = [[[0u8; DIM]; DIM]; DIM];
            let flat = indices.as_flattened_mut().as_flattened_mut();
            for (slot, v) in flat.iter_mut().zip(cube.as_flattened().as_flattened()) {
                *slot = entries.iter().position(|(p, _)| p == v).unwrap_or(0) as u8;
            }
            let storage = Self::storage_from_flat_indices(flat, entries.len());
            entries.shrink_to_fit();
            Self::Heterogeneous(Box::new(HeterogeneousPaletteData { storage, entries }))
        } else {
            Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                storage: PaletteStorage::Dense(cube),
                entries,
            }))
        }
    }

    fn flat_storage_from_indices(flat: &[u8], palette_len: usize) -> PaletteStorage<V, DIM> {
        if palette_len <= 2 && Self::VOLUME.is_multiple_of(8) {
            let mut bits = vec![0u8; Self::VOLUME / 8].into_boxed_slice();
            for (bi, chunk) in flat.as_chunks::<8>().0.iter().enumerate() {
                bits[bi] = (chunk[0] & 1)
                    | ((chunk[1] & 1) << 1)
                    | ((chunk[2] & 1) << 2)
                    | ((chunk[3] & 1) << 3)
                    | ((chunk[4] & 1) << 4)
                    | ((chunk[5] & 1) << 5)
                    | ((chunk[6] & 1) << 6)
                    | ((chunk[7] & 1) << 7);
            }
            PaletteStorage::Packed1(bits)
        } else if palette_len <= 4 && Self::VOLUME.is_multiple_of(4) {
            let mut crumbs = vec![0u8; Self::VOLUME / 4].into_boxed_slice();
            for (bi, quad) in flat.as_chunks::<4>().0.iter().enumerate() {
                crumbs[bi] = (quad[0] & 0x03)
                    | ((quad[1] & 0x03) << 2)
                    | ((quad[2] & 0x03) << 4)
                    | ((quad[3] & 0x03) << 6);
            }
            PaletteStorage::Packed2(crumbs)
        } else if palette_len <= 16 && Self::VOLUME.is_multiple_of(2) {
            let mut nibbles = vec![0u8; Self::VOLUME / 2].into_boxed_slice();
            for (bi, pair) in flat.as_chunks::<2>().0.iter().enumerate() {
                nibbles[bi] = (pair[0] & 0x0F) | ((pair[1] & 0x0F) << 4);
            }
            PaletteStorage::Packed4(nibbles)
        } else {
            let mut indices = Box::new([[[0u8; DIM]; DIM]; DIM]);
            indices
                .as_flattened_mut()
                .as_flattened_mut()
                .copy_from_slice(flat);
            PaletteStorage::Indexed(indices)
        }
    }

    fn storage_from_flat_indices(flat: &[u8], palette_len: usize) -> PaletteStorage<V, DIM> {
        if DIM == 16
            && palette_len <= 256
            && let Ok(arr) = <&[u8; 4096]>::try_from(flat)
            && let Some(layered) = super::layered_palette::try_encode(
                arr,
                super::layered_palette::max_bytes_for_palette_len(palette_len),
            )
        {
            return PaletteStorage::Layered(layered);
        }
        Self::flat_storage_from_indices(flat, palette_len)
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

        let mut entries = Vec::with_capacity(4);
        entries.push((first, first_count));
        entries.push((second, 1));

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
                        } else if let Some(idx) = entries.iter().position(|&(e, _)| e == value) {
                            last_val = value;
                            last_idx = idx;
                            idx
                        } else {
                            entries.push((value, 0));
                            last_val = value;
                            last_idx = entries.len() - 1;
                            last_idx
                        };
                        entries[index].1 += 1;
                    }
                }
            }

            return Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                storage: PaletteStorage::Dense(cube),
                entries,
            }));
        }

        let mut indices = [[[0u8; DIM]; DIM]; DIM];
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
                        entries[last_idx].1 += 1;
                        last_idx
                    } else if value == first {
                        entries[0].1 += 1;
                        last_val = first;
                        last_idx = 0;
                        0
                    } else if let Some(idx) = entries.iter().position(|&(e, _)| e == value) {
                        entries[idx].1 += 1;
                        last_val = value;
                        last_idx = idx;
                        idx
                    } else {
                        entries.push((value, 1));
                        let idx = entries.len() - 1;
                        last_val = value;
                        last_idx = idx;
                        if idx == 256 {
                            let mut cube = Box::new([[[first; DIM]; DIM]; DIM]);
                            for cy in 0..=y {
                                let cz_end = if cy == y { z + 1 } else { DIM };
                                for cz in 0..cz_end {
                                    let cx_end = if cy == y && cz == z { x } else { DIM };
                                    for cx in 0..cx_end {
                                        cube[cy][cz][cx] = entries[indices[cy][cz][cx] as usize].0;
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
                let flat = indices.as_flattened().as_flattened();
                Self::storage_from_flat_indices(flat, entries.len())
            },
            PaletteStorage::Dense,
        );
        entries.shrink_to_fit();
        Self::Heterogeneous(Box::new(HeterogeneousPaletteData { storage, entries }))
    }

    fn bits_per_entry(&self) -> u8 {
        match self {
            Self::Homogeneous(_) => 0,
            Self::Heterogeneous(data) => encompassing_bits(data.entries.len()),
        }
    }

    fn visit_packed_by_index<W, E>(
        writer: &mut W,
        bits_per_entry: u8,
        blocks_per_i64: usize,
        mut index_at: impl FnMut(usize) -> u64,
        mut on_word: impl FnMut(&mut W, i64) -> Result<(), E>,
    ) -> Result<(), E> {
        let n_longs = Self::VOLUME.div_ceil(blocks_per_i64);
        let mut idx = 0usize;
        for _ in 0..n_longs {
            let mut acc = 0u64;
            for slot in 0..blocks_per_i64 {
                if idx >= Self::VOLUME {
                    break;
                }
                let key_index = index_at(idx);
                debug_assert!((1u64 << bits_per_entry) > key_index);
                acc |= key_index << (u64::from(bits_per_entry) * slot as u64);
                idx += 1;
            }
            on_word(writer, acc as i64)?;
        }
        Ok(())
    }

    fn visit_packed_slice<W, E, T: Copy>(
        writer: &mut W,
        slice: &[T],
        bits_per_entry: u8,
        blocks_per_i64: usize,
        mut map: impl FnMut(T) -> u64,
        mut on_word: impl FnMut(&mut W, i64) -> Result<(), E>,
    ) -> Result<(), E> {
        for chunk in slice.chunks(blocks_per_i64) {
            let mut acc = 0u64;
            for (slot, &val) in chunk.iter().enumerate() {
                let key_index = map(val);
                debug_assert!((1u64 << bits_per_entry) > key_index);
                acc |= key_index << (u64::from(bits_per_entry) * slot as u64);
            }
            on_word(writer, acc as i64)?;
        }
        Ok(())
    }

    fn visit_le_u64_words<W, E>(
        writer: &mut W,
        bytes: &[u8],
        mut on_word: impl FnMut(&mut W, i64) -> Result<(), E>,
    ) -> Result<(), E> {
        for chunk in bytes.as_chunks::<8>().0 {
            on_word(writer, u64::from_le_bytes(*chunk) as i64)?;
        }
        Ok(())
    }

    fn visit_non_dense_packed_words<W, E>(
        writer: &mut W,
        storage: &PaletteStorage<V, DIM>,
        bits_per_entry: u8,
        mut on_word: impl FnMut(&mut W, i64) -> Result<(), E>,
    ) -> Result<(), E> {
        let blocks_per_i64 = (64 / bits_per_entry) as usize;
        match storage {
            PaletteStorage::Indexed(indices) => {
                let flat = indices.as_flattened().as_flattened();
                Self::visit_packed_slice(
                    writer,
                    flat,
                    bits_per_entry,
                    blocks_per_i64,
                    u64::from,
                    on_word,
                )
            }
            PaletteStorage::Packed1(bits) => {
                if bits_per_entry == 1 && bits.len().is_multiple_of(8) {
                    Self::visit_le_u64_words(writer, bits, on_word)
                } else if bits_per_entry == 4 && bits.len().is_multiple_of(2) {
                    for &[b0, b1] in bits.as_chunks::<2>().0 {
                        let word = u64::from(EXPAND_1_TO_4[usize::from(b0)])
                            | (u64::from(EXPAND_1_TO_4[usize::from(b1)]) << 32);
                        on_word(writer, word as i64)?;
                    }
                    Ok(())
                } else {
                    Self::visit_packed_by_index(
                        writer,
                        bits_per_entry,
                        blocks_per_i64,
                        |i| u64::from(HeterogeneousPaletteData::<V, DIM>::get_packed1(bits, i)),
                        on_word,
                    )
                }
            }
            PaletteStorage::Packed2(crumbs) => {
                if bits_per_entry == 2 && crumbs.len().is_multiple_of(8) {
                    Self::visit_le_u64_words(writer, crumbs, on_word)
                } else if bits_per_entry == 4 && crumbs.len().is_multiple_of(4) {
                    for &[b0, b1, b2, b3] in crumbs.as_chunks::<4>().0 {
                        let word = u64::from(EXPAND_2_TO_4[usize::from(b0)])
                            | (u64::from(EXPAND_2_TO_4[usize::from(b1)]) << 16)
                            | (u64::from(EXPAND_2_TO_4[usize::from(b2)]) << 32)
                            | (u64::from(EXPAND_2_TO_4[usize::from(b3)]) << 48);
                        on_word(writer, word as i64)?;
                    }
                    Ok(())
                } else {
                    Self::visit_packed_by_index(
                        writer,
                        bits_per_entry,
                        blocks_per_i64,
                        |i| u64::from(HeterogeneousPaletteData::<V, DIM>::get_packed2(crumbs, i)),
                        on_word,
                    )
                }
            }
            PaletteStorage::Packed4(nibbles) => {
                if bits_per_entry == 4 && nibbles.len().is_multiple_of(8) {
                    Self::visit_le_u64_words(writer, nibbles, on_word)
                } else {
                    Self::visit_packed_by_index(
                        writer,
                        bits_per_entry,
                        blocks_per_i64,
                        |i| u64::from(HeterogeneousPaletteData::<V, DIM>::get_packed4(nibbles, i)),
                        on_word,
                    )
                }
            }
            PaletteStorage::Layered(layered) => {
                let mut flat = [0u8; 4096];
                super::layered_palette::decode(layered, &mut flat);
                Self::visit_packed_slice(
                    writer,
                    &flat[..Self::VOLUME],
                    bits_per_entry,
                    blocks_per_i64,
                    u64::from,
                    on_word,
                )
            }
            PaletteStorage::Dense(_) => Ok(()),
        }
    }

    pub fn to_palette_and_packed_data(&self, bits_per_entry: u8) -> (Box<[V]>, Box<[i64]>) {
        match self {
            Self::Homogeneous(registry_id) => (Box::new([*registry_id]), Box::new([])),
            Self::Heterogeneous(data) => {
                debug_assert!(bits_per_entry >= encompassing_bits(data.entries.len()));
                debug_assert!(bits_per_entry <= 15);

                let blocks_per_i64 = (64 / bits_per_entry) as usize;
                let n_longs = Self::VOLUME.div_ceil(blocks_per_i64);
                let mut packed_indices = Vec::with_capacity(n_longs);
                let Ok(()) = match &data.storage {
                    PaletteStorage::Dense(cube) => {
                        let flat = cube.as_flattened().as_flattened();
                        if data.entries.len() <= 16 {
                            Self::visit_packed_slice::<_, std::convert::Infallible, _>(
                                &mut packed_indices,
                                flat,
                                bits_per_entry,
                                blocks_per_i64,
                                |key| {
                                    data.entries
                                        .iter()
                                        .position(|&(x, _)| x == key)
                                        .unwrap_or(0) as u64
                                },
                                |out, word| {
                                    out.push(word);
                                    Ok(())
                                },
                            )
                        } else {
                            let mut map: FxHashMap<V, u16> = FxHashMap::with_capacity_and_hasher(
                                data.entries.len(),
                                default_fx(),
                            );
                            for (idx, &(v, _)) in data.entries.iter().enumerate() {
                                map.insert(v, idx as u16);
                            }
                            Self::visit_packed_slice::<_, std::convert::Infallible, _>(
                                &mut packed_indices,
                                flat,
                                bits_per_entry,
                                blocks_per_i64,
                                |key| u64::from(map.get(&key).copied().unwrap_or(0)),
                                |out, word| {
                                    out.push(word);
                                    Ok(())
                                },
                            )
                        }
                    }
                    other => Self::visit_non_dense_packed_words::<_, std::convert::Infallible>(
                        &mut packed_indices,
                        other,
                        bits_per_entry,
                        |out, word| {
                            out.push(word);
                            Ok(())
                        },
                    ),
                };

                (
                    data.entries.iter().map(|&(v, _)| v).collect(),
                    packed_indices.into_boxed_slice(),
                )
            }
        }
    }

    #[must_use]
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

        // Optimized path for 1/2/4-bit packed storage if palette is small enough
        if palette.len() <= 256 && std::mem::size_of::<V>() > 1 {
            let mut indices = [[[0u8; DIM]; DIM]; DIM];
            let mut entries: Vec<(V, u16)> = palette.iter().map(|&v| (v, 0)).collect();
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
                if idx < entries.len() {
                    *index_out = idx as u8;
                    entries[idx].1 += 1;
                } else {
                    warn!("Lookup index out of bounds! Defaulting...");
                    entries[0].1 += 1;
                }
            }

            let storage = Self::storage_from_flat_indices(indices_flat, entries.len());
            return Self::Heterogeneous(Box::new(HeterogeneousPaletteData { storage, entries }));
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

        // Now, with all decompressed values, build the palette entries with counts.
        let mut entries: Vec<(V, u16)> = palette.iter().map(|&v| (v, 0)).collect();

        for &value in &decompressed_values {
            if let Some(entry) = entries.iter_mut().find(|(v, _)| v == &value) {
                entry.1 += 1;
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
            entries,
        }))
    }

    #[inline]
    pub fn get(&self, x: usize, y: usize, z: usize) -> V {
        match self {
            Self::Homogeneous(value) => *value,
            Self::Heterogeneous(data) => data.get(x, y, z),
        }
    }

    /// Samples `samples` random coordinates using vanilla's 32-bit LCG
    /// (`state = state * 3 + 1013904223`), matching the storage variant once per
    /// section instead of once per sample.
    #[inline]
    pub fn sample_random_ticks(
        &self,
        lcg: &mut u32,
        samples: usize,
        mut on_sample: impl FnMut(usize, usize, usize, V),
    ) {
        const LCG_ADD: u32 = 1_013_904_223;
        #[inline]
        const fn next_coords(lcg: &mut u32) -> (usize, usize, usize) {
            *lcg = lcg.wrapping_mul(3).wrapping_add(LCG_ADD);
            let r = *lcg >> 2;
            let x = (r & 0xF) as usize;
            let z = ((r >> 8) & 0xF) as usize;
            let y = ((r >> 16) & 0xF) as usize;
            (x, y, z)
        }

        match self {
            Self::Homogeneous(value) => {
                let value = *value;
                for _ in 0..samples {
                    let (x, y, z) = next_coords(lcg);
                    on_sample(x, y, z, value);
                }
            }
            Self::Heterogeneous(data) => match &data.storage {
                PaletteStorage::Dense(cube) => {
                    for _ in 0..samples {
                        let (x, y, z) = next_coords(lcg);
                        on_sample(x, y, z, cube[y][z][x]);
                    }
                }
                PaletteStorage::Indexed(indices) => {
                    let entries = &data.entries;
                    for _ in 0..samples {
                        let (x, y, z) = next_coords(lcg);
                        on_sample(x, y, z, entries[indices[y][z][x] as usize].0);
                    }
                }
                PaletteStorage::Packed1(bits) => {
                    assert!(bits.len() >= (DIM * DIM * DIM) >> 3);
                    let entries = &data.entries;
                    for _ in 0..samples {
                        let (x, y, z) = next_coords(lcg);
                        let flat = HeterogeneousPaletteData::<V, DIM>::flat_index(x, y, z);
                        let idx =
                            HeterogeneousPaletteData::<V, DIM>::get_packed1(bits, flat) as usize;
                        on_sample(x, y, z, entries[idx].0);
                    }
                }
                PaletteStorage::Packed2(crumbs) => {
                    assert!(crumbs.len() >= (DIM * DIM * DIM) >> 2);
                    let entries = &data.entries;
                    for _ in 0..samples {
                        let (x, y, z) = next_coords(lcg);
                        let flat = HeterogeneousPaletteData::<V, DIM>::flat_index(x, y, z);
                        let idx =
                            HeterogeneousPaletteData::<V, DIM>::get_packed2(crumbs, flat) as usize;
                        on_sample(x, y, z, entries[idx].0);
                    }
                }
                PaletteStorage::Packed4(nibbles) => {
                    assert!(nibbles.len() >= (DIM * DIM * DIM) >> 1);
                    let entries = &data.entries;
                    for _ in 0..samples {
                        let (x, y, z) = next_coords(lcg);
                        let flat = HeterogeneousPaletteData::<V, DIM>::flat_index(x, y, z);
                        let idx =
                            HeterogeneousPaletteData::<V, DIM>::get_packed4(nibbles, flat) as usize;
                        on_sample(x, y, z, entries[idx].0);
                    }
                }
                PaletteStorage::Layered(layered) => {
                    let entries = &data.entries;
                    for _ in 0..samples {
                        let (x, y, z) = next_coords(lcg);
                        let flat = HeterogeneousPaletteData::<V, DIM>::flat_index(x, y, z);
                        let idx = super::layered_palette::get(layered, flat) as usize;
                        on_sample(x, y, z, entries[idx].0);
                    }
                }
            },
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
                    let mut cube = Box::new([[[original; DIM]; DIM]; DIM]);
                    cube[y][z][x] = value;
                    *self = Self::from_cube(cube);
                }
                original
            }
            Self::Heterogeneous(data) => {
                let original = data.set(x, y, z, value);
                if data.entries.len() == 1 {
                    *self = Self::Homogeneous(data.entries[0].0);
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
                .entries
                .iter()
                .any(|&(value, count)| count > 0 && predicate(value)),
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
                        .map(|&idx| data.entries[idx as usize].0),
                ),
                PaletteStorage::Packed1(bits) => Box::new((0..Self::VOLUME).map(|i| {
                    let idx = HeterogeneousPaletteData::<V, DIM>::get_packed1(bits, i) as usize;
                    data.entries[idx].0
                })),
                PaletteStorage::Packed2(crumbs) => Box::new((0..Self::VOLUME).map(|i| {
                    let idx = HeterogeneousPaletteData::<V, DIM>::get_packed2(crumbs, i) as usize;
                    data.entries[idx].0
                })),
                PaletteStorage::Packed4(nibbles) => Box::new((0..Self::VOLUME).map(|i| {
                    let idx = HeterogeneousPaletteData::<V, DIM>::get_packed4(nibbles, i) as usize;
                    data.entries[idx].0
                })),
                PaletteStorage::Layered(layered) => Box::new((0..Self::VOLUME).map(|i| {
                    let idx = super::layered_palette::get(layered, i) as usize;
                    data.entries[idx].0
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
                        .map(|&idx| data.entries[idx as usize].0),
                ),
                PaletteStorage::Packed1(bits) => {
                    Box::new((0..PalettedContainer::<V, DIM>::VOLUME).map(|i| {
                        let idx = HeterogeneousPaletteData::<V, DIM>::get_packed1(bits, i) as usize;
                        data.entries[idx].0
                    }))
                }
                PaletteStorage::Packed2(crumbs) => {
                    Box::new((0..PalettedContainer::<V, DIM>::VOLUME).map(|i| {
                        let idx =
                            HeterogeneousPaletteData::<V, DIM>::get_packed2(crumbs, i) as usize;
                        data.entries[idx].0
                    }))
                }
                PaletteStorage::Packed4(nibbles) => {
                    Box::new((0..PalettedContainer::<V, DIM>::VOLUME).map(|i| {
                        let idx =
                            HeterogeneousPaletteData::<V, DIM>::get_packed4(nibbles, i) as usize;
                        data.entries[idx].0
                    }))
                }
                PaletteStorage::Layered(layered) => {
                    Box::new((0..PalettedContainer::<V, DIM>::VOLUME).map(|i| {
                        let idx = super::layered_palette::get(layered, i) as usize;
                        data.entries[idx].0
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
    /// Streams the network palette header and packed 64-bit words without allocating intermediate
    /// palette or word buffers.
    pub fn visit_network<W, E>(
        &self,
        writer: &mut W,
        on_header: impl FnOnce(&mut W, u8, NetworkPaletteEntries<'_, u8>, usize) -> Result<(), E>,
        mut on_word: impl FnMut(&mut W, i64) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::Homogeneous(registry_id) => {
                on_header(writer, 0, NetworkPaletteEntries::Single(*registry_id), 0)
            }
            Self::Heterogeneous(data) => {
                let raw_bits_per_entry = encompassing_bits(data.entries.len());
                if raw_bits_per_entry > BIOME_NETWORK_MAX_MAP_BITS {
                    let bits_per_entry = crate::biome::custom::direct_bits();
                    let values_per_i64 = (64 / bits_per_entry) as usize;
                    let word_count = Self::VOLUME.div_ceil(values_per_i64);
                    on_header(
                        writer,
                        bits_per_entry,
                        NetworkPaletteEntries::Direct,
                        word_count,
                    )?;
                    if let PaletteStorage::Dense(cube) = &data.storage {
                        let flat = cube.as_flattened().as_flattened();
                        Self::visit_packed_slice(
                            writer,
                            flat,
                            bits_per_entry,
                            values_per_i64,
                            u64::from,
                            on_word,
                        )
                    } else {
                        Self::visit_packed_by_index(
                            writer,
                            bits_per_entry,
                            values_per_i64,
                            |idx| {
                                let y = idx / (Self::SIZE * Self::SIZE);
                                let z = (idx / Self::SIZE) % Self::SIZE;
                                let x = idx % Self::SIZE;
                                u64::from(data.get(x, y, z))
                            },
                            on_word,
                        )
                    }
                } else {
                    let bits_per_entry = raw_bits_per_entry.max(BIOME_NETWORK_MIN_MAP_BITS);
                    let blocks_per_i64 = (64 / bits_per_entry) as usize;
                    let word_count = Self::VOLUME.div_ceil(blocks_per_i64);
                    on_header(
                        writer,
                        bits_per_entry,
                        NetworkPaletteEntries::Indirect(&data.entries),
                        word_count,
                    )?;
                    if let PaletteStorage::Dense(cube) = &data.storage {
                        let mut lookup = [0u8; 256];
                        for (idx, &(biome, _)) in data.entries.iter().enumerate() {
                            lookup[usize::from(biome)] = idx as u8;
                        }
                        let flat = cube.as_flattened().as_flattened();
                        Self::visit_packed_slice(
                            writer,
                            flat,
                            bits_per_entry,
                            blocks_per_i64,
                            |biome| u64::from(lookup[usize::from(biome)]),
                            &mut on_word,
                        )
                    } else {
                        Self::visit_non_dense_packed_words(
                            writer,
                            &data.storage,
                            bits_per_entry,
                            on_word,
                        )
                    }
                }
            }
        }
    }

    #[must_use]
    pub fn convert_network(&self) -> NetworkSerialization<u8> {
        let mut state = (0u8, NetworkPalette::Direct, Vec::new());
        let Ok(()) = self.visit_network::<_, std::convert::Infallible>(
            &mut state,
            |state, bits, header, word_count| {
                state.0 = bits;
                state.1 = match header {
                    NetworkPaletteEntries::Single(v) => NetworkPalette::Single(v),
                    NetworkPaletteEntries::Indirect(entries) => {
                        NetworkPalette::Indirect(entries.iter().map(|&(v, _)| v).collect())
                    }
                    NetworkPaletteEntries::Direct => NetworkPalette::Direct,
                };
                state.2.reserve_exact(word_count);
                Ok(())
            },
            |state, word| {
                state.2.push(word);
                Ok(())
            },
        );
        NetworkSerialization {
            bits_per_entry: state.0,
            palette: state.1,
            packed_data: state.2.into_boxed_slice(),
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
                let bits_per_entry = bedrock_palette_bits(data.entries.len());

                let key_to_index_map: HashMap<_, usize> = data
                    .entries
                    .iter()
                    .enumerate()
                    .map(|(index, &(key, _))| (key, index))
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
                        data.entries
                            .iter()
                            .map(|&(id, _)| {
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
        let data = nbt.data.unwrap_or_default();

        // Java 26.4 saves a biome per block. At this offset in a noise cell, the zoom reads the
        // cell itself.
        if data.len() >= SectionBiomePalette::VOLUME / 64 {
            let blocks = SectionBiomePalette::from_palette_and_packed_data(
                &palette,
                &data,
                BIOME_DISK_MIN_BITS,
            );
            return Self::from_fn(|x, y, z| blocks.get(x * 4 + 2, y * 4 + 2, z * 4 + 2));
        }
        Self::from_palette_and_packed_data(&palette, &data, BIOME_DISK_MIN_BITS)
    }

    #[must_use]
    pub fn to_disk_nbt(&self) -> ChunkSectionBiomes {
        // Java 26.4 reads a biome per block here and drops smaller data.
        let blocks = SectionBiomePalette::from_fn(|x, y, z| self.get(x / 4, y / 4, z / 4));
        #[expect(clippy::unnecessary_min_or_max)]
        let bits_per_entry = blocks.bits_per_entry().max(BIOME_DISK_MIN_BITS);
        let (palette, packed_data) = blocks.to_palette_and_packed_data(bits_per_entry);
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
                    .entries
                    .iter()
                    .map(|&(id, _)| bedrock_water_state(id) != air)
                    .collect::<Vec<_>>();
                if !water_states.iter().any(|&waterlogged| waterlogged) {
                    return None;
                }

                let key_to_index = data
                    .entries
                    .iter()
                    .enumerate()
                    .map(|(index, &(id, _))| (id, index))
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

    fn visit_dense_indirect_words<W, E>(
        writer: &mut W,
        entries: &[(BlockStateId, u16)],
        flat: &[BlockStateId],
        bits_per_entry: u8,
        blocks_per_i64: usize,
        mut on_word: impl FnMut(&mut W, i64) -> Result<(), E>,
    ) -> Result<(), E> {
        if entries.len() <= 256 && entries.iter().all(|&(s, _)| s.as_u32() != u32::MAX) {
            // Open-addressed 512-slot stack table keeps load factor <= 0.5 with zero heap
            // allocation.
            let mut table = [(u32::MAX, 0u8); 512];
            for (idx, &(state, _)) in entries.iter().enumerate() {
                let key = state.as_u32();
                let mut slot = ((key.wrapping_mul(0x9E37_79B1)) >> 23) as usize;
                while table[slot].0 != u32::MAX {
                    slot = (slot + 1) & 511;
                }
                table[slot] = (key, idx as u8);
            }
            Self::visit_packed_slice(
                writer,
                flat,
                bits_per_entry,
                blocks_per_i64,
                |state| {
                    let key = state.as_u32();
                    let mut slot = ((key.wrapping_mul(0x9E37_79B1)) >> 23) as usize;
                    loop {
                        let (k, v) = table[slot];
                        if k == key {
                            return u64::from(v);
                        }
                        if k == u32::MAX {
                            return 0;
                        }
                        slot = (slot + 1) & 511;
                    }
                },
                &mut on_word,
            )
        } else {
            let mut map: FxHashMap<BlockStateId, u16> =
                FxHashMap::with_capacity_and_hasher(entries.len(), default_fx());
            for (idx, &(v, _)) in entries.iter().enumerate() {
                map.insert(v, idx as u16);
            }
            Self::visit_packed_slice(
                writer,
                flat,
                bits_per_entry,
                blocks_per_i64,
                |state| u64::from(map.get(&state).copied().unwrap_or(0)),
                &mut on_word,
            )
        }
    }

    /// Streams the network palette header and packed 64-bit words without allocating intermediate
    /// palette or word buffers.
    pub fn visit_network<W, E>(
        &self,
        writer: &mut W,
        on_header: impl FnOnce(
            &mut W,
            u8,
            NetworkPaletteEntries<'_, BlockStateId>,
            usize,
        ) -> Result<(), E>,
        on_word: impl FnMut(&mut W, i64) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::Homogeneous(registry_id) => {
                on_header(writer, 0, NetworkPaletteEntries::Single(*registry_id), 0)
            }
            Self::Heterogeneous(data) => {
                let raw_bits_per_entry = encompassing_bits(data.entries.len());
                if raw_bits_per_entry > BLOCK_NETWORK_MAX_MAP_BITS {
                    let bits_per_entry = BLOCK_NETWORK_MAX_BITS;
                    let values_per_i64 = (64 / bits_per_entry) as usize;
                    let word_count = Self::VOLUME.div_ceil(values_per_i64);
                    on_header(
                        writer,
                        bits_per_entry,
                        NetworkPaletteEntries::Direct,
                        word_count,
                    )?;
                    let translate = data.entries.iter().any(|&(id, _)| id != id.vanilla_view());
                    if let PaletteStorage::Dense(cube) = &data.storage {
                        let flat = cube.as_flattened().as_flattened();
                        if translate {
                            Self::visit_packed_slice(
                                writer,
                                flat,
                                bits_per_entry,
                                values_per_i64,
                                |state| u64::from(state.vanilla_view().as_u16()),
                                on_word,
                            )
                        } else {
                            Self::visit_packed_slice(
                                writer,
                                flat,
                                bits_per_entry,
                                values_per_i64,
                                |state| u64::from(state.as_u16()),
                                on_word,
                            )
                        }
                    } else {
                        Self::visit_packed_by_index(
                            writer,
                            bits_per_entry,
                            values_per_i64,
                            |idx| {
                                let y = idx / (Self::SIZE * Self::SIZE);
                                let z = (idx / Self::SIZE) % Self::SIZE;
                                let x = idx % Self::SIZE;
                                let state = data.get(x, y, z);
                                let value = if translate {
                                    state.vanilla_view()
                                } else {
                                    state
                                }
                                .as_u16();
                                u64::from(value)
                            },
                            on_word,
                        )
                    }
                } else {
                    let bits_per_entry = raw_bits_per_entry.max(BLOCK_NETWORK_MIN_MAP_BITS);
                    let blocks_per_i64 = (64 / bits_per_entry) as usize;
                    let word_count = Self::VOLUME.div_ceil(blocks_per_i64);
                    on_header(
                        writer,
                        bits_per_entry,
                        NetworkPaletteEntries::Indirect(&data.entries),
                        word_count,
                    )?;
                    if let PaletteStorage::Dense(cube) = &data.storage {
                        Self::visit_dense_indirect_words(
                            writer,
                            &data.entries,
                            cube.as_flattened().as_flattened(),
                            bits_per_entry,
                            blocks_per_i64,
                            on_word,
                        )
                    } else {
                        Self::visit_non_dense_packed_words(
                            writer,
                            &data.storage,
                            bits_per_entry,
                            on_word,
                        )
                    }
                }
            }
        }
    }

    #[must_use]
    pub fn convert_network(&self) -> NetworkSerialization<u16> {
        let mut state = (0u8, NetworkPalette::Direct, Vec::new());
        let Ok(()) = self.visit_network::<_, std::convert::Infallible>(
            &mut state,
            |state, bits, header, word_count| {
                state.0 = bits;
                state.1 = match header {
                    NetworkPaletteEntries::Single(v) => {
                        NetworkPalette::Single(v.vanilla_view().as_u16())
                    }
                    NetworkPaletteEntries::Indirect(entries) => NetworkPalette::Indirect(
                        entries
                            .iter()
                            .map(|&(v, _)| v.vanilla_view().as_u16())
                            .collect(),
                    ),
                    NetworkPaletteEntries::Direct => NetworkPalette::Direct,
                };
                state.2.reserve_exact(word_count);
                Ok(())
            },
            |state, word| {
                state.2.push(word);
                Ok(())
            },
        );
        NetworkSerialization {
            bits_per_entry: state.0,
            palette: state.1,
            packed_data: state.2.into_boxed_slice(),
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
                let bits_per_entry = bedrock_palette_bits(data.entries.len());

                let key_to_index_map: HashMap<_, usize> = data
                    .entries
                    .iter()
                    .enumerate()
                    .map(|(index, &(key, _))| (key, index))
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
                        data.entries
                            .iter()
                            .map(|&(id, _)| BlockState::to_be_network_id(id))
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
            Self::Heterogeneous(data) => data.entries.iter().all(|&(id, _)| is_air(id)),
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
            Self::Heterogeneous(data) => data.entries.iter().fold(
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
                .entries
                .iter()
                .filter_map(|&(registry_id, count)| (!is_air(registry_id)).then_some(count))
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
                .entries
                .iter()
                .filter_map(|&(registry_id, count)| is_liquid(registry_id).then_some(count))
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
                        .entries
                        .iter()
                        .any(|(id, _)| id.as_u32() > u32::from(u16::MAX));
                    out.put_u8(if wide { 4 } else { 1 });
                    out.put_u16(data.entries.len() as u16);
                    for &(id, count) in &data.entries {
                        if wide {
                            out.put_u32(id.as_u32());
                        } else {
                            out.put_u16(id.as_u16());
                        }
                        out.put_u16(count);
                    }
                    out.extend_from_slice(indices.as_flattened().as_flattened());
                }
                PaletteStorage::Packed1(_)
                | PaletteStorage::Packed2(_)
                | PaletteStorage::Packed4(_)
                | PaletteStorage::Layered(_) => {
                    let wide = data
                        .entries
                        .iter()
                        .any(|(id, _)| id.as_u32() > u32::from(u16::MAX));
                    out.put_u8(if wide { 4 } else { 1 });
                    out.put_u16(data.entries.len() as u16);
                    for &(id, count) in &data.entries {
                        if wide {
                            out.put_u32(id.as_u32());
                        } else {
                            out.put_u16(id.as_u16());
                        }
                        out.put_u16(count);
                    }
                    let mut buf = [0u8; Self::VOLUME];
                    match &data.storage {
                        PaletteStorage::Packed1(bits) => {
                            for (dst, &b) in buf.as_chunks_mut::<8>().0.iter_mut().zip(bits.iter())
                            {
                                for (k, d) in dst.iter_mut().enumerate() {
                                    *d = (b >> k) & 1;
                                }
                            }
                        }
                        PaletteStorage::Packed2(crumbs) => {
                            for (dst, &b) in
                                buf.as_chunks_mut::<4>().0.iter_mut().zip(crumbs.iter())
                            {
                                *dst =
                                    [b & 0x03, (b >> 2) & 0x03, (b >> 4) & 0x03, (b >> 6) & 0x03];
                            }
                        }
                        PaletteStorage::Packed4(nibbles) => {
                            for (dst, &b) in
                                buf.as_chunks_mut::<2>().0.iter_mut().zip(nibbles.iter())
                            {
                                *dst = [b & 0x0F, b >> 4];
                            }
                        }
                        PaletteStorage::Layered(layered) => {
                            super::layered_palette::decode(layered, &mut buf);
                        }
                        _ => unreachable!(),
                    }
                    out.extend_from_slice(&buf);
                }
                PaletteStorage::Dense(cube) => {
                    let wide = data
                        .entries
                        .iter()
                        .any(|(id, _)| id.as_u32() > u32::from(u16::MAX));
                    out.put_u8(if wide { 5 } else { 2 });
                    out.reserve(Self::VOLUME * if wide { 4 } else { 2 });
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

    #[must_use]
    pub(crate) fn from_flat_yzx_and_palette(
        palette: &[BlockStateId],
        flat_yzx: &mut [u8; Self::VOLUME],
    ) -> Self {
        if palette.is_empty() {
            return Self::Homogeneous(BlockStateId::AIR);
        }
        if palette.len() == 1 {
            return Self::Homogeneous(palette[0]);
        }
        let plen = palette.len().min(256);
        let mut counts = [0u16; 256];
        for &idx in flat_yzx.iter() {
            counts[usize::from(idx)] += 1;
        }
        let any_zero = counts[..plen].contains(&0);
        let entries: Vec<(BlockStateId, u16)> = if any_zero {
            let mut remap = [0u8; 256];
            let mut kept = Vec::with_capacity(plen);
            for (old_idx, (&state, &count)) in
                palette[..plen].iter().zip(&counts[..plen]).enumerate()
            {
                if count > 0 {
                    remap[old_idx] = kept.len() as u8;
                    kept.push((state, count));
                }
            }
            if kept.is_empty() {
                return Self::Homogeneous(BlockStateId::AIR);
            }
            if kept.len() == 1 {
                return Self::Homogeneous(kept[0].0);
            }
            for idx in flat_yzx.iter_mut() {
                *idx = remap[usize::from(*idx)];
            }
            kept
        } else {
            palette[..plen]
                .iter()
                .copied()
                .zip(counts[..plen].iter().copied())
                .collect()
        };
        let storage = Self::storage_from_flat_indices(flat_yzx, entries.len());
        Self::Heterogeneous(Box::new(HeterogeneousPaletteData { storage, entries }))
    }

    /// Direct decode for `compact_chunk` encoding without packing/unpacking `Box<[i64]>`.
    /// Returns `Some(Some(vanilla_id))` if homogeneous, `Some(None)` after filling
    /// `palette_out` (vanilla u16 IDs, len 2..=256) and `vals_out` (4096 YZX indices),
    /// or `None` when the caller should fall back to `convert_network()`.
    pub fn decode_for_compact_chunk_into(
        &self,
        palette_out: &mut Vec<u16>,
        vals_out: &mut [u16; Self::VOLUME],
    ) -> Option<Option<u16>> {
        match self {
            Self::Homogeneous(id) => Some(Some(id.vanilla_view().as_u16())),
            Self::Heterogeneous(data) => {
                if data.entries.len() <= 1 || data.entries.len() > 256 {
                    return None;
                }
                if matches!(data.storage, PaletteStorage::Dense(_)) {
                    return None;
                }
                palette_out.clear();
                palette_out.extend(data.entries.iter().map(|&(v, _)| v.vanilla_view().as_u16()));
                match &data.storage {
                    PaletteStorage::Layered(layered) => {
                        let mut flat = [0u8; Self::VOLUME];
                        super::layered_palette::decode(layered, &mut flat);
                        for (dst, &idx) in vals_out.iter_mut().zip(&flat) {
                            *dst = u16::from(idx);
                        }
                    }
                    PaletteStorage::Indexed(indices) => {
                        for (dst, &idx) in vals_out
                            .iter_mut()
                            .zip(indices.as_flattened().as_flattened())
                        {
                            *dst = u16::from(idx);
                        }
                    }
                    PaletteStorage::Packed1(bits) => {
                        for (i, &byte) in bits.iter().enumerate() {
                            let base = i << 3;
                            for bit in 0..8 {
                                vals_out[base + bit] = u16::from((byte >> bit) & 1);
                            }
                        }
                    }
                    PaletteStorage::Packed2(crumbs) => {
                        for (i, &byte) in crumbs.iter().enumerate() {
                            let base = i << 2;
                            vals_out[base] = u16::from(byte & 3);
                            vals_out[base + 1] = u16::from((byte >> 2) & 3);
                            vals_out[base + 2] = u16::from((byte >> 4) & 3);
                            vals_out[base + 3] = u16::from((byte >> 6) & 3);
                        }
                    }
                    PaletteStorage::Packed4(nibbles) => {
                        for (i, &byte) in nibbles.iter().enumerate() {
                            let base = i << 1;
                            vals_out[base] = u16::from(byte & 0x0F);
                            vals_out[base + 1] = u16::from(byte >> 4);
                        }
                    }
                    PaletteStorage::Dense(_) => unreachable!(),
                }
                Some(None)
            }
        }
    }

    /// Direct decode for `compact_chunk` encoding without packing/unpacking `Box<[i64]>`.
    /// Returns `Some(Some(vanilla_id))` if homogeneous, `Some(None)` after filling
    /// `palette_out` (vanilla u16 IDs, len 2..=256) and `vals_out` (4096 YZX indices),
    /// or `None` when the caller should fall back to `convert_network()`.
    pub fn decode_for_compact_chunk(
        &self,
        palette_out: &mut Vec<u16>,
        vals_out: &mut Vec<u16>,
    ) -> Option<Option<u16>> {
        match self {
            Self::Homogeneous(id) => Some(Some(id.vanilla_view().as_u16())),
            Self::Heterogeneous(data) => {
                if data.entries.len() <= 1
                    || data.entries.len() > 256
                    || matches!(data.storage, PaletteStorage::Dense(_))
                {
                    return None;
                }
                vals_out.resize(Self::VOLUME, 0);
                let arr: &mut [u16; Self::VOLUME] = vals_out.as_mut_slice().try_into().ok()?;
                self.decode_for_compact_chunk_into(palette_out, arr)
            }
        }
    }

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
                let mut entries = Vec::with_capacity(palette_len);
                for _ in 0..palette_len {
                    entries.push((read_id(raw_id(buf)), 0u16));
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
                    return Ok(Self::Homogeneous(entries[0].0));
                }
                let mut flat = [0u8; Self::VOLUME];
                flat.copy_from_slice(&buf[..Self::VOLUME]);
                buf.advance(Self::VOLUME);
                for idx in &mut flat {
                    if *idx as usize >= palette_len {
                        *idx = 0;
                    }
                    entries[*idx as usize].1 += 1;
                }
                let storage = Self::storage_from_flat_indices(&flat, entries.len());
                Ok(Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage,
                    entries,
                })))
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
            Self::Heterogeneous(data) => data.entries.iter().any(|&(id, _)| custom(id)),
        };
        if has_custom {
            // Datapack ordering can change the numeric IDs between server starts.
            let disk = self.to_disk_nbt();
            out.put_u8(2);
            out.put_u8(disk.palette.len() as u8);
            for &id in &disk.palette {
                let custom = crate::biome::custom::name(id);
                let name = custom.as_deref().unwrap_or_else(|| {
                    Biome::from_id(id).map_or("plains", |biome| biome.registry_id)
                });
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
                out.put_u8(data.entries.len() as u8);
                for &(id, count) in &data.entries {
                    out.put_u8(id);
                    out.put_u16(count);
                }
                match &data.storage {
                    PaletteStorage::Dense(cube) => {
                        out.extend_from_slice(cube.as_flattened().as_flattened());
                    }
                    PaletteStorage::Indexed(indices) => {
                        for &idx in indices.as_flattened().as_flattened() {
                            out.put_u8(data.entries.get(idx as usize).map_or(0, |&(id, _)| id));
                        }
                    }
                    PaletteStorage::Packed1(bits) => {
                        for i in 0..Self::VOLUME {
                            let idx =
                                HeterogeneousPaletteData::<u8, 4>::get_packed1(bits, i) as usize;
                            out.put_u8(data.entries.get(idx).map_or(0, |&(id, _)| id));
                        }
                    }
                    PaletteStorage::Packed2(crumbs) => {
                        for i in 0..Self::VOLUME {
                            let idx =
                                HeterogeneousPaletteData::<u8, 4>::get_packed2(crumbs, i) as usize;
                            out.put_u8(data.entries.get(idx).map_or(0, |&(id, _)| id));
                        }
                    }
                    PaletteStorage::Packed4(nibbles) => {
                        for i in 0..Self::VOLUME {
                            let idx =
                                HeterogeneousPaletteData::<u8, 4>::get_packed4(nibbles, i) as usize;
                            out.put_u8(data.entries.get(idx).map_or(0, |&(id, _)| id));
                        }
                    }
                    PaletteStorage::Layered(layered) => {
                        for i in 0..Self::VOLUME {
                            let idx = super::layered_palette::get(layered, i) as usize;
                            out.put_u8(data.entries.get(idx).map_or(0, |&(id, _)| id));
                        }
                    }
                }
            }
        }
    }

    pub(super) fn read_pump_binary(
        buf: &mut &[u8],
        resolve: impl FnMut(&str) -> Option<u8>,
    ) -> Result<Self, super::ChunkParsingError> {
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
                let mut entries = Vec::with_capacity(palette_len);
                let mut count_sum = 0u32;
                for _ in 0..palette_len {
                    let id = buf.get_u8();
                    let c = buf.get_u16();
                    entries.push((id, c));
                    count_sum += u32::from(c);
                }
                let mut cube = Box::new([[[0u8; Self::SIZE]; Self::SIZE]; Self::SIZE]);
                cube.as_flattened_mut()
                    .as_flattened_mut()
                    .copy_from_slice(&buf[..Self::VOLUME]);
                buf.advance(Self::VOLUME);
                if palette_len == 1 {
                    return Ok(Self::Homogeneous(entries[0].0));
                }
                if count_sum != Self::VOLUME as u32 {
                    return Ok(Self::from_cube(cube));
                }
                Ok(Self::Heterogeneous(Box::new(HeterogeneousPaletteData {
                    storage: PaletteStorage::Dense(cube),
                    entries,
                })))
            }
            2 => Self::read_named_pump_palette(buf, resolve),
            mode => Err(super::ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unknown biome palette mode {mode}"
            ))),
        }
    }

    fn read_named_pump_palette(
        buf: &mut &[u8],
        mut resolve: impl FnMut(&str) -> Option<u8>,
    ) -> Result<Self, super::ChunkParsingError> {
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
            palette.push(
                Biome::from_name(name)
                    .map(|biome| biome.id)
                    .or_else(|| resolve(name))
                    .ok_or_else(|| super::ChunkParsingError::MissingCustomBiome(name.into()))?,
            );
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
/// Bits of a direct biome palette while only vanilla biomes are registered.
pub(crate) const VANILLA_BIOME_BITS: u8 = 7;
const BIOME_DISK_MIN_BITS: u8 = 0;
const BIOME_NETWORK_MIN_MAP_BITS: u8 = 1;
const BIOME_NETWORK_MAX_MAP_BITS: u8 = 3;

pub type SectionBiomePalette = PalettedContainer<u8, 16>;

impl SectionBiomePalette {
    /// Streams the network palette header and packed 64-bit words without allocating intermediate
    /// palette or word buffers.
    pub fn visit_network<W, E>(
        &self,
        writer: &mut W,
        on_header: impl FnOnce(&mut W, u8, NetworkPaletteEntries<'_, u8>, usize) -> Result<(), E>,
        mut on_word: impl FnMut(&mut W, i64) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::Homogeneous(registry_id) => {
                on_header(writer, 0, NetworkPaletteEntries::Single(*registry_id), 0)
            }
            Self::Heterogeneous(data) => {
                let bits_per_entry = encompassing_bits(data.entries.len());
                let blocks_per_i64 = (64 / bits_per_entry) as usize;
                let word_count = Self::VOLUME.div_ceil(blocks_per_i64);
                on_header(
                    writer,
                    bits_per_entry,
                    NetworkPaletteEntries::Indirect(&data.entries),
                    word_count,
                )?;
                if let PaletteStorage::Dense(cube) = &data.storage {
                    let mut lookup = [0u8; 256];
                    for (idx, &(biome, _)) in data.entries.iter().enumerate() {
                        lookup[usize::from(biome)] = idx as u8;
                    }
                    let flat = cube.as_flattened().as_flattened();
                    Self::visit_packed_slice(
                        writer,
                        flat,
                        bits_per_entry,
                        blocks_per_i64,
                        |biome| u64::from(lookup[usize::from(biome)]),
                        &mut on_word,
                    )
                } else {
                    Self::visit_non_dense_packed_words(
                        writer,
                        &data.storage,
                        bits_per_entry,
                        on_word,
                    )
                }
            }
        }
    }

    #[must_use]
    pub fn convert_network(&self) -> NetworkSerialization<u8> {
        let mut state = (0u8, NetworkPalette::Direct, Vec::new());
        let Ok(()) = self.visit_network::<_, std::convert::Infallible>(
            &mut state,
            |state, bits, header, word_count| {
                state.0 = bits;
                state.1 = match header {
                    NetworkPaletteEntries::Single(v) => NetworkPalette::Single(v),
                    NetworkPaletteEntries::Indirect(entries) => {
                        NetworkPalette::Indirect(entries.iter().map(|&(v, _)| v).collect())
                    }
                    NetworkPaletteEntries::Direct => NetworkPalette::Direct,
                };
                state.2.reserve_exact(word_count);
                Ok(())
            },
            |state, word| {
                state.2.push(word);
                Ok(())
            },
        );
        NetworkSerialization {
            bits_per_entry: state.0,
            palette: state.1,
            packed_data: state.2.into_boxed_slice(),
        }
    }
}

#[inline]
const fn default_fx() -> rustc_hash::FxBuildHasher {
    rustc_hash::FxBuildHasher
}

#[cfg(test)]
mod section_biome_tests {
    use super::{BiomePalette, NetworkPalette, SectionBiomePalette};

    #[test]
    fn section_biomes_use_per_block_network_layout() {
        let network = SectionBiomePalette::from_fn(|x, _, _| (x % 9) as u8).convert_network();
        assert_eq!(network.bits_per_entry, 4);
        assert_eq!(network.packed_data.len(), 4096 / 16);
        assert!(matches!(network.palette, NetworkPalette::Indirect(values) if values.len() == 9));
    }

    #[test]
    fn saved_biomes_are_per_block_and_round_trip() {
        for biomes in [2usize, 5, 40] {
            let cells = BiomePalette::from_fn(|x, y, z| ((y * 16 + z * 4 + x) % biomes) as u8);
            let saved = cells.to_disk_nbt();
            let data = saved.data.as_ref().unwrap();
            let bits = biomes.next_power_of_two().ilog2() as usize;
            assert_eq!(data.len(), 4096usize.div_ceil(64 / bits));
            let loaded = BiomePalette::from_disk_nbt(saved);
            for (x, y, z) in [(0, 0, 0), (3, 1, 2), (1, 3, 3)] {
                assert_eq!(loaded.get(x, y, z), cells.get(x, y, z));
            }
        }
    }

    #[test]
    fn network_packing_fast_paths_round_trip_every_block_and_biome() {
        use super::BlockPalette;
        use pumpkin_data::BlockStateId;

        for distinct in [1usize, 2, 3, 4, 9, 16, 40, 200, 300] {
            let palette = BlockPalette::from_fn(|x, y, z| {
                let idx = (y * 256 + z * 16 + x) % distinct;
                BlockStateId::new(idx as u16).unwrap_or(BlockStateId::AIR)
            });
            let net = palette.convert_network();
            let mask = if net.bits_per_entry == 0 {
                0
            } else {
                (1u64 << net.bits_per_entry) - 1
            };
            let per_word = 64u8.checked_div(net.bits_per_entry).unwrap_or(0) as usize;
            for y in 0..16 {
                for z in 0..16 {
                    for x in 0..16 {
                        let linear = y * 256 + z * 16 + x;
                        let actual = match &net.palette {
                            NetworkPalette::Single(v) => *v,
                            NetworkPalette::Indirect(entries) => {
                                let word = net.packed_data[linear / per_word] as u64;
                                let idx = ((word
                                    >> ((linear % per_word) * net.bits_per_entry as usize))
                                    & mask) as usize;
                                entries[idx]
                            }
                            NetworkPalette::Direct => {
                                let word = net.packed_data[linear / per_word] as u64;
                                ((word >> ((linear % per_word) * net.bits_per_entry as usize))
                                    & mask) as u16
                            }
                        };
                        assert_eq!(actual, palette.get(x, y, z).vanilla_view().as_u16());
                    }
                }
            }
        }

        for distinct in [1usize, 2, 4, 9, 32] {
            let section =
                SectionBiomePalette::from_fn(|x, y, z| ((y * 256 + z * 16 + x) % distinct) as u8);
            let net = section.convert_network();
            let mask = if net.bits_per_entry == 0 {
                0
            } else {
                (1u64 << net.bits_per_entry) - 1
            };
            let per_word = 64u8.checked_div(net.bits_per_entry).unwrap_or(0) as usize;
            for y in 0..16 {
                for z in 0..16 {
                    for x in 0..16 {
                        let linear = y * 256 + z * 16 + x;
                        let actual = match &net.palette {
                            NetworkPalette::Single(v) => *v,
                            NetworkPalette::Indirect(entries) => {
                                let word = net.packed_data[linear / per_word] as u64;
                                let idx = ((word
                                    >> ((linear % per_word) * net.bits_per_entry as usize))
                                    & mask) as usize;
                                entries[idx]
                            }
                            NetworkPalette::Direct => 0,
                        };
                        assert_eq!(actual, section.get(x, y, z));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod random_tick_fluid_tests {
    use super::has_random_ticking_fluid;
    use pumpkin_data::{BlockStateId, block_properties::is_liquid, fluid::Fluid};

    #[test]
    fn vanilla_random_ticking_fluid_matches_fluid_table() {
        let mut checked = 0usize;
        for raw in 0..=u16::MAX {
            let Some(id) = BlockStateId::new(raw) else {
                break;
            };
            if !id.is_vanilla() {
                break;
            }
            let expected = id != BlockStateId::AIR
                && is_liquid(id)
                && Fluid::from_state_id(id)
                    .is_some_and(|fluid| Fluid::same_fluid_type(fluid.id, Fluid::LAVA.id));
            assert_eq!(
                has_random_ticking_fluid(id),
                expected,
                "mismatch for vanilla state {id:?}"
            );
            checked += 1;
        }
        assert!(
            checked > 20_000,
            "expected full vanilla state table, got {checked}"
        );
    }
}
