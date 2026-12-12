//! Piece-local chests placed after terrain alignment and before construction.
use std::sync::OnceLock;

use pumpkin_util::{math::block_box::BlockBox, random::RandomGenerator};

use super::{
    piece::StructurePieceType,
    structures::{StructurePiece, swamp_hut},
};
use crate::ProtoChunk;

#[derive(Debug)]
pub struct PieceChest {
    piece: StructurePieceType,
    local: [i32; 3],
    loot_table: String,
}

impl PieceChest {
    /// Only pieces with a placement hook and a known local footprint are accepted.
    #[must_use]
    pub fn new(piece: &str, local: [i32; 3], loot_table: String) -> Option<Self> {
        let (piece, size) = match piece {
            "minecraft:swamp_hut" => (
                StructurePieceType::SwampHut,
                [swamp_hut::WIDTH, swamp_hut::HEIGHT, swamp_hut::DEPTH],
            ),
            _ => return None,
        };
        if !local
            .into_iter()
            .zip(size)
            .all(|(v, limit)| (0..limit).contains(&v))
        {
            return None;
        }
        Some(Self {
            piece,
            local,
            loot_table,
        })
    }

    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.piece == other.piece && self.local == other.local
    }
}

static CHESTS: OnceLock<Vec<PieceChest>> = OnceLock::new();

/// Freeze the ordered declarations before world generation starts.
pub fn install(chests: Vec<PieceChest>) -> Result<(), &'static str> {
    for (i, chest) in chests.iter().enumerate() {
        if chests[..i].iter().any(|previous| previous.overlaps(chest)) {
            return Err("duplicate piece chest position");
        }
    }
    CHESTS
        .set(chests)
        .map_err(|_| "piece chests already installed")
}

impl StructurePiece {
    pub(super) fn place_registered_chests(
        &self,
        chunk: &mut ProtoChunk,
        chunk_box: &BlockBox,
        random: &mut RandomGenerator,
    ) {
        let Some(chests) = CHESTS.get() else { return };
        for chest in chests.iter().filter(|chest| chest.piece == self.r#type) {
            let [x, y, z] = chest.local;
            // add_chest checks the owning chunk and existing chest before drawing a seed.
            self.add_chest(chunk, chunk_box, random, x, y, z, &chest.loot_table);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PieceChest;

    #[test]
    fn validate_before_rotating_the_piece() {
        let hut = |pos| PieceChest::new("minecraft:swamp_hut", pos, "test:chest".into());
        assert!(hut([6, 6, 8]).is_some());
        for outside in [[7, 2, 6], [2, 7, 6], [2, 2, 9], [-1, 2, 6]] {
            assert!(hut(outside).is_none());
        }
        assert!(PieceChest::new("minecraft:unknown", [0; 3], "test:chest".into()).is_none());
    }
}
