//! A pinned live chunk cell for cross-file transactions. The caller owns the
//! entity lifecycle gate and must finish the durable decision before returning.
use super::{BlockFlags, World, block_entity_nbt};
use crate::block::entities::{BlockEntity, content::ContentBlockEntity};
use pumpkin_data::BlockStateId;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::{chunk::io::Dirtiable, level::SyncChunk};
use std::sync::{Arc, RwLockReadGuard};

thread_local! {
    // Only the world thread's serial tail of the block-entity phase may
    // borrow its already-held fence. Parallel Rayon workers must reject.
    static SERIAL_BLOCK_ENTITY_WORLD: std::cell::Cell<*const World> = const {
        std::cell::Cell::new(std::ptr::null())
    };
}

pub struct BlockEntityTickCheckpoint<'a> {
    _guard: Option<std::sync::MutexGuard<'a, ()>>,
}

struct SerialBlockEntityScope(*const World);

impl Drop for SerialBlockEntityScope {
    fn drop(&mut self) {
        SERIAL_BLOCK_ENTITY_WORLD.with(|active| active.set(self.0));
    }
}

thread_local! {
    static ACTIVE_BLOCK_MUTATION: std::cell::Cell<(usize, u32)> = const { std::cell::Cell::new((0, 0)) };
}

pub(super) struct BlockMutationGuard<'a>(#[allow(dead_code)] Option<RwLockReadGuard<'a, ()>>);

pub(super) struct BlockMutationBatchGuard<'a> {
    _lock: Option<RwLockReadGuard<'a, ()>>,
    prev: (usize, u32),
}

impl Drop for BlockMutationBatchGuard<'_> {
    fn drop(&mut self) {
        ACTIVE_BLOCK_MUTATION.with(|slot| slot.set(self.prev));
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BlockCellSnapshot {
    pub state: BlockStateId,
    pub incarnation: u64,
    pub entity: Option<NbtCompound>,
}

pub struct BlockCellCheckpoint<'a> {
    world: &'a World,
    chunk: &'a SyncChunk,
    position: BlockPos,
    transition: Option<(BlockStateId, BlockStateId)>,
}

pub struct BlockCellChange {
    position: BlockPos,
    before: BlockStateId,
    after: BlockStateId,
}

impl BlockCellChange {
    /// Publish notifications after the caller releases every participant lock.
    pub fn publish(self, world: &World) {
        if let Some(world) = world.weak_self().and_then(|weak| weak.upgrade()) {
            let _mutation = world.block_mutation();
            world.close_container_screens_at(&self.position);
            world.on_block_state_set(
                &self.position,
                self.before,
                self.after,
                BlockFlags::NOTIFY_LISTENERS
                    | BlockFlags::NOTIFY_NEIGHBORS
                    | BlockFlags::SKIP_DROPS
                    | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
                    | BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK,
                true,
            );
        }
    }
}

