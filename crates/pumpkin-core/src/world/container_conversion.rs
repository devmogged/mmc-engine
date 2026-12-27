//! Deferred-container proposals run outside world and inventory locks.
//! Transactions support untouched native chests, barrels, shulker boxes, pots and brushables.
use super::{
    Arc, Block, BlockFlags, BlockPos, BlockStateId, NbtCompound, World, border::Worldborder,
};
use crate::block::blocks::chests::{chest_properties, registered_chest_template};
use crate::block::entities::{
    BlockEntity, barrel::BarrelBlockEntity, brushable_block::BrushableBlockBlockEntity,
    chest::ChestBlockEntity, content::ContentBlockEntity, decorated_pot::DecoratedPotBlockEntity,
    shulker_box::ShulkerBoxBlockEntity, trapped_chest::TrappedChestBlockEntity,
};
use pumpkin_data::block_properties::{
    BlockProperties, ChestLikeProperties, ChestType, SuspiciousSandLikeProperties,
};
use pumpkin_data::{
    item_stack::ItemStack,
    tag::{self, Taggable},
};
use pumpkin_util::math::vector2::Vector2;
use pumpkin_world::chunk::io::Dirtiable;
use std::{
    cell::Cell,
    sync::{
        Mutex, OnceLock, RwLock,
        atomic::{AtomicU8, Ordering},
    },
};

pub enum Proposal {
    Pass,
    Defer,
    Replace(BlockStateId, NbtCompound),
    /// Allow conversion outside the border when the entire neighborhood is already loaded.
    ReplaceIgnoringBorder(BlockStateId, NbtCompound),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pass,
    Deferred,
    Converted,
}

type Hook = fn(&World, BlockPos, BlockStateId, &NbtCompound) -> Proposal;
static HOOK: OnceLock<Hook> = OnceLock::new();
thread_local! { static IN_PROPOSAL: Cell<bool> = const { Cell::new(false) }; }

pub fn install(hook: Hook) -> bool {
    HOOK.set(hook).is_ok()
}

#[inline]
pub(crate) fn is_installed() -> bool {
    HOOK.get().is_some()
}

// A chest-shaped carrier alone does not guarantee native inventory semantics.
// Keep the source ID for the proposal and read only the properties via its template.
fn single_chest_entity(state: BlockStateId) -> Option<&'static str> {
    let block = state.to_block();
    let template = if state.is_vanilla() {
        ChestLikeProperties::handles_block_id(block.id).then_some(block)?
    } else {
        registered_chest_template(block)?
    };
    if chest_properties(state).r#type != ChestType::Single {
        return None;
    }
    Some(if template == &Block::TRAPPED_CHEST {
        TrappedChestBlockEntity::ID
    } else {
        ChestBlockEntity::ID
    })
}

fn supported(state: BlockStateId, nbt: &NbtCompound) -> bool {
    let block = state.to_block();
    let expected_id = if let Some(id) = single_chest_entity(state) {
        id
    } else if block == &Block::BARREL {
        BarrelBlockEntity::ID
    } else if block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES) {
        ShulkerBoxBlockEntity::ID
    } else if block == &Block::DECORATED_POT {
        if nbt.get("item").is_some() {
            return false;
        }
        DecoratedPotBlockEntity::ID
    } else if block == &Block::SUSPICIOUS_SAND || block == &Block::SUSPICIOUS_GRAVEL {
        if nbt.get("item").is_some()
            || nbt.get("hits").is_some()
            || nbt.get("hit_direction").is_some()
            || nbt.get("direction").is_some()
            || SuspiciousSandLikeProperties::from_state_id(state).dusted != 0
        {
            return false;
        }
        BrushableBlockBlockEntity::ID
    } else {
        return false;
    };
    nbt.get_string("id") == Some(expected_id)
        && nbt
            .get_string("LootTable")
            .is_some_and(|key| !key.is_empty())
        && (nbt.get("Items").is_none()
            || nbt
                .get_list("Items")
                .is_some_and(<[pumpkin_nbt::tag::NbtTag]>::is_empty))
}

struct NativeSource<'a> {
    items: NativeSlots<'a>,
    loot: &'a crate::block::entities::loot_table::LootTableSlot,
    access: &'a AtomicU8,
}

