use pumpkin_protocol::codec::bit_set::BitSet;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::{CLightUpdate, LightData};
use pumpkin_protocol::ser::WritingError;
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_world::chunk::format::LightContainer;
use pumpkin_world::chunk::{ChunkData, ChunkLight, LightUpdateSections};

pub trait ChunkLightExt {
    fn from_chunk(chunk: &ChunkData, version: JavaMinecraftVersion) -> Result<Self, WritingError>
    where
        Self: Sized;
}

impl ChunkLightExt for CLightUpdate {
    fn from_chunk(chunk: &ChunkData, version: JavaMinecraftVersion) -> Result<Self, WritingError> {
        let light_data = light_data_from_chunk(chunk, version)?;
        Ok(Self {
            chunk_x: VarInt(chunk.x),
            chunk_z: VarInt(chunk.z),
            light_data,
        })
    }
}

/// Build a live light update, omitting untouched sections (which clients must retain).
#[must_use]
pub fn changed_light_data(light: &ChunkLight, changed: &LightUpdateSections) -> LightData {
    let (sky_light_mask, empty_sky_light_mask, sky_light_arrays) =
        changed_arrays(&light.sky_light, |f| changed.for_each_sky(f));
    let (block_light_mask, empty_block_light_mask, block_light_arrays) =
        changed_arrays(&light.block_light, |f| changed.for_each_block(f));
    LightData {
        trust_edges: true,
        sky_light_mask,
        block_light_mask,
        empty_sky_light_mask,
        empty_block_light_mask,
        sky_light_arrays,
        block_light_arrays,
    }
}

fn changed_arrays(
    sections: &[LightContainer],
    for_each_changed: impl FnOnce(&mut dyn FnMut(usize)),
) -> (BitSet, BitSet, Vec<Vec<u8>>) {
    let mut present = BitSet::default();
    let mut empty = BitSet::default();
    let mut arrays = Vec::new();
    for_each_changed(&mut |index| {
        let Some(section) = sections.get(index) else {
            return;
        };
        // The wire includes an extra section below the world.
        let bit = index + 1;
        if section.is_all_zero() {
            empty.set_bit(bit, true);
            return;
        }
        match section {
            LightContainer::Empty(0) | LightContainer::Uniform(0) => empty.set_bit(bit, true),
            LightContainer::Empty(value) | LightContainer::Uniform(value) => {
                present.set_bit(bit, true);
                arrays.push(vec![*value << 4 | *value; LightContainer::ARRAY_SIZE]);
            }
            LightContainer::Full(data) => {
                present.set_bit(bit, true);
                arrays.push(data.to_vec());
            }
            LightContainer::Layered(_) => {
                present.set_bit(bit, true);
                arrays.push(section.to_nibble_vec());
            }
        }
    });
    (present, empty, arrays)
}

