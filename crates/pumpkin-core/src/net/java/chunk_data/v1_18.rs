use super::super::logical_shapes::{self, SectionSnapshot};
use super::util::write_compound_nbt;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::codec::bit_set::BitSet;
use pumpkin_protocol::codec::item_stack_seralizer::item_client_nbt;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::ser::NetworkWriteExt;
use pumpkin_protocol::ser::WritingError;
use pumpkin_util::math::position::get_local_cord;
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::chunk::format::LightContainer;
use pumpkin_world::chunk::palette::NetworkPalette;
use std::cell::RefCell;
use std::io::Write;

thread_local! {
    static BLOCKS_AND_BIOMES_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Serializes chunk data for Minecraft 1.18+ through 26.2+.
pub fn write_chunk_data(
    chunk: &ChunkData,
    write: impl Write,
    version: &JavaMinecraftVersion,
) -> Result<(), WritingError> {
    write_chunk_data_with_shapes(chunk, write, *version, None)
}

/// Collect the sidecar from the exact same locked block palettes as the wire chunk.
#[expect(clippy::too_many_lines)]
pub(crate) fn write_chunk_data_with_shapes(
    chunk: &ChunkData,
    mut write: impl Write,
    version: JavaMinecraftVersion,
    mut shapes: Option<&mut Vec<SectionSnapshot>>,
) -> Result<(), WritingError> {
    write.write_i32_be(chunk.x)?;
    write.write_i32_be(chunk.z)?;

    let heightmaps = chunk
        .heightmap
        .lock()
        .map_err(|_| WritingError::Message("heightmap lock poisoned".into()))?;
    if version >= JavaMinecraftVersion::V_1_21_5 {
        write.write_var_int(&VarInt(3))?; // Map size

        let mut write_heightmap = |index: i32, data: &[i64]| -> Result<(), WritingError> {
            write.write_var_int(&VarInt(index))?;
            write.write_var_int(&VarInt(data.len() as i32))?;
            for val in data {
                write.write_i64_be(*val)?;
            }
            Ok(())
        };

        write_heightmap(1, heightmaps.world_surface.as_deref().unwrap_or(&[0; 37]))?;
        write_heightmap(4, heightmaps.motion_blocking.as_deref().unwrap_or(&[0; 37]))?;
        write_heightmap(
            5,
            heightmaps
                .motion_blocking_no_leaves
                .as_deref()
                .unwrap_or(&[0; 37]),
        )?;
    } else {
        let mut comp = pumpkin_nbt::compound::NbtCompound::new();
        if let Some(ref ws) = heightmaps.world_surface {
            comp.put(
                "WORLD_SURFACE",
                pumpkin_nbt::tag::NbtTag::LongArray(ws.to_vec()),
            );
        }
        if let Some(ref mb) = heightmaps.motion_blocking {
            comp.put(
                "MOTION_BLOCKING",
                pumpkin_nbt::tag::NbtTag::LongArray(mb.to_vec()),
            );
        }
        if let Some(ref mbnl) = heightmaps.motion_blocking_no_leaves {
            comp.put(
                "MOTION_BLOCKING_NO_LEAVES",
                pumpkin_nbt::tag::NbtTag::LongArray(mbnl.to_vec()),
            );
        }
        write_compound_nbt(&mut write, &comp, version)?;
    }
    drop(heightmaps);

    BLOCKS_AND_BIOMES_SCRATCH.with_borrow_mut(
        |blocks_and_biomes_buf| -> Result<(), WritingError> {
            blocks_and_biomes_buf.clear();
            let block_sections =
                chunk.section.block_sections.read().map_err(|_| {
                    WritingError::Message("block_sections read lock poisoned".into())
                })?;
            let biome_sections =
                chunk.section.biome_sections.read().map_err(|_| {
                    WritingError::Message("biome_sections read lock poisoned".into())
                })?;

            let mut zero_bytes_count = 0;

            for (section_index, (block_palette, biome_palette)) in
                block_sections.iter().zip(biome_sections.iter()).enumerate()
            {
                if let Some(sidecar) = shapes.as_deref_mut()
                    && let Some(snapshot) = logical_shapes::snapshot(
                        pumpkin_util::math::vector3::Vector3::new(
                            chunk.x,
                            chunk.section.min_y.div_euclid(16) + section_index as i32,
                            chunk.z,
                        ),
                        block_palette,
                    )
                {
                    sidecar.push(snapshot);
                }
                let non_empty_block_count = block_palette.non_air_block_count() as i16;
                blocks_and_biomes_buf.write_i16_be(non_empty_block_count)?;
                if version >= JavaMinecraftVersion::V_26_1 {
                    // New in 26.1, fluid count
                    let liquid_count = block_palette.liquid_block_count() as i16;
                    blocks_and_biomes_buf.write_i16_be(liquid_count)?;
                }

                let block_network = block_palette.convert_network();
                blocks_and_biomes_buf.write_u8(block_network.bits_per_entry)?;

                match block_network.palette {
                    NetworkPalette::Single(registry_id) => {
                        blocks_and_biomes_buf.write_var_int(&registry_id.into())?;
                    }
                    NetworkPalette::Indirect(palette) => {
                        blocks_and_biomes_buf.write_var_int(&palette.len().try_into().map_err(
                            |_| {
                                WritingError::Message(format!(
                                    "{} is not representable as a VarInt!",
                                    palette.len()
                                ))
                            },
                        )?)?;
                        for registry_id in palette {
                            blocks_and_biomes_buf.write_var_int(&registry_id.into())?;
                        }
                    }
                    NetworkPalette::Direct => {}
                }

                if version <= JavaMinecraftVersion::V_1_21_4 {
                    blocks_and_biomes_buf.write_var_int(
                        &block_network.packed_data.len().try_into().map_err(|_| {
                            WritingError::Message(format!(
                                "{} is not representable as a VarInt!",
                                block_network.packed_data.len()
                            ))
                        })?,
                    )?;
                }
                blocks_and_biomes_buf.reserve(block_network.packed_data.len() * 8);
                for &packed in &block_network.packed_data {
                    blocks_and_biomes_buf.extend_from_slice(&packed.to_be_bytes());
                }

                let biome_network = biome_palette.convert_network();
                blocks_and_biomes_buf.write_u8(biome_network.bits_per_entry)?;

                match biome_network.palette {
                    NetworkPalette::Single(registry_id) => {
                        blocks_and_biomes_buf.write_var_int(&registry_id.into())?;
                    }
                    NetworkPalette::Indirect(palette) => {
                        blocks_and_biomes_buf.write_var_int(&palette.len().try_into().map_err(
                            |_| {
                                WritingError::Message(format!(
                                    "{} is not representable as a VarInt!",
                                    palette.len()
                                ))
                            },
                        )?)?;
                        for registry_id in palette {
                            blocks_and_biomes_buf.write_var_int(&registry_id.into())?;
                        }
                    }
                    NetworkPalette::Direct => {}
                }

                if version <= JavaMinecraftVersion::V_1_21_4 {
                    blocks_and_biomes_buf.write_var_int(
                        &biome_network.packed_data.len().try_into().map_err(|_| {
                            WritingError::Message(format!(
                                "{} is not representable as a VarInt!",
                                biome_network.packed_data.len()
                            ))
                        })?,
                    )?;
                }
                blocks_and_biomes_buf.reserve(biome_network.packed_data.len() * 8);
                for &packed in &biome_network.packed_data {
                    blocks_and_biomes_buf.extend_from_slice(&packed.to_be_bytes());
                }

                if version == JavaMinecraftVersion::V_1_21_5 {
                    let block_storage_len = block_network.packed_data.len() as i32;
                    let biome_storage_len = biome_network.packed_data.len() as i32;
                    zero_bytes_count += VarInt(block_storage_len).written_size()
                        + VarInt(biome_storage_len).written_size();
                }
            }

            if version == JavaMinecraftVersion::V_1_21_5 && zero_bytes_count > 0 {
                blocks_and_biomes_buf.resize(blocks_and_biomes_buf.len() + zero_bytes_count, 0);
            }

            write.write_var_int(&blocks_and_biomes_buf.len().try_into().map_err(|_| {
                WritingError::Message(format!(
                    "{} is not representable as a VarInt!",
                    blocks_and_biomes_buf.len()
                ))
            })?)?;
            write.write_slice(blocks_and_biomes_buf)?;
            if blocks_and_biomes_buf.capacity() > 512 * 1024 {
                blocks_and_biomes_buf.clear();
                blocks_and_biomes_buf.shrink_to(64 * 1024);
            }
            Ok(())
        },
    )?;

    let block_entities = chunk
        .pending_block_entities
        .lock()
        .map_err(|_| WritingError::Message("block_entities lock poisoned".into()))?;
    write.write_var_int(&VarInt(block_entities.len() as i32))?;
    for (pos, nbt) in block_entities.iter() {
        let local_xz = ((get_local_cord(pos.0.x) & 0xF) << 4) | (get_local_cord(pos.0.z) & 0xF);

        write.write_u8(local_xz as u8)?;
        write.write_i16_be(pos.0.y as i16)?;

        let id = nbt.get_string("id").map_or(0, |id_str| {
            let name = id_str.split(':').next_back().unwrap_or(id_str);
            pumpkin_data::block_properties::BLOCK_ENTITY_TYPES
                .iter()
                .position(|&n| n == name)
                .unwrap_or(0)
        });
        write.write_var_int(&VarInt(id as i32))?;

        let client_nbt = block_entity_client_nbt(nbt);
        write_compound_nbt(&mut write, &client_nbt, version)?;
    }

    {
        // Light masks include sections from -1 (below world) to num_sections (above world)
        // This means we need to account for 2 extra sections in the bitset
        let light_engine = chunk
            .light_engine
            .lock()
            .map_err(|_| WritingError::Message("light_engine lock poisoned".into()))?;
        let num_sections = light_engine.sky_light.len();

        let mut sky_light_empty_mask = 0u64;
        let mut block_light_empty_mask = 0u64;
        let mut sky_light_mask = 0u64;
        let mut block_light_mask = 0u64;

        // Bit 0 represents the section below the world (always empty)
        sky_light_empty_mask |= 1 << 0;
        block_light_empty_mask |= 1 << 0;

        // Bits 1..=num_sections represent the actual world sections
        for section_index in 0..num_sections {
            let bit_index = section_index + 1; // Offset by 1 for the below-world section

            if let LightContainer::Full(_) = &light_engine.sky_light[section_index] {
                sky_light_mask |= 1 << bit_index;
            } else {
                sky_light_empty_mask |= 1 << bit_index;
            }

            if let LightContainer::Full(_) = &light_engine.block_light[section_index] {
                block_light_mask |= 1 << bit_index;
            } else {
                block_light_empty_mask |= 1 << bit_index;
            }
        }

        // Bit num_sections+1 represents the section above the world (always empty)
        sky_light_empty_mask |= 1 << (num_sections + 1);
        block_light_empty_mask |= 1 << (num_sections + 1);

        // Trust edges (1.18 - 1.19.4; removed in 1.20)
        if version < JavaMinecraftVersion::V_1_20 {
            write.write_bool(true)?;
        }

        // Write Sky Light Mask
        BitSet(Box::new([sky_light_mask as i64])).encode_with_version(&mut write, &version)?;
        // Write Block Light Mask
        BitSet(Box::new([block_light_mask as i64])).encode_with_version(&mut write, &version)?;
        // Write Empty Sky Light Mask
        BitSet(Box::new([sky_light_empty_mask as i64]))
            .encode_with_version(&mut write, &version)?;
        // Write Empty Block Light Mask
        BitSet(Box::new([block_light_empty_mask as i64]))
            .encode_with_version(&mut write, &version)?;

        let light_data_size: VarInt = VarInt(LightContainer::ARRAY_SIZE as i32);

        // Write Sky Light arrays
        write.write_var_int(&VarInt(sky_light_mask.count_ones() as i32))?;
        for section_index in 0..num_sections {
            if let LightContainer::Full(data) = &light_engine.sky_light[section_index] {
                write.write_var_int(&light_data_size)?;
                write.write_slice(data.as_ref())?;
            }
        }

        // Write Block Light arrays
        write.write_var_int(&VarInt(block_light_mask.count_ones() as i32))?;
        for section_index in 0..num_sections {
            if let LightContainer::Full(data) = &light_engine.block_light[section_index] {
                write.write_var_int(&light_data_size)?;
                write.write_slice(data.as_ref())?;
            }
        }
    }

    Ok(())
}

pub(crate) fn block_entity_client_nbt(saved: &NbtCompound) -> NbtCompound {
    let mut client = saved.clone();
    // Chunk packets read persisted records, not the live block entity's update NBT.
    // Keep native IDs on disk and translate the embedded record only for Java.
    if saved.get_string("id") == Some("minecraft:jukebox")
        && let Some(record) = saved.get_compound("RecordItem")
        && let Some(stack) = ItemStack::read_item_stack(record)
        && stack.item.id >= Item::VANILLA_COUNT
    {
        if let Some(projected) = item_client_nbt(&stack) {
            client.put_compound("RecordItem", projected);
        } else {
            client.child_tags.remove("RecordItem");
        }
    }
    for key in [
        "id",
        "x",
        "y",
        "z",
        "LootTable",
        "LootTableSeed",
        "PumpkinCustomData",
        "BukkitValues",
    ] {
        client.child_tags.remove(key);
    }
    client
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::content::{ItemDefinition, Registry};

    #[test]
    fn chunk_jukebox_projects_native_record_without_mutating_saved_data() {
        let dir = tempfile::tempdir().unwrap();
        Registry::open(
            &dir.path().join("content.json"),
            &[],
            &[ItemDefinition {
                name: "test:chunk_record".into(),
                display_name: "Record".into(),
                carrier: &Item::MUSIC_DISC_13,
                components: Vec::new(),
                removed_components: Vec::new(),
                client_components: Vec::new(),
                crafting_remainder: None,
            }],
        )
        .unwrap()
        .install()
        .unwrap();

        let mut record = NbtCompound::new();
        record.put_string("id", "test:chunk_record".into());
        record.put_int("count", 1);
        let mut saved = NbtCompound::new();
        saved.put_string("id", "minecraft:jukebox".into());
        saved.put_compound("RecordItem", record);
        saved.put_long("ticks_since_song_started", 17);

        let client = block_entity_client_nbt(&saved);
        let projected = client.get_compound("RecordItem").unwrap();
        assert_eq!(projected.get_string("id"), Some("minecraft:music_disc_13"));
        assert_eq!(
            saved.get_compound("RecordItem").unwrap().get_string("id"),
            Some("test:chunk_record")
        );
        assert_eq!(client.get_long("ticks_since_song_started"), Some(17));
        assert_eq!(saved.get_string("id"), Some("minecraft:jukebox"));
        assert_eq!(client.get_string("id"), None);
    }
}