enum NativeSlots<'a> {
    Inventory(&'a RwLock<Option<Box<[ItemStack; 27]>>>),
    Single(&'a Mutex<Option<ItemStack>>),
}

impl NativeSlots<'_> {
    fn commit_if_empty(self, commit: impl FnOnce() -> bool) -> bool {
        match self {
            Self::Inventory(items) => {
                let items = items
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                items
                    .as_deref()
                    .is_none_or(|slots| slots.iter().all(ItemStack::is_empty))
                    && commit()
            }
            Self::Single(item) => {
                let item = item
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                item.as_ref().is_none_or(ItemStack::is_empty) && commit()
            }
        }
    }
}

/// Mark inventory as exposed, or reject a stale source that has been converted.
pub(crate) fn claim_vanilla_inventory(access: &AtomicU8) -> bool {
    matches!(
        access.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire),
        Ok(_) | Err(1)
    )
}

fn native_source(entity: &dyn BlockEntity) -> Option<NativeSource<'_>> {
    macro_rules! source {
        ($ty:ty) => {
            if let Some(entity) = entity.as_any().downcast_ref::<$ty>() {
                return Some(NativeSource {
                    items: NativeSlots::Inventory(&entity.items),
                    loot: &entity.loot_table,
                    access: &entity.inventory_access,
                });
            }
        };
    }
    source!(ChestBlockEntity);
    source!(TrappedChestBlockEntity);
    source!(BarrelBlockEntity);
    source!(ShulkerBoxBlockEntity);
    if let Some(pot) = entity.as_any().downcast_ref::<DecoratedPotBlockEntity>() {
        return Some(NativeSource {
            items: NativeSlots::Single(&pot.item),
            loot: &pot.loot_table,
            access: &pot.inventory_access,
        });
    }
    if let Some(brushable) = entity.as_any().downcast_ref::<BrushableBlockBlockEntity>() {
        return Some(NativeSource {
            items: NativeSlots::Single(&brushable.item),
            loot: &brushable.loot_table,
            access: &brushable.inventory_access,
        });
    }
    None
}

/// Propose only for the pending record; live conversion has a separate guard.
/// A successful conversion commits before publishing any entity to a caller.
pub(super) fn pending(world: &World, pos: BlockPos, commit: bool) -> Outcome {
    let Some(hook) = HOOK.get() else {
        return Outcome::Pass;
    };
    let chunk_pos = pos.chunk_position();
    let relative = pos.chunk_relative_position();
    let Some((state, source)) = world
        .level
        .read_chunk_sync(&chunk_pos, |chunk| {
            let pending = chunk
                .pending_block_entities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if world
                .block_entities
                .get(&chunk_pos)
                .is_some_and(|entities| entities.contains_key(&pos))
            {
                return None;
            }
            let state = chunk.section.get_block_absolute_y(
                relative.x as usize,
                relative.y,
                relative.z as usize,
            )?;
            let nbt = pending.get(&pos)?;
            supported(state, nbt).then(|| (state, nbt.clone()))
        })
        .flatten()
    else {
        return Outcome::Pass;
    };
    replace(world, pos, state, &source, None, *hook, commit)
}

/// Called before loot unpack, and when a live entity with newly assigned
/// deferred loot is discovered by migration.
///
/// An already exposed vanilla
/// inventory stays vanilla rather than invalidating another owner's handle.
pub fn live(world: &World, entity: &Arc<dyn BlockEntity>, commit: bool) -> Outcome {
    let Some(hook) = HOOK.get() else {
        return Outcome::Pass;
    };
    let Some(container) = native_source(entity.as_ref()) else {
        return Outcome::Pass;
    };
    match container.access.load(Ordering::Acquire) {
        2 => return Outcome::Converted,
        1 => return Outcome::Pass,
        _ => {}
    }
    if !entity.has_loot_table() {
        return Outcome::Pass;
    }
    let pos = entity.get_position();
    let Some(state) = world.get_block_state_id_if_loaded(&pos) else {
        return Outcome::Deferred;
    };
    let source = super::block_entity_nbt(entity.as_ref());
    if !supported(state, &source) {
        return Outcome::Pass;
    }
    let outcome = replace(world, pos, state, &source, Some(entity), *hook, commit);
    if outcome == Outcome::Deferred {
        world
            .pending_block_entity_migrations
            .push(pos.chunk_position());
    }
    outcome
}

