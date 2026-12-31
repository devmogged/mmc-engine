//! Isolated custom-registry regression for the ordinary native falling source.
use std::{
    path::Path,
    sync::{Arc, Weak},
};

use arc_swap::ArcSwap;
use pumpkin_config::{lighting::LightingEngineConfig, world::LevelConfig};
use pumpkin_core::{
    block::{
        blocks::falling::FallingBlock,
        registry::{default_registry, install_content_behaviour},
    },
    entity::{EntityBase, falling::FallingEntity},
    world::{World, install_protected_cell_hook},
};
use pumpkin_data::{
    Block, BlockStateId,
    content::{BlockDefinition, Registry, StateDefinition, StatePredicates, is_lazy_entity},
    dimension::Dimension,
    entity::EntityType,
    item::Item,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::{
    math::{boundingbox::BoundingBox, position::BlockPos, vector3::Vector3},
    world_seed::Seed,
};
use pumpkin_world::{chunk::ChunkData, level::Level, world::BlockFlags, world_info::LevelData};

fn definition(name: &str, lazy_entity: bool, carrier: &Block) -> BlockDefinition {
    BlockDefinition {
        name: name.into(),
        display_name: name.into(),
        entity: Some(name.into()),
        lazy_entity,
        item_carrier: &Item::PAPER,
        item_alias: None,
        item_components: Vec::new(),
        material: None,
        fire: None,
        experience: None,
        states: vec![StateDefinition {
            properties: Arc::default(),
            physical: Block::STONE.default_state,
            luminance: None,
            face_support: None,
            connections: None,
            predicates: StatePredicates::default(),
            water_fill: None,
            random_ticks: false,
            carrier: carrier.default_state.id,
            carrier_replacement: None,
            shape: Vec::new(),
        }],
    }
}

fn world(path: &Path) -> Result<Arc<World>, Box<dyn std::error::Error>> {
    let dimension = Dimension::OVERWORLD.clone();
    // This synthetic full chunk tests persisted falling state, not lighting.
    // Use the native uniform-light mode so loading does not regenerate it
    // from the Features stage solely to relight its empty fixture sections.
    let config = LevelConfig {
        lighting: LightingEngineConfig::Full,
        ..LevelConfig::default()
    };
    let world = World::load(
        Level::from_root_folder(&config, path.to_path_buf(), 0, dimension.clone())?,
        Arc::new(ArcSwap::from_pointee(LevelData::default(Seed(0)))),
        dimension,
        default_registry(),
        Weak::new(),
    );
    world.attach_level_hooks();
    Ok(world)
}

fn falling_in_arena(world: &World) -> Vec<Arc<dyn EntityBase>> {
    world.get_entities_of_type_at_box(
        &BoundingBox::new(Vector3::new(0.0, 60.0, 0.0), Vector3::new(16.0, 80.0, 16.0)),
        |kind| kind == &EntityType::FALLING_BLOCK,
    )
}

fn no_pending_wrapper(chunk: &ChunkData, pos: &BlockPos) -> bool {
    !chunk
        .pending_block_entities
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(pos)
}

fn assert_absent_wrapper(world: &World, chunk: &ChunkData, pos: &BlockPos) {
    assert!(world.get_live_block_entity(pos).is_none());
    assert!(no_pending_wrapper(chunk, pos));
}

fn seed_cell(chunk: &ChunkData, pos: BlockPos, state: BlockStateId) {
    chunk.set_block_absolute_y(pos.0.x as usize, pos.0.y, pos.0.z as usize, state);
}

fn reject_fall(world: &Arc<World>, pos: BlockPos, state: BlockStateId) {
    let before = world.get_block_state_id_if_loaded(&pos);
    let count = falling_in_arena(world).len();
    assert!(FallingEntity::fall_exact(world, pos, state).is_none());
    assert_eq!(world.get_block_state_id_if_loaded(&pos), before);
    assert_eq!(falling_in_arena(world).len(), count);
}

#[tokio::test(flavor = "multi_thread")]
async fn untouched_lazy_fall_survives_saved_due_tick_without_discarding_any_entity_record()
-> Result<(), Box<dyn std::error::Error>> {
    // This is one test in a separate integration binary: the content and
    // behavior registries are process-wide and installed exactly once.
    let registry_dir = tempfile::tempdir()?;
    let registry = Registry::open(
        &registry_dir.path().join("registry.dat"),
        &[
            definition("test:lazy_falling", true, &Block::NOTE_BLOCK),
            definition("test:eager_falling", false, &Block::BROWN_MUSHROOM_BLOCK),
            definition("test:protected_falling", true, &Block::RED_MUSHROOM_BLOCK),
        ],
        &[],
    )?;
    let lazy = registry
        .block("test:lazy_falling")
        .ok_or("missing lazy block")?
        .default_state
        .id;
    let eager = registry
        .block("test:eager_falling")
        .ok_or("missing eager block")?
        .default_state
        .id;
    let protected = registry
        .block("test:protected_falling")
        .ok_or("missing protected block")?
        .default_state
        .id;
    registry.install()?;
    assert!(is_lazy_entity(lazy) && lazy.to_state().has_block_entity());
    assert!(!is_lazy_entity(eager) && eager.to_state().has_block_entity());
    assert!(install_content_behaviour(Arc::new(FallingBlock)));
    assert!(install_protected_cell_hook(
        |state| state.to_block().name == "test:protected_falling",
        |_, _, _| false,
    ));

    saved_due_tick(lazy).await?;
    invalid_preimages(lazy, eager, protected).await
}

async fn saved_due_tick(lazy: BlockStateId) -> Result<(), Box<dyn std::error::Error>> {
    let folder = tempfile::tempdir()?;
    let pos = BlockPos::new(8, 65, 8);
    let chunk_pos = pos.chunk_position();
    let warm = world(folder.path())?;
    let chunk = ChunkData::empty_sync(0, 0);
    warm.level.loaded_chunks.insert(chunk_pos, chunk.clone());
    let warm_ticket = warm.chunk_load_ticket(chunk_pos, false);
    assert!(!warm.level.chunk_eviction_in_progress(&chunk_pos));
    warm.set_block_state(
        &pos.down(),
        Block::OBSIDIAN.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    warm.set_block_state(&pos, lazy, BlockFlags::NOTIFY_ALL);
    assert_absent_wrapper(&warm, &chunk, &pos);
    warm.tick_chunks();
    warm.tick_chunks();
    assert_eq!(warm.get_block_state_id_if_loaded(&pos), Some(lazy));
    assert!(falling_in_arena(&warm).is_empty());
    assert!(!warm.is_block_tick_scheduled(&pos, lazy.to_block()));

    warm.set_block_state(&pos.down(), BlockStateId::AIR, BlockFlags::NOTIFY_ALL);
    warm.tick_chunks();
    assert_eq!(warm.get_block_state_id_if_loaded(&pos), Some(lazy));
    let ticks = chunk.block_ticks.to_vec();
    let [pending] = ticks.as_slice() else {
        return Err("expected exactly the remaining native falling tick".into());
    };
    assert_eq!(pending.position, pos);
    assert_eq!(pending.value.id, lazy.to_block().id);
    assert_eq!(pending.delay, 1);
    assert_absent_wrapper(&warm, &chunk, &pos);
    assert!(falling_in_arena(&warm).is_empty());
    warm.level.write_chunk_durable(chunk_pos, chunk).await?;
    drop(warm_ticket);
    warm.level.shutdown().await;
    drop(warm);

    let cold = world(folder.path())?;
    assert_saved_due_tick_preimage(&cold, pos, lazy).await?;

    // Exercise the same real scheduler load (tickets also start it lazily).
    cold.level.ensure_chunk_system_started();
    let cold_ticket = cold.chunk_load_ticket(chunk_pos, false);
    let restored = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        cold.level.try_get_or_fetch_chunk(chunk_pos, Arc::clone),
    )
    .await
    .map_err(|_| "timed out loading saved falling chunk")?
    .ok_or("missing saved falling chunk")?;
    assert!(!cold.level.chunk_eviction_in_progress(&chunk_pos));
    assert_eq!(cold.get_block_state_id_if_loaded(&pos), Some(lazy));
    assert_absent_wrapper(&cold, &restored, &pos);
    assert!(cold.is_block_tick_scheduled(&pos, lazy.to_block()));
    assert!(falling_in_arena(&cold).is_empty());
    cold.tick_chunks();
    assert_eq!(
        cold.get_block_state_id_if_loaded(&pos),
        Some(BlockStateId::AIR)
    );
    assert_absent_wrapper(&cold, &restored, &pos);
    let entities = falling_in_arena(&cold);
    let [actor] = entities.as_slice() else {
        return Err("expected one native falling actor".into());
    };
    let mut nbt = NbtCompound::new();
    actor.write_nbt(&mut nbt);
    assert_eq!(
        nbt.get_compound("BlockState")
            .and_then(|state| state.get_string("Name")),
        Some("test:lazy_falling")
    );
    assert!(
        cold.get_entity_by_uuid(actor.get_entity().entity_uuid)
            .is_some()
    );
    drop(cold_ticket);
    cold.level.shutdown().await;

    Ok(())
}

async fn assert_saved_due_tick_preimage(
    cold: &World,
    pos: BlockPos,
    lazy: BlockStateId,
) -> Result<(), Box<dyn std::error::Error>> {
    let chunk_pos = pos.chunk_position();
    // Inspect the durable image before any cold activation ticket. This
    // distinguishes missing or corrupt persisted state from scheduler loading.
    assert!(!cold.level.is_chunk_loaded(&chunk_pos));
    let stored = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        cold.level.fetch_saved_chunk(chunk_pos),
    )
    .await
    .map_err(|_| "timed out reading persisted falling chunk")??
    .ok_or("missing persisted falling chunk before activation")?;
    assert!(!cold.level.is_chunk_loaded(&chunk_pos));
    assert_eq!(stored.status, pumpkin_data::chunk::ChunkStatus::Full);
    let relative = pos.chunk_relative_position();
    assert_eq!(
        stored
            .section
            .get_block_absolute_y(relative.x as usize, relative.y, relative.z as usize,),
        Some(lazy)
    );
    assert_absent_wrapper(cold, &stored, &pos);
    let saved_ticks = stored.block_ticks.to_vec();
    let [saved_tick] = saved_ticks.as_slice() else {
        return Err("expected exactly one saved native falling tick".into());
    };
    assert_eq!(saved_tick.position, pos);
    assert_eq!(saved_tick.value.id, lazy.to_block().id);
    assert_eq!(saved_tick.delay, 1);
    drop(stored);
    Ok(())
}

