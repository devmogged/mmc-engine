//! Save-only view of explicitly ordered, transient bed occupations.
//! A missing entry is native terrain. Nothing in this table is decoded from game data.
use super::{ChunkData, palette::BlockPalette};
use pumpkin_data::{
    BlockState, BlockStateId,
    block_properties::WhiteBedLikeProperties,
    tag::{Block as BlockTag, Taggable},
};
use pumpkin_util::math::position::BlockPos;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    sync::{Mutex, OnceLock, atomic::Ordering},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Write {
    Native,
    Acquire,
    EndOrOrdinary,
}

impl Write {
    pub(super) fn permits(self, old: BlockStateId, new: BlockStateId) -> bool {
        if self != Self::Acquire {
            return true;
        }
        let (block, _) = BlockState::from_id_with_block(old);
        if !block.has_tag(&BlockTag::MINECRAFT_BEDS) {
            return false;
        }
        let mut props = WhiteBedLikeProperties::from_state_id(old);
        if props.occupied {
            return false;
        }
        props.occupied = true;
        props.to_state_id(block) == new
    }
}

type States = (BlockStateId, BlockStateId);
type Cells = BTreeMap<usize, States>;
const WIDTH: usize = BlockPalette::SIZE;
const VOLUME: usize = WIDTH * WIDTH * WIDTH;

#[derive(Default)]
pub(super) struct SaveBeds(OnceLock<Box<Mutex<Cells>>>);

const fn index(x: usize, y: usize, z: usize) -> usize {
    (y * WIDTH + z) * WIDTH + x
}

impl SaveBeds {
    /// Caller holds the terrain write lock, or the pending-record lock while actually
    /// retiring the live object. A duplicate ordinary state write isn't a replacement.
    pub(super) fn write(
        &self,
        key: usize,
        mode: Write,
        old: BlockStateId,
        new: BlockStateId,
    ) -> bool {
        match mode {
            Write::Acquire => {
                self.0
                    .get_or_init(Box::default)
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(key, (new, old))
                    != Some((new, old))
            }
            Write::Native if old == new => false,
            _ => self.remove(key),
        }
    }

    pub(super) const fn key(x: usize, y: usize, z: usize) -> usize {
        index(x, y, z)
    }

    fn remove(&self, key: usize) -> bool {
        self.0.get().is_some_and(|rows| {
            rows.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key)
                .is_some()
        })
    }

    /// Both terrain encoders already hold the same pending-record and block-section guards.
    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot(self.0.get().map_or_else(Cells::new, |rows| {
            rows.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }))
    }
}

pub(super) struct Snapshot(Cells);
impl Snapshot {
    pub(super) fn palette<'a>(
        &self,
        section: usize,
        original: &'a BlockPalette,
    ) -> Cow<'a, BlockPalette> {
        let mut result = Cow::Borrowed(original);
        for (&key, &(occupied, free)) in self.0.range(section * VOLUME..(section + 1) * VOLUME) {
            let cell = key % VOLUME;
            let (x, y, z) = (cell % WIDTH, cell / (WIDTH * WIDTH), cell / WIDTH % WIDTH);
            if original.get(x, y, z) == occupied {
                result.to_mut().set(x, y, z, free);
            }
        }
        result
    }
}

