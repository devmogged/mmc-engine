//! A pinned live chunk cell for cross-file transactions. The caller owns the
//! entity lifecycle gate and must finish the durable decision before returning.
use super::{BlockFlags, World, block_entity_nbt};
use crate::block::entities::{
    BlockEntity,
    barrel::BarrelBlockEntity,
    campfire::{CampfireBlockEntity, CookingOffer},
    content::ContentBlockEntity,
    dispenser::DispenserBlockEntity,
    dropper::DropperBlockEntity,
    jukebox::JukeboxBlockEntity,
};
use pumpkin_data::block_properties::{BarrelLikeProperties, JukeboxLikeProperties};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::{Block, BlockStateId};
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
    world: &'a World,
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
    allow_mounted_capture: bool,
    allow_mounted_campfire_release: bool,
    mounted_inventory: Option<MountedInventoryCapture>,
    jukebox: Option<JukeboxCheckpoint>,
    campfire: Option<CampfireCheckpoint>,
}

struct CampfireCheckpoint {
    original: Arc<dyn BlockEntity>,
    input: Option<CampfireInput>,
}

struct CampfireInput {
    offer: CookingOffer,
    stack: ItemStack,
    image: NbtCompound,
}

struct JukeboxCheckpoint {
    original: Arc<dyn BlockEntity>,
    state: BlockStateId,
    image: NbtCompound,
    announcement: JukeboxAnnouncement,
}

#[derive(Clone, Copy)]
struct JukeboxAnnouncement {
    song: Option<i32>,
    was_playing: bool,
}

struct MountedInventoryCapture {
    original: Arc<dyn BlockEntity>,
    barrel_access: Option<u8>,
    removed: bool,
}

impl Drop for MountedInventoryCapture {
    fn drop(&mut self) {
        if self.removed {
            return;
        }
        let entity = self.original.as_any();
        if let Some((barrel, access)) = entity
            .downcast_ref::<BarrelBlockEntity>()
            .zip(self.barrel_access)
        {
            barrel
                .inventory_access
                .store(access, std::sync::atomic::Ordering::Release);
        } else if let Some(dispenser) = entity.downcast_ref::<DispenserBlockEntity>() {
            dispenser.cancel_mounted_capture();
        } else if let Some(dropper) = entity.downcast_ref::<DropperBlockEntity>() {
            dropper.cancel_mounted_capture();
        }
    }
}

pub struct BlockCellChange {
    position: BlockPos,
    before: BlockStateId,
    after: BlockStateId,
    jukebox: Option<JukeboxAnnouncement>,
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
            if let Some(announcement) = self.jukebox
                && world.get_block_state_id_if_loaded(&self.position) == Some(self.after)
            {
                if announcement.was_playing {
                    world.emit_game_event(
                        pumpkin_data::game_event::GameEvent::JukeboxStopPlay.name(),
                        self.position.to_centered_f64(),
                    );
                }
                JukeboxBlockEntity::announce_record(&world, self.position, announcement.song);
            }
        }
    }
}

