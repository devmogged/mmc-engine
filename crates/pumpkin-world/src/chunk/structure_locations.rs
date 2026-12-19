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

fn includes(row: &NbtCompound, custom: bool, pos: &BlockPos) -> bool {
    if custom && row.get_bool("location_resolved") != Some(true) {
        // An old procedural row can describe the pre-alignment height. Do not guess.
        return false;
    }
    let Some(original) = row.get_int_array("boxes").and_then(|boxes| boxes.get(6..)) else {
        return false;
    };
    let pieces = if custom && row.get("location_pieces").is_some() {
        let Some(resolved) = row.get_int_array("location_pieces") else {
            return false;
        };
        resolved
    } else {
        original
    };
    let (bounds, incomplete) = pieces.as_chunks::<6>();
    !bounds.is_empty()
        && incomplete.is_empty()
        && bounds.iter().any(|b| {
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
        for malformed in [vec![], vec![0, -12, 0, 2, -8]] {
            row.put("location_pieces", NbtTag::IntArray(malformed));
            assert!(!includes(&row, true, &written));
        }
    }
}