async fn invalid_preimages(
    lazy: BlockStateId,
    eager: BlockStateId,
    protected: BlockStateId,
) -> Result<(), Box<dyn std::error::Error>> {
    let chunk_pos = BlockPos::new(8, 65, 8).chunk_position();
    // The positive persisted case above uses only ordinary placement,
    // support changes, scheduled ticks and the real saved-chunk loader.
    // Build deliberate invalid preimages in a separate world to exercise
    // fail-closed source guards without disturbing that case.
    let guard_folder = tempfile::tempdir()?;
    let guards = world(guard_folder.path())?;
    let chunk = ChunkData::empty_sync(0, 0);
    guards.level.loaded_chunks.insert(chunk_pos, chunk.clone());
    let guard_ticket = guards.chunk_load_ticket(chunk_pos, false);
    assert!(!guards.level.chunk_eviction_in_progress(&chunk_pos));

    empty_and_upward_takeoff(&guards, &chunk, lazy)?;

    let occupied = BlockPos::new(4, 65, 2);
    seed_cell(&chunk, occupied, lazy);
    let mut payload = NbtCompound::new();
    payload.put_int("fixture_value", 37);
    assert_eq!(guards.load_block_entity_nbt(occupied, &payload), Some(true));
    let entity = guards
        .get_live_block_entity(&occupied)
        .ok_or("missing written wrapper")?;
    reject_fall(&guards, occupied, lazy);
    let mut unchanged = NbtCompound::new();
    entity.write_nbt(&mut unchanged);
    assert_eq!(unchanged, payload);
    assert!(
        guards
            .get_live_block_entity(&occupied)
            .is_some_and(|current| Arc::ptr_eq(&current, &entity))
    );

    let eager_missing = BlockPos::new(6, 65, 2);
    seed_cell(&chunk, eager_missing, eager);
    reject_fall(&guards, eager_missing, eager);
    assert!(
        guards.get_live_block_entity(&eager_missing).is_none()
            && no_pending_wrapper(&chunk, &eager_missing)
    );

    let wrong_pending = BlockPos::new(8, 65, 2);
    let mut wrong = NbtCompound::new();
    wrong.put_string("id", "test:eager_falling".to_string());
    wrong.put_int("x", wrong_pending.0.x);
    wrong.put_int("y", wrong_pending.0.y);
    wrong.put_int("z", wrong_pending.0.z);
    wrong.put_int("fixture_value", 41);
    reject_pending_record(&guards, &chunk, wrong_pending, lazy, &wrong);

    let malformed_pos = BlockPos::new(10, 65, 2);
    let mut malformed = NbtCompound::new();
    malformed.put_int("fixture_value", 42);
    reject_pending_record(&guards, &chunk, malformed_pos, lazy, &malformed);

    reject_detached_metadata(&guards, &chunk, lazy)?;
    let protected_pos = BlockPos::new(4, 65, 4);
    seed_cell(&chunk, protected_pos, protected);
    reject_fall(&guards, protected_pos, protected);
    let changed_pos = BlockPos::new(6, 65, 4);
    seed_cell(&chunk, changed_pos, Block::STONE.default_state.id);
    reject_fall(&guards, changed_pos, lazy);
    let recomputed = BlockPos::new(8, 65, 4);
    seed_cell(&chunk, recomputed, lazy);
    assert!(FallingEntity::replace_spawn(&guards, recomputed, protected).is_none());
    assert_eq!(guards.get_block_state_id_if_loaded(&recomputed), Some(lazy));
    reject_fall(&guards, BlockPos::new(32, 65, 2), lazy);
    assert_eq!(falling_in_arena(&guards).len(), 2);
    drop(guard_ticket);
    guards.level.shutdown().await;
    Ok(())
}

