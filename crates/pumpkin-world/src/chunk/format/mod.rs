use std::{
    path::PathBuf,
    str::FromStr,
    sync::{
        RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use bytes::{Buf, BufMut, Bytes};
use pumpkin_data::{Block, BlockId, BlockStateId, chunk::ChunkStatus, fluid::Fluid};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::resource_location::{FromResourceLocation, ResourceLocation, ToResourceLocation};
use rustc_hash::FxHashMap;

use crate::{
    chunk::{
        ChunkEntityData, ChunkReadingError, ChunkSerializingError,
        format::anvil::{SingleChunkDataSerializer, WORLD_DATA_VERSION},
        io::{Dirtiable, file_manager::PathFromLevelFolder},
    },
    generation::section_coords,
    level::LevelFolder,
    tick::{ScheduledTick, TickPriority, scheduler::ChunkTickScheduler},
    world_info::{MAXIMUM_SUPPORTED_WORLD_DATA_VERSION, MINIMUM_SUPPORTED_WORLD_DATA_VERSION},
};
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;

use super::{
    ChunkData, ChunkHeightmaps, ChunkLight, ChunkParsingError, ChunkSections, LightUpdateSections,
    palette::{BiomePalette, BlockPalette, saved_block_state},
    post_processing::PostProcessing,
};
pub mod anvil;
mod layered_light;
pub mod linear;
pub mod pump;
pub mod pump_v2;
mod pump_v3_codec;
pub(crate) mod zstd;

/// Root tags `internal_from_bytes` consumes or `internal_to_bytes` regenerates.
/// Everything else a chunk carries is data this server does not model, and it
/// rides through a load/save cycle untouched rather than being dropped.
const MODELLED_ROOT_TAGS: &[&str] = &[
    "DataVersion",
    "xPos",
    "yPos",
    "zPos",
    "Status",
    "status",
    "Heightmaps",
    "sections",
    "block_entities",
    "block_ticks",
    "fluid_ticks",
    "isLightOn",
    "InhabitedTime",
    "PumpkinCustomData",
    "BukkitValues",
];

fn preserved_root_tags(root_tag: &NbtCompound) -> NbtCompound {
    let mut preserved = NbtCompound::new();
    for (name, tag) in &root_tag.child_tags {
        if !MODELLED_ROOT_TAGS.contains(&&**name) {
            preserved.put(name, tag.clone());
        }
    }
    preserved
}

impl SingleChunkDataSerializer for ChunkData {
    #[inline]
    fn from_bytes(bytes: &Bytes, pos: Vector2<i32>) -> Result<Self, ChunkReadingError> {
        Self::internal_from_bytes(bytes, pos).map_err(ChunkReadingError::ParsingError)
    }

    #[inline]
    fn to_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
        Ok(self.internal_to_bytes())
    }

    #[inline]
    fn to_pump_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
        Ok(self.internal_to_pump_bytes())
    }

    #[inline]
    fn position(&self) -> (i32, i32) {
        (self.x, self.z)
    }
}

impl PathFromLevelFolder for ChunkData {
    #[inline]
    fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf {
        folder.region_folder.join(file_name)
    }
}

impl Dirtiable for ChunkData {
    #[inline]
    fn mark_dirty(&self, flag: bool) {
        self.dirty.store(flag, Ordering::Relaxed);
        if flag {
            self.modified_since_gen.store(true, Ordering::Relaxed);
        }
    }

    #[inline]
    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }
}

/// The section stores `Y` as a byte, short, int or long depending on who wrote
/// the file. The datafixer writes ints. Reading only bytes would map every int
/// section to `Y = 0`, and they would overwrite each other.
fn section_y(section: &NbtCompound) -> i32 {
    use pumpkin_nbt::tag::NbtTag;

    match section.get("Y") {
        Some(NbtTag::Byte(value)) => i32::from(*value),
        Some(NbtTag::Short(value)) => i32::from(*value),
        Some(NbtTag::Int(value)) => *value,
        Some(NbtTag::Long(value)) => i32::try_from(*value).unwrap_or(0),
        _ => 0,
    }
}

/// What vanilla does when `yPos` is missing, for example after it upgrades a
/// world in place: the lowest section that stores biomes, and never above 0.
/// That gives `-4` in the Overworld and `0` in the Nether and End, which are
/// the section minimums of those dimensions.
fn lowest_biome_section_y(root_tag: &NbtCompound) -> Option<i32> {
    let sections = root_tag.get_list("sections")?;
    sections
        .iter()
        .filter_map(|tag| match tag {
            pumpkin_nbt::tag::NbtTag::Compound(compound)
                if compound.has("biomes") || compound.has("noise_biomes") =>
            {
                Some(section_y(compound))
            }
            _ => None,
        })
        .min()
        .map(|y| y.min(0))
}

fn extract_block_state_array(
    tag: &pumpkin_nbt::tag::NbtTag,
    removed: &mut bool,
) -> Option<Box<[BlockStateId]>> {
    match tag {
        pumpkin_nbt::tag::NbtTag::IntArray(arr) => Some(
            arr.iter()
                .map(|&x| saved_block_state(x as u32, removed))
                .collect(),
        ),
        pumpkin_nbt::tag::NbtTag::ByteArray(arr) => Some(
            arr.iter()
                .map(|&x| saved_block_state(u32::from(x as u16), removed))
                .collect(),
        ),
        pumpkin_nbt::tag::NbtTag::LongArray(arr) => Some(
            arr.iter()
                .map(|&x| saved_block_state(u32::try_from(x).unwrap_or(u32::MAX), removed))
                .collect(),
        ),
        pumpkin_nbt::tag::NbtTag::List(list) => {
            let ids: Box<[BlockStateId]> = list
                .iter()
                .map(|t| match t {
                    pumpkin_nbt::tag::NbtTag::Int(x) => saved_block_state(*x as u32, removed),
                    pumpkin_nbt::tag::NbtTag::Short(x) => saved_block_state(u32::from(*x as u16), removed),
                    pumpkin_nbt::tag::NbtTag::Byte(x) => saved_block_state(u32::from(*x as u16), removed),
                    pumpkin_nbt::tag::NbtTag::Long(x) => saved_block_state(u32::try_from(*x).unwrap_or(u32::MAX), removed),
                    pumpkin_nbt::tag::NbtTag::String(s) => {
                        if is_custom_id(s) {
                            return resolve_saved_custom_block(Block::from_name(s).map(|block| block.default_state.id), removed);
                        }
                        let entry =
                            crate::generation::structure::template::PaletteEntry::new(s.to_string());
                        if let Some(state) =
                            crate::generation::structure::template::BlockStateResolver::resolve_simple(
                                &entry,
                            )
                        {
                            return state.id;
                        }
                        BlockStateId::AIR
                    }
                    pumpkin_nbt::tag::NbtTag::Compound(compound) => {
                        if compound.get_string("Name").is_some_and(is_custom_id) {
                            return resolve_saved_custom_block(crate::block::BlockStateCodec::state_from_nbt(compound), removed);
                        }
                        if let Ok(entry) =
                            crate::generation::structure::template::PaletteEntry::from_nbt_compound(
                                compound,
                            )
                            && let Some(state) =
                                crate::generation::structure::template::BlockStateResolver::resolve_simple(
                                    &entry,
                                )
                        {
                            return state.id;
                        }
                        BlockStateId::AIR
                    }
                    _ => BlockStateId::AIR,
                })
                .collect();
            Some(ids)
        }
        _ => None,
    }
}

fn is_custom_id(id: &str) -> bool {
    id.contains(':') && !id.starts_with("minecraft:")
}

fn inexact_chunk() -> ChunkParsingError {
    ChunkParsingError::ErrorDeserializingChunk(
        "saved chunk cannot be decoded without losing block data".into(),
    )
}

fn exact_palette_tags(tag: &pumpkin_nbt::tag::NbtTag) -> bool {
    use crate::block::BlockStateCodec;
    use pumpkin_nbt::tag::NbtTag;
    match tag {
        NbtTag::List(tags) => tags.iter().all(|tag| match tag {
            NbtTag::Compound(saved) => {
                BlockStateCodec::state_from_nbt(saved).is_some_and(|state| {
                    let canonical = BlockStateCodec::state_to_nbt(state);
                    saved.get_string("Name") == canonical.get_string("Name")
                        && saved.get("Properties") == canonical.get("Properties")
                })
            }
            // Legacy name-only and numeric palettes are handled by ordinary
            // world loading, but not authoritative enough for a snapshot.
            _ => false,
        }),
        _ => false,
    }
}

fn valid_saved_palette(count: usize, data: Option<&[i64]>) -> bool {
    if count == 1 {
        return data.is_none_or(<[i64]>::is_empty);
    }
    if !(2..=4096).contains(&count) {
        return false;
    }
    let bits = ((count - 1).bit_width() as usize).max(4);
    let per_word = 64 / bits;
    let mask = (1u64 << bits) - 1;
    data.is_some_and(|data| {
        data.len() == 4096usize.div_ceil(per_word)
            && (0..4096).all(|i| {
                ((data[i / per_word] as u64 >> ((i % per_word) * bits)) & mask) < count as u64
            })
    })
}

fn resolve_saved_custom_block(state: Option<BlockStateId>, removed: &mut bool) -> BlockStateId {
    state.unwrap_or_else(|| {
        *removed = true;
        BlockStateId::AIR
    })
}

