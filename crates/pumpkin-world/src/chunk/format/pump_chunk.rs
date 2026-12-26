//! Versioned PCHK payloads. The region container and its grouping codec are independent.
use super::{
    Block, BlockStateId, ChunkHeightmaps, ChunkParsingError, ChunkSerializingError, Fluid,
    LightContainer,
};
use bytes::{Buf, BufMut};
use pumpkin_data::biome::Biome;

const BIOME_ID_COUNT: usize = 256;
type PumpBiomeIds = [u8; BIOME_ID_COUNT];
pub(super) const PUMP_CHUNK_VERSION_NAMED_BIOMES: u8 = 3;
pub(super) const PUMP_BLOCK_LIGHT_FULL: u8 = 1;
pub(super) const PUMP_SKY_LIGHT_FULL: u8 = 1 << 1;
pub(super) const PUMP_BLOCK_LIGHT_UNIFORM: u8 = 1 << 2;
pub(super) const PUMP_SKY_LIGHT_UNIFORM: u8 = 1 << 3;
pub(super) const PUMP_HEIGHTMAP_WORLD_SURFACE: u8 = 0;
pub(super) const PUMP_HEIGHTMAP_MOTION_BLOCKING: u8 = 4;
pub(super) const PUMP_HEIGHTMAP_MOTION_BLOCKING_NO_LEAVES: u8 = 5;
pub(super) const PUMP_MAX_STRING_BYTES: usize = 1024;
pub(super) const PUMP_MAX_BLOCK_PROPERTIES: usize = 64;
pub(super) const PUMP_MAX_HEIGHTMAPS: usize = 16;
pub(super) const PUMP_MAX_HEIGHTMAP_LONGS: usize = 256;

pub(super) fn read_pump_biome_names(
    buf: &mut &[u8],
    mut resolve: impl FnMut(u8, &str) -> Option<u8>,
) -> Result<PumpBiomeIds, ChunkParsingError> {
    let invalid =
        || ChunkParsingError::ErrorDeserializingChunk("Invalid Pump biome name table".into());
    let count = usize::from(buf.try_get_u16().map_err(|_| invalid())?);
    if count == 0 || count > BIOME_ID_COUNT {
        return Err(invalid());
    }

    let mut seen = [false; BIOME_ID_COUNT];
    let mut ids = std::array::from_fn(|id| id as u8);
    for _ in 0..count {
        let id = usize::from(buf.try_get_u8().map_err(|_| invalid())?);
        let len = usize::from(buf.try_get_u16().map_err(|_| invalid())?);
        if len == 0 || buf.remaining() < len || std::mem::replace(&mut seen[id], true) {
            return Err(invalid());
        }
        let name = std::str::from_utf8(&buf[..len]).map_err(|_| invalid())?;
        buf.advance(len);
        ids[id] = resolve(id as u8, name)
            .ok_or_else(|| ChunkParsingError::MissingCustomBiome(name.into()))?;
    }
    Ok(ids)
}

pub(super) fn write_pump_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.put_u16(bytes.len() as u16);
    out.extend_from_slice(bytes);
}

pub(super) fn write_pump_resource_location(out: &mut Vec<u8>, name: &str) {
    if name.contains(':') {
        write_pump_str(out, name);
    } else {
        let len = "minecraft:".len() + name.len();
        out.put_u16(len as u16);
        out.extend_from_slice(b"minecraft:");
        out.extend_from_slice(name.as_bytes());
    }
}

fn read_pump_str<'a>(buf: &mut &'a [u8], what: &str) -> Result<&'a str, ChunkParsingError> {
    if buf.remaining() < 2 {
        return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
            "Unexpected EOF reading {what} length"
        )));
    }
    let len = buf.get_u16() as usize;
    if len > PUMP_MAX_STRING_BYTES || buf.remaining() < len {
        return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
            "Invalid {what} length {len}"
        )));
    }
    let raw = &buf[..len];
    buf.advance(len);
    if raw.contains(&0) {
        return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
            "Null byte in {what}"
        )));
    }
    std::str::from_utf8(raw).map_err(|err| {
        ChunkParsingError::ErrorDeserializingChunk(format!("Invalid UTF-8 in {what}: {err}"))
    })
}

