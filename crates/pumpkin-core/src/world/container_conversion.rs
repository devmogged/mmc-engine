//! Deferred-container proposals run outside world and inventory locks.
//! Transactions support untouched native chests, barrels, shulker boxes, pots and brushables.
use super::{
    Arc, Block, BlockFlags, BlockPos, BlockStateId, NbtCompound, World, border::Worldborder,
};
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
        atomic::{AtomicI64, AtomicU8, Ordering},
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

fn supported(state: BlockStateId, nbt: &NbtCompound) -> bool {
    let block = state.to_block();
    let expected_id = if ChestLikeProperties::handles_block_id(block.id) {
        if ChestLikeProperties::from_state_id(state).r#type != ChestType::Single {
            return false;
        }
        if block == &Block::TRAPPED_CHEST {
            TrappedChestBlockEntity::ID
        } else {
            ChestBlockEntity::ID
        }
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
    loot: &'a Mutex<Option<String>>,
    seed: NativeSeed<'a>,
    access: &'a AtomicU8,
}

enum NativeSeed<'a> {
    Fixed(i64),
    Atomic(&'a AtomicI64),
    Locked(&'a Mutex<i64>),
}

impl NativeSeed<'_> {
    fn get(&self) -> i64 {
        match self {
            Self::Fixed(seed) => *seed,
            Self::Atomic(seed) => seed.load(Ordering::Acquire),
            Self::Locked(seed) => *seed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        }
    }
}