fn discard_removed_block_entities(
    section: &ChunkSections,
    entities: &mut FxHashMap<BlockPos, NbtCompound>,
) {
    entities.retain(|pos, data| {
        !data.get_string("id").is_some_and(is_custom_id)
            || section
                .get_block_absolute_y((pos.0.x & 15) as usize, pos.0.y, (pos.0.z & 15) as usize)
                .is_some_and(|state| !state.is_vanilla())
    });
}

fn extract_u8_array(tag: &pumpkin_nbt::tag::NbtTag) -> Option<Box<[u8]>> {
    match tag {
        pumpkin_nbt::tag::NbtTag::ByteArray(arr) => Some(arr.iter().map(|&x| x as u8).collect()),
        pumpkin_nbt::tag::NbtTag::IntArray(arr) => Some(arr.iter().map(|&x| x as u8).collect()),
        pumpkin_nbt::tag::NbtTag::List(list) => {
            let bytes: Box<[u8]> = list
                .iter()
                .map(|t| match t {
                    pumpkin_nbt::tag::NbtTag::Byte(x) => *x as u8,
                    pumpkin_nbt::tag::NbtTag::Int(x) => *x as u8,
                    pumpkin_nbt::tag::NbtTag::Short(x) => *x as u8,
                    pumpkin_nbt::tag::NbtTag::String(s) => {
                        let name = s.strip_prefix("minecraft:").unwrap_or(s);
                        pumpkin_data::biome::Biome::from_name(name).map_or(0, |b| b.id)
                    }
                    _ => 0,
                })
                .collect();
            Some(bytes)
        }
        _ => None,
    }
}

fn parse_scheduled_tick<T>(nbt: &pumpkin_nbt::compound::NbtCompound) -> Option<ScheduledTick<T>>
where
    T: FromResourceLocation,
{
    let x = nbt.get_int("x")?;
    let y = nbt.get_int("y")?;
    let z = nbt.get_int("z")?;
    let delay = nbt.get_int("t")?;
    let priority = TickPriority::try_from(nbt.get_int("p")?).ok()?;
    let res_loc_str = nbt.get_string("i")?;
    let res_loc = ResourceLocation::from_str(res_loc_str).ok()?;
    let value = T::from_resource_location(&res_loc)?;
    Some(ScheduledTick {
        delay,
        priority,
        position: BlockPos::new(x, y, z),
        value,
    })
}

fn check_chunk_data_version(data_version: i32) -> Result<(), ChunkParsingError> {
    if (MINIMUM_SUPPORTED_WORLD_DATA_VERSION..=MAXIMUM_SUPPORTED_WORLD_DATA_VERSION)
        .contains(&data_version)
    {
        Ok(())
    } else {
        Err(ChunkParsingError::UnsupportedDataVersion(data_version))
    }
}

/// Metadata read without activating or generating a terrain chunk.
/// Live chunks have no implied save time. PUMP has a versioned binary header,
/// not the optional NBT fields of a Java terrain record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerrainSource {
    Memory,
    Pump,
    Nbt {
        has_light_tag: bool,
        positive_last_update: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerrainInfo {
    pub status: ChunkStatus,
    pub source: TerrainSource,
    pub current_version: bool,
}

impl TerrainInfo {
    pub(crate) const fn in_memory(status: ChunkStatus) -> Self {
        Self {
            status,
            source: TerrainSource::Memory,
            current_version: false,
        }
    }
}

fn nbt_terrain_status(root: &NbtCompound) -> Option<ChunkStatus> {
    // 26.4 renamed `Status` to `status`.
    root.get_string("status")
        .or_else(|| root.get_string("Status"))
        .and_then(terrain_status)
}

fn terrain_status(status: &str) -> Option<ChunkStatus> {
    Some(match status.strip_prefix("minecraft:").unwrap_or(status) {
        "empty" => ChunkStatus::Empty,
        "structure_starts" => ChunkStatus::StructureStarts,
        "structure_references" => ChunkStatus::StructureReferences,
        "noise_biomes" => ChunkStatus::NoiseBiomes,
        "biomes" => ChunkStatus::Biomes,
        "terrain" | "noise" | "surface" | "carvers" => ChunkStatus::Terrain,
        "features" => ChunkStatus::Features,
        "initialize_light" => ChunkStatus::InitializeLight,
        "light" => ChunkStatus::Light,
        "spawn" => ChunkStatus::Spawn,
        "full" => ChunkStatus::Full,
        _ => return None,
    })
}

const fn pump_terrain_status(status: u8) -> Option<ChunkStatus> {
    Some(match status {
        0 => ChunkStatus::Empty,
        1 => ChunkStatus::StructureStarts,
        2 => ChunkStatus::StructureReferences,
        3 => ChunkStatus::Biomes,
        4 => ChunkStatus::Terrain,
        5 => ChunkStatus::Features,
        6 => ChunkStatus::InitializeLight,
        7 => ChunkStatus::Light,
        8 => ChunkStatus::Spawn,
        9 => ChunkStatus::Full,
        10 => ChunkStatus::NoiseBiomes,
        _ => return None,
    })
}

fn decode_section_bounds(
    root_tag: &NbtCompound,
    exact: bool,
) -> Result<(i8, usize), ChunkParsingError> {
    // Vanilla omits yPos when it upgrades a world in place. It uses the
    // dimension minimum for such chunks, which is the lowest section that
    // stores biomes. Do the same instead of rejecting the chunk.
    let min_y_section = match root_tag.get_int("yPos") {
        Some(y_pos) => y_pos,
        None => lowest_biome_section_y(root_tag).ok_or_else(|| {
            ChunkParsingError::ErrorDeserializingChunk("Missing yPos".to_string())
        })?,
    };

    // Section indices are bytes in this format, and the loops below already
    // treat them as such. Reject a yPos outside that range instead of
    // truncating it, because the untruncated value sizes the vectors below.
    let Ok(min_y_section) = i8::try_from(min_y_section) else {
        return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
            "yPos {min_y_section} is outside the range of a section index"
        )));
    };

    let mut max_y_section = min_y_section;
    if let Some(sections_list) = root_tag.get_list("sections") {
        let mut seen = rustc_hash::FxHashSet::default();
        let mut block_sections = rustc_hash::FxHashSet::default();
        for section_tag in sections_list {
            if let pumpkin_nbt::tag::NbtTag::Compound(section_compound) = section_tag {
                use pumpkin_nbt::tag::NbtTag;
                let exact_y = match section_compound.get("Y") {
                    Some(NbtTag::Byte(value)) => Some(*value),
                    Some(NbtTag::Short(value)) => i8::try_from(*value).ok(),
                    Some(NbtTag::Int(value)) => i8::try_from(*value).ok(),
                    Some(NbtTag::Long(value)) => i8::try_from(*value).ok(),
                    _ => None,
                };
                if exact && !exact_y.is_some_and(|y| seen.insert(y)) {
                    return Err(inexact_chunk());
                }
                let y = section_y(section_compound) as i8;
                if exact {
                    if section_compound.get_compound("block_states").is_some() {
                        if y < min_y_section {
                            return Err(inexact_chunk());
                        }
                        block_sections.insert(y);
                    } else if section_compound.has("block_states")
                        || section_compound.has("biomes")
                        || section_compound.has("noise_biomes")
                    {
                        return Err(inexact_chunk());
                    } else {
                        // Vanilla may store lighting beyond the build height.
                        continue;
                    }
                }
                if y > max_y_section {
                    max_y_section = y;
                }
            } else if exact {
                return Err(inexact_chunk());
            }
        }
        if exact && (min_y_section..=max_y_section).any(|y| !block_sections.contains(&y)) {
            return Err(inexact_chunk());
        }
    }

    let section_count = (i32::from(max_y_section) - i32::from(min_y_section) + 1).max(0) as usize;
    Ok((min_y_section, section_count))
}

fn decode_section_light(section: &NbtCompound, name: &str) -> LightContainer {
    // Full skips the length check that LightContainer::new makes.
    section
        .get(name)
        .and_then(|tag| tag.extract_byte_array())
        .filter(|data| data.len() == LightContainer::ARRAY_SIZE)
        .map_or(LightContainer::Empty(0), |arr| {
            // SAFETY: u8 and i8 have identical size and alignment, and the slice
            // is borrowed for the duration of the copy.
            let data = unsafe { std::slice::from_raw_parts(arr.as_ptr().cast::<u8>(), arr.len()) };
            LightContainer::from_bytes(data)
        })
}