impl World {
    /// Fence the parallel block-entity tick before checkpointing a ticking
    /// inventory. The serial tail already owns the fence on this thread.
    pub fn try_block_entity_tick_checkpoint(&self) -> Option<BlockEntityTickCheckpoint<'_>> {
        if SERIAL_BLOCK_ENTITY_WORLD.with(|active| active.get() == std::ptr::from_ref(self)) {
            return Some(BlockEntityTickCheckpoint {
                _guard: None,
                world: self,
            });
        }
        Some(BlockEntityTickCheckpoint {
            _guard: Some(self.block_entity_tick_gate.try_lock().ok()?),
            world: self,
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
        self.with_block_checkpoints_inner(positions, false, false, operation)
    }

    /// Cell fence for marked carts collecting an exact native inventory or
    /// releasing an exact native Campfire. Keep native ticks excluded through
    /// the completed decision; ordinary cart releases still use the normal fence.
    pub fn with_mounted_cargo_checkpoints<T>(
        &self,
        _entity_gate: &tokio::sync::MutexGuard<'_, ()>,
        positions: &[BlockPos],
        capture: bool,
        operation: impl FnOnce(&mut [BlockCellCheckpoint<'_>]) -> T,
    ) -> Option<(T, Vec<BlockCellChange>)> {
        let _ticks = self.try_block_entity_tick_checkpoint()?;
        self.with_block_checkpoints_inner(positions, capture, !capture, operation)
    }

    fn with_block_checkpoints_inner<T>(
        &self,
        positions: &[BlockPos],
        allow_mounted_capture: bool,
        allow_mounted_campfire_release: bool,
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
                allow_mounted_capture,
                allow_mounted_campfire_release,
                mounted_inventory: None,
                jukebox: None,
                campfire: None,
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
                        jukebox: checkpoint.jukebox.map(|record| record.announcement),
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
        let (result, transition, jukebox) =
            self.level
                .read_chunk_sync(&position.chunk_position(), |chunk| {
                    let mut checkpoint = BlockCellCheckpoint {
                        world: self,
                        chunk,
                        position,
                        transition: None,
                        allow_mounted_capture: false,
                        allow_mounted_campfire_release: false,
                        mounted_inventory: None,
                        jukebox: None,
                        campfire: None,
                    };
                    let result = operation(&mut checkpoint);
                    (
                        result,
                        checkpoint.transition,
                        checkpoint.jukebox.map(|record| record.announcement),
                    )
                })?;
        drop(gate);
        Some((
            result?,
            transition.map(|(before, after)| BlockCellChange {
                position,
                before,
                after,
                jukebox,
            }),
        ))
    }
}

fn custom_kind(state: BlockStateId) -> Option<&'static str> {
    pumpkin_data::content::state(state.as_u32()).and_then(|entry| entry.entity)
}

fn valid_entity(state: BlockStateId, pos: BlockPos, entity: Option<&NbtCompound>) -> bool {
    entity.map_or_else(
        || {
            (!state.to_state().has_block_entity() && custom_kind(state).is_none())
                || pumpkin_data::content::is_lazy_entity(state)
        },
        |tag| {
            (custom_kind(state).is_some_and(|kind| tag.get_string("id") == Some(kind))
                || crate::block::entities::valid_journaled_vanilla_entity(state, pos, tag)
                || JukeboxBlockEntity::valid_record_image(state, pos, tag))
                && tag.get_int("x") == Some(pos.0.x)
                && tag.get_int("y") == Some(pos.0.y)
                && tag.get_int("z") == Some(pos.0.z)
                && tag.get("PumpkinCustomData").is_none()
                && tag.get("BukkitValues").is_none()
        },
    )
}

// Marked native cart cargo is dry-only. Generic Campfire waterlogging uses
// its existing exact checkpoint and does not pass through this narrower gate.
fn valid_mounted_campfire_image(
    state: BlockStateId,
    position: BlockPos,
    image: &NbtCompound,
) -> bool {
    CampfireBlockEntity::is_campfire(state)
        && !state.is_waterlogged()
        && CampfireBlockEntity::valid_waterlogging_image(state, position, image)
}

fn valid_mounted_campfire_release(
    allowed: bool,
    expected: &BlockCellSnapshot,
    state: BlockStateId,
    position: BlockPos,
    entity: Option<&NbtCompound>,
) -> bool {
    allowed
        && expected.incarnation == 0
        && expected.entity.is_none()
        && expected.state != state
        && entity.is_some_and(|tag| valid_mounted_campfire_image(state, position, tag))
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
        let admitted_campfire = entity.as_ref().is_some_and(|tag| {
            (self.campfire.is_some()
                && CampfireBlockEntity::valid_waterlogging_image(state, self.position, tag))
                || ((self.mounted_inventory.is_some() || self.allow_mounted_campfire_release)
                    && valid_mounted_campfire_image(state, self.position, tag))
        });
        if records.get(&self.position) != entity.as_ref()
            || !(admitted_campfire || valid_entity(state, self.position, entity.as_ref()))
        {
            return None;
        }
        Some(BlockCellSnapshot {
            state,
            incarnation,
            entity,
        })
    }

    /// Reserve an exact unborrowed mounted inventory before the archive pays.
    /// Abandoning the decision leaves the original object and inventory live.
    pub fn prepare_mounted_inventory_capture(
        &mut self,
        expected: &BlockCellSnapshot,
    ) -> Option<()> {
        let image = expected.entity.as_ref()?;
        if !expected.state.is_vanilla() {
            return None;
        }
        let block = Block::from_state_id(expected.state);
        let campfire = CampfireBlockEntity::is_campfire(expected.state);
        let admitted = if block == &Block::BARREL {
            !BarrelLikeProperties::from_state_id(expected.state).open
        } else {
            campfire || block == &Block::DISPENSER || block == &Block::DROPPER
        };
        let valid = if campfire {
            valid_mounted_campfire_image(expected.state, self.position, image)
        } else {
            crate::block::entities::valid_journaled_vanilla_entity(
                expected.state,
                self.position,
                image,
            )
        };
        if !self.allow_mounted_capture
            || self.mounted_inventory.is_some()
            || expected.incarnation != 0
            || !admitted
            || self.state() != Some(expected.state)
            || self.chunk.has_pending_post_processing()
            || self
                .world
                .custom_block_entity_data
                .contains_key(&self.position)
            || !valid
        {
            return None;
        }

        let chunk_pos = self.position.chunk_position();
        let mut records = self.chunk.pending_block_entities.lock().ok()?;
        let live = self.world.block_entities.get(&chunk_pos)?;
        let original = live.get(&self.position)?;
        let ticks = self.world.tickable_block_entities.get(&chunk_pos)?;
        // Both native indices must contain the same object. Additional Arcs
        // (including queued native ticks/automation) are conservatively refused
        // in addition to the real tick, inventory, and viewer-state guards.
        if !Arc::ptr_eq(ticks.get(&self.position)?, original) || Arc::strong_count(original) != 2 {
            return None;
        }
        if let Some(saved) = records.get(&self.position) {
            // Only the existing native slot dirtiness, or elapsed cooking
            // progress for Campfire as in pin_campfire, can lag a live image.
            // Never discard private metadata or substitute cooked/pending items.
            let mut synced = saved.clone();
            if campfire {
                synced.put("CookingTimes", image.get("CookingTimes")?.clone());
            } else {
                synced.child_tags.remove("Items");
                synced.put("Items", image.get("Items")?.clone());
            }
            if &synced != image {
                return None;
            }
        }
        let entity = original.as_any();
        let barrel_access = if block == &Block::BARREL {
            Some(
                entity
                    .downcast_ref::<BarrelBlockEntity>()?
                    .try_reserve_mounted_capture(image)?,
            )
        } else if campfire {
            entity.downcast_ref::<CampfireBlockEntity>()?;
            if block_entity_nbt(original.as_ref()) != *image {
                return None;
            }
            None
        } else {
            if block == &Block::DISPENSER {
                entity
                    .downcast_ref::<DispenserBlockEntity>()?
                    .try_reserve_mounted_capture(image)?;
            } else {
                entity
                    .downcast_ref::<DropperBlockEntity>()?
                    .try_reserve_mounted_capture(image)?;
            }
            None
        };
        self.mounted_inventory = Some(MountedInventoryCapture {
            original: Arc::clone(original),
            barrel_access,
            removed: false,
        });
        if records.get(&self.position) != Some(image) {
            records.insert(self.position, image.clone());
            self.chunk.mark_dirty(true);
        }
        Some(())
    }

    /// Reserve the live native record slot for an exact one-record insert or take.
    /// The caller must hold the block-entity tick checkpoint. This accepts no
    /// caller-supplied block-entity data and cannot replace the Jukebox itself.
    pub fn prepare_jukebox_record(
        &mut self,
        _tick_gate: &BlockEntityTickCheckpoint<'_>,
        state: BlockStateId,
        expected: &ItemStack,
        replacement: &ItemStack,
    ) -> Option<(BlockCellSnapshot, BlockCellSnapshot)> {
        if self.jukebox.is_some()
            || !state.is_vanilla()
            || state.to_block() != &Block::JUKEBOX
            || self.state() != Some(state)
            || expected.is_empty() == replacement.is_empty()
            || JukeboxLikeProperties::from_state_id(state).has_record == expected.is_empty()
            || (!expected.is_empty() && !JukeboxBlockEntity::accepts_record(expected))
            || (!replacement.is_empty() && !JukeboxBlockEntity::accepts_record(replacement))
            || self
                .world
                .custom_block_entity_data
                .contains_key(&self.position)
        {
            return None;
        }
        let chunk_pos = self.position.chunk_position();
        let mut pending = self.chunk.pending_block_entities.lock().ok()?;
        let entities = self.world.block_entities.get(&chunk_pos)?;
        let original = entities.get(&self.position)?;
        let jukebox = original.as_any().downcast_ref::<JukeboxBlockEntity>()?;
        let ticking = self.world.tickable_block_entities.get(&chunk_pos)?;
        if !Arc::ptr_eq(ticking.get(&self.position)?, original)
            || Arc::strong_count(original) != 2
            || jukebox.get_record().to_nbt() != expected.to_nbt()
        {
            return None;
        }
        let mut image = block_entity_nbt(original.as_ref());
        if !JukeboxBlockEntity::valid_record_image(state, self.position, &image) {
            return None;
        }
        if let Some(saved) = pending.get(&self.position)
            && saved != &image
        {
            // Background persistence may lag the native record timer only.
            // Never discard opaque metadata or a different dormant record.
            let mut prior = saved.clone();
            let ticks = image.child_tags.remove("ticks_since_song_started");
            prior.child_tags.remove("ticks_since_song_started");
            if prior != image {
                return None;
            }
            if let Some(ticks) = ticks {
                image.put("ticks_since_song_started", ticks);
            }
        }
        let (after, next, song) =
            JukeboxBlockEntity::checkpoint_image(self.world, self.position, replacement);
        if !JukeboxBlockEntity::valid_record_image(after, self.position, &next) {
            return None;
        }
        if pending.get(&self.position) != Some(&image) {
            pending.insert(self.position, image.clone());
            self.chunk.mark_dirty(true);
        }
        self.jukebox = Some(JukeboxCheckpoint {
            original: Arc::clone(original),
            state: after,
            image: next.clone(),
            announcement: JukeboxAnnouncement {
                song,
                was_playing: jukebox.is_playing(),
            },
        });
        Some((
            BlockCellSnapshot {
                state,
                incarnation: 0,
                entity: Some(image),
            },
            BlockCellSnapshot {
                state: after,
                incarnation: 0,
                entity: Some(next),
            },
        ))
    }

    /// Snapshot the native cooking inventory and timers under the tick and cell
    /// fences. The settlement may only wet this same Campfire and retain this Arc.
    pub fn prepare_campfire_waterlogging(
        &mut self,
        tick_gate: &BlockEntityTickCheckpoint<'_>,
        before: BlockStateId,
        after: BlockStateId,
    ) -> Option<BlockCellSnapshot> {
        if CampfireBlockEntity::waterlogged_state(before) != Some(after) {
            return None;
        }
        self.pin_campfire(tick_gate, before)
    }

    /// Plan a single real cooking ingredient without allowing a caller-supplied
    /// Campfire image. The same checkpoint also pins the original cooking data.
    pub fn prepare_campfire_input(
        &mut self,
        tick_gate: &BlockEntityTickCheckpoint<'_>,
        state: BlockStateId,
        stack: &ItemStack,
    ) -> Option<(BlockCellSnapshot, BlockCellSnapshot)> {
        let before = self.pin_campfire(tick_gate, state)?;
        let pin = self.campfire.as_mut()?;
        let campfire = pin
            .original
            .as_any()
            .downcast_ref::<CampfireBlockEntity>()?;
        let offer = campfire.cooking_offer(self.world, stack)?;
        let planned = CampfireBlockEntity::from_nbt(before.entity.as_ref()?, self.position);
        if !planned.apply_cooking_offer(offer, stack) {
            return None;
        }
        let image = block_entity_nbt(&planned);
        pin.input = Some(CampfireInput {
            offer,
            stack: stack.clone(),
            image: image.clone(),
        });
        Some((
            before,
            BlockCellSnapshot {
                state,
                incarnation: 0,
                entity: Some(image),
            },
        ))
    }

    fn pin_campfire(
        &mut self,
        tick_gate: &BlockEntityTickCheckpoint<'_>,
        before: BlockStateId,
    ) -> Option<BlockCellSnapshot> {
        if !std::ptr::eq(tick_gate.world, self.world)
            || self.campfire.is_some()
            || self.state() != Some(before)
            || !CampfireBlockEntity::is_campfire(before)
            || self
                .world
                .custom_block_entity_data
                .contains_key(&self.position)
        {
            return None;
        }
        let chunk_pos = self.position.chunk_position();
        let mut records = self.chunk.pending_block_entities.lock().ok()?;
        let live = self.world.block_entities.get(&chunk_pos)?;
        let original = live.get(&self.position)?;
        original.as_any().downcast_ref::<CampfireBlockEntity>()?;
        let ticking = self.world.tickable_block_entities.get(&chunk_pos)?;
        if !Arc::ptr_eq(ticking.get(&self.position)?, original) || Arc::strong_count(original) != 2
        {
            return None;
        }
        let image = block_entity_nbt(original.as_ref());
        if !CampfireBlockEntity::valid_waterlogging_image(before, self.position, &image) {
            return None;
        }
        if let Some(saved) = records.get(&self.position)
            && saved != &image
        {
            // Native cooking ticks dirty the chunk without rewriting its last
            // record until needed. Only elapsed cooking progress may lag.
            let mut synced = saved.clone();
            synced.put("CookingTimes", image.get("CookingTimes")?.clone());
            if synced != image {
                return None;
            }
        }
        if records.get(&self.position) != Some(&image) {
            records.insert(self.position, image.clone());
            self.chunk.mark_dirty(true);
        }
        self.campfire = Some(CampfireCheckpoint {
            original: Arc::clone(original),
            input: None,
        });
        Some(BlockCellSnapshot {
            state: before,
            incarnation: 0,
            entity: Some(image),
        })
    }

    fn admits_campfire(
        &self,
        expected: &BlockCellSnapshot,
        state: BlockStateId,
        entity: Option<&NbtCompound>,
    ) -> bool {
        let Some(campfire) = &self.campfire else {
            return false;
        };
        if expected.incarnation != 0 || expected.entity.is_none() {
            return false;
        }
        campfire.input.as_ref().map_or_else(
            || {
                expected.entity.as_ref() == entity
                    && CampfireBlockEntity::waterlogged_state(expected.state) == Some(state)
            },
            |input| expected.state == state && entity == Some(&input.image),
        )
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

    fn admits_replacement(
        &self,
        expected: &BlockCellSnapshot,
        state: BlockStateId,
        entity: Option<&NbtCompound>,
    ) -> bool {
        let mounted_inventory_removal = state == BlockStateId::AIR && entity.is_none();
        let jukebox_change = self
            .jukebox
            .as_ref()
            .is_some_and(|plan| plan.state == state && Some(&plan.image) == entity);
        let campfire_edit = self.admits_campfire(expected, state, entity);
        let mounted_campfire_release = valid_mounted_campfire_release(
            self.allow_mounted_campfire_release,
            expected,
            state,
            self.position,
            entity,
        );
        self.snapshot().as_ref() == Some(expected)
            && (campfire_edit
                || mounted_campfire_release
                || valid_entity(state, self.position, entity))
            && (self.campfire.is_none() || campfire_edit)
            && (self.mounted_inventory.is_none() || mounted_inventory_removal)
            && (self.jukebox.is_none() || jukebox_change)
            // Other settlements never replace an existing native inventory.
            && (expected.incarnation != 0
                || expected.entity.is_none()
                || self.mounted_inventory.is_some() && mounted_inventory_removal
                || jukebox_change
                || campfire_edit)
    }

    fn matches_reserved_entity(&self, live: Option<&Arc<dyn BlockEntity>>) -> bool {
        self.mounted_inventory
            .as_ref()
            .is_none_or(|inventory| live.is_some_and(|live| Arc::ptr_eq(&inventory.original, live)))
            && self
                .jukebox
                .as_ref()
                .is_none_or(|jukebox| live.is_some_and(|live| Arc::ptr_eq(&jukebox.original, live)))
            && self.campfire.as_ref().is_none_or(|campfire| {
                live.is_some_and(|live| Arc::ptr_eq(&campfire.original, live))
            })
    }

    fn replace_entity_data(
        &self,
        live: &dyn BlockEntity,
        expected: &BlockCellSnapshot,
        before: &NbtCompound,
        after: &NbtCompound,
    ) -> bool {
        if let Some(input) = self.campfire.as_ref().and_then(|plan| plan.input.as_ref()) {
            return live
                .as_any()
                .downcast_ref::<CampfireBlockEntity>()
                .is_some_and(|campfire| campfire.apply_cooking_offer(input.offer, &input.stack));
        }
        live.as_any()
            .downcast_ref::<ContentBlockEntity>()
            .is_some_and(|custom| {
                custom.incarnation() == expected.incarnation
                    && custom.compare_data(before, after).is_some()
            })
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
        if !self.admits_replacement(expected, state, entity) {
            return false;
        }
        let (chunk_pos, relative) = self.position.chunk_and_chunk_relative_position();
        let Ok(mut pending) = self.chunk.pending_block_entities.lock() else {
            return false;
        };
        let mut entities = self.world.block_entities.entry(chunk_pos).or_default();
        if !self.matches_reserved_entity(entities.get(&self.position)) {
            return false;
        }
        if expected.state == state {
            match (expected.entity.as_ref(), entity) {
                (Some(before), Some(after)) => {
                    let Some(live) = entities.get(&self.position) else {
                        return false;
                    };
                    if !self.replace_entity_data(live.as_ref(), expected, before, after) {
                        return false;
                    }
                    pending.insert(self.position, after.clone());
                }
                (None, None) => {}
                _ => return false,
            }
        } else {
            let next: Option<Arc<dyn BlockEntity>> = if self.campfire.is_some() {
                None
            } else if let Some(saved) = entity {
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
            if self.campfire.is_none() {
                entities.remove(&self.position);
                if let Some(inventory) = &mut self.mounted_inventory {
                    inventory.removed = true;
                }
                self.world
                    .sync_tickable_block_entity(chunk_pos, self.position, next.as_ref());
                if let Some(next) = next {
                    entities.insert(self.position, next);
                }
                self.world.clear_block_entity_metadata(&self.position);
            }
            if let Some(saved) = entity {
                pending.insert(self.position, saved.clone());
            } else {
                pending.remove(&self.position);
            }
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
    use super::{
        Block, BlockCellSnapshot, BlockPos, BlockStateId, CampfireBlockEntity, ItemStack,
        block_entity_nbt, valid_entity, valid_mounted_campfire_image,
        valid_mounted_campfire_release,
    };
    use pumpkin_data::item::Item;
    use std::sync::atomic::Ordering;

    #[test]
    fn mounted_campfire_release_does_not_widen_ordinary_native_admission() -> Result<(), &'static str> {
        let pos = BlockPos::new(2, 70, 4);
        let campfire = CampfireBlockEntity::new(pos);
        let beef = Item::from_registry_key("minecraft:beef").ok_or("beef")?;
        *campfire.items[2].lock().map_err(|_| "cooking slot")? = ItemStack::new(1, beef);
        campfire.cooking_times[2].store(17, Ordering::Relaxed);
        campfire.cooking_total_times[2].store(600, Ordering::Relaxed);
        let image = block_entity_nbt(&campfire);
        let state = Block::CAMPFIRE.default_state.id;
        let mut prior = BlockCellSnapshot {
            state: BlockStateId::AIR,
            incarnation: 0,
            entity: None,
        };
        assert!(!valid_entity(state, pos, Some(&image)));
        assert!(!valid_mounted_campfire_release(false, &prior, state, pos, Some(&image)));
        assert!(valid_mounted_campfire_release(true, &prior, state, pos, Some(&image)));
        assert!(valid_mounted_campfire_release(
            true,
            &prior,
            Block::SOUL_CAMPFIRE.default_state.id,
            pos,
            Some(&image),
        ));
        for dry in [state, Block::SOUL_CAMPFIRE.default_state.id] {
            let wet = CampfireBlockEntity::waterlogged_state(dry).ok_or("wet campfire state")?;
            assert!(wet.is_waterlogged());
            assert!(CampfireBlockEntity::valid_waterlogging_image(wet, pos, &image));
            assert!(valid_mounted_campfire_image(dry, pos, &image));
            assert!(!valid_mounted_campfire_image(wet, pos, &image));
            assert!(!valid_mounted_campfire_release(true, &prior, wet, pos, Some(&image)));
        }
        assert!(!valid_mounted_campfire_release(
            true,
            &prior,
            state,
            BlockPos::new(3, 70, 4),
            Some(&image),
        ));
        assert!(!valid_mounted_campfire_release(true, &prior, state, pos, None));
        prior.incarnation = 1;
        assert!(!valid_mounted_campfire_release(true, &prior, state, pos, Some(&image)));
        prior.incarnation = 0;
        prior.state = state;
        assert!(!valid_mounted_campfire_release(true, &prior, state, pos, Some(&image)));
        prior.state = BlockStateId::AIR;
        prior.entity = Some(image.clone());
        assert!(!valid_mounted_campfire_release(true, &prior, state, pos, Some(&image)));
        Ok(())
    }
}
