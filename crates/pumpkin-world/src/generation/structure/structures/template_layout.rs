use std::sync::{Arc, Mutex};

use pumpkin_data::{Mirror, Rotation, structure_registry::TemplateLayout};
use pumpkin_util::{math::position::BlockPos, random::RandomImpl};
use serde::Deserialize;

use super::{
    StructureGeneratorContext, StructurePiece, StructurePiecesCollector, StructurePosition,
    jigsaw::{
        JigsawProjection, PoolElement, PoolElementKind, PoolElementStructurePiece, ProcessorListRef,
    },
    jigsaw_placement::{LiquidSettings, MAX_TOTAL_STRUCTURE_RANGE},
};
use crate::generation::structure::{piece::StructurePieceType, template::get_template};

pub const TYPE_ID: &str = "moddedmc:template_layout";
const MAX_PIECES: usize = 64;
// A structure start is referenced by chunks up to eight chunks away.
const MAX_RADIUS: i32 = MAX_TOTAL_STRUCTURE_RANGE - 1;

pub fn parse(value: &serde_json::Value) -> Result<TemplateLayout, String> {
    let config = TemplateLayout::deserialize(value).map_err(|error| error.to_string())?;
    if !(1..=MAX_PIECES).contains(&config.pieces.len()) {
        return Err(format!(
            "layout requires between 1 and {MAX_PIECES} templates"
        ));
    }
    if config.pieces.iter().any(|piece| {
        piece
            .offset
            .iter()
            .any(|&axis| !(-MAX_RADIUS..=MAX_RADIUS).contains(&axis))
    }) {
        return Err(format!("layout offsets must be within {MAX_RADIUS} blocks"));
    }
    Ok(config)
}

pub fn generate(
    layout: &TemplateLayout,
    mut context: StructureGeneratorContext<'_>,
    valid_biome: impl FnOnce(BlockPos) -> bool,
) -> Option<StructurePosition> {
    let x = context.chunk_x * 16;
    let z = context.chunk_z * 16;
    let highest_y = context.min_y + i32::from(context.height.checked_sub(1)?);
    if !(context.min_y..=highest_y).contains(&layout.y) {
        return None;
    }
    let start_pos = BlockPos::new(x + 8, layout.y, z + 8);
    if !valid_biome(start_pos) {
        return None;
    }
    let rotation = Rotation::from_index(context.random.next_bounded_i32(4) as u8);
    let mut collector = StructurePiecesCollector::new();
    for descriptor in &layout.pieces {
        let template = get_template(&descriptor.template)?;
        let [dx, dy, dz] = descriptor.offset;
        let (dx, dz) = rotation.rotate_offset(dx, dz);
        let pos = BlockPos::new(x + dx, layout.y.checked_add(dy)?, z + dz);
        if !(context.min_y..=highest_y).contains(&pos.0.y) {
            return None;
        }
        let element = PoolElement {
            weight: 1,
            projection: JigsawProjection::Rigid,
            placement: None,
            kind: PoolElementKind::Single {
                template: descriptor.template.clone(),
                resolved_template: Some(template),
                processors: descriptor
                    .processors
                    .as_ref()
                    .map_or(ProcessorListRef::Empty, |name| {
                        ProcessorListRef::Named(name.clone())
                    }),
                legacy: false,
            },
        };
        let bounds = element.get_bounding_box(pos, rotation);
        if bounds.min.x < x - MAX_RADIUS
            || bounds.max.x > x + MAX_RADIUS
            || bounds.min.z < z - MAX_RADIUS
            || bounds.max.z > z + MAX_RADIUS
            || bounds.min.y < context.min_y
            || bounds.max.y > highest_y
        {
            return None;
        }
        collector.add_piece(Box::new(PoolElementStructurePiece {
            piece: StructurePiece::new(StructurePieceType::Jigsaw, bounds, 0),
            element: Arc::new(element),
            pos,
            rotation,
            mirror: Mirror::None,
            jigsaw_blocks: Vec::new(),
            junctions: Vec::new(),
            ground_level_delta: 0,
            liquid_settings: LiquidSettings::IgnoreWaterlogDone,
            projection: JigsawProjection::Rigid,
        }));
    }
    Some(StructurePosition {
        start_pos,
        collector: Arc::new(Mutex::new(collector)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation::structure::structures::{HeightSampler, create_chunk_random};

    struct Surface;

    impl HeightSampler for Surface {
        fn estimate_height(&mut self, _: i32, _: i32) -> i32 {
            127
        }
    }

    #[test]
    fn rotates_template_offsets_and_keeps_their_distinct_heights() -> Result<(), &'static str> {
        let layout = parse(&serde_json::json!({
            "y": 90,
            "pieces": [
                {"template": "minecraft:igloo/top", "offset": [0, 0, 0]},
                {"template": "minecraft:igloo/top", "offset": [20, -12, -4]}
            ]
        }))
        .map_err(|_| "layout parsing failed")?;
        let mut surface = Surface;
        let context = StructureGeneratorContext {
            seed: 0,
            chunk_x: 0,
            chunk_z: 0,
            random: create_chunk_random(0, 0, 0),
            sea_level: 63,
            min_y: -64,
            height: 384,
            height_sampler: Some(&mut surface),
            structure_key: None,
        };
        let start = generate(&layout, context, |pos| pos == BlockPos::new(8, 90, 8))
            .ok_or("layout did not generate")?;
        let pieces = start.collector.lock().map_err(|_| "collector poisoned")?;
        let anchors = pieces
            .pieces
            .iter()
            .map(|piece| {
                piece
                    .as_any()
                    .downcast_ref::<PoolElementStructurePiece>()
                    .map(|pool_piece| (pool_piece.pos, pool_piece.rotation))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or("unexpected piece type")?;
        // The first bounded draw from Java's seed zero is 2 (180 degrees).
        assert_eq!(
            anchors,
            [
                (BlockPos::new(0, 90, 0), Rotation::Rotate180),
                (BlockPos::new(-20, 78, 4), Rotation::Rotate180),
            ]
        );
        Ok(())
    }
}
