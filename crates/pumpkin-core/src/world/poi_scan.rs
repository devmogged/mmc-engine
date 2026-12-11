use pumpkin_data::poi_type::PoiType;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::chunk::ChunkData;
use pumpkin_world::chunk::palette::BlockPalette;
use pumpkin_world::poi::SectionPos;

pub(crate) const MAX_CHUNKS_PER_TICK: usize = 8;

fn collect_section_palette(
    palette: &BlockPalette,
    chunk_x: i32,
    section_y: i32,
    chunk_z: i32,
) -> Vec<(BlockPos, PoiType)> {
    if !palette.contains_matching(|state| {
        state.is_vanilla() && PoiType::from_state_id(state.as_u16()).is_some()
    }) {
        return Vec::new();
    }
    let mut found = Vec::new();
    for y in 0..BlockPalette::SIZE {
        for z in 0..BlockPalette::SIZE {
            for x in 0..BlockPalette::SIZE {
                let state = palette.get(x, y, z);
                if state.is_vanilla()
                    && let Some(poi_type) = PoiType::from_state_id(state.as_u16())
                {
                    found.push((
                        BlockPos(Vector3::new(
                            chunk_x * BlockPalette::SIZE as i32 + x as i32,
                            section_y * BlockPalette::SIZE as i32 + y as i32,
                            chunk_z * BlockPalette::SIZE as i32 + z as i32,
                        )),
                        poi_type,
                    ));
                }
            }
        }
    }
    found
}

pub(crate) fn collect_chunk_sections(
    chunk: &ChunkData,
) -> Vec<(SectionPos, Vec<(BlockPos, PoiType)>)> {
    let mut sections = Vec::new();
    let palettes = chunk
        .section
        .block_sections
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let base_y = chunk.section.min_y / 16;
    for (index, palette) in palettes.iter().enumerate() {
        let section_y = base_y + index as i32;
        let found = collect_section_palette(palette, chunk.x, section_y, chunk.z);
        sections.push((SectionPos::new(chunk.x, section_y, chunk.z), found));
    }
    sections
}
