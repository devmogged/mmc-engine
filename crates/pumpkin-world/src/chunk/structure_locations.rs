//! Exact piece geometry of starts referenced by a loaded chunk. Spawn overrides use
//! their own filtered cache; advancement discovery must not infer membership from it.
use pumpkin_data::structures::StructureKeys;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;

use super::{ChunkData, STRUCTURE_BOUNDS_TAG};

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

fn includes(row: &NbtCompound, custom: bool, pos: &BlockPos) -> bool {
    if custom && row.get_bool("location_resolved") != Some(true) {
        // An old procedural row can describe the pre-alignment height. Do not guess.
        return false;
    }
    let Some((_, original)) = row
        .get_int_array("boxes")
        .and_then(boxes)
        .and_then(<[_]>::split_first)
    else {
        return false;
    };
    if original.is_empty() {
        return false;
    }
    let pieces = if custom && row.get("location_pieces").is_some() {
        let Some(resolved) = row.get_int_array("location_pieces").and_then(boxes) else {
            return false;
        };
        resolved
    } else {
        original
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
    use pumpkin_nbt::tag::NbtTag;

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
