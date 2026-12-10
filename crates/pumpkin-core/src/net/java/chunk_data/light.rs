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
        changed_arrays(&light.sky_light, &changed.sky);
    let (block_light_mask, empty_block_light_mask, block_light_arrays) =
        changed_arrays(&light.block_light, &changed.block);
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

fn changed_arrays(sections: &[LightContainer], changed: &[u64]) -> (BitSet, BitSet, Vec<Vec<u8>>) {
    let mut present = BitSet::default();
    let mut empty = BitSet::default();
    let mut arrays = Vec::new();
    for (index, section) in sections.iter().enumerate() {
        if changed
            .get(index / 64)
            .is_none_or(|word| word & (1 << (index % 64)) == 0)
        {
            continue;
        }
        // The wire includes an extra section below the world.
        let bit = index + 1;
        match section {
            LightContainer::Empty(0) => empty.set_bit(bit, true),
            LightContainer::Empty(value) => {
                present.set_bit(bit, true);
                arrays.push(vec![*value << 4 | *value; LightContainer::ARRAY_SIZE]);
            }
            LightContainer::Full(data) => {
                if section.is_all_zero() {
                    empty.set_bit(bit, true);
                } else {
                    present.set_bit(bit, true);
                    arrays.push(data.to_vec());
                }
            }
        }
    }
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
                LightContainer::Full(data) => {
                    sky_light_mask |= 1 << 0;
                    sky_light_arrays.push(data.to_vec());
                }
                LightContainer::Empty(val) if *val > 0 => {
                    sky_light_mask |= 1 << 0;
                    sky_light_arrays.push(vec![*val << 4 | *val; 2048]);
                }
                LightContainer::Empty(_) => {
                    sky_light_empty_mask |= 1 << 0;
                }
            }
        } else {
            sky_light_empty_mask |= 1 << 0;
        }

        if base_section > 0 && base_section - 1 < light_engine.block_light.len() {
            match &light_engine.block_light[base_section - 1] {
                LightContainer::Full(data) => {
                    block_light_mask |= 1 << 0;
                    block_light_arrays.push(data.to_vec());
                }
                LightContainer::Empty(val) if *val > 0 => {
                    block_light_mask |= 1 << 0;
                    block_light_arrays.push(vec![*val << 4 | *val; 2048]);
                }
                LightContainer::Empty(_) => {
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
                    LightContainer::Full(data) => {
                        sky_light_mask |= 1 << bit_index;
                        sky_light_arrays.push(data.to_vec());
                    }
                    LightContainer::Empty(val) if *val > 0 => {
                        sky_light_mask |= 1 << bit_index;
                        sky_light_arrays.push(vec![*val << 4 | *val; 2048]);
                    }
                    LightContainer::Empty(_) => {
                        sky_light_empty_mask |= 1 << bit_index;
                    }
                }
            } else {
                sky_light_empty_mask |= 1 << bit_index;
            }

            if sec_idx < light_engine.block_light.len() {
                match &light_engine.block_light[sec_idx] {
                    LightContainer::Full(data) => {
                        block_light_mask |= 1 << bit_index;
                        block_light_arrays.push(data.to_vec());
                    }
                    LightContainer::Empty(val) if *val > 0 => {
                        block_light_mask |= 1 << bit_index;
                        block_light_arrays.push(vec![*val << 4 | *val; 2048]);
                    }
                    LightContainer::Empty(_) => {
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
                LightContainer::Full(data) => {
                    sky_light_mask |= 1 << 17;
                    sky_light_arrays.push(data.to_vec());
                }
                LightContainer::Empty(val) if *val > 0 => {
                    sky_light_mask |= 1 << 17;
                    sky_light_arrays.push(vec![*val << 4 | *val; 2048]);
                }
                LightContainer::Empty(_) => {
                    sky_light_empty_mask |= 1 << 17;
                }
            }
        } else {
            sky_light_empty_mask |= 1 << 17;
        }

        if top_sec < light_engine.block_light.len() {
            match &light_engine.block_light[top_sec] {
                LightContainer::Full(data) => {
                    block_light_mask |= 1 << 17;
                    block_light_arrays.push(data.to_vec());
                }
                LightContainer::Empty(val) if *val > 0 => {
                    block_light_mask |= 1 << 17;
                    block_light_arrays.push(vec![*val << 4 | *val; 2048]);
                }
                LightContainer::Empty(_) => {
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

            let sky = &light_engine.sky_light[section_index];
            if let LightContainer::Full(data) = sky
                && !sky.is_all_zero()
            {
                sky_light_mask |= 1 << bit_index;
                sky_light_arrays.push(data.to_vec());
            } else {
                sky_light_empty_mask |= 1 << bit_index;
            }

            let block = &light_engine.block_light[section_index];
            if let LightContainer::Full(data) = block
                && !block.is_all_zero()
            {
                block_light_mask |= 1 << bit_index;
                block_light_arrays.push(data.to_vec());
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

#[cfg(test)]
mod live_tests {
    use super::*;

    #[test]
    fn live_updates_retain_untouched_sections_and_clear_dark_sections() {
        let light = ChunkLight {
            sky_light: vec![LightContainer::new_filled(15); 3].into_boxed_slice(),
            block_light: vec![
                LightContainer::new_filled(9),
                LightContainer::new_empty(0),
                LightContainer::new_empty(7),
            ]
            .into_boxed_slice(),
            pending_updates: LightUpdateSections::default(),
        };
        let data = changed_light_data(
            &light,
            &LightUpdateSections {
                sky: vec![],
                block: vec![0b110],
            },
        );
        assert_eq!(data.sky_light_mask.as_u64(), 0);
        assert_eq!(data.empty_sky_light_mask.as_u64(), 0);
        assert!(data.sky_light_arrays.is_empty());
        assert_eq!(data.block_light_mask.as_u64(), 0b1000);
        assert_eq!(data.empty_block_light_mask.as_u64(), 0b100);
        assert_eq!(
            data.block_light_arrays,
            vec![vec![0x77; LightContainer::ARRAY_SIZE]]
        );
    }

    #[test]
    fn live_updates_encode_sections_above_the_first_mask_word() {
        let mut sections = vec![LightContainer::new_empty(0); 66];
        sections[65] = LightContainer::new_filled(12);
        let (present, empty, arrays) = changed_arrays(&sections, &[0, 0b11]);
        assert!(empty.get_bit(65));
        assert!(present.get_bit(66));
        assert!(!present.get_bit(65));
        assert!(!empty.get_bit(66));
        assert_eq!(arrays, vec![vec![0xcc; LightContainer::ARRAY_SIZE]]);
    }
}