fn empty_and_upward_takeoff(
    guards: &Arc<World>,
    chunk: &ChunkData,
    lazy: BlockStateId,
) -> Result<(), Box<dyn std::error::Error>> {
    let empty = BlockPos::new(2, 65, 2);
    seed_cell(chunk, empty, lazy);
    let wrapper = guards
        .ensure_content_block_entity(&empty)
        .ok_or("missing empty wrapper")?;
    let mut data = NbtCompound::new();
    wrapper.write_nbt(&mut data);
    assert!(data.is_empty());
    assert!(FallingEntity::fall_exact(guards, empty, lazy).is_some());
    assert_eq!(
        guards.get_block_state_id_if_loaded(&empty),
        Some(BlockStateId::AIR)
    );
    assert_absent_wrapper(guards, chunk, &empty);
    assert_eq!(falling_in_arena(guards).len(), 1);

    let upward = BlockPos::new(8, 65, 6);
    seed_cell(chunk, upward, lazy);
    assert_absent_wrapper(guards, chunk, &upward);
    let actor =
        FallingEntity::fall_exact_upward(guards, upward, lazy).ok_or("missing upward actor")?;
    assert_eq!(
        guards.get_block_state_id_if_loaded(&upward),
        Some(BlockStateId::AIR)
    );
    let mut actor_nbt = NbtCompound::new();
    actor.write_nbt(&mut actor_nbt);
    assert_eq!(actor_nbt.get_float("fallDirection"), Some(1.0));
    assert_absent_wrapper(guards, chunk, &upward);
    assert_eq!(falling_in_arena(guards).len(), 2);

    Ok(())
}