pub(super) fn write_block_state(
    out: &mut Vec<u8>,
    id: BlockStateId,
) -> Result<(), ChunkSerializingError> {
    let block = Block::from_state_id(id);
    write_pump_resource_location(out, block.name);
    if let Some(entry) = pumpkin_data::content::state(id.as_u32()) {
        if entry.properties.len() > PUMP_MAX_BLOCK_PROPERTIES
            || entry
                .properties
                .iter()
                .any(|(k, v)| k.len() > PUMP_MAX_STRING_BYTES || v.len() > PUMP_MAX_STRING_BYTES)
        {
            return Err(ChunkSerializingError::InvalidPumpTable);
        }
        out.put_u8(entry.properties.len() as u8);
        for (key, value) in entry.properties {
            write_pump_str(out, key);
            write_pump_str(out, value);
        }
    } else {
        out.put_u8(block.property_slots.len() as u8);
        for prop in block.property_values(id) {
            write_pump_str(out, prop.key_str());
            write_pump_str(out, prop.value_str());
        }
    }
    Ok(())
}

pub(super) fn read_pump_v4_block_state_table(
    buf: &mut &[u8],
    exact: bool,
    removed: &mut bool,
) -> Result<Vec<BlockStateId>, ChunkParsingError> {
    let invalid =
        || ChunkParsingError::ErrorDeserializingChunk("Invalid PCHK block state table".into());
    let count = usize::from(buf.try_get_u16().map_err(|_| invalid())?);
    let mut table = Vec::with_capacity(count);
    for _ in 0..count {
        let name = read_pump_str(buf, "block state name")?;
        let count = usize::from(buf.try_get_u8().map_err(|_| invalid())?);
        if count > PUMP_MAX_BLOCK_PROPERTIES {
            return Err(invalid());
        }
        let mut properties = Vec::with_capacity(count);
        for _ in 0..count {
            let key = read_pump_str(buf, "block property key")?;
            let value = read_pump_str(buf, "block property value")?;
            properties.push((key, value));
        }
        let state = Block::from_name(name).and_then(|block| {
            if !block.default_state.id.is_vanilla() {
                return pumpkin_data::content::state_from_properties(block, properties);
            }
            let mut id = block.default_state.id;
            for (key, value) in properties {
                if let Ok(property) = block.parse_property(key, value)
                    && let Some(next) = block.with_property(id, property)
                {
                    id = next;
                } else if exact {
                    return None;
                }
            }
            Some(id)
        });
        match state {
            Some(id) => table.push(id),
            None if exact => return Err(super::inexact_chunk()),
            None => {
                *removed = true;
                table.push(BlockStateId::AIR);
            }
        }
    }
    Ok(table)
}

pub(super) fn read_pump_v4_biome_table(
    buf: &mut &[u8],
    mut resolve: impl FnMut(u8, &str) -> Option<u8>,
) -> Result<Vec<u8>, ChunkParsingError> {
    if buf.remaining() < 2 {
        return Err(ChunkParsingError::ErrorDeserializingChunk(
            "Unexpected EOF reading biome table count".into(),
        ));
    }
    let count = buf.get_u16() as usize;
    if count > BIOME_ID_COUNT {
        return Err(ChunkParsingError::ErrorDeserializingChunk(
            "Invalid PCHK biome table length".into(),
        ));
    }
    let mut table = Vec::with_capacity(count);
    let mut next_custom_id = u8::MAX;
    for _ in 0..count {
        let name = read_pump_str(buf, "biome name")?;
        let key = name.strip_prefix("minecraft:").unwrap_or(name);
        let id = if let Some(biome) = Biome::from_name(key) {
            biome.id
        } else {
            if usize::from(next_custom_id) < Biome::ALL.len() {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Too many custom PCHK biomes".into(),
                ));
            }
            if let Some(custom) = resolve(next_custom_id, name) {
                next_custom_id = next_custom_id.saturating_sub(1);
                custom
            } else if name.contains(':') {
                return Err(ChunkParsingError::MissingCustomBiome(name.into()));
            } else {
                0
            }
        };
        table.push(id);
    }
    Ok(table)
}

pub(super) fn read_pump_v4_block_table(
    buf: &mut &[u8],
) -> Result<Vec<Option<&'static Block>>, ChunkParsingError> {
    if buf.remaining() < 2 {
        return Err(ChunkParsingError::ErrorDeserializingChunk(
            "Unexpected EOF reading block tick table count".into(),
        ));
    }
    let count = buf.get_u16() as usize;
    let mut table = Vec::with_capacity(count);
    for _ in 0..count {
        let name = read_pump_str(buf, "block tick target")?;
        table.push(Block::from_name(name));
    }
    Ok(table)
}

pub(super) fn read_pump_v4_fluid_table(
    buf: &mut &[u8],
) -> Result<Vec<Option<&'static Fluid>>, ChunkParsingError> {
    if buf.remaining() < 2 {
        return Err(ChunkParsingError::ErrorDeserializingChunk(
            "Unexpected EOF reading fluid tick table count".into(),
        ));
    }
    let count = buf.get_u16() as usize;
    let mut table = Vec::with_capacity(count);
    for _ in 0..count {
        let name = read_pump_str(buf, "fluid tick target")?;
        let key = name.strip_prefix("minecraft:").unwrap_or(name);
        table.push(Fluid::from_registry_key(key));
    }
    Ok(table)
}

