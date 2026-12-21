//! Exact placed piece geometry of starts referenced by a loaded chunk. Only
//! structures that register spawn overrides enter the separate spawn cache.
use pumpkin_data::structures::StructureKeys;
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::math::{block_box::BlockBox, position::BlockPos};

use super::{ChunkData, ChunkStructureBounds, STRUCTURE_BOUNDS_TAG, caches_spawn_bounds};

impl ChunkData {
    /// Verified structure IDs whose saved pieces contain the actual block position.
    /// Never regenerates a chunk or treats its aggregate bounding box as a piece.
    #[must_use]
    pub fn structures_at_block(&self, pos: &BlockPos) -> Vec<&'static str> {
        if (self.x, self.z) != (pos.0.x >> 4, pos.0.z >> 4) {
            return Vec::new();
        }
        let saved = self
            .preserved_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ids = Vec::new();
        if let Some(rows) = saved.get_list(STRUCTURE_BOUNDS_TAG) {
            for row in rows {
                let Some(row) = row.extract_compound() else {
                    continue;
                };
                let Some(key) = row.get_string("id").and_then(StructureKeys::from_name) else {
                    continue;
                };
                if includes(row, matches!(key, StructureKeys::Custom(_)), pos)
                    && !ids.contains(&key.to_name())
                {
                    ids.push(key.to_name());
                }
            }
        }
        ids
    }

    pub(crate) fn extend_saved_custom_spawn_bounds(&self, bounds: &mut Vec<ChunkStructureBounds>) {
        let saved = self
            .preserved_tags
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rows) = saved.get_list(STRUCTURE_BOUNDS_TAG) {
            ChunkStructureBounds::extend_resolved_custom(bounds, self.x, self.z, rows);
        }
    }
}

impl ChunkStructureBounds {
    // Fresh promotion and cold opening read the same resolved rows. Re-running
    // the start generator cannot know whether or where a native handler placed.
    pub(crate) fn extend_resolved_custom(
        bounds: &mut Vec<Self>,
        chunk_x: i32,
        chunk_z: i32,
        rows: &[NbtTag],
    ) {
        for row in rows.iter().filter_map(NbtTag::extract_compound) {
            let Some(structure @ StructureKeys::Custom(_)) =
                row.get_string("id").and_then(StructureKeys::from_name)
            else {
                continue;
            };
            if !caches_spawn_bounds(structure) {
                continue;
            }
            if let Some((bounding_box, pieces)) = custom_spawn_geometry(row, chunk_x, chunk_z) {
                bounds.push(Self {
                    structure,
                    bounding_box,
                    pieces,
                });
            }
        }
    }
}

fn custom_spawn_geometry(
    row: &NbtCompound,
    chunk_x: i32,
    chunk_z: i32,
) -> Option<(BlockBox, Box<[BlockBox]>)> {
    let (scheduled, pieces) = location_geometry(row, true)?;
    let from_coordinates = |&[min_x, min_y, min_z, max_x, max_y, max_z]: &[i32; 6]| {
        BlockBox::new(min_x, min_y, min_z, max_x, max_y, max_z)
    };
    let min_x = crate::generation::positions::chunk_pos::start_block_x(chunk_x);
    let min_z = crate::generation::positions::chunk_pos::start_block_z(chunk_z);
    let pieces: Box<[BlockBox]> = pieces
        .iter()
        .filter(|b| b[3] >= min_x && b[0] <= min_x + 15 && b[5] >= min_z && b[2] <= min_z + 15)
        .map(from_coordinates)
        .collect();
    (!pieces.is_empty()).then(|| (from_coordinates(scheduled), pieces))
}

fn boxes(raw: &[i32]) -> Option<&[[i32; 6]]> {
    let (boxes, remainder) = raw.as_chunks::<6>();
    (remainder.is_empty()
        && !boxes.is_empty()
        && boxes
            .iter()
            .all(|b| b[0] <= b[3] && b[1] <= b[4] && b[2] <= b[5]))
    .then_some(boxes)
}

type LocationGeometry<'a> = (&'a [i32; 6], &'a [[i32; 6]]);

fn location_geometry(row: &NbtCompound, custom: bool) -> Option<LocationGeometry<'_>> {
    if custom && row.get_bool("location_resolved") != Some(true) {
        // An old procedural row can describe the pre-alignment height. Do not guess.
        return None;
    }
    let (scheduled, original) = row.get_int_array("boxes").and_then(boxes)?.split_first()?;
    if original.is_empty() {
        return None;
    }
    let pieces = if custom && row.get("location_pieces").is_some() {
        row.get_int_array("location_pieces").and_then(boxes)?
    } else {
        original
    };
    Some((scheduled, pieces))
}

