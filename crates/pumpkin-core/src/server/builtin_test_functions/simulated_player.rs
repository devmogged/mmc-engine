use std::sync::Arc;

use pumpkin_data::Block;
use pumpkin_data::{item::Item, item_stack::ItemStack};
use pumpkin_gametest::{GameTestContext, GameTestError, GameTestResult};
use pumpkin_util::{
    GameMode, Hand,
    math::{position::BlockPos, vector3::Vector3},
};

use crate::{
    entity::{
        EntityBase,
        player::{ClientMove, ClientMoveOutcome, Player, statistics::CustomStatistic},
    },
    server::{Server, server_test_manager::server_world},
};

pub(super) async fn test_simulated_player_is_ephemeral(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(3, 3, 3).await?;
    test.build_floor(3, 3, &Block::STONE).await?;

    let world = server_world(&test)?;
    let server = world
        .server
        .upgrade()
        .ok_or_else(|| GameTestError::World("Server stopped".to_string()))?;
    let simulated_player = test
        .spawn_simulated_player(
            "EphemeralPlayer",
            Vector3::new(1.5, 1.0, 1.5),
            GameMode::Survival,
        )
        .await?;
    let player = world
        .get_player_by_id(simulated_player.entity_id())
        .ok_or_else(|| GameTestError::World("Simulated player is missing".to_string()))?;
    let uuid = player.gameprofile.id;

    let save_server = server.clone();
    let save_player = player.clone();
    tokio::task::spawn_blocking(move || {
        save_server
            .player_data_storage
            .extract_data_and_save_player(&save_player)
    })
    .await
    .map_err(|error| GameTestError::World(error.to_string()))?
    .map_err(|error| GameTestError::World(error.to_string()))?;
    server
        .advancement_manager
        .save_player(&player)
        .await
        .map_err(|error| GameTestError::World(error.to_string()))?;
    simulated_player.disconnect().await?;

    let cached = server
        .data
        .user_cache
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_by_uuid(uuid)
        .is_some();
    test.assert_true(!cached, "A simulated player was added to the user cache")?;

    let data = tokio::task::spawn_blocking(move || server.player_data_storage.load_data(&uuid))
        .await
        .map_err(|error| GameTestError::World(error.to_string()))?
        .map_err(|error| GameTestError::World(error.to_string()))?;
    test.assert_true(data.is_none(), "A simulated player's data was saved")?;

    let advancement_path = player
        .advancements
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .path
        .clone();
    let advancement_file = tokio::fs::try_exists(advancement_path)
        .await
        .map_err(|error| GameTestError::World(error.to_string()))?;
    test.assert_true(
        !advancement_file,
        "A simulated player's advancements were saved",
    )?;
    test.succeed();
    Ok(())
}