#[expect(clippy::too_many_lines)]
pub fn light_data_from_chunk(
    chunk: &ChunkData,
    version: JavaMinecraftVersion,
) -> Result<LightData, WritingError> {
    let light_engine = chunk
        .light_engine
        .lock()
        .map_err(|_| WritingError::Message("light_engine lock poisoned".into()))?;

    if version < JavaMinecraftVersion::V_1_18 {
        let base_section = (0 - chunk.section.min_y).max(0) as usize / 16;
        let mut sky_light_mask = 0u64;
        let mut block_light_mask = 0u64;
        let mut sky_light_empty_mask = 0u64;
        let mut block_light_empty_mask = 0u64;
        let mut sky_light_arrays = Vec::new();
        let mut block_light_arrays = Vec::new();

        // Bit 0: Y = -1 (below world section 0)
        if base_section > 0 && base_section - 1 < light_engine.sky_light.len() {
            match &light_engine.sky_light[base_section - 1] {
                LightContainer::Full(_) | LightContainer::Layered(_) => {
                    sky_light_mask |= 1 << 0;
                    sky_light_arrays.push(light_engine.sky_light[base_section - 1].to_nibble_vec());
                }
                LightContainer::Empty(val) | LightContainer::Uniform(val) if *val > 0 => {
                    sky_light_mask |= 1 << 0;
                    sky_light_arrays.push(vec![*val << 4 | *val; 2048]);
                }
                LightContainer::Empty(_) | LightContainer::Uniform(_) => {
                    sky_light_empty_mask |= 1 << 0;
                }
            }
        } else {
            sky_light_empty_mask |= 1 << 0;
        }

        if base_section > 0 && base_section - 1 < light_engine.block_light.len() {
            match &light_engine.block_light[base_section - 1] {
                LightContainer::Full(_) | LightContainer::Layered(_) => {
                    block_light_mask |= 1 << 0;
                    block_light_arrays
                        .push(light_engine.block_light[base_section - 1].to_nibble_vec());
                }
                LightContainer::Empty(val) | LightContainer::Uniform(val) if *val > 0 => {
                    block_light_mask |= 1 << 0;
                    block_light_arrays.push(vec![*val << 4 | *val; 2048]);
                }
                LightContainer::Empty(_) | LightContainer::Uniform(_) => {
                    block_light_empty_mask |= 1 << 0;
                }
            }
        } else {
            block_light_empty_mask |= 1 << 0;
        }

        // Bits 1..=16: world sections (Y = 0..15)
        for i in 0..16 {
            let bit_index = i + 1;
            let sec_idx = base_section + i;

            if sec_idx < light_engine.sky_light.len() {
                match &light_engine.sky_light[sec_idx] {
                    LightContainer::Full(_) | LightContainer::Layered(_) => {
                        sky_light_mask |= 1 << bit_index;
                        sky_light_arrays.push(light_engine.sky_light[sec_idx].to_nibble_vec());
                    }
                    LightContainer::Empty(val) | LightContainer::Uniform(val) if *val > 0 => {
                        sky_light_mask |= 1 << bit_index;
                        sky_light_arrays.push(vec![*val << 4 | *val; 2048]);
                    }
                    LightContainer::Empty(_) | LightContainer::Uniform(_) => {
                        sky_light_empty_mask |= 1 << bit_index;
                    }
                }
            } else {
                sky_light_empty_mask |= 1 << bit_index;
            }

            if sec_idx < light_engine.block_light.len() {
                match &light_engine.block_light[sec_idx] {
                    LightContainer::Full(_) | LightContainer::Layered(_) => {
                        block_light_mask |= 1 << bit_index;
                        block_light_arrays.push(light_engine.block_light[sec_idx].to_nibble_vec());
                    }
                    LightContainer::Empty(val) | LightContainer::Uniform(val) if *val > 0 => {
                        block_light_mask |= 1 << bit_index;
                        block_light_arrays.push(vec![*val << 4 | *val; 2048]);
                    }
                    LightContainer::Empty(_) | LightContainer::Uniform(_) => {
                        block_light_empty_mask |= 1 << bit_index;
                    }
                }
            } else {
                block_light_empty_mask |= 1 << bit_index;
            }
        }

        // Bit 17: Y = 16 (above world section 15)
        let top_sec = base_section + 16;
        if top_sec < light_engine.sky_light.len() {
            match &light_engine.sky_light[top_sec] {
                LightContainer::Full(_) | LightContainer::Layered(_) => {
                    sky_light_mask |= 1 << 17;
                    sky_light_arrays.push(light_engine.sky_light[top_sec].to_nibble_vec());
                }
                LightContainer::Empty(val) | LightContainer::Uniform(val) if *val > 0 => {
                    sky_light_mask |= 1 << 17;
                    sky_light_arrays.push(vec![*val << 4 | *val; 2048]);
                }
                LightContainer::Empty(_) | LightContainer::Uniform(_) => {
                    sky_light_empty_mask |= 1 << 17;
                }
            }
        } else {
            sky_light_empty_mask |= 1 << 17;
        }

        if top_sec < light_engine.block_light.len() {
            match &light_engine.block_light[top_sec] {
                LightContainer::Full(_) | LightContainer::Layered(_) => {
                    block_light_mask |= 1 << 17;
                    block_light_arrays.push(light_engine.block_light[top_sec].to_nibble_vec());
                }
                LightContainer::Empty(val) | LightContainer::Uniform(val) if *val > 0 => {
                    block_light_mask |= 1 << 17;
                    block_light_arrays.push(vec![*val << 4 | *val; 2048]);
                }
                LightContainer::Empty(_) | LightContainer::Uniform(_) => {
                    block_light_empty_mask |= 1 << 17;
                }
            }
        } else {
            block_light_empty_mask |= 1 << 17;
        }

        Ok(LightData {
            trust_edges: true,
            sky_light_mask: BitSet::from_u64(sky_light_mask),
            block_light_mask: BitSet::from_u64(block_light_mask),
            empty_sky_light_mask: BitSet::from_u64(sky_light_empty_mask),
            empty_block_light_mask: BitSet::from_u64(block_light_empty_mask),
            sky_light_arrays,
            block_light_arrays,
        })
    } else {
        let num_sections = light_engine.sky_light.len();
        let mut sky_light_empty_mask = 0u64;
        let mut block_light_empty_mask = 0u64;
        let mut sky_light_mask = 0u64;
        let mut block_light_mask = 0u64;

        let mut sky_light_arrays = Vec::new();
        let mut block_light_arrays = Vec::new();

        sky_light_empty_mask |= 1 << 0;
        block_light_empty_mask |= 1 << 0;

        for section_index in 0..num_sections {
            let bit_index = section_index + 1;

            if light_engine.sky_light[section_index].is_all_zero() {
                sky_light_empty_mask |= 1 << bit_index;
            } else if light_engine.sky_light[section_index].is_full() {
                sky_light_mask |= 1 << bit_index;
                sky_light_arrays.push(light_engine.sky_light[section_index].to_nibble_vec());
            } else {
                sky_light_empty_mask |= 1 << bit_index;
            }

            if light_engine.block_light[section_index].is_all_zero() {
                block_light_empty_mask |= 1 << bit_index;
            } else if light_engine.block_light[section_index].is_full() {
                block_light_mask |= 1 << bit_index;
                block_light_arrays.push(light_engine.block_light[section_index].to_nibble_vec());
            } else {
                block_light_empty_mask |= 1 << bit_index;
            }
        }

        sky_light_empty_mask |= 1 << (num_sections + 1);
        block_light_empty_mask |= 1 << (num_sections + 1);

        Ok(LightData {
            trust_edges: true,
            sky_light_mask: BitSet::from_u64(sky_light_mask),
            block_light_mask: BitSet::from_u64(block_light_mask),
            empty_sky_light_mask: BitSet::from_u64(sky_light_empty_mask),
            empty_block_light_mask: BitSet::from_u64(block_light_empty_mask),
            sky_light_arrays,
            block_light_arrays,
        })
    }
}
