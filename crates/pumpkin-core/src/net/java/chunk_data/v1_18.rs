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
use pumpkin_world::biome::cached_chunk_resolver::BiomeZoom;
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::chunk::format::LightContainer;
use pumpkin_world::chunk::palette::NetworkPaletteEntries;
use std::io::Write;

/// Serializes chunk data for Minecraft 1.18+ through 26.2+.
pub fn write_chunk_data(
    chunk: &ChunkData,
    zoom: &BiomeZoom,
    write: impl Write,
    version: &JavaMinecraftVersion,
) -> Result<(), WritingError> {
    write_chunk_data_with_shapes(chunk, zoom, write, *version, None)
}

/// Collect the sidecar from the exact same locked block palettes as the wire chunk.
#[expect(clippy::too_many_lines)]
pub(crate) fn write_chunk_data_with_shapes(
    chunk: &ChunkData,
    zoom: &BiomeZoom,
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

    {
        enum BiomeSource<'a> {
            Zoomed(Box<[pumpkin_world::chunk::palette::SectionBiomePalette]>),
            Raw(std::sync::RwLockReadGuard<'a, Box<[pumpkin_world::chunk::palette::BiomePalette]>>),
        }

        let mut blocks_and_biomes_buf = Vec::with_capacity(16 * 1024);
        let zoomed_biomes = (version >= JavaMinecraftVersion::V_26_4).then(|| zoom.sections(chunk));
        let block_sections = chunk
            .section
            .block_sections
            .read()
            .map_err(|_| WritingError::Message("block_sections read lock poisoned".into()))?;
        let biomes =
            match zoomed_biomes {
                Some(sections) => BiomeSource::Zoomed(sections),
                None => BiomeSource::Raw(chunk.section.biome_sections.read().map_err(|_| {
                    WritingError::Message("biome_sections read lock poisoned".into())
                })?),
            };

        let mut zero_bytes_count = 0;

        for (section_index, block_palette) in block_sections.iter().enumerate() {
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

            let mut block_storage_len = 0i32;
            block_palette.visit_network(
                &mut blocks_and_biomes_buf,
                |buf, bits_per_entry, palette, word_count| {
                    buf.write_u8(bits_per_entry)?;
                    match palette {
                        NetworkPaletteEntries::Single(state) => {
                            buf.write_var_int(&state.vanilla_view().as_u16().into())?;
                        }
                        NetworkPaletteEntries::Indirect(entries) => {
                            buf.write_var_int(&entries.len().try_into().map_err(|_| {
                                WritingError::Message(format!(
                                    "{} is not representable as a VarInt!",
                                    entries.len()
                                ))
                            })?)?;
                            for &(state, _) in entries {
                                buf.write_var_int(&state.vanilla_view().as_u16().into())?;
                            }
                        }
                        NetworkPaletteEntries::Direct => {}
                    }
                    block_storage_len = word_count as i32;
                    if version <= JavaMinecraftVersion::V_1_21_4 {
                        buf.write_var_int(&VarInt(block_storage_len))?;
                    }
                    Ok(())
                },
                NetworkWriteExt::write_i64_be,
            )?;

            let mut biome_storage_len = 0i32;
            let write_biome_header = |buf: &mut Vec<u8>,
                                      bits_per_entry: u8,
                                      palette: NetworkPaletteEntries<'_, u8>,
                                      word_count: usize,
                                      storage_len: &mut i32|
             -> Result<(), WritingError> {
                buf.write_u8(bits_per_entry)?;
                match palette {
                    NetworkPaletteEntries::Single(registry_id) => {
                        buf.write_var_int(&registry_id.into())?;
                    }
                    NetworkPaletteEntries::Indirect(entries) => {
                        buf.write_var_int(&entries.len().try_into().map_err(|_| {
                            WritingError::Message(format!(
                                "{} is not representable as a VarInt!",
                                entries.len()
                            ))
                        })?)?;
                        for &(registry_id, _) in entries {
                            buf.write_var_int(&registry_id.into())?;
                        }
                    }
                    NetworkPaletteEntries::Direct => {}
                }
                *storage_len = word_count as i32;
                if version <= JavaMinecraftVersion::V_1_21_4 {
                    buf.write_var_int(&VarInt(*storage_len))?;
                }
                Ok(())
            };
            match &biomes {
                BiomeSource::Zoomed(sections) => sections[section_index].visit_network(
                    &mut blocks_and_biomes_buf,
                    |buf, bits, palette, word_count| {
                        write_biome_header(buf, bits, palette, word_count, &mut biome_storage_len)
                    },
                    NetworkWriteExt::write_i64_be,
                )?,
                BiomeSource::Raw(sections) => sections[section_index].visit_network(
                    &mut blocks_and_biomes_buf,
                    |buf, bits, palette, word_count| {
                        write_biome_header(buf, bits, palette, word_count, &mut biome_storage_len)
                    },
                    NetworkWriteExt::write_i64_be,
                )?,
            }

            if version == JavaMinecraftVersion::V_1_21_5 {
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
        write.write_slice(&blocks_and_biomes_buf)?;
    };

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

            let sky = &light_engine.sky_light[section_index];
            if sky.is_full() && !sky.is_all_zero() {
                sky_light_mask |= 1 << bit_index;
            } else {
                sky_light_empty_mask |= 1 << bit_index;
            }

            let block = &light_engine.block_light[section_index];
            if block.is_full() && !block.is_all_zero() {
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

        for mask in [
            sky_light_mask,
            block_light_mask,
            sky_light_empty_mask,
            block_light_empty_mask,
        ] {
            BitSet::encode_word_with_version(mask, &mut write, &version)?;
        }

        let light_data_size: VarInt = VarInt(LightContainer::ARRAY_SIZE as i32);

        let mut light_buf = [0u8; LightContainer::ARRAY_SIZE];

        // Write Sky Light arrays (only non-zero Full sections marked in sky_light_mask)
        write.write_var_int(&VarInt(sky_light_mask.count_ones() as i32))?;
        for section_index in 0..num_sections {
            if (sky_light_mask & (1 << (section_index + 1))) != 0
                && light_engine.sky_light[section_index].is_full()
            {
                light_engine.sky_light[section_index].write_nibble_array(&mut light_buf);
                write.write_var_int(&light_data_size)?;
                write.write_slice(&light_buf)?;
            }
        }

        // Write Block Light arrays (only non-zero Full sections marked in block_light_mask)
        write.write_var_int(&VarInt(block_light_mask.count_ones() as i32))?;
        for section_index in 0..num_sections {
            if (block_light_mask & (1 << (section_index + 1))) != 0
                && light_engine.block_light[section_index].is_full()
            {
                light_engine.block_light[section_index].write_nibble_array(&mut light_buf);
                write.write_var_int(&light_data_size)?;
                write.write_slice(&light_buf)?;
            }
        }
    }

    Ok(())
}

pub(crate) fn block_entity_client_nbt(saved: &NbtCompound) -> NbtCompound {
    let id = saved.get_string("id");
    // Trial spawner configurations can be registry references that Java clients cannot resolve.
    // Project the display fields directly from the save, without cloning either configuration.
    if matches!(id, Some("minecraft:trial_spawner" | "trial_spawner")) {
        let data = saved.get_compound("spawner_data").unwrap_or(saved);
        let mut client = NbtCompound::new();
        for key in ["spawn_data", "next_mob_spawns_at"] {
            if let Some(value) = data.get(key) {
                client.put(key, value.clone());
            }
        }
        return client;
    }

    let mut client = saved.clone();
    // Chunk packets read persisted records, not the live block entity's update NBT.
    // Keep native IDs on disk and translate the embedded record only for Java.
    if id == Some("minecraft:jukebox")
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
    use super::block_entity_client_nbt;
    use crate::block::entities::{BlockEntity, trial_spawner::TrialSpawnerBlockEntity};
    use pumpkin_nbt::compound::NbtCompound;
    use pumpkin_util::math::position::BlockPos;

    #[test]
    fn trial_spawner_updates_keep_registry_keys_on_the_server() {
        let mut entity = NbtCompound::new();
        entity.put_string("id", "minecraft:breeze".into());
        let mut spawn = NbtCompound::new();
        spawn.put_compound("entity", entity);
        let mut expected = NbtCompound::new();
        expected.put_long("next_mob_spawns_at", 1234);
        expected.put_compound("spawn_data", spawn);

        let mut saved = expected.clone();
        saved.put_string("id", TrialSpawnerBlockEntity::ID.into());
        for variant in ["normal", "ominous"] {
            saved.put_string(
                &format!("{variant}_config"),
                format!("minecraft:trial_chamber/breeze/{variant}"),
            );
        }
        saved.put_long("cooldown_ends_at", 5678);
        assert_eq!(block_entity_client_nbt(&saved), expected);

        let spawner = TrialSpawnerBlockEntity::from_nbt(&saved, BlockPos::new(0, 42, 0));
        assert_eq!(spawner.update_packet_nbt().as_ref(), Some(&expected));
        let mut disk = NbtCompound::new();
        spawner.write_internal(&mut disk);
        assert!(disk.get_compound("normal_config").is_some());
        assert!(disk.get_compound("ominous_config").is_some());
        assert_eq!(disk.get_long("cooldown_ends_at"), Some(5678));
        assert_eq!(block_entity_client_nbt(&disk), expected);

        let mut legacy = NbtCompound::new();
        legacy.put_string("id", "trial_spawner".into());
        legacy.put_compound("spawner_data", saved);
        assert_eq!(block_entity_client_nbt(&legacy), expected);
    }
}