/// Convert a native inventory only when the block-entity map is the sole owner.
///
/// A screen, hopper or other borrowed inventory pins the old entity until its
/// operation completes. New borrowers are excluded at commit.
pub fn populated(
    world: &World,
    pos: BlockPos,
    propose: impl FnOnce(BlockStateId, &NbtCompound) -> Option<(BlockStateId, NbtCompound)>,
) -> bool {
    if !world.is_in_build_limit(pos) {
        return false;
    }
    let Some(state) = world.get_block_state_id_if_loaded(&pos) else {
        return false;
    };
    if !populated_family(state) {
        return false;
    }
    let Some(previous) = world.get_block_entity(&pos) else {
        return false;
    };
    let Some(native) = native_source(previous.as_ref()) else {
        return false;
    };
    let NativeSlots::Inventory(items) = &native.items else {
        return false;
    };
    let snapshot = super::block_entity_nbt(previous.as_ref());
    if !has_populated_slots(&snapshot) {
        return false;
    }
    let Some((destination, mut data)) = propose(state, &snapshot) else {
        return false;
    };
    let Some(id) = prepare_populated_destination(pos, destination, &snapshot, &mut data) else {
        return false;
    };

    let chunk_pos = pos.chunk_position();
    let relative = pos.chunk_relative_position();
    let mutation = world.block_mutation();
    let committed = world
        .level
        .read_chunk_sync(&chunk_pos, |chunk| {
            if chunk.has_pending_post_processing() {
                return false;
            }
            let Ok(mut pending) = chunk.pending_block_entities.lock() else {
                return false;
            };
            let mut entities = world.block_entities.entry(chunk_pos).or_default();
            if !entities
                .get(&pos)
                .is_some_and(|current| Arc::ptr_eq(current, &previous))
                || Arc::strong_count(&previous) != 2
                || world.custom_block_entity_data.contains_key(&pos)
                || super::block_entity_nbt(previous.as_ref()) != snapshot
            {
                return false;
            }
            let Ok(slots) = items.read() else {
                return false;
            };
            if snapshot.get_list("Items").map_or(0, <[_]>::len)
                != slots.iter().filter(|stack| !stack.is_empty()).count()
            {
                return false;
            }
            if chunk
                .set_block_absolute_y_if(
                    relative.x as usize,
                    relative.y,
                    relative.z as usize,
                    destination,
                    |current| {
                        current == state
                            && !super::is_protected_cell(current)
                            && !super::is_protected_cell(destination)
                    },
                )
                .is_none()
            {
                return false;
            }
            native.access.store(2, Ordering::Release);
            let entity = ContentBlockEntity::from_saved(id, &data, pos);
            if let Some(weak) = world.weak_self() {
                entity.set_world(weak);
            }
            let entity: Arc<dyn BlockEntity> = Arc::new(entity);
            entities.insert(pos, Arc::clone(&entity));
            world.track_tickable_block_entity(chunk_pos, pos, &entity);
            pending.insert(pos, data);
            world.clear_block_entity_metadata(&pos);
            chunk.mark_dirty(true);
            true
        })
        .unwrap_or(false);
    drop(mutation);
    if committed {
        notify_populated_conversion(world, pos, state, destination);
    }
    committed
}

fn prepare_populated_destination(
    pos: BlockPos,
    destination: BlockStateId,
    snapshot: &NbtCompound,
    data: &mut NbtCompound,
) -> Option<&'static str> {
    let id = pumpkin_data::content::state(destination.as_u32())?.entity?;
    data.put_string("id", id.to_owned());
    data.put_int("x", pos.0.x);
    data.put_int("y", pos.0.y);
    data.put_int("z", pos.0.z);
    ["Lock", "lock", "CustomName", "custom_name"]
        .into_iter()
        .all(|key| snapshot.get(key) == data.get(key))
        .then_some(id)
}

fn notify_populated_conversion(
    world: &World,
    pos: BlockPos,
    state: BlockStateId,
    destination: BlockStateId,
) {
    if let Some(world) = world.weak_self().and_then(|weak| weak.upgrade()) {
        world.on_block_state_set(
            &pos,
            state,
            destination,
            BlockFlags::NOTIFY_LISTENERS
                | BlockFlags::NOTIFY_NEIGHBORS
                | BlockFlags::SKIP_DROPS
                | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
                | BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK,
            true,
        );
    }
}

fn populated_family(state: BlockStateId) -> bool {
    let block = state.to_block();
    block == &Block::BARREL
        || block.has_tag(&tag::Block::MINECRAFT_SHULKER_BOXES)
        || single_chest_entity(state).is_some()
}

fn has_populated_slots(snapshot: &NbtCompound) -> bool {
    snapshot.get("LootTable").is_none()
        && snapshot
            .get_list("Items")
            .is_some_and(|items| !items.is_empty())
}