impl ChunkData {
    /// Called only under the saved block-entity lock when an actual object is removed or
    /// replaced, even by one with the same color and occupied state. No live cell is written.
    pub fn retire_ordered_bed_save_identity(&self, position: &BlockPos) {
        let rel = position.chunk_relative_position();
        if let Ok(y) = usize::try_from(rel.y - self.section.min_y)
            && self
                .section
                .save_beds
                .remove(index(rel.x as usize, y, rel.z as usize))
        {
            self.revision.fetch_add(1, Ordering::Release);
            self.modified_since_gen.store(true, Ordering::Relaxed);
            self.dirty.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::{Block, block_properties::BedPart};
    use pumpkin_util::math::vector2::Vector2;

    fn states(part: BedPart) -> (BlockStateId, BlockStateId) {
        let block = &Block::BLUE_BED;
        let mut p = WhiteBedLikeProperties::from_state_id(block.default_state.id);
        p.part = part;
        p.occupied = false;
        let free = p.to_state_id(block);
        p.occupied = true;
        (free, p.to_state_id(block))
    }

    fn roundtrip(chunk: &ChunkData, expected: &[(usize, i32, usize, BlockStateId)]) {
        for bytes in [
            chunk.internal_to_bytes(),
            chunk.internal_to_pump_bytes(),
            chunk
                .to_pump_v4()
                .expect("ordered beds serialize in PUMP v4"),
        ] {
            let loaded = ChunkData::internal_from_bytes(&bytes, Vector2::new(0, 0)).unwrap();
            for &(x, y, z, expected) in expected {
                assert_eq!(loaded.section.get_block_absolute_y(x, y, z), Some(expected));
            }
            assert!(loaded.section.save_beds.snapshot().0.is_empty());
        }
    }

    #[test]
    fn serializers_project_only_current_ordered_occupancy_and_never_mutate_live_cells() {
        let chunk = ChunkData::empty(0, 0);
        let (fh, oh) = states(BedPart::Head);
        let (ff, of) = states(BedPart::Foot);
        chunk.set_block_absolute_y(3, 72, 5, fh);
        chunk.set_block_absolute_y(3, 72, 6, ff);
        chunk.set_block_absolute_y(8, 72, 5, oh);
        chunk.set_block_absolute_y(8, 72, 6, of);
        assert_eq!(
            chunk.set_bed_half_state_if([3, 5], 72, oh, true, |s| s == fh),
            Some(fh)
        );
        assert_eq!(
            chunk.set_bed_half_state_if([3, 6], 72, of, true, |s| s == ff),
            Some(ff)
        );
        roundtrip(
            &chunk,
            &[
                (3, 72, 5, fh),
                (3, 72, 6, ff),
                (8, 72, 5, oh),
                (8, 72, 6, of),
            ],
        );
        assert_eq!(chunk.section.get_block_absolute_y(3, 72, 5), Some(oh));
        assert_eq!(chunk.section.get_block_absolute_y(3, 72, 6), Some(of));

        // A no-op ordinary write does not change the current object/owner. Refused calls
        // must not invalidate someone else's projection or project arbitrary blocks.
        chunk.set_block_absolute_y(3, 72, 5, oh);
        assert!(
            chunk
                .set_bed_half_state_if([3, 5], 72, oh, false, |_| false)
                .is_none()
        );
        assert!(
            chunk
                .set_bed_half_state_if([9, 5], 72, oh, true, |_| true)
                .is_none()
        );
        roundtrip(
            &chunk,
            &[
                (3, 72, 5, fh),
                (3, 72, 6, ff),
                (9, 72, 5, BlockStateId::AIR),
            ],
        );
    }

    #[test]
    fn real_replacement_ordinary_takeover_and_bulk_overwrite_retire_the_previous_owner() {
        let chunk = ChunkData::empty(0, 0);
        let (free, used) = states(BedPart::Head);
        for x in [3, 4, 5, 6] {
            chunk.set_block_absolute_y(x, 72, 3, free);
            assert_eq!(
                chunk.set_bed_half_state_if([x, 3], 72, used, true, |s| s == free),
                Some(free)
            );
        }
        roundtrip(
            &chunk,
            &[
                (3, 72, 3, free),
                (4, 72, 3, free),
                (5, 72, 3, free),
                (6, 72, 3, free),
            ],
        );
        let revision = chunk.revision.load(Ordering::Acquire);
        chunk.dirty.store(false, Ordering::Relaxed);
        chunk.retire_ordered_bed_save_identity(&BlockPos::new(3, 72, 3));
        assert!(chunk.dirty.load(Ordering::Relaxed));
        assert!(chunk.revision.load(Ordering::Acquire) > revision);
        let revision = chunk.revision.load(Ordering::Acquire);
        chunk.dirty.store(false, Ordering::Relaxed);
        assert_eq!(
            chunk.set_bed_half_state_if([4, 3], 72, used, false, |s| s == used),
            Some(used)
        );
        assert!(chunk.dirty.load(Ordering::Relaxed));
        assert!(chunk.revision.load(Ordering::Acquire) > revision);
        chunk.set_blocks_batch([(5, 72, 3, BlockStateId::AIR), (5, 72, 3, used)]);
        chunk.set_block_absolute_y(6, 72, 3, free);
        chunk.set_block_absolute_y(6, 72, 3, used);
        roundtrip(
            &chunk,
            &[
                (3, 72, 3, used),
                (4, 72, 3, used),
                (5, 72, 3, used),
                (6, 72, 3, used),
            ],
        );
    }
}