impl World {
    /// Fence the parallel block-entity tick before checkpointing a ticking
    /// inventory. The serial tail already owns the fence on this thread.
    pub fn try_block_entity_tick_checkpoint(&self) -> Option<BlockEntityTickCheckpoint<'_>> {
        if SERIAL_BLOCK_ENTITY_WORLD.with(|active| active.get() == std::ptr::from_ref(self)) {
            return Some(BlockEntityTickCheckpoint { _guard: None });
        }
        Some(BlockEntityTickCheckpoint {
            _guard: Some(self.block_entity_tick_gate.try_lock().ok()?),
        })
    }

    pub(super) fn with_serial_block_entity_ticks(
        &self,
        _fence: &std::sync::MutexGuard<'_, ()>,
        operation: impl FnOnce(),
    ) {
        let previous =
            SERIAL_BLOCK_ENTITY_WORLD.with(|active| active.replace(std::ptr::from_ref(self)));
        let _scope = SerialBlockEntityScope(previous);
        operation();
    }

    /// Read a bounded batch of cells while the caller pins the loaded chunk.
    /// Return None if the mutation fence is unavailable; the caller may retry
    /// after releasing the loaded-map guard. Never activate a block entity.
    pub fn try_capture_block_snapshots<R>(
        &self,
        chunk: &pumpkin_world::chunk::ChunkData,
        positions: impl Iterator<Item = BlockPos>,
        mut capture: impl FnMut(BlockPos, Option<(BlockStateId, Option<NbtCompound>)>) -> R,
    ) -> Option<Vec<R>> {
        let _gate = self.block_checkpoint_gate.try_write().ok()?;
        Some(
            positions
                .map(|pos| capture(pos, self.snapshot_block_in_chunk(chunk, &pos)))
                .collect(),
        )
    }

    fn snapshot_block_in_chunk(
        &self,
        chunk: &pumpkin_world::chunk::ChunkData,
        pos: &BlockPos,
    ) -> Option<(BlockStateId, Option<NbtCompound>)> {
        let (chunk_pos, relative) = pos.chunk_and_chunk_relative_position();
        if chunk_pos.x != chunk.x || chunk_pos.y != chunk.z {
            return None;
        }
        let pending = chunk.pending_block_entities.lock().ok()?;
        let state = chunk.section.get_block_absolute_y(
            relative.x as usize,
            relative.y,
            relative.z as usize,
        )?;
        let mut entity = self
            .block_entities
            .get(&chunk_pos)
            .and_then(|entities| {
                entities
                    .get(pos)
                    .map(|entity| block_entity_nbt(entity.as_ref()))
            })
            .or_else(|| pending.get(pos).cloned());
        if let Some(entity) = &mut entity
            && let Some(custom) = self.custom_block_entity_data.get(pos)
            && !custom.is_empty()
        {
            entity.put_compound("PumpkinCustomData", custom.clone());
        }
        Some((state, entity))
    }

    /// Pin every distinct loaded cell under a single mutation fence.
    /// The operation must settle its decision before releasing the fence.
    pub fn with_block_checkpoints<T>(
        &self,
        _entity_gate: &tokio::sync::MutexGuard<'_, ()>,
        positions: &[BlockPos],
        operation: impl FnOnce(&mut [BlockCellCheckpoint<'_>]) -> T,
    ) -> Option<(T, Vec<BlockCellChange>)> {
        if positions.is_empty()
            || positions.iter().enumerate().any(|(index, position)| {
                !self.is_in_build_limit(*position) || positions[..index].contains(position)
            })
        {
            return None;
        }
        let _gate = self.block_checkpoint_gate.try_write().ok()?;
        // Keep the loaded map entries pinned; use nonblocking reads because
        // several cells can occupy the same map shard.
        let chunks = positions
            .iter()
            .map(|position| {
                self.level
                    .loaded_chunks
                    .try_get(&position.chunk_position())
                    .try_unwrap()
            })
            .collect::<Option<Vec<_>>>()?;
        let mut checkpoints = positions
            .iter()
            .zip(&chunks)
            .map(|(&position, chunk)| BlockCellCheckpoint {
                world: self,
                chunk: chunk.value(),
                position,
                transition: None,
            })
            .collect::<Vec<_>>();
        let result = operation(&mut checkpoints);
        let changes = checkpoints
            .into_iter()
            .filter_map(|checkpoint| {
                checkpoint
                    .transition
                    .map(|(before, after)| BlockCellChange {
                        position: checkpoint.position,
                        before,
                        after,
                    })
            })
            .collect();
        Some((result, changes))
    }

    /// Publish both cells with the exact original placing hand in one live decision.
    pub(crate) fn place_native_pair(
        &self,
        player: &crate::entity::player::Player,
        cells: [(BlockPos, BlockStateId, BlockStateId); 2],
        hand: crate::block::registry::NativePlacementHand<'_>,
    ) -> bool {
        use crate::block::registry::NativePlacementHand;
        use pumpkin_data::item_stack::ItemStack;
        use pumpkin_inventory::player::player_inventory::PlayerInventory;

        let NativePlacementHand {
            slot,
            expected,
            committed,
            ..
        } = hand;
        let Some(gate) = self.try_entity_checkpoint() else {
            return false;
        };
        let positions = cells.map(|(pos, _, _)| pos);
        let result = self.with_block_checkpoints(&gate, &positions, |checkpoints| {
            if !std::ptr::eq(self, player.world().as_ref()) || !player.living_entity.is_alive() {
                return None;
            }
            let [first, second] = checkpoints else { return None; };
            let [a, b] = cells;
            let first_before = first.snapshot().filter(|snapshot| snapshot.state == a.1 && snapshot.entity.is_none())?;
            let second_before = second.snapshot().filter(|snapshot| snapshot.state == b.1 && snapshot.entity.is_none())?;
            let entity_image = |(position, _, state): (BlockPos, BlockStateId, BlockStateId)| {
                let mut nbt = NbtCompound::new();
                ContentBlockEntity::new(custom_kind(state)?, position).write_internal(&mut nbt);
                Some(nbt)
            };
            let first_entity = entity_image(a)?;
            let second_entity = entity_image(b)?;
            let inventory = player.inventory();
            let _selection = inventory.try_selection_gate()?;
            let mut equipment = inventory.entity_equipment.try_lock().ok()?;
            let mut main = inventory.main_inventory.try_write().ok()?;
            let equipment_slot = if slot == PlayerInventory::OFF_HAND_SLOT {
                Some(inventory.equipment_slots.get(&slot)?)
            } else {
                if slot != usize::from(inventory.get_selected_slot()) {
                    return None;
                }
                None
            };
            let current = if let Some(equipped) = equipment_slot { equipment.get(equipped) } else { main.get(slot)?.clone() };
            if !current.are_equal(expected) || current.is_empty() {
                return None;
            }

            if !first.replace(&first_before, a.2, Some(&first_entity)) {
                return None;
            }
            if !second.replace(&second_before, b.2, Some(&second_entity)) {
                let restored = first.snapshot().is_some_and(|placed| first.replace(&placed, a.1, None));
                if !restored {
                    tracing::error!(position = ?a.0, "Could not restore a rejected paired block placement");
                }
                return None;
            }
            let mut remaining = current;
            if !player.is_creative() {
                remaining.decrement(1);
            }
            if remaining.is_empty() {
                remaining = ItemStack::EMPTY.clone();
            }
            if let Some(equipped) = equipment_slot {
                equipment.put(equipped, remaining.clone());
            } else {
                main[slot] = remaining.clone();
            }
            Some(remaining)
        });
        drop(gate);
        let Some((Some(remaining), changes)) = result else {
            return false;
        };
        *committed = Some(remaining.clone());
        for change in changes {
            change.publish(self);
        }
        player.sync_hand_slot(slot, remaining);
        true
    }

    pub(super) fn block_mutation(&self) -> BlockMutationGuard<'_> {
        let world_ptr = std::ptr::from_ref(self) as usize;
        let already_held = ACTIVE_BLOCK_MUTATION.with(|slot| {
            let (ptr, depth) = slot.get();
            depth > 0 && ptr == world_ptr
        });
        if already_held {
            BlockMutationGuard(None)
        } else {
            BlockMutationGuard(Some(
                self.block_checkpoint_gate
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            ))
        }
    }

    pub(super) fn enter_block_mutation_batch(&self) -> BlockMutationBatchGuard<'_> {
        let world_ptr = std::ptr::from_ref(self) as usize;
        let prev = ACTIVE_BLOCK_MUTATION.with(std::cell::Cell::get);
        let lock = if prev.1 > 0 && prev.0 == world_ptr {
            ACTIVE_BLOCK_MUTATION.with(|slot| slot.set((world_ptr, prev.1 + 1)));
            None
        } else {
            let guard = self
                .block_checkpoint_gate
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ACTIVE_BLOCK_MUTATION.with(|slot| slot.set((world_ptr, 1)));
            Some(guard)
        };
        BlockMutationBatchGuard { _lock: lock, prev }
    }

    /// Pin the active chunk and exclude block mutations, lazy entity
    /// publication and unload snapshots for the entire synchronous operation.
    /// The caller must retain the world entity lifecycle gate; never invoke
    /// gameplay callbacks or reenter a world block API inside the operation.
    pub fn with_block_checkpoint<T>(
        &self,
        _entity_gate: &tokio::sync::MutexGuard<'_, ()>,
        position: BlockPos,
        operation: impl FnOnce(&mut BlockCellCheckpoint<'_>) -> Option<T>,
    ) -> Option<(T, Option<BlockCellChange>)> {
        if !self.is_in_build_limit(position) {
            return None;
        }
        let gate = self.block_checkpoint_gate.try_write().ok()?;
        let (result, transition) =
            self.level
                .read_chunk_sync(&position.chunk_position(), |chunk| {
                    let mut checkpoint = BlockCellCheckpoint {
                        world: self,
                        chunk,
                        position,
                        transition: None,
                    };
                    let result = operation(&mut checkpoint);
                    (result, checkpoint.transition)
                })?;
        drop(gate);
        Some((
            result?,
            transition.map(|(before, after)| BlockCellChange {
                position,
                before,
                after,
            }),
        ))
    }
}