fn includes(row: &NbtCompound, custom: bool, pos: &BlockPos) -> bool {
    let Some((_, pieces)) = location_geometry(row, custom) else {
        return false;
    };
    pieces.iter().any(|b| {
        (b[0]..=b[3]).contains(&pos.0.x)
            && (b[1]..=b[4]).contains(&pos.0.y)
            && (b[2]..=b[5]).contains(&pos.0.z)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shifted_ruin_admits_its_dark_water_cell_not_the_stale_ceiling_or_neighbor() {
        // Seed 12345, original Abyssal Ruin at (3440, 2400).
        // The wild dark column at (3446, -54, 2400) has Muck as its floor.
        let scheduled = [3440, -49, 2400, 3447, -33, 2407];
        let placed = [3440, -56, 2400, 3447, -40, 2407];
        let mut row = NbtCompound::new();
        row.put("boxes", NbtTag::IntArray([scheduled, scheduled].concat()));
        assert!(custom_spawn_geometry(&row, 215, 150).is_none());

        row.put_bool("location_resolved", true);
        row.put("location_pieces", NbtTag::IntArray(placed.to_vec()));
        let (bounds, pieces) = custom_spawn_geometry(&row, 215, 150).unwrap();
        let wet = BlockPos::new(3446, -54, 2400);
        let stale = BlockPos::new(3446, -33, 2400);
        assert!(!bounds.contains_pos(&wet.0));
        assert!(pieces[0].contains_pos(&wet.0));
        assert!(bounds.contains_pos(&stale.0));
        assert!(!pieces[0].contains_pos(&stale.0));
        assert!(custom_spawn_geometry(&row, 216, 150).is_none());
        assert!(custom_spawn_geometry(&row, 215, 149).is_none());

        // An explicitly declined native piece had no placement; an unrelated
        // vanilla piece retains its original (never the custom) geometry.
        row.put("location_pieces", NbtTag::IntArray(Vec::new()));
        assert!(custom_spawn_geometry(&row, 215, 150).is_none());
        assert!(includes(&row, false, &stale));
        assert!(!includes(&row, false, &wet));
    }

    #[test]
    fn vanilla_fortress_keeps_its_full_box_and_selects_local_pieces() {
        use crate::generation::structure::{
            piece::StructurePieceType::NetherFortressBridge,
            structures::{StructurePiece, StructurePiecesCollector},
        };

        let bridge = BlockBox::new(0, 50, 3, 12, 57, 9);
        let farther_bridge = BlockBox::new(18, 50, 3, 25, 57, 9);
        let mut collector = StructurePiecesCollector::new();
        collector.add_piece(Box::new(StructurePiece::new(
            NetherFortressBridge,
            bridge,
            0,
        )));
        collector.add_piece(Box::new(StructurePiece::new(
            NetherFortressBridge,
            farther_bridge,
            0,
        )));
        let collector = std::sync::Mutex::new(collector);
        let bounds = ChunkStructureBounds::from_vanilla_collectors(
            0,
            0,
            [(StructureKeys::Fortress, &collector)],
        );
        assert_eq!(bounds.len(), 1);
        assert_eq!(bounds[0].structure, StructureKeys::Fortress);
        // Vanilla's separate fortress-brick rule still sees the full gap.
        assert!(
            bounds[0]
                .bounding_box
                .contains_pos(&BlockPos::new(15, 52, 6).0)
        );
        assert_eq!(&*bounds[0].pieces, &[bridge]);
    }

    #[test]
    fn location_checks_actual_pieces_not_aggregate_or_stale_scheduling_height() {
        let mut row = NbtCompound::new();
        row.put(
            "boxes",
            NbtTag::IntArray(vec![
                0, 1, 0, 15, 5, 15, 0, 1, 0, 2, 5, 2, 12, 1, 12, 15, 5, 15,
            ]),
        );
        let written = BlockPos::new(1, -11, 1);
        let scheduled = BlockPos::new(1, 3, 1);
        let gap = BlockPos::new(8, 3, 8);
        assert!(!includes(&row, true, &scheduled));
        assert!(includes(&row, false, &scheduled));
        assert!(!includes(&row, false, &gap));
        row.put_bool("location_resolved", true);
        row.put(
            "location_pieces",
            NbtTag::IntArray(vec![0, -12, 0, 2, -8, 2]),
        );
        assert!(includes(&row, true, &written));
        assert!(!includes(&row, true, &scheduled));
        for malformed in [
            vec![0; 6],
            vec![0; 13],
            vec![1, 2, 3, 0, 2, 3, 1, 2, 3, 1, 2, 3],
        ] {
            let mut invalid_start = row.clone();
            invalid_start.put("boxes", NbtTag::IntArray(malformed));
            assert!(!includes(&invalid_start, true, &written));
        }
        for malformed in [
            vec![],
            vec![0, -12, 0, 2, -8],
            vec![0, -12, 0, 2, -8, 2, 5, 0, 0, 4, 0, 0],
        ] {
            row.put("location_pieces", NbtTag::IntArray(malformed));
            assert!(!includes(&row, true, &written));
        }
    }
}