fn decode_sections(
    root_tag: &NbtCompound,
    exact: bool,
    min_y_section: i8,
    section_count: usize,
) -> Result<(ChunkSections, ChunkLight, bool), ChunkParsingError> {
    let mut block_lights = vec![LightContainer::Empty(0); section_count];
    let mut sky_lights = vec![LightContainer::Empty(0); section_count];
    let mut removed = false;
    let mut block_palettes = vec![BlockPalette::default(); section_count];
    let mut biome_palettes = vec![BiomePalette::default(); section_count];

    if let Some(sections_list) = root_tag.get_list("sections") {
        for section_tag in sections_list {
            if let pumpkin_nbt::tag::NbtTag::Compound(section_compound) = section_tag {
                let y = section_y(section_compound);
                let Ok(index) = usize::try_from(y.saturating_sub(i32::from(min_y_section))) else {
                    continue;
                };
                if index >= section_count {
                    continue;
                }

                block_lights[index] = decode_section_light(section_compound, "BlockLight");
                sky_lights[index] = decode_section_light(section_compound, "SkyLight");

                if let Some(bs_compound) = section_compound.get_compound("block_states") {
                    let data = bs_compound
                        .get_long_array("data")
                        .map(|arr| arr.to_vec().into_boxed_slice());
                    let palette = bs_compound
                        .get("palette")
                        .and_then(|tag| {
                            if exact && !exact_palette_tags(tag) {
                                removed = true;
                            }
                            extract_block_state_array(tag, &mut removed)
                        })
                        .unwrap_or_else(|| vec![BlockStateId::AIR].into_boxed_slice());
                    if exact
                        && (bs_compound.get("palette").is_none()
                            || !valid_saved_palette(palette.len(), data.as_deref())
                            || (bs_compound.get("data").is_some() && data.is_none()))
                    {
                        return Err(inexact_chunk());
                    }

                    block_palettes[index] =
                        BlockPalette::from_disk_nbt(ChunkSectionBlockStates { data, palette });
                } else {
                    if exact && section_compound.get("block_states").is_some() {
                        return Err(inexact_chunk());
                    }
                    block_palettes[index] = BlockPalette::default();
                }

                if let Some(b_compound) = section_compound
                    .get_compound("noise_biomes")
                    .or_else(|| section_compound.get_compound("biomes"))
                {
                    let data = b_compound
                        .get_long_array("data")
                        .map(|arr| arr.to_vec().into_boxed_slice());
                    let palette = b_compound
                        .get("palette")
                        .and_then(extract_u8_array)
                        .unwrap_or_else(|| vec![0].into_boxed_slice());

                    biome_palettes[index] =
                        BiomePalette::from_disk_nbt(ChunkSectionBiomes { data, palette });
                } else {
                    biome_palettes[index] = BiomePalette::default();
                }
            }
        }
    }

    // Assemble the LightEngine
    let light_engine = ChunkLight {
        block_light: block_lights.into_boxed_slice(),
        sky_light: sky_lights.into_boxed_slice(),
        pending_updates: LightUpdateSections::default(),
    };

    // Assemble the ChunkSections
    let min_y = section_coords::section_to_block(i32::from(min_y_section));
    let (random_tick_sections, randomly_ticking_mask) =
        ChunkSections::build_random_tick_sections_cache(&block_palettes);
    let section = ChunkSections {
        count: block_palettes.len(),
        block_sections: RwLock::new(block_palettes.into_boxed_slice()),
        random_tick_sections: RwLock::new(random_tick_sections),
        randomly_ticking_mask,
        contact_hazard_known: std::sync::atomic::AtomicU64::new(0),
        contact_hazard_bits: std::sync::atomic::AtomicU64::new(0),
        biome_sections: RwLock::new(biome_palettes.into_boxed_slice()),
        min_y,
    };

    Ok((section, light_engine, removed))
}

fn decode_heightmaps(root_tag: &NbtCompound) -> ChunkHeightmaps {
    root_tag.get_compound("Heightmaps").map_or(
        ChunkHeightmaps {
            world_surface: None,
            motion_blocking: None,
            motion_blocking_no_leaves: None,
        },
        // A heightmap of the wrong length is dropped rather than stored:
        // every reader indexes it by column and would run off the end.
        |h_compound| ChunkHeightmaps {
            world_surface: h_compound
                .get_long_array("WORLD_SURFACE")
                .and_then(|a| <[i64; ChunkHeightmaps::LONGS]>::try_from(a).ok())
                .map(Box::new),
            motion_blocking: h_compound
                .get_long_array("MOTION_BLOCKING")
                .and_then(|a| <[i64; ChunkHeightmaps::LONGS]>::try_from(a).ok())
                .map(Box::new),
            motion_blocking_no_leaves: h_compound
                .get_long_array("MOTION_BLOCKING_NO_LEAVES")
                .and_then(|a| <[i64; ChunkHeightmaps::LONGS]>::try_from(a).ok())
                .map(Box::new),
        },
    )
}

fn decode_ticks<T: FromResourceLocation>(
    root_tag: &NbtCompound,
    name: &str,
) -> Vec<ScheduledTick<T>> {
    let mut ticks = Vec::new();
    if let Some(list) = root_tag.get_list(name) {
        for tag in list {
            if let pumpkin_nbt::tag::NbtTag::Compound(compound) = tag
                && let Some(tick) = parse_scheduled_tick::<T>(compound)
            {
                ticks.push(tick);
            }
        }
    }
    ticks
}

fn decode_block_entities(
    root_tag: &NbtCompound,
    position: Vector2<i32>,
    exact: bool,
) -> Result<FxHashMap<BlockPos, NbtCompound>, ChunkParsingError> {
    let mut block_entities = FxHashMap::default();
    if let Some(list) = root_tag.get_list("block_entities") {
        for tag in list {
            if let pumpkin_nbt::tag::NbtTag::Compound(nbt) = tag
                && let Some(x) = nbt.get_int("x")
                && let Some(y) = nbt.get_int("y")
                && let Some(z) = nbt.get_int("z")
            {
                let pos = BlockPos::new(x, y, z);
                if exact
                    && (pos.chunk_position() != position
                        || nbt.get_string("id").is_none()
                        || block_entities.contains_key(&pos))
                {
                    return Err(inexact_chunk());
                }
                block_entities.insert(pos, nbt.clone());
            } else if exact {
                return Err(inexact_chunk());
            }
        }
    } else if exact && root_tag.get("block_entities").is_some() {
        return Err(inexact_chunk());
    }

    Ok(block_entities)
}

impl ChunkData {
    pub fn internal_from_bytes(
        chunk_data: &[u8],
        position: Vector2<i32>,
    ) -> Result<Self, ChunkParsingError> {
        Self::decode(chunk_data, position, false)
    }

    pub(crate) fn from_bytes_exact(
        bytes: &Bytes,
        position: Vector2<i32>,
    ) -> Result<Self, ChunkReadingError> {
        Self::decode(bytes, position, true).map_err(ChunkReadingError::ParsingError)
    }

    #[cfg(test)]
    pub(crate) fn stored_status(data: &[u8], pos: Vector2<i32>) -> Option<ChunkStatus> {
        Self::stored_info(data, pos).map(|info| info.status)
    }

    pub(crate) fn stored_info(data: &[u8], pos: Vector2<i32>) -> Option<TerrainInfo> {
        if data.starts_with(&pump::PUMP_CHUNK_MAGIC) {
            let mut header = data.get(4..31)?;
            if !matches!(header.get_u8(), 1 | 2) {
                return None;
            }
            let data_version = header.get_i32();
            if header.get_i32() != pos.x || header.get_i32() != pos.y {
                return None;
            }
            let _min_y = header.get_i32();
            return Some(TerrainInfo {
                status: pump_terrain_status(header.get_u8())?,
                current_version: data_version >= WORLD_DATA_VERSION,
                source: TerrainSource::Pump,
            });
        }
        let mut cursor = std::io::Cursor::new(data);
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
        let nbt = if data.starts_with(&[0x0a, 0, 0]) {
            pumpkin_nbt::Nbt::read(&mut reader)
        } else {
            pumpkin_nbt::Nbt::read_unnamed(&mut reader)
        }
        .ok()?;
        let root = nbt.root_tag;
        if root.get_int("xPos")? != pos.x || root.get_int("zPos")? != pos.y {
            return None;
        }
        Some(TerrainInfo {
            status: nbt_terrain_status(&root)?,
            source: TerrainSource::Nbt {
                has_light_tag: root.get("isLightOn").is_some(),
                positive_last_update: root.get_long("LastUpdate").is_some_and(|tick| tick > 0),
            },
            current_version: root
                .get_int("DataVersion")
                .is_some_and(|v| v >= WORLD_DATA_VERSION),
        })
    }