pub(super) fn read_heightmaps(buf: &mut &[u8]) -> Result<ChunkHeightmaps, ChunkParsingError> {
    let invalid = || ChunkParsingError::ErrorDeserializingChunk("Invalid PCHK heightmaps".into());
    let count = usize::from(buf.try_get_u8().map_err(|_| invalid())?);
    if count > PUMP_MAX_HEIGHTMAPS {
        return Err(invalid());
    }
    let mut maps = ChunkHeightmaps {
        world_surface: None,
        motion_blocking: None,
        motion_blocking_no_leaves: None,
    };
    for _ in 0..count {
        let kind = buf.try_get_u8().map_err(|_| invalid())?;
        let len = usize::from(buf.try_get_u16().map_err(|_| invalid())?);
        if len > PUMP_MAX_HEIGHTMAP_LONGS || buf.remaining() < len * 8 {
            return Err(invalid());
        }
        let target = match kind {
            PUMP_HEIGHTMAP_WORLD_SURFACE => &mut maps.world_surface,
            PUMP_HEIGHTMAP_MOTION_BLOCKING => &mut maps.motion_blocking,
            PUMP_HEIGHTMAP_MOTION_BLOCKING_NO_LEAVES => &mut maps.motion_blocking_no_leaves,
            _ => {
                buf.advance(len * 8);
                continue;
            }
        };
        if len != ChunkHeightmaps::LONGS {
            buf.advance(len * 8);
            continue;
        }
        *target = Some(Box::new(std::array::from_fn(|_| buf.get_i64())));
    }
    Ok(maps)
}

/// Compact uniform light has a one-byte payload. Expand layered light only in the converter.
pub(super) fn write_lights(
    out: &mut Vec<u8>,
    block: Option<&LightContainer>,
    sky: Option<&LightContainer>,
) {
    let flags = |light: Option<&LightContainer>, full, uniform| match light {
        None | Some(LightContainer::Empty(0)) => 0,
        Some(LightContainer::Empty(_) | LightContainer::Uniform(_)) => uniform,
        _ => full,
    };
    out.put_u8(
        flags(block, PUMP_BLOCK_LIGHT_FULL, PUMP_BLOCK_LIGHT_UNIFORM)
            | flags(sky, PUMP_SKY_LIGHT_FULL, PUMP_SKY_LIGHT_UNIFORM),
    );
    for light in [block, sky].into_iter().flatten() {
        match light {
            LightContainer::Empty(0) => {}
            LightContainer::Empty(level) | LightContainer::Uniform(level) => out.put_u8(*level),
            LightContainer::Full(raw) => out.extend_from_slice(raw.as_ref()),
            LightContainer::Layered(_) => {
                let mut scratch = [0; LightContainer::ARRAY_SIZE];
                light.write_nibble_array(&mut scratch);
                out.extend_from_slice(&scratch);
            }
        }
    }
}

pub(super) fn read_pump_light(
    buf: &mut &[u8],
    light_flags: u8,
    full_flag: u8,
    uniform_flag: u8,
    what: &str,
) -> Result<LightContainer, ChunkParsingError> {
    if light_flags & full_flag != 0 {
        if buf.remaining() < LightContainer::ARRAY_SIZE {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unexpected EOF reading {what}"
            )));
        }
        let data = LightContainer::from_bytes(&buf[..LightContainer::ARRAY_SIZE]);
        buf.advance(LightContainer::ARRAY_SIZE);
        Ok(data)
    } else if light_flags & uniform_flag != 0 {
        if !buf.has_remaining() {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unexpected EOF reading {what}"
            )));
        }
        let level = buf.get_u8();
        if level > 15 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Invalid {what} level {level}"
            )));
        }
        Ok(LightContainer::Uniform(level))
    } else {
        Ok(LightContainer::Empty(0))
    }
}

pub(super) fn write_heightmaps(out: &mut Vec<u8>, maps: [Option<&[i64]>; 3]) {
    let heightmaps = [
        (PUMP_HEIGHTMAP_WORLD_SURFACE, maps[0]),
        (PUMP_HEIGHTMAP_MOTION_BLOCKING, maps[1]),
        (PUMP_HEIGHTMAP_MOTION_BLOCKING_NO_LEAVES, maps[2]),
    ];
    let heightmap_count = heightmaps.iter().filter(|(_, hm)| hm.is_some()).count() as u8;
    out.put_u8(heightmap_count);
    for (kind, hm) in heightmaps {
        if let Some(arr) = hm {
            out.put_u8(kind);
            out.put_u16(arr.len() as u16);
            for &val in arr {
                out.put_i64(val);
            }
        }
    }
}