pub(super) async fn test_simulated_player_lifecycle(test: GameTestContext) -> GameTestResult<()> {
    test.set_dimensions(5, 5, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;

    let name = "GameTestPlayer";
    let start = test.absolute_vec(Vector3::new(1.5, 1.0, 1.5));
    let destination = test.absolute_vec(Vector3::new(2.5, 1.0, 1.5));
    let second_position = test.absolute_vec(Vector3::new(3.5, 1.0, 1.5));
    let simulated_player = test
        .spawn_simulated_player(name, Vector3::new(1.5, 1.0, 1.5), GameMode::Creative)
        .await?;

    test.assert_true(
        test.simulated_player_position(name).await == Some(start),
        "Simulated player was not admitted to the world",
    )?;

    let second = test
        .spawn_simulated_player(name, Vector3::new(3.5, 1.0, 1.5), GameMode::Creative)
        .await?;
    test.assert_true(
        simulated_player.name() != second.name()
            && test.simulated_player_position(name).await == Some(second_position),
        "Simulated players with the same requested name were not admitted independently",
    )?;

    simulated_player.move_to(destination).await?;
    test.assert_true(
        simulated_player.position() == destination
            && test.simulated_player_position(name).await == Some(second_position),
        "Simulated player movement did not update the world roster",
    )?;

    second.disconnect().await?;
    test.assert_true(
        test.simulated_player_position(name).await == Some(destination),
        "Disconnecting one simulated player removed the other",
    )?;
    let world = server_world(&test)?;
    let server = world
        .server
        .upgrade()
        .ok_or_else(|| GameTestError::World("Server stopped".to_string()))?;
    let other_world = server
        .worlds
        .load()
        .iter()
        .find(|candidate| !Arc::ptr_eq(candidate, &world))
        .cloned()
        .ok_or_else(|| GameTestError::World("Cross-world teleport needs two worlds".to_string()))?;
    let player_id = simulated_player.entity_id();
    let player = world
        .get_player_by_id(player_id)
        .ok_or_else(|| GameTestError::World("Simulated player is missing".to_string()))?;
    player.teleport(start, None, None, other_world.clone());

    let destination_world = other_world.clone();
    let disconnected = player.clone();
    test.start_sequence()
        .then_wait_until(move |test| {
            let player = player.clone();
            let world = world.clone();
            let destination_world = destination_world.clone();
            async move {
                test.assert_true(
                    Arc::ptr_eq(&player.world(), &destination_world)
                        && player.position() == start
                        && world.get_player_by_id(player_id).is_none()
                        && destination_world.get_player_by_id(player_id).is_some()
                        && !player.get_entity().is_removed(),
                    "Simulated player did not teleport to the destination world",
                )
            }
        })
        .then_execute(move |test| {
            let simulated_player = simulated_player.clone();
            let other_world = other_world.clone();
            let disconnected = disconnected.clone();
            async move {
                simulated_player.disconnect().await?;
                test.assert_true(
                    other_world.get_player_by_id(player_id).is_none(),
                    "Simulated player remained in the destination world after disconnect",
                )?;
                test.assert_true(
                    disconnected.get_entity().is_removed(),
                    "Simulated player was not marked as removed after disconnect",
                )
            }
        })
        .then_succeed();
    Ok(())
}

pub(super) async fn test_simulated_player_actions(test: GameTestContext) -> GameTestResult<()> {
    test.set_dimensions(5, 5, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;
    let simulated_player = test
        .spawn_simulated_player(
            "ActionTester",
            Vector3::new(2.5, 1.0, 2.5),
            GameMode::Survival,
        )
        .await?;

    let main_hand = ItemStack::new(2, &Item::DIAMOND);
    let off_hand = ItemStack::new(1, &Item::SHIELD);
    simulated_player.set_selected_hotbar_slot(4)?;
    simulated_player.set_held_item(Hand::Right, main_hand.clone())?;
    simulated_player.set_held_item(Hand::Left, off_hand.clone())?;
    test.assert_true(
        simulated_player.selected_hotbar_slot() == 4
            && simulated_player
                .held_item(Hand::Right)
                .are_equal(&main_hand)
            && simulated_player.held_item(Hand::Left).are_equal(&off_hand),
        "Simulated player did not equip the requested items",
    )?;
    simulated_player.set_selected_hotbar_slot(0)?;
    test.assert_true(
        simulated_player.held_item(Hand::Right).is_empty()
            && simulated_player.held_item(Hand::Left).are_equal(&off_hand),
        "Changing hotbar slot did not change the held item",
    )?;
    simulated_player.set_selected_hotbar_slot(4)?;
    test.assert_true(
        simulated_player
            .held_item(Hand::Right)
            .are_equal(&main_hand),
        "Returning to the hotbar slot did not restore its item",
    )?;

    simulated_player.set_sprinting(true)?;
    test.assert_true(
        simulated_player.is_sprinting(),
        "Starting sprint did not update player state",
    )?;
    simulated_player.set_sprinting(false)?;
    test.assert_true(
        !simulated_player.is_sprinting(),
        "Stopping sprint did not update player state",
    )?;
    test.succeed();
    Ok(())
}

pub(super) async fn test_simulated_player_slot_change_stops_item_use(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(3, 3, 3).await?;
    test.build_floor(3, 3, &Block::STONE).await?;
    let simulated_player = test
        .spawn_simulated_player(
            "SlotChangeTester",
            Vector3::new(1.5, 1.0, 1.5),
            GameMode::Survival,
        )
        .await?;
    let player = server_world(&test)?
        .get_player_by_id(simulated_player.entity_id())
        .ok_or_else(|| GameTestError::World("Simulated player is missing".to_string()))?;
    let active_hand = || {
        *player
            .living_entity
            .active_hand
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };

    let potion = ItemStack::new(1, &Item::POTION);
    let duration = potion.get_max_use_time();
    test.assert_true(duration > 0, "A potion cannot be used")?;

    simulated_player.set_selected_hotbar_slot(0)?;
    simulated_player.set_held_item(Hand::Right, potion.clone())?;
    player
        .living_entity
        .set_active_hand(Hand::Right, potion.clone(), duration);
    test.assert_true(
        active_hand() == Some(Hand::Right),
        "Main hand item use did not start",
    )?;

    simulated_player.set_selected_hotbar_slot(0)?;
    test.assert_true(
        active_hand() == Some(Hand::Right),
        "Selecting the same slot stopped the item use",
    )?;

    simulated_player.set_selected_hotbar_slot(1)?;
    test.assert_true(
        active_hand().is_none(),
        "Changing the slot did not stop the main hand item use",
    )?;

    simulated_player.set_selected_hotbar_slot(0)?;
    simulated_player.set_held_item(Hand::Left, potion.clone())?;
    player
        .living_entity
        .set_active_hand(Hand::Left, potion, duration);
    simulated_player.set_selected_hotbar_slot(1)?;
    test.assert_true(
        active_hand() == Some(Hand::Left),
        "Changing the slot stopped the off hand item use",
    )?;

    test.succeed();
    Ok(())
}

fn apply_fall_sample(
    test: &GameTestContext,
    player: &Player,
    server: &Arc<Server>,
    position: Vector3<f64>,
    on_ground: bool,
) -> GameTestResult<()> {
    let outcome = player.apply_client_move(
        server,
        ClientMove {
            position: Some(position),
            yaw: None,
            pitch: None,
            head_yaw: None,
            on_ground,
            horizontal_collision: false,
        },
    );
    test.assert_true(
        outcome == ClientMoveOutcome::Applied
            && player.position() == position
            && player
                .get_entity()
                .on_ground
                .load(std::sync::atomic::Ordering::Relaxed)
                == on_ground,
        "The scripted client movement was not admitted at its requested position",
    )
}

pub(super) async fn test_simulated_player_landing_distance(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(13, 13, 5).await?;
    test.build_floor(13, 5, &Block::STONE).await?;
    test.set_block_default(&BlockPos::new(4, 0, 2), &Block::HAY_BLOCK)
        .await?;
    test.set_block_default(&BlockPos::new(7, 0, 2), &Block::SLIME_BLOCK)
        .await?;
    for (x, z) in [(9, 2), (11, 2), (10, 1), (10, 3)] {
        test.set_block_default(&BlockPos::new(x, 1, z), &Block::STONE)
            .await?;
    }
    test.set_block_default(&BlockPos::new(10, 1, 2), &Block::WATER)
        .await?;
    let world = server_world(&test)?;
    let server = world
        .server
        .upgrade()
        .ok_or_else(|| GameTestError::World("Server stopped".to_string()))?;
    test.assert_true(
        world.level_info.load().game_rules.fall_damage,
        "Fall damage must be enabled",
    )?;

    for case in [
        ("FallStone", 1.5, 13.0, 1000),
        ("FallHay", 4.5, 19.0, 1000),
        ("BesideSlime", 6.5, 13.0, 1000),
        ("FallSlime", 7.5, 20.0, 0),
        ("FallWater", 10.5, 20.0, 0),
    ] {
        check_landing_case(&test, &world, &server, case).await?;
    }
    test.succeed();
    Ok(())
}

// Exercise the same server-side ClientMove entry as a genuine player, rather
// than pre-seeding the fall distance or directly invoking damage.
async fn check_landing_case(
    test: &GameTestContext,
    world: &crate::world::World,
    server: &Arc<Server>,
    (name, x, health, distance_cm): (&str, f64, f32, i32),
) -> GameTestResult<()> {
    let pre_landing_y = 1.332_932_755_424_08;
    let simulated = test
        .spawn_simulated_player(name, Vector3::new(x, 11.0, 2.5), GameMode::Survival)
        .await?;
    let player = world
        .get_player_by_id(simulated.entity_id())
        .ok_or_else(|| GameTestError::World(format!("Missing {name}")))?;
    let feet = |y| test.absolute_vec(Vector3::new(x, y, 2.5));
    let living = &player.living_entity;
    test.assert_true(
        player.position() == feet(11.0)
            && (living.health.load() - 20.0).abs() < f32::EPSILON
            && living.entity.fall_distance.load().abs() < f64::EPSILON
            && player.get_custom_stat(CustomStatistic::FallOneCm) == 0,
        format!("{name} must begin with full health and no fall history"),
    )?;
    for y in [10.25, 9.5, 8.375, 7.125, 5.625, 4.125, 2.625, pre_landing_y] {
        apply_fall_sample(test, &player, server, feet(y), false)?;
    }
    let expected_airborne = if distance_cm > 0 {
        11.0 - pre_landing_y
    } else {
        0.0
    };
    test.assert_true(
        (living.entity.fall_distance.load() - expected_airborne).abs() < 1.0e-5
            && (living.health.load() - 20.0).abs() < f32::EPSILON,
        format!("{name}: expected previously accumulated or protection-reset distance {expected_airborne} before landing, got {}", living.entity.fall_distance.load()),
    )?;
    // Stone is the direct damage control; hay exercises block-specific
    // damage scaling. Slime and water keep their existing protections.
    apply_fall_sample(test, &player, server, feet(1.0), true)?;
    test.assert_true(
        (living.health.load() - health).abs() < f32::EPSILON
            && player.get_custom_stat(CustomStatistic::FallOneCm) == distance_cm
            && living.entity.fall_distance.load().abs() < f64::EPSILON,
        format!("{name}: expected health {health} and fall distance {distance_cm} cm, got health {} and {} cm",
            living.health.load(), player.get_custom_stat(CustomStatistic::FallOneCm)),
    )?;
    apply_fall_sample(test, &player, server, feet(1.0), true)?;
    test.assert_true(
        (living.health.load() - health).abs() < f32::EPSILON
            && player.get_custom_stat(CustomStatistic::FallOneCm) == distance_cm,
        format!("{name}: repeated stationary ground sample counted the fall again"),
    )?;
    simulated.disconnect().await?;
    Ok(())
}
