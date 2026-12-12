//! Compact seed-delta chunk encoding (`PDLT`) for Pump v2.

use bytes::{Buf, BufMut, Bytes, BytesMut};
use pumpkin_data::{Block, BlockId, BlockStateId, fluid::Fluid};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};
use rustc_hash::{FxBuildHasher, FxHashMap};
use std::io::Cursor;
use std::sync::atomic::Ordering;

use crate::chunk::{
    ChunkData, ChunkParsingError, LightContainer, WorldgenDelta, post_processing::PostProcessing,
};
use crate::tick::{ScheduledTick, TickPriority, scheduler::ChunkTickScheduler};

pub const PUMP_DELTA_MAGIC: [u8; 4] = *b"PDLT";
const PUMP_DELTA_VERSION: u8 = 1;
const MAX_DELTA_BLOCKS_WIRE: usize = 65_536;
const MAX_TICKS: usize = 65_536;
const MAX_BLOCK_ENTITIES: usize = 65_536;

fn err(msg: impl Into<String>) -> ChunkParsingError {
    ChunkParsingError::ErrorDeserializingChunk(msg.into())
}

fn write_varint(out: &mut BytesMut, mut v: u32) {
    while v >= 0x80 {
        out.put_u8(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.put_u8(v as u8);
}

fn read_varint(buf: &mut &[u8]) -> Result<u32, ChunkParsingError> {
    let (mut res, mut shift) = (0u32, 0u32);
    loop {
        if !buf.has_remaining() || shift >= 35 {
            return Err(err("Truncated or overflowing varint in PDLT"));
        }
        let b = buf.get_u8();
        res |= u32::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok(res);
        }
        shift += 7;
    }
}

fn write_nbt(out: &mut BytesMut, comp: NbtCompound) {
    let bytes = pumpkin_nbt::Nbt::new(String::new(), comp).write_unnamed();
    write_varint(out, bytes.len() as u32);
    out.extend_from_slice(&bytes);
}

fn read_nbt(buf: &mut &[u8]) -> Result<NbtCompound, ChunkParsingError> {
    let len = read_varint(buf)? as usize;
    if buf.remaining() < len {
        return Err(err("Truncated NBT in PDLT"));
    }
    let mut cursor = Cursor::new(&buf[..len]);
    let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
    let comp = pumpkin_nbt::Nbt::read_unnamed(&mut reader)
        .map_err(|e| err(format!("PDLT NBT: {e}")))?
        .root_tag;
    buf.advance(len);
    Ok(comp)
}

fn write_light_section(out: &mut BytesMut, lc: Option<&LightContainer>) {
    match lc {
        Some(LightContainer::Full(data)) if data.len() == LightContainer::ARRAY_SIZE => {
            out.put_u8(1);
            out.extend_from_slice(data.as_ref());
        }
        Some(LightContainer::Empty(level)) => {
            out.put_u8(0);
            out.put_u8(*level & 0x0f);
        }
        _ => {
            out.put_u8(0);
            out.put_u8(0);
        }
    }
}

fn read_light_section(buf: &mut &[u8]) -> Result<LightContainer, ChunkParsingError> {
    if !buf.has_remaining() {
        return Err(err("Truncated light section kind in PDLT"));
    }
    match buf.get_u8() {
        0 => {
            if !buf.has_remaining() {
                return Err(err("Truncated uniform light level in PDLT"));
            }
            Ok(LightContainer::new_empty(buf.get_u8() & 0x0f))
        }
        1 => {
            if buf.remaining() < LightContainer::ARRAY_SIZE {
                return Err(err("Truncated full light section in PDLT"));
            }
            let mut data = vec![0u8; LightContainer::ARRAY_SIZE].into_boxed_slice();
            buf.copy_to_slice(&mut data);
            Ok(LightContainer::new(data))
        }
        k => Err(err(format!("Invalid light section kind {k} in PDLT"))),
    }
}

#[allow(clippy::too_many_lines)]
pub fn try_encode_delta(chunk: &ChunkData) -> Option<Bytes> {
    if !chunk.has_worldgen_delta.load(Ordering::Acquire) || chunk.section.count > 64 {
        return None;
    }

    let delta_guard = chunk
        .worldgen_delta
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let delta = delta_guard.as_ref()?;
    let mut sorted_blocks: Vec<(u32, u16)> = delta
        .blocks
        .iter()
        .map(|(&k, &v)| (k, v.as_u16()))
        .collect();
    drop(delta_guard);
    sorted_blocks.sort_unstable_by_key(|&(k, _)| k);

    let is_light_correct = chunk.light_populated.load(Ordering::Relaxed);
    let block_entities_nbt: Vec<NbtCompound> = chunk
        .pending_block_entities
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .cloned()
        .collect();

    let light_lock = chunk
        .light_engine
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dirty_sky_mask = light_lock.pending_updates.dirty_sky_mask;
    let dirty_block_mask = light_lock.pending_updates.dirty_block_mask;

    let custom_data = chunk
        .custom_data
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let preserved_tags = chunk
        .preserved_tags
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let post_processing = chunk
        .post_processing
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let block_ticks = chunk.block_ticks.to_vec();
    let fluid_ticks = chunk.fluid_ticks.to_vec();
    let extended_delays = block_ticks.iter().any(|t| u8::try_from(t.delay).is_err())
        || fluid_ticks.iter().any(|t| u8::try_from(t.delay).is_err());

    let (has_custom, has_preserved, has_pp) = (
        !custom_data.is_empty(),
        !preserved_tags.is_empty(),
        !post_processing.is_empty(),
    );
    let flags = u8::from(is_light_correct)
        | (u8::from(has_custom) << 1)
        | (u8::from(has_preserved) << 2)
        | (u8::from(has_pp) << 3)
        | (u8::from(extended_delays) << 4);

    let mut out = BytesMut::with_capacity(64 + sorted_blocks.len() * 4);
    out.extend_from_slice(&PUMP_DELTA_MAGIC);
    out.put_u8(PUMP_DELTA_VERSION);
    out.put_i32(chunk.x);
    out.put_i32(chunk.z);
    out.put_i32(chunk.section.min_y);
    out.put_u8(chunk.status as u8);
    out.put_u8(flags);
    out.put_u64(chunk.inhabited_time.load(Ordering::Relaxed));
    out.put_u64(dirty_sky_mask);
    out.put_u64(dirty_block_mask);

    write_varint(&mut out, sorted_blocks.len() as u32);
    let mut prev_pos = 0u32;
    for (packed_pos, state_id) in sorted_blocks {
        write_varint(&mut out, packed_pos - prev_pos);
        write_varint(&mut out, u32::from(state_id));
        prev_pos = packed_pos;
    }

    let mut m = dirty_sky_mask;
    while m != 0 {
        let sec = m.trailing_zeros() as usize;
        m &= m - 1;
        write_light_section(&mut out, light_lock.sky_light.get(sec));
    }
    let mut m = dirty_block_mask;
    while m != 0 {
        let sec = m.trailing_zeros() as usize;
        m &= m - 1;
        write_light_section(&mut out, light_lock.block_light.get(sec));
    }
    drop(light_lock);

    write_varint(&mut out, block_ticks.len() as u32);
    for tick in block_ticks {
        out.put_i32(tick.position.0.x);
        out.put_i32(tick.position.0.y);
        out.put_i32(tick.position.0.z);
        if extended_delays {
            out.put_i32(tick.delay);
        } else {
            out.put_u8(tick.delay as u8);
        }
        out.put_i8(tick.priority as i32 as i8);
        out.put_u16(tick.value.id.as_u16());
    }

    write_varint(&mut out, fluid_ticks.len() as u32);
    for tick in fluid_ticks {
        out.put_i32(tick.position.0.x);
        out.put_i32(tick.position.0.y);
        out.put_i32(tick.position.0.z);
        if extended_delays {
            out.put_i32(tick.delay);
        } else {
            out.put_u8(tick.delay as u8);
        }
        out.put_i8(tick.priority as i32 as i8);
        out.put_u16(tick.value.id);
    }

    write_varint(&mut out, block_entities_nbt.len() as u32);
    for entity_comp in block_entities_nbt {
        write_nbt(&mut out, entity_comp);
    }
    if has_custom {
        write_nbt(&mut out, custom_data.clone());
    }
    if has_preserved {
        write_nbt(&mut out, preserved_tags.clone());
    }
    if has_pp {
        let mut data = NbtCompound::new();
        data.put_list(
            "PostProcessing",
            post_processing.to_nbt(chunk.section.count),
        );
        write_nbt(&mut out, data);
    }
    Some(out.freeze())
}

#[allow(clippy::too_many_lines)]
pub fn apply_delta(chunk: &mut ChunkData, delta_bytes: &[u8]) -> Result<(), ChunkParsingError> {
    const HEADER_LEN: usize = 4 + 1 + 4 + 4 + 4 + 1 + 1 + 8 + 8 + 8;
    if delta_bytes.len() < HEADER_LEN || delta_bytes[..4] != PUMP_DELTA_MAGIC {
        return Err(err("Invalid PDLT chunk header"));
    }

    let mut buf = &delta_bytes[4..];
    let version = buf.get_u8();
    if version != PUMP_DELTA_VERSION {
        return Err(err(format!("Unsupported PDLT version {version}")));
    }
    let (x_pos, z_pos, min_y) = (buf.get_i32(), buf.get_i32(), buf.get_i32());
    if x_pos != chunk.x || z_pos != chunk.z || min_y != chunk.section.min_y {
        return Err(err("PDLT chunk coordinate or min_y mismatch"));
    }

    let status_u8 = buf.get_u8();
    let flags = buf.get_u8();
    let inhabited_time = buf.get_u64();
    let dirty_sky_mask = buf.get_u64();
    let dirty_block_mask = buf.get_u64();

    let is_light_correct = (flags & 1) != 0;
    let has_custom = (flags & (1 << 1)) != 0;
    let has_preserved = (flags & (1 << 2)) != 0;
    let has_pp = (flags & (1 << 3)) != 0;
    let extended_delays = (flags & (1 << 4)) != 0;

    let block_count = read_varint(&mut buf)? as usize;
    if block_count > MAX_DELTA_BLOCKS_WIRE {
        return Err(err("PDLT delta block count exceeds limit"));
    }

    let mut delta_map = FxHashMap::with_capacity_and_hasher(block_count, FxBuildHasher);
    let mut updates = Vec::with_capacity(block_count);
    let mut prev_pos = 0u32;
    for _ in 0..block_count {
        let packed_pos = prev_pos
            .checked_add(read_varint(&mut buf)?)
            .ok_or_else(|| err("PDLT pos overflow"))?;
        prev_pos = packed_pos;
        let raw_state = read_varint(&mut buf)?;
        let state_id = BlockStateId::from_runtime_id(raw_state).unwrap_or(BlockStateId::AIR);
        delta_map.insert(packed_pos, state_id);
        updates.push((
            (packed_pos & 0x0f) as usize,
            min_y + (packed_pos >> 8) as i32,
            ((packed_pos >> 4) & 0x0f) as usize,
            state_id,
        ));
    }

    let mut sky_updates = Vec::new();
    let mut m = dirty_sky_mask;
    while m != 0 {
        let sec = m.trailing_zeros() as usize;
        m &= m - 1;
        sky_updates.push((sec, read_light_section(&mut buf)?));
    }
    let mut block_updates = Vec::new();
    let mut m = dirty_block_mask;
    while m != 0 {
        let sec = m.trailing_zeros() as usize;
        m &= m - 1;
        block_updates.push((sec, read_light_section(&mut buf)?));
    }

    let tick_bytes = if extended_delays { 19 } else { 16 };
    let block_tick_count = read_varint(&mut buf)? as usize;
    if block_tick_count > MAX_TICKS || buf.remaining() < block_tick_count * tick_bytes {
        return Err(err("Invalid block ticks in PDLT"));
    }
    let mut block_ticks = Vec::with_capacity(block_tick_count);
    for _ in 0..block_tick_count {
        let (tx, ty, tz) = (buf.get_i32(), buf.get_i32(), buf.get_i32());
        let delay = if extended_delays {
            buf.get_i32()
        } else {
            i32::from(buf.get_u8())
        };
        let priority =
            TickPriority::try_from(i32::from(buf.get_i8())).unwrap_or(TickPriority::Normal);
        if let Some(block_id) = BlockId::from_runtime_id(buf.get_u16()) {
            block_ticks.push(ScheduledTick {
                position: BlockPos(Vector3::new(tx, ty, tz)),
                delay,
                priority,
                value: Block::from_id(block_id),
            });
        }
    }

    let fluid_tick_count = read_varint(&mut buf)? as usize;
    if fluid_tick_count > MAX_TICKS || buf.remaining() < fluid_tick_count * tick_bytes {
        return Err(err("Invalid fluid ticks in PDLT"));
    }
    let mut fluid_ticks = Vec::with_capacity(fluid_tick_count);
    for _ in 0..fluid_tick_count {
        let (tx, ty, tz) = (buf.get_i32(), buf.get_i32(), buf.get_i32());
        let delay = if extended_delays {
            buf.get_i32()
        } else {
            i32::from(buf.get_u8())
        };
        let priority =
            TickPriority::try_from(i32::from(buf.get_i8())).unwrap_or(TickPriority::Normal);
        if let Some(fluid) = Fluid::from_id(buf.get_u16()) {
            fluid_ticks.push(ScheduledTick {
                position: BlockPos(Vector3::new(tx, ty, tz)),
                delay,
                priority,
                value: fluid,
            });
        }
    }

    let be_count = read_varint(&mut buf)? as usize;
    if be_count > MAX_BLOCK_ENTITIES {
        return Err(err("Block entity count exceeds limit in PDLT"));
    }
    let mut pending_block_entities = FxHashMap::default();
    for _ in 0..be_count {
        let comp = read_nbt(&mut buf)?;
        if let (Some(bx), Some(by), Some(bz)) =
            (comp.get_int("x"), comp.get_int("y"), comp.get_int("z"))
        {
            pending_block_entities.insert(BlockPos(Vector3::new(bx, by, bz)), comp);
        }
    }
    let custom_data = if has_custom {
        read_nbt(&mut buf)?
    } else {
        NbtCompound::new()
    };
    let preserved_tags = if has_preserved {
        read_nbt(&mut buf)?
    } else {
        NbtCompound::new()
    };
    let post_processing = if has_pp {
        PostProcessing::from_nbt(
            read_nbt(&mut buf)?.get_list("PostProcessing"),
            chunk.section.count,
        )
    } else {
        PostProcessing::default()
    };

    if !updates.is_empty() {
        chunk.has_worldgen_delta.store(false, Ordering::Relaxed);
        chunk.set_blocks_batch(updates);
    }
    let mut light = chunk
        .light_engine
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (sec, lc) in sky_updates {
        if let Some(slot) = light.sky_light.get_mut(sec) {
            *slot = lc;
        }
    }
    for (sec, lc) in block_updates {
        if let Some(slot) = light.block_light.get_mut(sec) {
            *slot = lc;
        }
    }
    light.pending_updates.dirty_sky_mask = dirty_sky_mask;
    light.pending_updates.dirty_block_mask = dirty_block_mask;
    drop(light);

    chunk
        .light_populated
        .store(is_light_correct, Ordering::Relaxed);
    chunk
        .inhabited_time
        .store(inhabited_time, Ordering::Relaxed);
    chunk.status = super::pump_terrain_status(status_u8).unwrap_or(chunk.status);
    chunk.block_ticks = ChunkTickScheduler::from_iter(block_ticks);
    chunk.fluid_ticks = ChunkTickScheduler::from_iter(fluid_ticks);
    *chunk
        .post_processing
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = post_processing;
    *chunk
        .pending_block_entities
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = pending_block_entities;
    *chunk
        .custom_data
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = custom_data;
    *chunk
        .preserved_tags
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = preserved_tags;

    *chunk
        .worldgen_delta
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(Box::new(WorldgenDelta { blocks: delta_map }));
    chunk.has_worldgen_delta.store(true, Ordering::Release);
    chunk.virgin.store(false, Ordering::Relaxed);
    chunk.dirty.store(false, Ordering::Relaxed);
    Ok(())
}

#[must_use]
pub fn is_delta_payload(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[..4] == PUMP_DELTA_MAGIC
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::{ChunkHeightmaps, ChunkLight, ChunkSections, ChunkStatus};
    use std::sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64},
    };

    fn make_base_chunk(x: i32, z: i32) -> ChunkData {
        let light = ChunkLight {
            sky_light: (0..24).map(|_| LightContainer::new_empty(15)).collect(),
            block_light: (0..24).map(|_| LightContainer::new_empty(0)).collect(),
            ..Default::default()
        };
        ChunkData {
            section: ChunkSections::new(24, -64),
            heightmap: Mutex::new(ChunkHeightmaps::default()),
            x,
            z,
            block_ticks: ChunkTickScheduler::default(),
            fluid_ticks: ChunkTickScheduler::default(),
            post_processing: Mutex::new(PostProcessing::default()),
            pending_block_entities: Mutex::new(FxHashMap::default()),
            light_engine: Mutex::new(light),
            light_populated: AtomicBool::new(true),
            status: ChunkStatus::Full,
            blending_data: None,
            dirty: AtomicBool::new(false),
            virgin: AtomicBool::new(true),
            has_worldgen_delta: AtomicBool::new(true),
            worldgen_delta: Mutex::new(Some(Box::new(WorldgenDelta::default()))),
            inhabited_time: AtomicU64::new(0),
            custom_data: Mutex::new(NbtCompound::new()),
            preserved_tags: Mutex::new(NbtCompound::new()),
            structure_spawn_bounds: OnceLock::new(),
        }
    }

    #[test]
    fn pdlt_round_trip_preserves_blocks_light_and_metadata() {
        let chunk = make_base_chunk(3, -5);
        let stone = Block::STONE.default_state.id;
        let oak = Block::OAK_PLANKS.default_state.id;
        chunk.set_block_absolute_y_if(2, 64, 7, stone, |_| true);
        chunk.set_blocks_batch(vec![(4, 0, 9, oak), (15, -60, 15, stone)]);
        chunk.inhabited_time.store(12345, Ordering::Relaxed);
        let mut light = chunk.light_engine.lock().unwrap();
        light.block_light[8].set(2, 0, 7, 14);
        light.pending_updates.record(8, false);
        drop(light);

        let bytes = try_encode_delta(&chunk).expect("should encode as PDLT");
        assert!(is_delta_payload(&bytes));
        assert!(
            bytes.len() < 2200,
            "delta should be compact, got {} B",
            bytes.len()
        );

        let mut restored = make_base_chunk(3, -5);
        apply_delta(&mut restored, &bytes).expect("apply_delta should succeed");

        assert_eq!(restored.section.get_block_absolute_y(2, 64, 7), Some(stone));
        assert_eq!(restored.section.get_block_absolute_y(4, 0, 9), Some(oak));
        assert_eq!(
            restored.section.get_block_absolute_y(15, -60, 15),
            Some(stone)
        );
        assert_eq!(restored.inhabited_time.load(Ordering::Relaxed), 12345);
        let light = restored.light_engine.lock().unwrap();
        assert_eq!(light.block_light[8].get(2, 0, 7), 14);
        assert_eq!(light.pending_updates.dirty_block_mask, 1u64 << 8);
    }
}