/// The index of saved candidates is advisory. The actual replacement still
/// checks the loaded inventory and source state under the normal fence.
pub fn saved_populated_positions(
    chunk: &pumpkin_world::chunk::ChunkData,
    bounds: Option<(BlockPos, BlockPos)>,
) -> Vec<BlockPos> {
    if chunk.status != pumpkin_data::chunk::ChunkStatus::Full {
        return Vec::new();
    }
    let pending = chunk
        .pending_block_entities
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pending
        .iter()
        .filter_map(|(&pos, record)| {
            if !within_bounds(bounds, pos) || !has_populated_slots(record) {
                return None;
            }
            let relative = pos.chunk_relative_position();
            let state = chunk.section.get_block_absolute_y(
                relative.x as usize,
                relative.y,
                relative.z as usize,
            )?;
            populated_family(state).then_some(pos)
        })
        .collect()
}

fn within_bounds(bounds: Option<(BlockPos, BlockPos)>, pos: BlockPos) -> bool {
    bounds.is_none_or(|(lo, hi)| {
        (lo.0.x..=hi.0.x).contains(&pos.0.x)
            && (lo.0.y..=hi.0.y).contains(&pos.0.y)
            && (lo.0.z..=hi.0.z).contains(&pos.0.z)
    })
}

/// Snapshot block-entity positions in loaded chunks without activating the
/// entities. The conversion itself rechecks each position after the scan.
pub fn loaded_positions(world: &World, bounds: Option<(BlockPos, BlockPos)>) -> Vec<BlockPos> {
    let in_bounds = |pos| within_bounds(bounds, pos);
    let mut positions = Vec::new();
    // Release loaded-map guards before taking any world block-entity locks.
    let keys: Vec<_> = world
        .level
        .loaded_chunks
        .iter()
        .map(|chunk| *chunk.key())
        .collect();
    for key in keys {
        if bounds.is_some_and(|(lo, hi)| {
            let min = lo.chunk_position();
            let max = hi.chunk_position();
            !(min.x..=max.x).contains(&key.x) || !(min.y..=max.y).contains(&key.y)
        }) {
            continue;
        }
        world.level.read_chunk_sync(&key, |chunk| {
            if let Ok(pending) = chunk.pending_block_entities.lock() {
                positions.extend(pending.keys().copied().filter(|pos| in_bounds(*pos)));
            }
        });
        if let Some(live) = world.block_entities.get(&key) {
            positions.extend(live.keys().copied().filter(|pos| in_bounds(*pos)));
        }
    }
    positions.sort_unstable_by_key(|pos| (pos.0.x, pos.0.y, pos.0.z));
    positions.dedup();
    positions
}

fn neighborhood_ready(
    pos: BlockPos,
    border: Option<&Worldborder>,
    is_loaded: impl Fn(Vector2<i32>) -> bool,
) -> bool {
    if border.is_some_and(|border| !border.contains_block(pos.0.x, pos.0.z)) {
        return false;
    }
    let chunk = pos.chunk_position();
    (-2..=2).all(|dx| {
        (-2..=2).all(|dz| {
            let neighbor = Vector2::new(chunk.x + dx, chunk.y + dz);
            // With border checks enabled, skip wholly out-of-border neighbors.
            // With checks disabled, every neighbor must be loaded.
            border.is_some_and(|border| {
                let x = f64::from(neighbor.x * 16 + 8);
                let z = f64::from(neighbor.y * 16 + 8);
                !border.is_within_bounds(x, z, 8.0)
            }) || is_loaded(neighbor)
        })
    })
}