fn reject_pending_record(
    world: &Arc<World>,
    chunk: &ChunkData,
    pos: BlockPos,
    state: BlockStateId,
    record: &NbtCompound,
) {
    seed_cell(chunk, pos, state);
    chunk
        .pending_block_entities
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(pos, record.clone());
    reject_fall(world, pos, state);
    assert_eq!(
        chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&pos),
        Some(record)
    );
}

fn reject_detached_metadata(
    guards: &Arc<World>,
    chunk: &ChunkData,
    lazy: BlockStateId,
) -> Result<(), Box<dyn std::error::Error>> {
    let metadata_pos = BlockPos::new(12, 65, 2);
    seed_cell(chunk, metadata_pos, lazy);
    let mut detached = NbtCompound::new();
    detached.put_int("fixture_value", 43);
    guards
        .custom_block_entity_data
        .insert(metadata_pos, detached.clone());
    reject_fall(guards, metadata_pos, lazy);
    assert_eq!(
        guards
            .custom_block_entity_data
            .get(&metadata_pos)
            .map(|tag| tag.clone()),
        Some(detached)
    );

    let stale_identity_pos = BlockPos::new(2, 65, 4);
    seed_cell(chunk, stale_identity_pos, lazy);
    let (state, identity, _) = guards
        .native_block_metadata_snapshot(&stale_identity_pos, "test", "key")
        .ok_or("missing fixture metadata identity")?;
    assert_eq!(state, lazy);
    assert_ne!(identity, 0);
    let pending_removed = {
        let mut pending = chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut live = guards
            .block_entities
            .get_mut(&stale_identity_pos.chunk_position())
            .ok_or("missing fixture live map")?;
        assert!(live.remove(&stale_identity_pos).is_some());
        pending.remove(&stale_identity_pos).is_some()
    };
    assert!(pending_removed);
    assert!(guards.get_live_block_entity(&stale_identity_pos).is_none());
    reject_fall(guards, stale_identity_pos, lazy);
    // An unsuccessful takeoff must not silently clear the stale identity.
    reject_fall(guards, stale_identity_pos, lazy);
    assert!(no_pending_wrapper(chunk, &stale_identity_pos));

    Ok(())
}