fn custom_kind(state: BlockStateId) -> Option<&'static str> {
    pumpkin_data::content::state(state.as_u32()).and_then(|entry| entry.entity)
}

fn valid_entity(state: BlockStateId, pos: BlockPos, entity: Option<&NbtCompound>) -> bool {
    entity.map_or_else(
        || !state.to_state().has_block_entity() && custom_kind(state).is_none(),
        |tag| {
            (custom_kind(state).is_some_and(|kind| tag.get_string("id") == Some(kind))
                || crate::block::entities::valid_journaled_vanilla_entity(state, pos, tag))
                && tag.get_int("x") == Some(pos.0.x)
                && tag.get_int("y") == Some(pos.0.y)
                && tag.get_int("z") == Some(pos.0.z)
                && tag.get("PumpkinCustomData").is_none()
                && tag.get("BukkitValues").is_none()
        },
    )
}

impl BlockCellCheckpoint<'_> {
    pub(crate) fn state(&self) -> Option<BlockStateId> {
        let (_, relative) = self.position.chunk_and_chunk_relative_position();
        self.chunk.section.get_block_absolute_y(
            relative.x as usize,
            relative.y,
            relative.z as usize,
        )
    }

    /// Read a live record and its matching chunk record. Only explicitly
    /// replayable vanilla entities are admitted; lazy records and external
    /// plugin data are still rejected.
    #[must_use]
    pub fn snapshot(&self) -> Option<BlockCellSnapshot> {
        let records = self.chunk.pending_block_entities.lock().ok()?;
        let state = self.state()?;
        if self
            .world
            .custom_block_entity_data
            .get(&self.position)
            .is_some_and(|data| !data.is_empty())
        {
            return None;
        }
        let live = self
            .world
            .block_entities
            .get(&self.position.chunk_position())
            .and_then(|entities| entities.get(&self.position).cloned());
        let (incarnation, entity) = live.map_or((0, None), |live| {
            let incarnation = live
                .as_any()
                .downcast_ref::<ContentBlockEntity>()
                .map_or(0, ContentBlockEntity::incarnation);
            (incarnation, Some(block_entity_nbt(live.as_ref())))
        });
        if records.get(&self.position) != entity.as_ref()
            || !valid_entity(state, self.position, entity.as_ref())
        {
            return None;
        }
        Some(BlockCellSnapshot {
            state,
            incarnation,
            entity,
        })
    }

    /// Flush the pinned chunk and await region durability. The caller holds
    /// the checkpoint until the corresponding archive/player publication.
    pub async fn flush(&self) -> Result<(), String> {
        self.world
            .level
            .write_chunk_durable(self.position.chunk_position(), self.chunk.clone())
            .await
            .map_err(|err| err.to_string())
    }

    /// Apply an exact cell image after the journal decision. This only
    /// changes the live/pending representations, never generates item drops.
    /// The caller must flush immediately and fail-stop on a post-decision error.
    pub fn replace(
        &mut self,
        expected: &BlockCellSnapshot,
        state: BlockStateId,
        entity: Option<&NbtCompound>,
    ) -> bool {
        if self.snapshot().as_ref() != Some(expected)
            || !valid_entity(state, self.position, entity)
            // Vanilla records are admitted as newly placed destinations only;
            // existing inventories have independent mutation/identity rules.
            || (expected.incarnation == 0 && expected.entity.is_some())
        {
            return false;
        }
        let (chunk_pos, relative) = self.position.chunk_and_chunk_relative_position();
        let Ok(mut pending) = self.chunk.pending_block_entities.lock() else {
            return false;
        };
        let mut entities = self.world.block_entities.entry(chunk_pos).or_default();
        if expected.state == state {
            match (expected.entity.as_ref(), entity) {
                (Some(before), Some(after)) => {
                    let Some(custom) = entities
                        .get(&self.position)
                        .and_then(|live| live.as_any().downcast_ref::<ContentBlockEntity>())
                    else {
                        return false;
                    };
                    if custom.incarnation() != expected.incarnation
                        || custom.compare_data(before, after).is_none()
                    {
                        return false;
                    }
                    pending.insert(self.position, after.clone());
                }
                (None, None) => {}
                _ => return false,
            }
        } else {
            let next: Option<Arc<dyn BlockEntity>> = if let Some(saved) = entity {
                if let Some(kind) = custom_kind(state) {
                    Some(Arc::new(ContentBlockEntity::from_saved(
                        kind,
                        saved,
                        self.position,
                    )))
                } else {
                    let Some(next) = crate::block::entities::block_entity_from_nbt(saved) else {
                        return false;
                    };
                    Some(next)
                }
            } else {
                None
            };
            if let Some(next) = &next
                && let Some(weak) = self.world.weak_self()
            {
                next.set_world(weak);
            }
            if self
                .chunk
                .set_block_absolute_y_if(
                    relative.x as usize,
                    relative.y,
                    relative.z as usize,
                    state,
                    |current| current == expected.state,
                )
                .is_none()
            {
                return false;
            }
            entities.remove(&self.position);
            if let Some(next) = next {
                entities.insert(self.position, next);
            }
            if let Some(saved) = entity {
                pending.insert(self.position, saved.clone());
            } else {
                pending.remove(&self.position);
            }
            self.world.clear_block_entity_metadata(&self.position);
            self.transition = Some((expected.state, state));
            self.chunk
                .light_populated
                .store(false, std::sync::atomic::Ordering::Release);
        }
        self.chunk.mark_dirty(true);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::Block;

    #[tokio::test]
    async fn serial_block_entity_checkpoint_borrows_only_its_world_fence()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        {
            let fence = world.block_entity_tick_gate.lock().unwrap();
            assert!(world.try_block_entity_tick_checkpoint().is_none());
            world.with_serial_block_entity_ticks(&fence, || {
                assert!(world.try_block_entity_tick_checkpoint().is_some());
                std::thread::scope(|scope| {
                    scope.spawn(|| {
                        assert!(world.try_block_entity_tick_checkpoint().is_none());
                    });
                });
            });
            assert!(world.try_block_entity_tick_checkpoint().is_none());
        };
        assert!(world.try_block_entity_tick_checkpoint().is_some());
        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn cell_validation_rejects_vanilla_containers_and_forged_entities() {
        let pos = BlockPos::new(1, 64, -2);
        assert!(valid_entity(Block::AIR.default_state.id, pos, None));
        assert!(valid_entity(Block::WATER.default_state.id, pos, None));
        assert!(!valid_entity(Block::CHEST.default_state.id, pos, None));
        assert!(!valid_entity(
            Block::AIR.default_state.id,
            pos,
            Some(&NbtCompound::new())
        ));
    }
}