use super::{BiomePalette, BlockId, BlockPalette, FxHashMap, ScheduledTick};

pub(super) struct PumpIndices {
    pub states: FxHashMap<BlockStateId, u16>,
    pub biomes: FxHashMap<u8, u16>,
    pub blocks: FxHashMap<BlockId, u16>,
    pub fluids: FxHashMap<u16, u16>,
}

impl PumpIndices {
    pub(super) fn write<'a>(
        out: &mut Vec<u8>,
        blocks: impl Iterator<Item = std::borrow::Cow<'a, BlockPalette>>,
        biomes: &[BiomePalette],
        block_ticks: &[ScheduledTick<&'static Block>],
        fluid_ticks: &[ScheduledTick<&'static Fluid>],
        custom_biome_name: impl Fn(u8) -> Option<Box<str>>,
    ) -> Result<Self, ChunkSerializingError> {
        let mut block_state_table = Vec::new();
        let mut block_state_index = FxHashMap::default();
        let mut biome_table = Vec::new();
        let mut biome_index = FxHashMap::default();
        for palette in blocks {
            palette.collect_pump_entries(&mut block_state_table, &mut block_state_index);
        }
        for palette in biomes {
            palette.collect_pump_entries(&mut biome_table, &mut biome_index);
        }

        let mut block_tick_table: Vec<&'static Block> = Vec::new();
        let mut block_tick_index: FxHashMap<BlockId, u16> = FxHashMap::default();
        for tick in block_ticks {
            if !block_tick_index.contains_key(&tick.value.id)
                && let Ok(idx) = u16::try_from(block_tick_table.len())
            {
                block_tick_index.insert(tick.value.id, idx);
                block_tick_table.push(tick.value);
            }
        }

        let mut fluid_tick_table: Vec<&'static Fluid> = Vec::new();
        let mut fluid_tick_index: FxHashMap<u16, u16> = FxHashMap::default();
        for tick in fluid_ticks {
            if !fluid_tick_index.contains_key(&tick.value.id)
                && let Ok(idx) = u16::try_from(fluid_tick_table.len())
            {
                fluid_tick_index.insert(tick.value.id, idx);
                fluid_tick_table.push(tick.value);
            }
        }

        if [
            block_state_table.len(),
            biome_table.len(),
            block_tick_table.len(),
            fluid_tick_table.len(),
        ]
        .into_iter()
        .any(|len| len > usize::from(u16::MAX))
        {
            return Err(ChunkSerializingError::InvalidPumpTable);
        }
        out.put_u16(block_state_table.len() as u16);
        for state in block_state_table {
            write_block_state(out, state)?;
        }

        out.put_u16(biome_table.len() as u16);
        for biome_id in biome_table {
            if let Some(biome) = Biome::vanilla_from_id(biome_id) {
                write_pump_resource_location(out, biome.registry_id);
            } else if let Some(name) = custom_biome_name(biome_id) {
                if name.len() > PUMP_MAX_STRING_BYTES {
                    return Err(ChunkSerializingError::BiomeNameTooLong(biome_id));
                }
                write_pump_str(out, &name);
            } else {
                return Err(ChunkSerializingError::InvalidPumpTable);
            }
        }

        out.put_u16(block_tick_table.len() as u16);
        for block in block_tick_table {
            write_pump_resource_location(out, block.name);
        }

        out.put_u16(fluid_tick_table.len() as u16);
        for fluid in fluid_tick_table {
            write_pump_resource_location(out, fluid.name);
        }

        Ok(Self {
            states: block_state_index,
            biomes: biome_index,
            blocks: block_tick_index,
            fluids: fluid_tick_index,
        })
    }
}

/// Only v2 is ambiguous. Check the length-prefixed tail before interpreting delays.
pub(super) fn tick_layout_matches(mut buf: &[u8], flags: u8, width: usize) -> bool {
    for _ in 0..2 {
        let Ok(count) = buf.try_get_u32() else {
            return false;
        };
        let Some(rest) = buf.get((count as usize).saturating_mul(width)..) else {
            return false;
        };
        buf = rest;
    }
    let Ok(count) = buf.try_get_u32() else {
        return false;
    };
    for _ in 0..count.saturating_add((flags & 0x70).count_ones()) {
        let Ok(size) = buf.try_get_u32() else {
            return false;
        };
        let Some(rest) = buf.get(size as usize..) else {
            return false;
        };
        buf = rest;
    }
    buf.is_empty()
}
