use pumpkin_data::{
    BlockState, BlockStateId,
    item::JavaToBedrockItemMapping,
    tag::{Block as BlockTag, Taggable},
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;

use super::BlockEntity;
use std::sync::{Arc, Mutex, OnceLock};

pub struct BedBlockEntity {
    pub position: BlockPos,
    // Normal vanilla beds allocate nothing. This is transient bookkeeping, never item or NBT data.
    ordered: OnceLock<Box<Mutex<OrderedHalf>>>,
}

#[derive(Default)]
struct OrderedHalf {
    epoch: u64,
    marker: Option<OrderedMarker>,
}

struct OrderedMarker {
    owner: Arc<()>,
    occupied: BlockStateId,
    free: BlockStateId,
}

impl BlockEntity for BedBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(_nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        Self::new(position)
    }

    fn write_nbt(&self, _nbt: &mut NbtCompound) {}

    fn bedrock_block_actor_data(&self, state_id: BlockStateId) -> Option<NbtCompound> {
        let (block, _) = BlockState::from_id_with_block(state_id);
        if !block.has_tag(&BlockTag::MINECRAFT_BEDS) {
            return None;
        }
        let color = JavaToBedrockItemMapping::from_java_item_id(block.item_id)?
            .bedrock_data
            .try_into()
            .ok()?;
        let mut nbt = NbtCompound::new();
        nbt.put_string("id", "Bed".to_string());
        nbt.put_int("x", self.position.0.x);
        nbt.put_int("y", self.position.0.y);
        nbt.put_int("z", self.position.0.z);
        nbt.put_byte("color", color);
        nbt.put_bool("isMovable", true);
        Some(nbt)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl BedBlockEntity {
    pub const ID: &'static str = "minecraft:bed";
    #[must_use]
    pub const fn new(position: BlockPos) -> Self {
        Self {
            position,
            ordered: OnceLock::new(),
        }
    }
}

impl BedBlockEntity {
    // Take a per-object witness before attempting the fenced, live chunk-cell mutation.
    pub(crate) fn ordered_epoch(&self) -> u64 {
        self.ordered
            .get_or_init(Box::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .epoch
    }

    pub(crate) fn mark_ordered(
        &self,
        epoch: u64,
        owner: &Arc<()>,
        occupied: BlockStateId,
        free: BlockStateId,
    ) -> bool {
        let Some(state) = self.ordered.get() else {
            return false;
        };
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.epoch != epoch || epoch == u64::MAX {
            return false;
        }
        // The caller verified the actual free block under its cell CAS. Any older marker is stale.
        state.marker = Some(OrderedMarker {
            owner: Arc::clone(owner),
            occupied,
            free,
        });
        true
    }

    pub(crate) fn holds_ordered(&self, owner: &Arc<()>) -> bool {
        self.ordered.get().is_some_and(|slot| {
            slot.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .marker
                .as_ref()
                .is_some_and(|marker| Arc::ptr_eq(&marker.owner, owner))
        })
    }

    /// A real ordinary sleeper may reuse the same colored bed object after a manual
    /// state change. Any in-flight cleanup belonging to the previous tenant must retire.
    pub(crate) fn supersede_ordered(&self) {
        if let Some(slot) = self.ordered.get() {
            let mut slot = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.epoch = slot.epoch.saturating_add(1);
            slot.marker = None;
        }
    }

    pub(crate) fn release_ordered(&self, owner: &Arc<()>) -> bool {
        let Some(state) = self.ordered.get() else {
            return false;
        };
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .marker
            .as_ref()
            .is_none_or(|marker| !Arc::ptr_eq(&marker.owner, owner))
        {
            return false;
        }
        state.marker = None;
        true
    }

    /// Retire only this transient claim on the chunk actually leaving memory. Never invoke
    /// a world lookup that can load, downgrade or reenter the chunk scheduler from this hook.
    pub(crate) fn release_ordered_before_eviction(
        &self,
        chunk: &pumpkin_world::chunk::ChunkData,
    ) -> bool {
        let Some((epoch, marker)) = self.take_eviction_marker() else {
            return false;
        };
        self.clear_eviction_marker(chunk, epoch, &marker)
    }

    fn take_eviction_marker(&self) -> Option<(u64, OrderedMarker)> {
        let mut slot = self
            .ordered
            .get()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.epoch = slot.epoch.saturating_add(1);
        Some((slot.epoch, slot.marker.take()?))
    }

    fn clear_eviction_marker(
        &self,
        chunk: &pumpkin_world::chunk::ChunkData,
        epoch: u64,
        marker: &OrderedMarker,
    ) -> bool {
        let Some(slot) = self.ordered.get() else {
            return false;
        };
        let relative = self.position.chunk_relative_position();
        chunk
            .set_block_absolute_y_if(
                relative.x as usize,
                relative.y,
                relative.z as usize,
                marker.free,
                |state| {
                    if state != marker.occupied {
                        return false;
                    }
                    let slot = slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    slot.epoch == epoch && slot.marker.is_none()
                },
            )
            .is_some()
    }
}

#[cfg(test)]
mod ordered_half_tests {
    use super::*;
    use pumpkin_data::{Block, block_properties::WhiteBedLikeProperties};
    use pumpkin_world::chunk::ChunkData;

    fn states() -> (BlockStateId, BlockStateId) {
        let block = &Block::BLUE_BED;
        let mut props = WhiteBedLikeProperties::from_state_id(block.default_state.id);
        props.occupied = false;
        let free = props.to_state_id(block);
        props.occupied = true;
        (free, props.to_state_id(block))
    }

    #[test]
    fn evict_only_the_original_transient_half_and_allow_a_fresh_rewatch() {
        let chunk = ChunkData::empty(0, 0);
        let p = BlockPos::new(3, 72, 4);
        let bed = BedBlockEntity::new(p);
        let (free, used) = states();
        let old = Arc::new(());
        let next = Arc::new(());
        let read = || chunk.section.get_block_absolute_y(3, 72, 4);
        chunk.set_block_absolute_y(3, 72, 4, used);
        assert!(!bed.release_ordered_before_eviction(&chunk));
        assert!(bed.ordered.get().is_none());
        assert_eq!(read(), Some(used)); // ordinary occupation, no marker
        let first_epoch = bed.ordered_epoch();
        assert!(bed.mark_ordered(first_epoch, &old, used, free));
        assert!(!bed.release_ordered(&next));
        assert!(bed.release_ordered_before_eviction(&chunk));
        assert_eq!(read(), Some(free));
        assert!(!bed.holds_ordered(&old));
        assert!(!bed.mark_ordered(first_epoch, &old, used, free));
        // If the host immediately re-watches the same chunk/object, allow a new
        // claim only against the fresh epoch. The previous actor cannot release it.
        assert!(bed.mark_ordered(bed.ordered_epoch(), &next, used, free));
        chunk.set_block_absolute_y(3, 72, 4, used);
        assert!(!bed.release_ordered(&old));
        assert!(bed.holds_ordered(&next));
        bed.supersede_ordered(); // an ordinary actor now owns the physical bed
        assert!(!bed.release_ordered_before_eviction(&chunk));
        assert_eq!(read(), Some(used));
    }

    #[test]
    fn delayed_evict_cannot_erase_a_new_tenant_of_the_identical_half() {
        let chunk = ChunkData::empty(0, 0);
        let bed = BedBlockEntity::new(BlockPos::new(3, 72, 4));
        let (free, used) = states();
        let old = Arc::new(());
        let new = Arc::new(());
        let epoch = bed.ordered_epoch();
        chunk.set_block_absolute_y(3, 72, 4, free);
        assert_eq!(
            chunk.set_block_absolute_y_if(3, 72, 4, used, |current| current == free
                && bed.mark_ordered(epoch, &old, used, free)),
            Some(free)
        );
        let (retiring, token) = bed.take_eviction_marker().unwrap();
        // Simulate a canceled eviction: an ordinary actor frees the cell, then
        // a newly validated order acquires exactly the same object and state.
        chunk
            .set_block_absolute_y_if(3, 72, 4, free, |_current| {
                bed.supersede_ordered();
                true
            })
            .unwrap();
        let fresh = bed.ordered_epoch();
        assert_eq!(
            chunk.set_block_absolute_y_if(3, 72, 4, used, |current| current == free
                && bed.mark_ordered(fresh, &new, used, free)),
            Some(free)
        );
        assert!(!bed.clear_eviction_marker(&chunk, retiring, &token));
        assert_eq!(chunk.section.get_block_absolute_y(3, 72, 4), Some(used));
        assert!(bed.holds_ordered(&new));
        assert!(!bed.holds_ordered(&old));
    }

    #[test]
    fn a_changed_cell_is_not_rewritten_from_its_old_lease() {
        let chunk = ChunkData::empty(0, 0);
        let bed = BedBlockEntity::new(BlockPos::new(3, 72, 4));
        let (free, used) = states();
        assert!(bed.mark_ordered(bed.ordered_epoch(), &Arc::new(()), used, free));
        chunk.set_block_absolute_y(3, 72, 4, Block::STONE.default_state.id);
        assert!(!bed.release_ordered_before_eviction(&chunk));
        assert_eq!(
            chunk.section.get_block_absolute_y(3, 72, 4),
            Some(Block::STONE.default_state.id)
        );
    }
}