enum NativeSlots<'a> {
    Inventory(&'a RwLock<[ItemStack; 27]>),
    Single(&'a Mutex<Option<ItemStack>>),
}

impl NativeSlots<'_> {
    fn commit_if_empty(self, commit: impl FnOnce() -> bool) -> bool {
        match self {
            Self::Inventory(items) => {
                let items = items
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                items.iter().all(ItemStack::is_empty) && commit()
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
                    seed: NativeSeed::Fixed(entity.loot_table_seed),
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
            seed: NativeSeed::Atomic(&pot.loot_table_seed),
            access: &pot.inventory_access,
        });
    }
    if let Some(brushable) = entity.as_any().downcast_ref::<BrushableBlockBlockEntity>() {
        return Some(NativeSource {
            items: NativeSlots::Single(&brushable.item),
            loot: &brushable.loot_table,
            seed: NativeSeed::Locked(&brushable.loot_table_seed),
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
            entities.insert(pos, Arc::new(entity));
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
        || (ChestLikeProperties::handles_block_id(block.id)
            && ChestLikeProperties::from_state_id(state).r#type == ChestType::Single)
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
                let mut loot = container
                    .loot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if loot.as_deref() != source.get_string("LootTable")
                    || container.seed.get() != source.get_long("LootTableSeed").unwrap_or(0)
                {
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

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_nbt::tag::NbtTag;

    #[test]
    fn border_override_still_requires_the_whole_loaded_neighborhood() {
        let border = Worldborder::new(8.0, 8.0, 8.0, 0, 0, 0);
        let inside = BlockPos::new(8, 0, 8);
        let outside = BlockPos::new(40, 0, 8);
        assert!(neighborhood_ready(inside, Some(&border), |chunk| {
            chunk == Vector2::new(0, 0)
        }));
        assert!(!neighborhood_ready(outside, Some(&border), |_| true));
        assert!(neighborhood_ready(outside, None, |_| true));
        assert!(!neighborhood_ready(outside, None, |chunk| {
            chunk != Vector2::new(4, 2)
        }));
    }

    fn unopened() -> NbtCompound {
        let mut nbt = NbtCompound::new();
        nbt.put_string("id", "minecraft:chest".to_owned());
        nbt.put_string("LootTable", "minecraft:chests/desert_pyramid".to_owned());
        nbt.put_long("LootTableSeed", 8451212618467398019);
        nbt
    }

    #[test]
    fn accepts_unopened_supported_native_container_families() {
        let single = Block::CHEST.default_state.id;
        let base = unopened();
        assert_eq!(
            ChestLikeProperties::from_state_id(single).r#type,
            ChestType::Single
        );
        assert!(supported(single, &base));
        assert!(!supported(Block::TRAPPED_CHEST.default_state.id, &base));
        assert!(!supported(Block::BARREL.default_state.id, &base));
        assert!(supported(Block::COPPER_CHEST.default_state.id, &base));
        assert!(supported(
            Block::WAXED_OXIDIZED_COPPER_CHEST.default_state.id,
            &base
        ));
        for (block, id) in [
            (&Block::TRAPPED_CHEST, TrappedChestBlockEntity::ID),
            (&Block::BARREL, BarrelBlockEntity::ID),
            (&Block::SHULKER_BOX, ShulkerBoxBlockEntity::ID),
        ] {
            let mut nbt = base.clone();
            nbt.put_string("id", id.to_owned());
            assert!(supported(block.default_state.id, &nbt));
            nbt.put_string("lock", "secret".to_owned());
            assert!(supported(block.default_state.id, &nbt));
        }
        let other_half = Block::CHEST
            .states
            .iter()
            .find(|candidate| {
                ChestLikeProperties::from_state_id(candidate.id).r#type != ChestType::Single
            })
            .expect("vanilla double chest state");
        assert!(!supported(other_half.id, &base));

        let mut already_opened = base.clone();
        already_opened.put_list("Items", vec![NbtTag::Compound(NbtCompound::new())]);
        assert!(!supported(single, &already_opened));

        let mut explicitly_empty = base.clone();
        explicitly_empty.put_list("Items", Vec::<NbtTag>::new());
        assert!(supported(single, &explicitly_empty));

        let mut invalid_item_encoding = base.clone();
        invalid_item_encoding.put_int("Items", 4);
        assert!(!supported(single, &invalid_item_encoding));

        for key in ["Lock", "lock"] {
            let mut locked = base.clone();
            locked.put_string(key, "secret".to_owned());
            assert!(supported(single, &locked));
        }
        let mut no_table = base.clone();
        no_table.child_tags.remove("LootTable");
        assert!(!supported(single, &no_table));
        let mut missing_id = base;
        missing_id.put_string("id", "minecraft:barrel".to_owned());
        assert!(!supported(single, &missing_id));
    }

    #[test]
    fn single_slot_candidates_must_be_unopened_and_unbrushed() {
        for (block, id) in [
            (&Block::DECORATED_POT, DecoratedPotBlockEntity::ID),
            (&Block::SUSPICIOUS_SAND, BrushableBlockBlockEntity::ID),
            (&Block::SUSPICIOUS_GRAVEL, BrushableBlockBlockEntity::ID),
        ] {
            let mut nbt = unopened();
            nbt.put_string("id", id.to_owned());
            assert!(supported(block.default_state.id, &nbt));
            let mut occupied = nbt.clone();
            occupied.put_compound("item", NbtCompound::new());
            assert!(!supported(block.default_state.id, &occupied));
            if id == BrushableBlockBlockEntity::ID {
                let mut props = SuspiciousSandLikeProperties::default(block);
                props.dusted = 1;
                assert!(!supported(props.to_state_id(block), &nbt));
                nbt.put_int("hits", 1);
                assert!(!supported(block.default_state.id, &nbt));
            }
        }
    }

    #[test]
    fn occupied_single_slot_cannot_reserve_conversion() {
        let item = Mutex::new(Some(ItemStack::new(1, &pumpkin_data::item::Item::BRICK)));
        let access = AtomicU8::new(0);
        assert!(!NativeSlots::Single(&item).commit_if_empty(|| {
            access.store(2, Ordering::Release);
            true
        }));
        assert!(claim_vanilla_inventory(&access));
        assert_eq!(access.load(Ordering::Acquire), 1);
    }
}