// Keep the compare-and-swap transaction and lock ordering visible together.
#[allow(clippy::too_many_lines)]
fn replace(
    world: &World,
    pos: BlockPos,
    state: BlockStateId,
    source: &NbtCompound,
    previous: Option<&Arc<dyn BlockEntity>>,
    hook: Hook,
    commit: bool,
) -> Outcome {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            IN_PROPOSAL.set(false);
        }
    }
    let _mutation = world.block_mutation();
    let chunk_pos = pos.chunk_position();
    let relative = pos.chunk_relative_position();
    if commit {
        let border = world
            .worldborder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if border.contains_block(pos.0.x, pos.0.z)
            && !neighborhood_ready(pos, Some(&border), |neighbor| {
                world.level.is_chunk_loaded(&neighbor)
            })
        {
            return Outcome::Deferred;
        }
    }
    if IN_PROPOSAL.replace(true) {
        return Outcome::Deferred;
    }
    let proposal = {
        let _guard = Guard;
        hook(world, pos, state, source)
    };
    let (destination, mut data, check_border) = match proposal {
        Proposal::Pass => return Outcome::Pass,
        Proposal::Defer => return Outcome::Deferred,
        Proposal::Replace(state, nbt) => (state, nbt, true),
        Proposal::ReplaceIgnoringBorder(state, nbt) => (state, nbt, false),
    };
    // Lazy readers and parallel hopper ticks must not run replacement
    // callbacks. The active chunk migration boundary performs the commit.
    if !commit {
        return Outcome::Deferred;
    }
    // No force-loading. A generated chunk may still need postprocessing.
    let ready = {
        let border = check_border.then(|| {
            world
                .worldborder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        neighborhood_ready(pos, border.as_deref(), |neighbor| {
            world.level.is_chunk_loaded(&neighbor)
        })
    };
    if !ready {
        return Outcome::Deferred;
    }
    let Some(id) =
        pumpkin_data::content::state(destination.as_u32()).and_then(|entry| entry.entity)
    else {
        return Outcome::Deferred;
    };
    if data.get_string("LootTable") != source.get_string("LootTable")
        || data.get_long("LootTableSeed").unwrap_or(0)
            != source.get_long("LootTableSeed").unwrap_or(0)
        || ["lock", "Lock"]
            .into_iter()
            .any(|key| data.get(key) != source.get(key))
    {
        return Outcome::Deferred;
    }
    data.put_string("id", id.to_owned());
    data.put_int("x", pos.0.x);
    data.put_int("y", pos.0.y);
    data.put_int("z", pos.0.z);
    let entity: Arc<dyn BlockEntity> = Arc::new(ContentBlockEntity::from_saved(id, &data, pos));
    let Some(world_arc) = world.weak_self().and_then(|weak| weak.upgrade()) else {
        return Outcome::Deferred;
    };
    let converted = world
        .level
        .read_chunk_sync(&chunk_pos, |chunk| {
            if chunk.has_pending_post_processing() {
                return false;
            }
            let mut pending = chunk
                .pending_block_entities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut entities = world.block_entities.entry(chunk_pos).or_default();
            let write = || {
                chunk
                    .set_block_absolute_y_if(
                        relative.x as usize,
                        relative.y,
                        relative.z as usize,
                        destination,
                        |current| {
                            current == state
                                && !super::is_protected_cell(current)
                                && !super::is_protected_cell(destination)
                        },
                    )
                    .is_some()
            };
            if let Some(previous) = previous {
                if !entities
                    .get(&pos)
                    .is_some_and(|current| Arc::ptr_eq(current, previous))
                {
                    return false;
                }
                let Some(container) = native_source(previous.as_ref()) else {
                    return false;
                };
                // The pending copy can include metadata that vanilla does not
                // understand. Do not replace a live record if that differs.
                if pending.get(&pos) != Some(source) {
                    return false;
                }
                let Some(mut loot) = container.loot.lock_if_initialized() else {
                    return false;
                };
                if loot.as_ref().is_none_or(|(key, seed)| {
                    Some(key.as_str()) != source.get_string("LootTable")
                        || *seed != source.get_long("LootTableSeed").unwrap_or(0)
                }) {
                    return false;
                }
                if !container.items.commit_if_empty(|| {
                    if container
                        .access
                        .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                    {
                        return false;
                    }
                    if !write() {
                        container.access.store(0, Ordering::Release);
                        return false;
                    }
                    // No stale Arc can obtain a vanilla inventory or unpack this key.
                    *loot = None;
                    true
                }) {
                    return false;
                }
            } else if pending.get(&pos) != Some(source) || entities.contains_key(&pos) || !write() {
                return false;
            }
            // State CAS rejects changed blocks. Pending and entity-map locks prevent
            // a lazy materialization or snapshot from observing the intermediate.
            entities.insert(pos, entity.clone());
            world.track_tickable_block_entity(chunk_pos, pos, &entity);
            pending.insert(pos, data.clone());
            world.clear_block_entity_metadata(&pos);
            chunk.mark_dirty(true);
            true
        })
        .unwrap_or(false);
    if !converted {
        return Outcome::Deferred;
    }
    // Notify only after both representations have been published.
    world_arc.on_block_state_set(
        &pos,
        state,
        destination,
        BlockFlags::NOTIFY_LISTENERS
            | BlockFlags::NOTIFY_NEIGHBORS
            | BlockFlags::SKIP_BLOCK_ADDED_CALLBACK
            | BlockFlags::SKIP_BLOCK_ENTITY_REPLACED_CALLBACK,
        true,
    );
    Outcome::Converted
}
