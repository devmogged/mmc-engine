//! Regression coverage for Creaking Heart publication, retirement and recovery.
use pumpkin_data::Block;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::{position::BlockPos, vector2::Vector2};
use pumpkin_world::chunk::io::Dirtiable;

#[tokio::test]
async fn delayed_removal_does_not_retire_a_new_heart() -> Result<(), Box<dyn std::error::Error>> {
    use crate::block::entities::creaking_heart::CreakingHeartBlockEntity;
    use pumpkin_world::{chunk::ChunkData, world::BlockFlags};

    let folder = tempfile::tempdir()?;
    let world = crate::entity::ai::test_support::world(&folder);
    let position = BlockPos::new(8, 64, 8);
    let chunk_pos = position.chunk_position();
    let chunk = ChunkData::empty_sync(chunk_pos.x, chunk_pos.y);
    world.level.loaded_chunks.insert(chunk_pos, chunk);
    let heart = Block::CREAKING_HEART.default_state.id;
    let chest = Block::CHEST.default_state.id;
    world.set_block_state(&position, heart, BlockFlags::NOTIFY_ALL);
    let original = world
        .get_block_entity(&position)
        .ok_or("missing original heart")?;
    let mut newest = None;
    let replaced = world.replace_creaking_heart(
        &position,
        heart,
        chest,
        BlockFlags::NOTIFY_ALL,
        Some(&original),
        |_| {
            assert!(!world.block_entities.contains_key(&chunk_pos));
            assert_eq!(
                world.set_block_state(&position, heart, BlockFlags::NOTIFY_ALL),
                chest
            );
            newest = world.get_block_entity(&position);
        },
    );
    assert_eq!(replaced, Some(heart));
    let newest = newest.ok_or("missing new heart")?;
    assert!(
        world
            .get_live_block_entity(&position)
            .is_some_and(|entity| std::sync::Arc::ptr_eq(&entity, &newest))
    );
    let newest = newest
        .as_any()
        .downcast_ref::<CreakingHeartBlockEntity>()
        .ok_or("wrong new type")?;
    assert!(newest.destroy_protector(&world, None, None, None));
    let original = original
        .as_any()
        .downcast_ref::<CreakingHeartBlockEntity>()
        .ok_or("wrong original type")?;
    assert!(!original.destroy_protector(&world, None, None, None));
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn heart_replacement_keeps_the_updated_furnace_state()
-> Result<(), Box<dyn std::error::Error>> {
    use pumpkin_data::block_properties::FurnaceLikeProperties;
    use pumpkin_world::{chunk::ChunkData, world::BlockFlags};

    let folder = tempfile::tempdir()?;
    let world = crate::entity::ai::test_support::world(&folder);
    let pos = BlockPos::new(8, 64, 8);
    let chunk = ChunkData::empty_sync(0, 0);
    world
        .level
        .loaded_chunks
        .insert(pos.chunk_position(), chunk.clone());
    world.set_block_state(
        &pos,
        Block::CREAKING_HEART.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    let detached = world.get_block_entity(&pos).ok_or("missing heart")?;
    let furnace = Block::FURNACE.default_state.id;
    let mut props = FurnaceLikeProperties::from_state_id(furnace);
    props.lit = true;
    let lit = props.to_state_id(&Block::FURNACE);
    let heart = Block::CREAKING_HEART.default_state.id;
    world
        .replace_creaking_heart(
            &pos,
            heart,
            furnace,
            BlockFlags::NOTIFY_ALL,
            Some(&detached),
            |_| {
                world.set_block_state(&pos, lit, BlockFlags::NOTIFY_ALL);
            },
        )
        .ok_or("missing chunk")?;
    assert_eq!(world.get_block_state_id(&pos), lit);
    let placed = world.get_live_block_entity(&pos).ok_or("missing furnace")?;
    assert_eq!(placed.resource_location(), "minecraft:furnace");

    // A late migration snapshot must not restore the removed heart.
    world.update_block_entity(&detached);
    assert!(
        chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&pos)
            .is_none_or(|nbt| nbt.get_string("id") == Some(placed.resource_location()))
    );
    // A listener that placed a whole new furnace already initialized its inventory.
    world.set_block_state(
        &pos,
        Block::CREAKING_HEART.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    let old = world.get_block_entity(&pos).ok_or("missing second heart")?;
    let mut nested = None;
    world
        .replace_creaking_heart(
            &pos,
            heart,
            furnace,
            BlockFlags::NOTIFY_ALL,
            Some(&old),
            |_| {
                world.set_block_state(&pos, Block::AIR.default_state.id, BlockFlags::NOTIFY_ALL);
                world.set_block_state(&pos, lit, BlockFlags::NOTIFY_ALL);
                nested = world.get_live_block_entity(&pos);
            },
        )
        .ok_or("missing chunk")?;
    let nested = nested.ok_or("missing nested furnace")?;
    assert!(
        world
            .get_live_block_entity(&pos)
            .is_some_and(|live| std::sync::Arc::ptr_eq(&live, &nested))
    );
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn heart_removal_updates_support_after_a_silent_replacement()
-> Result<(), Box<dyn std::error::Error>> {
    use pumpkin_world::{chunk::ChunkData, world::BlockFlags};

    let folder = tempfile::tempdir()?;
    let world = crate::entity::ai::test_support::world(&folder);
    let pos = BlockPos::new(8, 64, 8);
    let above = BlockPos::new(8, 65, 8);
    world
        .level
        .loaded_chunks
        .insert(pos.chunk_position(), ChunkData::empty_sync(0, 0));
    world.set_block_state(
        &pos,
        Block::CREAKING_HEART.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    world.set_block_state(
        &above,
        Block::TORCH.default_state.id,
        BlockFlags::NOTIFY_ALL,
    );
    let air = Block::AIR.default_state.id;
    let old = world.get_block_entity(&pos).ok_or("missing heart")?;
    world
        .replace_creaking_heart(
            &pos,
            Block::CREAKING_HEART.default_state.id,
            air,
            BlockFlags::NOTIFY_ALL,
            Some(&old),
            |_| {
                world.set_block_state(
                    &pos,
                    Block::CAVE_AIR.default_state.id,
                    BlockFlags::UPDATE_KNOWN_SHAPE,
                );
                assert_eq!(world.get_block(&above), &Block::TORCH);
            },
        )
        .ok_or("missing chunk")?;
    assert_eq!(world.get_block(&pos), &Block::CAVE_AIR);
    assert!(world.get_block_state(&above).is_air());
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn suspended_creaking_releases_pending_home_ticket() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::entity::{
        Entity,
        mob::{Mob, creaking::CreakingEntity},
    };
    use pumpkin_data::entity::EntityType;
    use pumpkin_world::chunk::ChunkData;
    let folder = tempfile::tempdir()?;
    let world = crate::entity::ai::test_support::world(&folder);
    let pos = BlockPos::new(0, 64, 0);
    let chunk = pos.chunk_position();
    let home = BlockPos::new(32, 64, 0);
    world
        .level
        .loaded_chunks
        .insert(chunk, ChunkData::empty_sync(0, 0));
    world.level.mark_chunks_as_newly_watched(&[chunk]);
    let protector = CreakingEntity::new(Entity::new(
        world.clone(),
        pos.to_centered_f64(),
        &EntityType::CREAKING,
    ));
    protector.set_transient(home);
    let mut active = rustc_hash::FxHashSet::default();
    active.insert(chunk);
    assert!(world.creaking_tick_active(protector.as_ref(), &active));
    assert!(!protector.prepare_mob_tick());
    assert!(world.level.is_chunk_retained(&home.chunk_position()));

    active.clear();
    let other_folder = tempfile::tempdir()?;
    let other = crate::entity::ai::test_support::world(&other_folder);
    assert!(!other.creaking_tick_active(protector.as_ref(), &active));
    assert!(world.level.is_chunk_retained(&home.chunk_position()));
    other.level.shutdown().await;
    assert!(!world.creaking_tick_active(protector.as_ref(), &active));
    assert!(world.level.is_chunk_retained(&chunk));
    assert!(!world.level.is_chunk_retained(&home.chunk_position()));

    active.insert(chunk);
    assert!(world.creaking_tick_active(protector.as_ref(), &active));
    assert!(!protector.prepare_mob_tick());
    assert!(world.level.is_chunk_retained(&home.chunk_position()));
    protector.release_chunk_tickets();
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn reloaded_heart_retry_runs_without_another_neighbor_update()
-> Result<(), Box<dyn std::error::Error>> {
    use pumpkin_data::block_properties::{
        Axis, CreakingHeartLikeProperties, CreakingHeartState, PaleOakWoodLikeProperties,
    };
    use pumpkin_world::{
        chunk::{ChunkData, format::anvil::SingleChunkDataSerializer},
        tick::TickPriority,
    };

    let pos = BlockPos::new(15, 64, 8);
    let chunk_pos = pos.chunk_position();
    let log = PaleOakWoodLikeProperties { axis: Axis::X }.to_state_id(&Block::PALE_OAK_LOG);
    let (drained, saved) = {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        let chunk = ChunkData::empty_sync(0, 0);
        let heart = CreakingHeartLikeProperties {
            axis: Axis::X,
            natural: true,
            creaking_heart_state: CreakingHeartState::Uprooted,
        };
        chunk.set_block_absolute_y(14, 64, 8, log);
        chunk.set_block_absolute_y(15, 64, 8, heart.to_state_id(&Block::CREAKING_HEART));
        world.level.loaded_chunks.insert(chunk_pos, chunk.clone());
        chunk.mark_dirty(false);
        world
            .level
            .schedule_block_tick(&Block::CREAKING_HEART, pos, 1, TickPriority::Normal);
        assert!(chunk.is_dirty());
        let due = world
            .level
            .get_tick_data(&rustc_hash::FxHashSet::default(), 0);
        let [check] = due.block_ticks.as_slice() else {
            return Err("expected exactly one heart check".into());
        };
        assert_eq!(check.position, pos);
        assert_eq!(check.value, &Block::CREAKING_HEART);

        // The save worker clears dirty before serializing. Pause dispatch until
        // this snapshot has missed the drained check.
        chunk.mark_dirty(false);
        let snapshot = ChunkData::from_bytes(&chunk.to_pump_bytes()?, chunk_pos)?;
        assert!(!snapshot.block_ticks.is_scheduled(pos, check.value));
        assert!(!chunk.is_dirty());
        world
            .block_registry
            .get_pumpkin_block(check.value.id)
            .ok_or("missing heart behavior")?
            .on_scheduled_tick(crate::block::OnScheduledTickArgs {
                world: &world,
                block: check.value,
                position: &check.position,
            });
        assert!(world.is_block_tick_scheduled(&pos, check.value));
        assert!(
            chunk.is_dirty(),
            "the retry must supersede the empty snapshot"
        );
        let saved = chunk.to_pump_bytes()?;
        world.level.shutdown().await;
        (snapshot, saved)
    };

    let retried = ChunkData::from_bytes(&saved, chunk_pos)?;
    assert!(
        retried
            .block_ticks
            .is_scheduled(pos, &Block::CREAKING_HEART)
    );
    for chunk in [drained, retried] {
        let folder = tempfile::tempdir()?;
        let world = crate::entity::ai::test_support::world(&folder);
        world
            .level
            .loaded_chunks
            .insert(chunk_pos, std::sync::Arc::new(chunk));
        world
            .forced_chunks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(chunk_pos);
        world.update_active_chunks();
        let neighbor = ChunkData::empty_sync(1, 0);
        neighbor.set_block_absolute_y(0, 64, 8, log);
        world
            .level
            .loaded_chunks
            .insert(pos.east().chunk_position(), neighbor);
        for _ in 0..20 {
            world.tick_chunks();
        }
        let state = CreakingHeartLikeProperties::from_state_id(world.get_block_state_id(&pos));
        assert_eq!(state.creaking_heart_state, CreakingHeartState::Dormant);
        world.level.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn recovered_natural_heart_ticks_without_a_block_entity_lookup()
-> Result<(), Box<dyn std::error::Error>> {
    use pumpkin_data::block_properties::{CreakingHeartLikeProperties, CreakingHeartState};
    use pumpkin_nbt::Nbt;
    use pumpkin_world::chunk::{
        ChunkData,
        format::anvil::{SingleChunkDataSerializer, WORLD_DATA_VERSION},
    };

    let folder = tempfile::tempdir()?;
    let world = crate::entity::ai::test_support::world(&folder);
    let chunk_pos = Vector2::new(0, 0);
    let position = BlockPos::new(8, 64, 8);
    let mut legacy = NbtCompound::new();
    legacy.put_int("DataVersion", WORLD_DATA_VERSION);
    legacy.put_int("xPos", chunk_pos.x);
    legacy.put_int("zPos", chunk_pos.y);
    legacy.put_int("yPos", 0);
    legacy.put_string("Status", "minecraft:full".to_string());
    let mut section = NbtCompound::new();
    section.put_int("Y", 4);
    legacy.put_list(
        "sections",
        vec![pumpkin_nbt::tag::NbtTag::Compound(section)],
    );
    let chunk = ChunkData::from_bytes(&Nbt::from(legacy).write(), chunk_pos)?;
    let mut props = CreakingHeartLikeProperties::default(&Block::CREAKING_HEART);
    props.creaking_heart_state = CreakingHeartState::Dormant;
    props.natural = true;
    let state = props.to_state_id(&Block::CREAKING_HEART);
    chunk.set_block_absolute_y(8, 64, 8, state);
    let chunk = std::sync::Arc::new(chunk);
    assert!(
        chunk
            .pending_block_entities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    );
    world.level.loaded_chunks.insert(chunk_pos, chunk);
    assert_eq!(world.get_block_state_id(&position), state);
    assert_eq!(world.get_block(&position.up()), &Block::AIR);
    assert_eq!(world.get_block(&position.down()), &Block::AIR);

    world
        .forced_chunks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(chunk_pos);
    world.update_active_chunks();
    let heart = world
        .block_entities
        .get(&chunk_pos)
        .and_then(|entities| entities.get(&position).cloned())
        .ok_or("migration must register the heart before any lookup")?;
    heart.tick(&world);
    heart.tick(&world);
    let updated = world.get_block_state_id(&position);
    assert_eq!(
        CreakingHeartLikeProperties::from_state_id(updated).creaking_heart_state,
        CreakingHeartState::Uprooted
    );
    world.level.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn free_creaking_damage_listener_changes_the_island_plan()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::entity::{
        Entity,
        mob::{Mob, creaking::CreakingEntity},
    };
    use crate::plugin::{
        BoxFuture, EventRwHandler, PluginManager,
        api::events::{
            EventPriority, block::block_physics::BlockPhysicsEvent,
            entity::entity_damage::EntityDamageEvent,
        },
    };
    use pumpkin_data::entity::EntityType;
    use pumpkin_util::math::vector3::Vector3;
    use std::sync::Arc;

    struct Listener;
    impl EventRwHandler<BlockPhysicsEvent> for Listener {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<crate::server::Server>,
            _event: &'a mut BlockPhysicsEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(std::future::ready(()))
        }
    }
    impl EventRwHandler<EntityDamageEvent> for Listener {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<crate::server::Server>,
            _event: &'a mut EntityDamageEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(std::future::ready(()))
        }
    }

    let folder = tempfile::tempdir()?;
    let world = crate::entity::ai::test_support::world(&folder);
    let creaking = CreakingEntity::new(Entity::new(
        world.clone(),
        Vector3::new(0.5, 64.0, 0.5),
        &EntityType::CREAKING,
    ));
    assert!(creaking.passive_block_writes().is_none());
    let unrelated = PluginManager::new(Vec::new());
    unrelated.register_blocking::<BlockPhysicsEvent, _>(
        Arc::new(Listener),
        EventPriority::Normal,
        None,
    );
    assert!(!creaking.requires_serial_tick(&unrelated));
    assert!(!super::entity_islands::plugins_observe_entity_ticks(
        &unrelated
    ));
    let relevant = PluginManager::new(Vec::new());
    relevant.register_blocking::<EntityDamageEvent, _>(
        Arc::new(Listener),
        EventPriority::Normal,
        None,
    );
    assert!(creaking.requires_serial_tick(&relevant));
    world.level.shutdown().await;
    Ok(())
}

mod explosion {
    use super::{Block, BlockPos};
    use crate::{
        block::entities::creaking_heart::CreakingHeartBlockEntity,
        entity::{Entity, EntityBase, mob::creaking::CreakingEntity},
        plugin::{
            BoxFuture, EventRwHandler,
            api::events::{
                EventPriority, block::block_drop_item::BlockDropItemEvent,
                world::generic_game::GenericGameEvent,
            },
        },
        server::Server,
        world::explosion::{BlockInteraction, Explosion, SimpleExplosionDamageCalculator},
    };
    use pumpkin_data::{
        block_properties::CreakingHeartLikeProperties, dimension::Dimension, entity::EntityType,
    };
    use pumpkin_util::math::vector3::Vector3;
    use pumpkin_world::{chunk::ChunkData, world::BlockFlags};
    use std::sync::Arc;

    struct ReplantHeart(BlockPos);

    impl EventRwHandler<GenericGameEvent> for ReplantHeart {
        fn handle<'a>(
            &'a self,
            server: &'a Arc<Server>,
            event: &'a mut GenericGameEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if event.event_key == "entity_die" {
                    let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
                    let mut props = CreakingHeartLikeProperties::from_state_id(
                        Block::CREAKING_HEART.default_state.id,
                    );
                    props.natural = !props.natural;
                    world.set_block_state(
                        &self.0,
                        props.to_state_id(&Block::CREAKING_HEART),
                        BlockFlags::NOTIFY_ALL,
                    );
                }
            })
        }
    }

    impl EventRwHandler<BlockDropItemEvent> for ReplantHeart {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut BlockDropItemEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                if event.block_pos == self.0 {
                    event.world.set_block_state(
                        &self.0,
                        Block::CREAKING_HEART.default_state.id,
                        BlockFlags::NOTIFY_ALL,
                    );
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn destructive_explosion_preserves_creaking_hearts_replanted_by_listeners()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = crate::entity::ai::test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let position = BlockPos::new(8, 64, 8);
        let chunk_pos = position.chunk_position();
        world
            .level
            .loaded_chunks
            .insert(chunk_pos, ChunkData::empty_sync(chunk_pos.x, chunk_pos.y));
        let heart_state = Block::CREAKING_HEART.default_state.id;
        world.set_block_state(&position, heart_state, BlockFlags::NOTIFY_ALL);
        let block_entity = world.get_block_entity(&position).ok_or("missing heart")?;
        let heart = block_entity
            .as_any()
            .downcast_ref::<CreakingHeartBlockEntity>()
            .ok_or("wrong heart type")?;
        let protector = CreakingEntity::new(Entity::new(
            world.clone(),
            Vector3::new(11.5, 64.0, 8.5),
            &EntityType::CREAKING,
        ));
        protector.set_transient(position);
        assert!(world.spawn_entity(protector.clone()));
        assert!(heart.try_adopt_legacy_protector(&world, &protector));
        assert!(heart.is_protector(protector.get_entity().entity_uuid));
        assert!(!protector.is_tearing_down());

        let explode = |interaction| {
            Explosion::new(6.0, position.to_centered_f64(), interaction)
                .with_damage_calculator(Arc::new(SimpleExplosionDamageCalculator::new(
                    true, false, None, None,
                )))
                .explode(&world)
        };
        assert!(explode(BlockInteraction::TriggerBlock) > 0);
        assert_eq!(world.get_block_state_id(&position), heart_state);
        assert!(!protector.is_tearing_down());

        let listener = Arc::new(ReplantHeart(position));
        server
            .plugin_manager
            .register_blocking::<GenericGameEvent, _>(
                listener.clone(),
                EventPriority::Normal,
                None,
            );
        assert!(explode(BlockInteraction::Destroy) > 0);
        assert!(protector.is_tearing_down());
        assert!(!protector.get_entity().is_removed());
        let next = world
            .get_block_entity(&position)
            .ok_or("missing death replacement")?;
        assert!(!Arc::ptr_eq(&block_entity, &next));
        assert_ne!(world.get_block_state_id(&position), heart_state);

        server
            .plugin_manager
            .register_blocking::<BlockDropItemEvent, _>(listener, EventPriority::Normal, None);
        assert!(explode(BlockInteraction::Destroy) > 0);
        assert_eq!(world.get_block_state_id(&position), heart_state);
        let last = world
            .get_block_entity(&position)
            .ok_or("missing loot replacement")?;
        assert!(!Arc::ptr_eq(&next, &last));
        server.shutdown().await;
        Ok(())
    }
}