    fn decode(
        chunk_data: &[u8],
        position: Vector2<i32>,
        exact: bool,
    ) -> Result<Self, ChunkParsingError> {
        if chunk_data.starts_with(&pump::PUMP_CHUNK_MAGIC) {
            return Self::decode_pump(chunk_data, position, exact);
        }

        let is_named = chunk_data.len() >= 3
            && chunk_data[0] == 0x0a
            && chunk_data[1] == 0x00
            && chunk_data[2] == 0x00;

        let mut cursor = std::io::Cursor::new(chunk_data);
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
        let nbt = if is_named {
            pumpkin_nbt::Nbt::read(&mut reader)
        } else {
            pumpkin_nbt::Nbt::read_unnamed(&mut reader)
        }
        .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?;

        let mut root_tag = nbt.root_tag;
        let data_version = root_tag.get_int("DataVersion").ok_or_else(|| {
            ChunkParsingError::ErrorDeserializingChunk("Missing DataVersion".to_string())
        })?;
        check_chunk_data_version(data_version)?;
        let upgraded = data_version < WORLD_DATA_VERSION
            && pumpkin_datafix::update_to_current(
                pumpkin_datafix::DataFixType::Chunk,
                &mut root_tag,
                data_version,
                &pumpkin_datafix::FixContext::default(),
            );
        if exact && root_tag.get_list("sections").is_none() {
            return Err(inexact_chunk());
        }

        let x_pos = root_tag.get_int("xPos").ok_or_else(|| {
            ChunkParsingError::ErrorDeserializingChunk("Missing xPos".to_string())
        })?;
        let z_pos = root_tag.get_int("zPos").ok_or_else(|| {
            ChunkParsingError::ErrorDeserializingChunk("Missing zPos".to_string())
        })?;

        if x_pos != position.x || z_pos != position.y {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Expected data for chunk {},{} but got it for {},{}!",
                position.x, position.y, x_pos, z_pos,
            )));
        }

        let (min_y_section, section_count) = decode_section_bounds(&root_tag, exact)?;
        let (section, light_engine, removed) =
            decode_sections(&root_tag, exact, min_y_section, section_count)?;
        let heightmaps = decode_heightmaps(&root_tag);
        let block_ticks = decode_ticks::<&'static Block>(&root_tag, "block_ticks");
        let fluid_ticks = decode_ticks::<&'static Fluid>(&root_tag, "fluid_ticks");
        let mut block_entities = decode_block_entities(&root_tag, position, exact)?;

        if removed {
            if exact {
                return Err(inexact_chunk());
            }
            discard_removed_block_entities(&section, &mut block_entities);
        }

        let light_correct = root_tag.get_bool("isLightOn").unwrap_or(false);

        let status = nbt_terrain_status(&root_tag).unwrap_or(ChunkStatus::Empty);

        let post_processing =
            PostProcessing::from_nbt(root_tag.get_list("PostProcessing"), section.count);
        let custom_data = root_tag
            .get_compound("PumpkinCustomData")
            .or_else(|| root_tag.get_compound("BukkitValues"))
            .cloned()
            .unwrap_or_default();

        let cold = Self::init_cold(post_processing, custom_data, std::sync::OnceLock::new());
        Ok(Self {
            section,
            heightmap: std::sync::Mutex::new(heightmaps),
            x: position.x,
            z: position.y,
            dirty: AtomicBool::new(removed || upgraded),
            block_entity_snapshot_revision: AtomicU64::new(0),
            modified_since_gen: AtomicBool::new(true),
            block_ticks: ChunkTickScheduler::from_iter(block_ticks),
            fluid_ticks: ChunkTickScheduler::from_iter(fluid_ticks),
            pending_block_entities: std::sync::Mutex::new(block_entities),
            light_engine: std::sync::Mutex::new(light_engine),
            light_populated: AtomicBool::new(light_correct),
            status,
            blending_data: None,
            revision: AtomicU64::new(0),
            inhabited_time: AtomicU64::new(root_tag.get_long("InhabitedTime").unwrap_or(0) as u64),
            preserved_tags: std::sync::Mutex::new(preserved_root_tags(&root_tag)),
            cold,
        })
    }

    #[allow(clippy::too_many_lines)]
    pub fn internal_to_bytes(&self) -> Bytes {
        use pumpkin_nbt::tag::NbtTag;

        let mut light_scratch = [0u8; LightContainer::ARRAY_SIZE];

        let is_light_correct = self
            .light_populated
            .load(std::sync::atomic::Ordering::Relaxed);

        // Hold the pending-record lock until the state snapshot is pinned.
        // Container conversion acquires this same lock before changing both.
        let entities_guard = self
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let block_entities_nbt = entities_guard.values().cloned().collect::<Vec<_>>();

        let light_lock = self
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let heightmap_lock = self
            .heightmap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let block_lock = self
            .section
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(entities_guard);
        let biome_lock = self
            .section
            .biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let min_section_y = (self.section.min_y >> 4) as i8;

        let mut root_compound = NbtCompound::new();

        // First, so that every tag this server does model overwrites whatever
        // the chunk arrived with. Going the other way round would let a stale
        // value survive any name missing from `MODELLED_ROOT_TAGS`, which is a
        // worse failure than the dropped tags this exists to prevent.
        {
            let preserved = self
                .preserved_tags
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (name, tag) in &preserved.child_tags {
                root_compound.put(name, tag.clone());
            }
        }

        root_compound.put_int("DataVersion", WORLD_DATA_VERSION);
        root_compound.put_int("xPos", self.x);
        root_compound.put_int("zPos", self.z);
        root_compound.put_int("yPos", section_coords::block_to_section(self.section.min_y));

        let status_str = match self.status {
            ChunkStatus::Empty => "minecraft:empty",
            ChunkStatus::StructureStarts => "minecraft:structure_starts",
            ChunkStatus::StructureReferences => "minecraft:structure_references",
            ChunkStatus::NoiseBiomes => "minecraft:noise_biomes",
            ChunkStatus::Biomes => "minecraft:biomes",
            ChunkStatus::Terrain => "minecraft:terrain",
            ChunkStatus::Features => "minecraft:features",
            ChunkStatus::InitializeLight => "minecraft:initialize_light",
            ChunkStatus::Light => "minecraft:light",
            ChunkStatus::Spawn => "minecraft:spawn",
            ChunkStatus::Full => "minecraft:full",
        };
        root_compound.put_string("Status", status_str.to_string());

        let mut heightmaps_compound = NbtCompound::new();
        if let Some(ref arr) = heightmap_lock.world_surface {
            heightmaps_compound.put("WORLD_SURFACE", NbtTag::LongArray(arr.to_vec()));
        }
        if let Some(ref arr) = heightmap_lock.motion_blocking {
            heightmaps_compound.put("MOTION_BLOCKING", NbtTag::LongArray(arr.to_vec()));
        }
        if let Some(ref arr) = heightmap_lock.motion_blocking_no_leaves {
            heightmaps_compound.put("MOTION_BLOCKING_NO_LEAVES", NbtTag::LongArray(arr.to_vec()));
        }
        root_compound.put_compound("Heightmaps", heightmaps_compound);

        let mut sections_list = Vec::new();
        for i in 0..self.section.count {
            let mut section_comp = NbtCompound::new();
            let y_val = i as i8 + min_section_y;
            section_comp.put_byte("Y", y_val);

            // block_states
            let block_states_nbt = block_lock[i].to_disk_nbt();
            let mut bs_comp = NbtCompound::new();
            if let Some(ref data_arr) = block_states_nbt.data {
                bs_comp.put("data", NbtTag::LongArray(data_arr.to_vec()));
            }
            let palette_tags: Vec<NbtTag> = block_states_nbt
                .palette
                .iter()
                .map(|&id| NbtTag::Compound(crate::block::BlockStateCodec::state_to_nbt(id)))
                .collect();
            bs_comp.put_list("palette", palette_tags);
            section_comp.put_compound("block_states", bs_comp);

            // biomes
            let biomes_nbt = biome_lock[i].to_disk_nbt();
            let mut b_comp = NbtCompound::new();
            if let Some(ref data_arr) = biomes_nbt.data {
                b_comp.put("data", NbtTag::LongArray(data_arr.to_vec()));
            }
            let biome_palette_tags: Vec<NbtTag> = biomes_nbt
                .palette
                .iter()
                .map(|&val| {
                    let name = pumpkin_data::biome::Biome::from_id(val)
                        .map_or("plains", |b| b.registry_id);
                    let full_name = if name.contains(':') {
                        name.to_string()
                    } else {
                        format!("minecraft:{name}")
                    };
                    NbtTag::String(full_name.into())
                })
                .collect();
            b_comp.put_list("palette", biome_palette_tags);
            section_comp.put_compound("biomes", b_comp);

            // block_light
            if let Some(lc) = light_lock.block_light.get(i)
                && lc.is_full()
            {
                lc.write_nibble_array(&mut light_scratch);
                let bytes: Box<[i8]> = light_scratch.iter().map(|&x| x as i8).collect();
                section_comp.put("BlockLight", NbtTag::ByteArray(bytes));
            }

            // sky_light
            if let Some(lc) = light_lock.sky_light.get(i)
                && lc.is_full()
            {
                lc.write_nibble_array(&mut light_scratch);
                let bytes: Box<[i8]> = light_scratch.iter().map(|&x| x as i8).collect();
                section_comp.put("SkyLight", NbtTag::ByteArray(bytes));
            }

            sections_list.push(NbtTag::Compound(section_comp));
        }
        root_compound.put_list("sections", sections_list);

        let mut block_ticks_list = Vec::new();
        for tick in self.block_ticks.to_vec() {
            let mut tick_comp = NbtCompound::new();
            tick_comp.put_int("x", tick.position.0.x);
            tick_comp.put_int("y", tick.position.0.y);
            tick_comp.put_int("z", tick.position.0.z);
            tick_comp.put_int("t", tick.delay);
            tick_comp.put_int("p", tick.priority as i32);
            tick_comp.put_string("i", tick.value.to_resource_location());
            block_ticks_list.push(NbtTag::Compound(tick_comp));
        }
        root_compound.put_list("block_ticks", block_ticks_list);

        let mut fluid_ticks_list = Vec::new();
        for tick in self.fluid_ticks.to_vec() {
            let mut tick_comp = NbtCompound::new();
            tick_comp.put_int("x", tick.position.0.x);
            tick_comp.put_int("y", tick.position.0.y);
            tick_comp.put_int("z", tick.position.0.z);
            tick_comp.put_int("t", tick.delay);
            tick_comp.put_int("p", tick.priority as i32);
            tick_comp.put_string("i", tick.value.to_resource_location());
            fluid_ticks_list.push(NbtTag::Compound(tick_comp));
        }
        root_compound.put_list("fluid_ticks", fluid_ticks_list);
        root_compound.put_list(
            "PostProcessing",
            self.post_processing_if_init().map_or_else(
                || PostProcessing::default().to_nbt(self.section.count),
                |pp| {
                    pp.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .to_nbt(self.section.count)
                },
            ),
        );

        let mut block_entities_list = Vec::new();
        for entity_comp in block_entities_nbt {
            block_entities_list.push(NbtTag::Compound(entity_comp));
        }
        root_compound.put_list("block_entities", block_entities_list);

        root_compound.put_bool("isLightOn", is_light_correct);
        root_compound.put_long(
            "InhabitedTime",
            self.inhabited_time.load(Ordering::Relaxed) as i64,
        );

        if let Some(custom_data) = self.custom_data_if_init() {
            let custom_data = custom_data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !custom_data.is_empty() {
                root_compound.put_compound("PumpkinCustomData", custom_data.clone());
            }
        }

        let nbt = pumpkin_nbt::Nbt::from(root_compound);
        nbt.write()
    }

    #[allow(clippy::too_many_lines)]
    pub fn internal_to_pump_bytes(&self) -> Bytes {
        let is_light_correct = self.light_populated.load(Ordering::Relaxed);
        // Match the NBT snapshot to the state snapshot in the native format too.
        let entities_guard = self
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let block_entities_nbt = entities_guard.values().cloned().collect::<Vec<_>>();

        let light_lock = self
            .light_engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let heightmap_lock = self
            .heightmap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let block_lock = self
            .section
            .block_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(entities_guard);
        let biome_lock = self
            .section
            .biome_sections
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let custom_data = self
            .custom_data_if_init()
            .map(|cd| cd.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        let preserved_tags = self
            .preserved_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let ws = heightmap_lock
            .world_surface
            .as_deref()
            .map(<[i64; ChunkHeightmaps::LONGS]>::as_slice);
        let mb = heightmap_lock
            .motion_blocking
            .as_deref()
            .map(<[i64; ChunkHeightmaps::LONGS]>::as_slice);
        let mbnl = heightmap_lock
            .motion_blocking_no_leaves
            .as_deref()
            .map(<[i64; ChunkHeightmaps::LONGS]>::as_slice);
        let has_custom = custom_data.as_deref().is_some_and(|cd| !cd.is_empty());
        let post_processing = self
            .post_processing_if_init()
            .map(|pp| pp.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        let has_post_processing = post_processing.as_deref().is_some_and(|pp| !pp.is_empty());
        let has_preserved = !preserved_tags.is_empty();

        let mut flags = u8::from(is_light_correct);
        if ws.is_some() {
            flags |= 1 << 1;
        }
        if mb.is_some() {
            flags |= 1 << 2;
        }
        if mbnl.is_some() {
            flags |= 1 << 3;
        }
        if has_custom {
            flags |= 1 << 4;
        }
        // Unmodeled Anvil root tags, so Anvil -> Pump -> Anvil keeps them.
        if has_preserved {
            flags |= 1 << 5;
        }

        if has_post_processing {
            flags |= 1 << 6;
        }

        let status_u8 = match self.status {
            ChunkStatus::Empty => 0,
            ChunkStatus::StructureStarts => 1,
            ChunkStatus::StructureReferences => 2,
            ChunkStatus::NoiseBiomes => 10,
            ChunkStatus::Biomes => 3,
            ChunkStatus::Terrain => 4,
            ChunkStatus::Features => 5,
            ChunkStatus::InitializeLight => 6,
            ChunkStatus::Light => 7,
            ChunkStatus::Spawn => 8,
            ChunkStatus::Full => 9,
        };

        let mut out = Vec::with_capacity(16 * 1024);
        let block_ticks = self.block_ticks.to_vec();
        let fluid_ticks = self.fluid_ticks.to_vec();
        let extended_delays = block_ticks
            .iter()
            .map(|tick| tick.delay)
            .chain(fluid_ticks.iter().map(|tick| tick.delay))
            .any(|delay| u8::try_from(delay).is_err());
        let chunk_version = if extended_delays { 2 } else { 1 };

        out.extend_from_slice(&pump::PUMP_CHUNK_MAGIC);
        out.put_u8(chunk_version);
        out.put_i32(WORLD_DATA_VERSION);
        out.put_i32(self.x);
        out.put_i32(self.z);
        out.put_i32(self.section.min_y);
        out.put_u8(status_u8);
        out.put_u8(flags);
        out.put_u64(self.inhabited_time.load(Ordering::Relaxed));

        for hm in [ws, mb, mbnl].into_iter().flatten() {
            for &val in hm {
                out.put_i64(val);
            }
        }

        out.put_u16(self.section.count as u16);
        for i in 0..self.section.count {
            block_lock[i].write_pump_binary(&mut out);
            biome_lock[i].write_pump_binary(&mut out);

            let bl = light_lock.block_light.get(i).filter(|lc| lc.is_full());
            let sl = light_lock.sky_light.get(i).filter(|lc| lc.is_full());
            let mut light_flags = 0u8;
            if bl.is_some() {
                light_flags |= 1;
            }
            if sl.is_some() {
                light_flags |= 2;
            }
            out.put_u8(light_flags);
            let mut light_scratch = [0u8; LightContainer::ARRAY_SIZE];
            if let Some(lc) = bl {
                lc.write_nibble_array(&mut light_scratch);
                out.extend_from_slice(&light_scratch);
            }
            if let Some(lc) = sl {
                lc.write_nibble_array(&mut light_scratch);
                out.extend_from_slice(&light_scratch);
            }
        }

        out.put_u32(block_ticks.len() as u32);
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

        out.put_u32(fluid_ticks.len() as u32);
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

        out.put_u32(block_entities_nbt.len() as u32);
        for entity_comp in block_entities_nbt {
            let bytes = pumpkin_nbt::Nbt::new(String::new(), entity_comp).write_unnamed();
            out.put_u32(bytes.len() as u32);
            out.extend_from_slice(&bytes);
        }

        if let Some(custom_data) = custom_data.as_deref().filter(|_| has_custom) {
            let bytes = pumpkin_nbt::Nbt::new(String::new(), custom_data.clone()).write_unnamed();
            out.put_u32(bytes.len() as u32);
            out.extend_from_slice(&bytes);
        }

        if has_preserved {
            let bytes =
                pumpkin_nbt::Nbt::new(String::new(), preserved_tags.clone()).write_unnamed();
            out.put_u32(bytes.len() as u32);
            out.extend_from_slice(&bytes);
        }

        if let Some(post_processing) = post_processing.as_deref().filter(|_| has_post_processing) {
            let mut data = NbtCompound::new();
            data.put_list("PostProcessing", post_processing.to_nbt(self.section.count));
            let bytes = pumpkin_nbt::Nbt::new(String::new(), data).write_unnamed();
            out.put_u32(bytes.len() as u32);
            out.extend_from_slice(&bytes);
        }

        out.into()
    }

    pub fn internal_from_pump_bytes(
        chunk_data: &[u8],
        position: Vector2<i32>,
    ) -> Result<Self, ChunkParsingError> {
        Self::decode_pump(chunk_data, position, false)
    }

    #[allow(clippy::too_many_lines)]
    fn decode_pump(
        chunk_data: &[u8],
        position: Vector2<i32>,
        exact: bool,
    ) -> Result<Self, ChunkParsingError> {
        const HEADER_MIN_LEN: usize = 4 + 1 + 4 + 4 + 4 + 4 + 1 + 1 + 8;
        const MAX_SECTIONS: usize = 256;
        const MAX_TICKS: usize = 65_536;
        const MAX_BLOCK_ENTITIES: usize = 65_536;

        if chunk_data.len() < HEADER_MIN_LEN || chunk_data[..4] != pump::PUMP_CHUNK_MAGIC {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid pump chunk header".into(),
            ));
        }

        let mut buf = &chunk_data[4..];
        let version = buf.get_u8();
        if !matches!(version, 1 | 2) {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Unsupported pump chunk version {version}"
            )));
        }

        let data_version = buf.get_i32();
        check_chunk_data_version(data_version)?;
        if data_version < WORLD_DATA_VERSION {
            // Pump payloads store raw numeric IDs tied to a single DataVersion.
            return Err(ChunkParsingError::UnsupportedDataVersion(data_version));
        }
        let x_pos = buf.get_i32();
        let z_pos = buf.get_i32();
        if x_pos != position.x || z_pos != position.y {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Expected data for chunk {},{} but got it for {},{}!",
                position.x, position.y, x_pos, z_pos,
            )));
        }

        let min_y = buf.get_i32();
        if exact && (min_y % 16 != 0 || i8::try_from(min_y / 16).is_err()) {
            return Err(inexact_chunk());
        }
        let status_u8 = buf.get_u8();
        let flags = buf.get_u8();
        let inhabited_time = buf.get_u64();

        let status = pump_terrain_status(status_u8).unwrap_or(ChunkStatus::Empty);
        let light_correct = (flags & 1) != 0;

        let read_heightmap =
            |buf: &mut &[u8],
             present: bool|
             -> Result<Option<Box<[i64; ChunkHeightmaps::LONGS]>>, ChunkParsingError> {
                if !present {
                    return Ok(None);
                }
                if buf.remaining() < ChunkHeightmaps::LONGS * 8 {
                    return Err(ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading heightmap".into(),
                    ));
                }
                let mut hm = Box::new([0i64; ChunkHeightmaps::LONGS]);
                for slot in &mut *hm {
                    *slot = buf.get_i64();
                }
                Ok(Some(hm))
            };

        let heightmaps = ChunkHeightmaps {
            world_surface: read_heightmap(&mut buf, (flags & (1 << 1)) != 0)?,
            motion_blocking: read_heightmap(&mut buf, (flags & (1 << 2)) != 0)?,
            motion_blocking_no_leaves: read_heightmap(&mut buf, (flags & (1 << 3)) != 0)?,
        };

        if buf.remaining() < 2 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading section count".into(),
            ));
        }
        let section_count = buf.get_u16() as usize;
        if section_count > MAX_SECTIONS {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Section count {section_count} exceeds maximum {MAX_SECTIONS}"
            )));
        }

        let mut removed = false;
        let mut block_palettes = Vec::with_capacity(section_count);
        let mut biome_palettes = Vec::with_capacity(section_count);
        let mut block_lights = Vec::with_capacity(section_count);
        let mut sky_lights = Vec::with_capacity(section_count);

        for _ in 0..section_count {
            block_palettes.push(BlockPalette::read_pump_binary_checked(
                &mut buf,
                &mut removed,
                exact,
            )?);
            biome_palettes.push(BiomePalette::read_pump_binary(&mut buf)?);

            if !buf.has_remaining() {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading section light flags".into(),
                ));
            }
            let light_flags = buf.get_u8();
            let block_light = if (light_flags & 1) != 0 {
                if buf.remaining() < LightContainer::ARRAY_SIZE {
                    return Err(ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading block light".into(),
                    ));
                }
                let light = LightContainer::from_bytes(&buf[..LightContainer::ARRAY_SIZE]);
                buf.advance(LightContainer::ARRAY_SIZE);
                light
            } else {
                LightContainer::Empty(0)
            };
            let sky_light = if (light_flags & 2) != 0 {
                if buf.remaining() < LightContainer::ARRAY_SIZE {
                    return Err(ChunkParsingError::ErrorDeserializingChunk(
                        "Unexpected EOF reading sky light".into(),
                    ));
                }
                let light = LightContainer::from_bytes(&buf[..LightContainer::ARRAY_SIZE]);
                buf.advance(LightContainer::ARRAY_SIZE);
                light
            } else {
                LightContainer::Empty(0)
            };
            block_lights.push(block_light);
            sky_lights.push(sky_light);
        }

        let (random_tick_sections, randomly_ticking_mask) =
            ChunkSections::build_random_tick_sections_cache(&block_palettes);
        let section = ChunkSections {
            count: block_palettes.len(),
            block_sections: RwLock::new(block_palettes.into_boxed_slice()),
            random_tick_sections: RwLock::new(random_tick_sections),
            randomly_ticking_mask,
            contact_hazard_known: std::sync::atomic::AtomicU64::new(0),
            contact_hazard_bits: std::sync::atomic::AtomicU64::new(0),
            biome_sections: RwLock::new(biome_palettes.into_boxed_slice()),
            min_y,
        };
        let light_engine = ChunkLight {
            block_light: block_lights.into_boxed_slice(),
            sky_light: sky_lights.into_boxed_slice(),
            pending_updates: LightUpdateSections::default(),
        };

        if buf.remaining() < 4 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading block tick count".into(),
            ));
        }
        let tick_bytes = if version == 1 { 16 } else { 19 };
        let block_tick_count = buf.get_u32() as usize;
        if block_tick_count > MAX_TICKS || buf.remaining() < block_tick_count * tick_bytes {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid block tick count".into(),
            ));
        }
        let mut block_ticks = Vec::with_capacity(block_tick_count);
        for _ in 0..block_tick_count {
            let x = buf.get_i32();
            let y = buf.get_i32();
            let z = buf.get_i32();
            let delay = if version == 1 {
                i32::from(buf.get_u8())
            } else {
                buf.get_i32()
            };
            let priority = i32::from(buf.get_i8());
            let raw_id = buf.get_u16();
            if let Ok(priority) = TickPriority::try_from(priority)
                && let Some(block_id) = BlockId::from_runtime_id(raw_id)
            {
                block_ticks.push(ScheduledTick {
                    delay,
                    priority,
                    position: BlockPos::new(x, y, z),
                    value: Block::from_id(block_id),
                });
            }
        }

        if buf.remaining() < 4 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading fluid tick count".into(),
            ));
        }
        let fluid_tick_count = buf.get_u32() as usize;
        if fluid_tick_count > MAX_TICKS || buf.remaining() < fluid_tick_count * tick_bytes {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid fluid tick count".into(),
            ));
        }
        let mut fluid_ticks = Vec::with_capacity(fluid_tick_count);
        for _ in 0..fluid_tick_count {
            let x = buf.get_i32();
            let y = buf.get_i32();
            let z = buf.get_i32();
            let delay = if version == 1 {
                i32::from(buf.get_u8())
            } else {
                buf.get_i32()
            };
            let priority = i32::from(buf.get_i8());
            let raw_id = buf.get_u16();
            if let Ok(priority) = TickPriority::try_from(priority)
                && let Some(fluid) = Fluid::from_id(raw_id)
            {
                fluid_ticks.push(ScheduledTick {
                    delay,
                    priority,
                    position: BlockPos::new(x, y, z),
                    value: fluid,
                });
            }
        }

        if buf.remaining() < 4 {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Unexpected EOF reading block entity count".into(),
            ));
        }
        let be_count = buf.get_u32() as usize;
        if be_count > MAX_BLOCK_ENTITIES {
            return Err(ChunkParsingError::ErrorDeserializingChunk(
                "Invalid block entity count".into(),
            ));
        }
        let mut block_entities = FxHashMap::default();
        for _ in 0..be_count {
            if buf.remaining() < 4 {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading block entity length".into(),
                ));
            }
            let len = buf.get_u32() as usize;
            if buf.remaining() < len {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading block entity payload".into(),
                ));
            }
            let mut cursor = std::io::Cursor::new(&buf[..len]);
            let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
            let nbt = pumpkin_nbt::Nbt::read_unnamed(&mut reader)
                .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?
                .root_tag;
            buf.advance(len);
            if let Some(x) = nbt.get_int("x")
                && let Some(y) = nbt.get_int("y")
                && let Some(z) = nbt.get_int("z")
            {
                let pos = BlockPos::new(x, y, z);
                if exact
                    && (pos.chunk_position() != position
                        || nbt.get_string("id").is_none()
                        || block_entities.contains_key(&pos)
                        || cursor.position() != len as u64)
                {
                    return Err(inexact_chunk());
                }
                block_entities.insert(pos, nbt);
            } else if exact {
                return Err(inexact_chunk());
            }
        }

        if removed {
            if exact {
                return Err(inexact_chunk());
            }
            discard_removed_block_entities(&section, &mut block_entities);
        }
        let read_nbt = |buf: &mut &[u8], what: &str| -> Result<NbtCompound, ChunkParsingError> {
            if buf.remaining() < 4 {
                return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                    "Unexpected EOF reading {what} length"
                )));
            }
            let len = buf.get_u32() as usize;
            if buf.remaining() < len {
                return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                    "Unexpected EOF reading {what} payload"
                )));
            }
            let mut cursor = std::io::Cursor::new(&buf[..len]);
            let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
            let nbt = pumpkin_nbt::Nbt::read_unnamed(&mut reader)
                .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?
                .root_tag;
            buf.advance(len);
            Ok(nbt)
        };

        let custom_data = if (flags & (1 << 4)) != 0 {
            read_nbt(&mut buf, "custom data")?
        } else {
            NbtCompound::default()
        };
        let preserved_tags = if (flags & (1 << 5)) != 0 {
            read_nbt(&mut buf, "preserved tags")?
        } else {
            NbtCompound::default()
        };

        let post_processing = if (flags & (1 << 6)) != 0 {
            if buf.remaining() < 4 {
                return Err(ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading post-processing length".into(),
                ));
            }
            let len = buf.get_u32() as usize;
            let payload = buf.get(..len).ok_or_else(|| {
                ChunkParsingError::ErrorDeserializingChunk(
                    "Unexpected EOF reading post-processing payload".into(),
                )
            })?;
            let mut cursor = std::io::Cursor::new(payload);
            let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(&mut cursor);
            let data = pumpkin_nbt::Nbt::read_unnamed(&mut reader)
                .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?
                .root_tag;
            PostProcessing::from_nbt(data.get_list("PostProcessing"), section.count)
        } else {
            PostProcessing::default()
        };

        let cold = Self::init_cold(post_processing, custom_data, std::sync::OnceLock::new());
        Ok(Self {
            section,
            heightmap: std::sync::Mutex::new(heightmaps),
            x: position.x,
            z: position.y,
            dirty: AtomicBool::new(removed),
            block_entity_snapshot_revision: AtomicU64::new(0),
            modified_since_gen: AtomicBool::new(true),
            block_ticks: ChunkTickScheduler::from_iter(block_ticks),
            fluid_ticks: ChunkTickScheduler::from_iter(fluid_ticks),
            pending_block_entities: std::sync::Mutex::new(block_entities),
            light_engine: std::sync::Mutex::new(light_engine),
            light_populated: AtomicBool::new(light_correct),
            status,
            blending_data: None,
            revision: AtomicU64::new(0),
            inhabited_time: AtomicU64::new(inhabited_time),
            preserved_tags: std::sync::Mutex::new(preserved_tags),
            cold,
        })
    }

    pub fn set_custom_data(&self, namespace: &str, key: &str, value: pumpkin_nbt::tag::NbtTag) {
        let mut custom_data = self
            .custom_data()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut namespace_data = custom_data
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                pumpkin_nbt::tag::NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        custom_data.child_tags.insert(
            namespace.into(),
            pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
        );
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn get_custom_data(&self, namespace: &str, key: &str) -> Option<pumpkin_nbt::tag::NbtTag> {
        let custom_data = self
            .custom_data_if_init()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        custom_data
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_custom_data(&self, namespace: &str, key: &str) {
        let Some(custom_data) = self.custom_data_if_init() else {
            return;
        };
        let mut custom_data = custom_data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some(pumpkin_nbt::tag::NbtTag::Compound(mut namespace_data)) =
            custom_data.child_tags.remove(namespace)
        else {
            return;
        };

        namespace_data.child_tags.remove(key);
        if !namespace_data.is_empty() {
            custom_data.child_tags.insert(
                namespace.into(),
                pumpkin_nbt::tag::NbtTag::Compound(namespace_data),
            );
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn has_custom_data(&self, namespace: &str, key: &str) -> bool {
        self.get_custom_data(namespace, key).is_some()
    }
}

impl PathFromLevelFolder for ChunkEntityData {
    #[inline]
    fn file_path(folder: &LevelFolder, file_name: &str) -> PathBuf {
        folder.entities_folder.join(file_name)
    }
}

impl Dirtiable for ChunkEntityData {
    #[inline]
    fn mark_dirty(&self, flag: bool) {
        self.dirty.store(flag, Ordering::Relaxed);
    }

    #[inline]
    fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }
}

impl SingleChunkDataSerializer for ChunkEntityData {
    #[inline]
    fn from_bytes(bytes: &Bytes, pos: Vector2<i32>) -> Result<Self, ChunkReadingError> {
        Self::internal_from_bytes(bytes, pos).map_err(ChunkReadingError::ParsingError)
    }

    #[inline]
    fn to_bytes(&self) -> Result<Bytes, ChunkSerializingError> {
        Ok(self.serialize_with(|_| ()).0)
    }

    #[inline]
    fn position(&self) -> (i32, i32) {
        (self.x, self.z)
    }
}

impl ChunkEntityData {
    fn internal_from_bytes(
        chunk_data: &[u8],
        position: Vector2<i32>,
    ) -> Result<Self, ChunkParsingError> {
        let is_named = chunk_data.len() >= 3
            && chunk_data[0] == 0x0a
            && chunk_data[1] == 0x00
            && chunk_data[2] == 0x00;
        let mut cursor = std::io::Cursor::new(chunk_data);
        let mut reader = pumpkin_nbt::deserializer::NbtReadHelperJava::new(
            pumpkin_nbt::deserializer::NbtStreamReader(&mut cursor),
        );
        let mut nbt = if is_named {
            pumpkin_nbt::Nbt::read(&mut reader)
        } else {
            pumpkin_nbt::Nbt::read_unnamed(&mut reader)
        }
        .map_err(|e| ChunkParsingError::ErrorDeserializingChunk(e.to_string()))?;
        // shortcut: an entity chunk without DataVersion is read as current, like before 26.4
        let data_version = nbt.get_int("DataVersion").unwrap_or(WORLD_DATA_VERSION);
        check_chunk_data_version(data_version)?;
        let upgraded = data_version < WORLD_DATA_VERSION
            && pumpkin_datafix::update_to_current(
                pumpkin_datafix::DataFixType::EntityChunk,
                &mut nbt.root_tag,
                data_version,
                &pumpkin_datafix::FixContext::default(),
            );

        let pos_array = match (nbt.get_int("Position-X"), nbt.get_int("Position-Z")) {
            (Some(x), Some(z)) => [x, z],
            _ => {
                if let Some(pumpkin_nbt::tag::NbtTag::IntArray(pos)) = nbt.get("Position") {
                    if pos.len() >= 2 {
                        [pos[0], pos[1]]
                    } else {
                        [0, 0]
                    }
                } else {
                    [0, 0]
                }
            }
        };

        if pos_array[0] != position.x || pos_array[1] != position.y {
            return Err(ChunkParsingError::ErrorDeserializingChunk(format!(
                "Expected data for entity chunk {},{} but got it for {},{}!",
                position.x, position.y, pos_array[0], pos_array[1],
            )));
        }

        let entities = match nbt.get("Entities") {
            Some(pumpkin_nbt::tag::NbtTag::List(list)) => list
                .iter()
                .filter_map(|t| match t {
                    pumpkin_nbt::tag::NbtTag::Compound(c) => Some(c.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };

        Ok(Self {
            x: position.x,
            z: position.y,
            data: std::sync::Mutex::new(entities),
            live: AtomicBool::new(false),
            dirty: AtomicBool::new(upgraded),
        })
    }

    pub(crate) fn serialize_with<T>(
        &self,
        inspect: impl FnOnce(&[NbtCompound]) -> T,
    ) -> (Bytes, T) {
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", WORLD_DATA_VERSION);
        root.put(
            "Position",
            pumpkin_nbt::tag::NbtTag::IntArray(vec![self.x, self.z]),
        );
        let (entities_tag, inspected) = {
            let records = self
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let inspected = inspect(&records);
            let tags = records
                .iter()
                .cloned()
                .map(pumpkin_nbt::tag::NbtTag::Compound)
                .collect();
            (tags, inspected)
        };
        root.put_list("Entities", entities_tag);
        (pumpkin_nbt::Nbt::from(root).write(), inspected)
    }
}

#[derive(Clone)]
pub struct ChunkSectionBiomes {
    pub(crate) data: Option<Box<[i64]>>,
    pub(crate) palette: Box<[u8]>,
}

#[derive(Clone)]
pub struct ChunkSectionBlockStates {
    pub(crate) data: Option<Box<[i64]>>,
    pub(crate) palette: Box<[BlockStateId]>,
}

#[derive(Debug, Clone)]
pub enum LightContainer {
    Empty(u8),
    Uniform(u8),
    Layered(Box<[u8]>),
    Full(Box<[u8; Self::ARRAY_SIZE]>),
}

const _: () = assert!(std::mem::size_of::<LightContainer>() <= 24);

static UNIFORM_LIGHT_BYTES: [[u8; LightContainer::ARRAY_SIZE]; 16] = {
    let mut levels = [[0; LightContainer::ARRAY_SIZE]; 16];
    let mut level = 0;
    while level < levels.len() {
        let nibble = level as u8;
        levels[level] = [nibble << 4 | nibble; LightContainer::ARRAY_SIZE];
        level += 1;
    }
    levels
};

impl LightContainer {
    pub const DIM: usize = 16;
    pub const ARRAY_SIZE: usize = Self::DIM * Self::DIM * Self::DIM / 2;

    #[must_use]
    pub fn new_empty(default: u8) -> Self {
        assert!(default <= 15, "Default value must be between 0 and 15");
        Self::Empty(default)
    }

    #[must_use]
    pub fn new(data: Box<[u8]>) -> Self {
        assert!(
            data.len() == Self::ARRAY_SIZE,
            "Data length must be {}",
            Self::ARRAY_SIZE
        );
        if let Some(level) = Self::uniform_level(&data) {
            return Self::Uniform(level);
        }
        if let Some(layered) = layered_light::try_encode(&data) {
            return Self::Layered(layered);
        }
        match Box::<[u8; Self::ARRAY_SIZE]>::try_from(data) {
            Ok(boxed) => Self::Full(boxed),
            Err(data) => Self::from_bytes(&data),
        }
    }

    fn from_bytes(data: &[u8]) -> Self {
        assert_eq!(
            data.len(),
            Self::ARRAY_SIZE,
            "Data length must be {}",
            Self::ARRAY_SIZE
        );
        if let Some(level) = Self::uniform_level(data) {
            return Self::Uniform(level);
        }
        if let Some(layered) = layered_light::try_encode(data) {
            return Self::Layered(layered);
        }
        let mut boxed = Box::new([0u8; Self::ARRAY_SIZE]);
        boxed.copy_from_slice(data);
        Self::Full(boxed)
    }

    fn uniform_level(data: &[u8]) -> Option<u8> {
        let level = data[0] & 15;
        let uniform = UNIFORM_LIGHT_BYTES[usize::from(level)].as_slice();
        (data == uniform).then_some(level)
    }

    #[must_use]
    pub fn new_filled(default: u8) -> Self {
        assert!(default <= 15, "Default value must be between 0 and 15");
        Self::Uniform(default)
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty(_))
    }

    #[must_use]
    pub const fn is_full(&self) -> bool {
        !matches!(self, Self::Empty(_))
    }

    pub fn write_nibble_array(&self, out: &mut [u8; Self::ARRAY_SIZE]) {
        match self {
            Self::Empty(level) | Self::Uniform(level) => {
                out.copy_from_slice(&UNIFORM_LIGHT_BYTES[usize::from(*level)]);
            }
            Self::Layered(data) => layered_light::decode(data, out),
            Self::Full(data) => out.copy_from_slice(data.as_slice()),
        }
    }

    #[must_use]
    pub fn to_nibble_vec(&self) -> Vec<u8> {
        match self {
            Self::Empty(level) | Self::Uniform(level) => {
                vec![(*level << 4) | *level; Self::ARRAY_SIZE]
            }
            Self::Full(data) => data.to_vec(),
            Self::Layered(data) => {
                let mut buf = vec![0u8; Self::ARRAY_SIZE];
                if let Ok(arr) = <&mut [u8; Self::ARRAY_SIZE]>::try_from(buf.as_mut_slice()) {
                    layered_light::decode(data, arr);
                }
                buf
            }
        }
    }

    #[must_use]
    pub fn has_intermediate_levels(&self) -> bool {
        match self {
            Self::Empty(val) | Self::Uniform(val) => *val != 0 && *val != 15,
            Self::Full(data) => data.iter().any(|&b| b != 0x00 && b != 0xFF),
            Self::Layered(data) => {
                let mut buf = [0u8; Self::ARRAY_SIZE];
                layered_light::decode(data, &mut buf);
                buf.iter().any(|&b| b != 0x00 && b != 0xFF)
            }
        }
    }

    pub fn compact_if_uniform(&mut self) {
        if let Self::Full(data) = self {
            if let Some(level) = Self::uniform_level(data.as_slice()) {
                *self = if level == 0 {
                    Self::Empty(0)
                } else {
                    Self::Uniform(level)
                };
            } else if let Some(layered) = layered_light::try_encode(data.as_slice()) {
                *self = Self::Layered(layered);
            }
        }
    }

    #[inline]
    #[must_use]
    pub fn is_all_zero(&self) -> bool {
        match self {
            Self::Empty(0) | Self::Uniform(0) => true,
            Self::Empty(_) | Self::Uniform(_) => false,
            Self::Layered(data) => data[..layered_light::HEADER_LEN].iter().all(|&b| b == 0),
            Self::Full(data) => data.iter().all(|&b| b == 0),
        }
    }

    #[inline]
    const fn index(x: usize, y: usize, z: usize) -> usize {
        ((y & 15) << 8) | ((z & 15) << 4) | (x & 15)
    }

    #[inline]
    #[must_use]
    pub const fn uniform_value(&self) -> Option<u8> {
        match self {
            Self::Empty(default) | Self::Uniform(default) => Some(*default),
            Self::Layered(_) | Self::Full(_) => None,
        }
    }

    #[inline]
    #[must_use]
    pub const fn get_nibble_raw(data: &[u8; Self::ARRAY_SIZE], idx: usize) -> u8 {
        (data[idx >> 1] >> ((idx & 1) << 2)) & 0x0F
    }

    #[inline]
    pub const fn set_nibble_raw(data: &mut [u8; Self::ARRAY_SIZE], idx: usize, value: u8) {
        let shift = (idx & 1) << 2;
        data[idx >> 1] = (data[idx >> 1] & !(0x0F << shift)) | ((value & 0x0F) << shift);
    }

    #[inline]
    #[must_use]
    pub fn get_by_index(&self, idx: usize) -> u8 {
        match self {
            Self::Empty(default) | Self::Uniform(default) => *default,
            Self::Layered(data) => layered_light::get_nibble(data, idx),
            Self::Full(data) => Self::get_nibble_raw(data, idx),
        }
    }

    #[inline]
    pub fn as_full_mut(&mut self) -> &mut [u8; Self::ARRAY_SIZE] {
        match self {
            Self::Full(data) => data,
            Self::Empty(default) | Self::Uniform(default) => {
                *self = Self::Full(Box::new(UNIFORM_LIGHT_BYTES[usize::from(*default)]));
                match self {
                    Self::Full(data) => data,
                    _ => unreachable!(),
                }
            }
            Self::Layered(data) => {
                let mut boxed = Box::new([0u8; Self::ARRAY_SIZE]);
                layered_light::decode(data, &mut boxed);
                *self = Self::Full(boxed);
                match self {
                    Self::Full(data) => data,
                    _ => unreachable!(),
                }
            }
        }
    }

    #[inline]
    #[must_use]
    pub fn get(&self, x: usize, y: usize, z: usize) -> u8 {
        self.get_by_index(Self::index(x, y, z))
    }

    #[inline]
    pub fn set(&mut self, x: usize, y: usize, z: usize, value: u8) {
        let index = Self::index(x, y, z);
        match self {
            Self::Full(data) => Self::set_nibble_raw(data, index, value),
            Self::Layered(data) => {
                if layered_light::get_nibble(data, index) == (value & 0x0F) {
                    return;
                }
                let mut boxed = Box::new([0u8; Self::ARRAY_SIZE]);
                layered_light::decode(data, &mut boxed);
                Self::set_nibble_raw(&mut boxed, index, value);
                *self = Self::Full(boxed);
            }
            Self::Empty(default) | Self::Uniform(default) => {
                if (value & 0x0F) != *default {
                    let mut boxed = Box::new(UNIFORM_LIGHT_BYTES[usize::from(*default)]);
                    Self::set_nibble_raw(&mut boxed, index, value);
                    *self = Self::Full(boxed);
                }
            }
        }
    }

    #[inline]
    pub fn set_column_y_range(
        &mut self,
        x: usize,
        z: usize,
        y_start: usize,
        y_end: usize,
        value: u8,
    ) {
        let y_end = y_end.min(16);
        if y_start >= y_end {
            return;
        }
        let target = value & 0x0F;
        if let Some(default) = self.uniform_value()
            && target == default
        {
            return;
        }
        let data = self.as_full_mut();
        let lx = x & 15;
        let lz = z & 15;
        let shift = 4 * (lx & 1);
        let mask = 0x0F << shift;
        let val = target << shift;
        let mut byte_idx = ((y_start << 8) | (lz << 4) | lx) >> 1;
        for _ in y_start..y_end {
            data[byte_idx] = (data[byte_idx] & !mask) | val;
            byte_idx += 128;
        }
    }

    #[inline]
    pub fn fill(&mut self, value: u8) {
        *self = Self::new_filled(value);
    }

    #[inline]
    /// Collapses a `Full` section to `Uniform` without paying layered-encoding cost.
    /// Used between generation stages where neighbor chunks may still mutate light.
    pub fn compact_uniform(&mut self) {
        if let Self::Full(bytes) = self
            && let Some(level) = Self::uniform_level(bytes.as_slice())
        {
            *self = Self::Uniform(level);
        }
    }

    pub fn compact(&mut self) {
        if let Self::Full(bytes) = self {
            if let Some(level) = Self::uniform_level(bytes.as_slice()) {
                *self = Self::Uniform(level);
            } else if let Some(layered) = layered_light::try_encode(bytes.as_slice()) {
                *self = Self::Layered(layered);
            }
        }
    }
}

impl Default for LightContainer {
    fn default() -> Self {
        Self::new_empty(15)
    }
}

#[cfg(test)]
mod terrain_info_tests {
    use super::*;

    fn inspect(root: NbtCompound) -> Option<TerrainInfo> {
        let data = pumpkin_nbt::Nbt::new(String::new(), root).write_unnamed();
        ChunkData::stored_info(&data, Vector2::new(-1, 32))
    }

    #[test]
    fn saved_fields_are_independent_and_coordinates_are_checked() {
        let mut root = NbtCompound::new();
        root.put_int("xPos", -1);
        root.put_int("zPos", 32);
        root.put_string("Status", "minecraft:full".into());
        let mut info = TerrainInfo {
            status: ChunkStatus::Full,
            current_version: false,
            source: TerrainSource::Nbt {
                has_light_tag: false,
                positive_last_update: false,
            },
        };
        assert_eq!(inspect(root.clone()), Some(info));
        root.put_int("LastUpdate", 17);
        root.put_int("DataVersion", WORLD_DATA_VERSION - 1);
        assert_eq!(inspect(root.clone()), Some(info));
        root.put_bool("isLightOn", false);
        info.source = TerrainSource::Nbt {
            has_light_tag: true,
            positive_last_update: false,
        };
        for tick in [-1, 0] {
            root.put_long("LastUpdate", tick);
            assert_eq!(inspect(root.clone()), Some(info));
        }
        root.put_long("LastUpdate", 17);
        info.source = TerrainSource::Nbt {
            has_light_tag: true,
            positive_last_update: true,
        };
        assert_eq!(inspect(root.clone()), Some(info));
        info.current_version = true;
        for version in [WORLD_DATA_VERSION, WORLD_DATA_VERSION + 1] {
            root.put_int("DataVersion", version);
            assert_eq!(inspect(root.clone()), Some(info));
        }
        root.child_tags.remove("Status");
        root.put_string("status", "full".into());
        assert_eq!(inspect(root.clone()), Some(info));
        root.put_int("xPos", 1);
        assert_eq!(inspect(root.clone()), None);
        root.put_int("xPos", -1);
        root.put_int("zPos", -32);
        assert_eq!(inspect(root), None);
    }

    #[test]
    fn pump_headers_keep_native_provenance_and_both_tick_encodings() {
        let chunk = ChunkData::empty(-1, 32);
        let mut bytes = chunk.internal_to_pump_bytes().to_vec();
        let pos = Vector2::new(-1, 32);
        for version in [1, 2] {
            bytes[4] = version;
            assert_eq!(
                ChunkData::stored_info(&bytes, pos),
                Some(TerrainInfo {
                    status: ChunkStatus::Full,
                    current_version: true,
                    source: TerrainSource::Pump,
                })
            );
            assert_eq!(ChunkData::stored_info(&bytes, Vector2::new(0, 32)), None);
            assert_eq!(ChunkData::stored_info(&bytes[..30], pos), None);
        }
        bytes[4] = 3;
        assert_eq!(ChunkData::stored_info(&bytes, pos), None);
    }
}
