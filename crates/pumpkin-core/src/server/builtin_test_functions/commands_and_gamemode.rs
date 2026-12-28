use std::time::Duration;

use pumpkin_data::{Block, block_properties::is_air, item::Item};
use pumpkin_gametest::{GameTestContext, GameTestError, GameTestResult};
use pumpkin_util::{
    GameMode, PermissionLvl,
    math::{position::BlockPos, vector3::Vector3},
};

use crate::{command::CommandSender, server::server_test_manager::server_world};

pub(super) async fn test_ban_ip_rejects_simulated_players(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(3, 3, 3).await?;
    test.build_floor(3, 3, &Block::STONE).await?;
    let player = test
        .spawn_simulated_player(
            "BanIpTester",
            Vector3::new(1.5, 1.0, 1.5),
            GameMode::Survival,
        )
        .await?;
    player.set_permission_level(PermissionLvl::Three)?;

    let server = server_world(&test)?
        .server
        .upgrade()
        .ok_or_else(|| GameTestError::World("Server stopped".to_string()))?;
    let ban_count = || {
        server
            .data
            .banned_ip_list
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .banned_ips
            .len()
    };
    let before = ban_count();
    let result = player.run_command(&format!("ban-ip {}", player.name()));
    test.assert_true(
        matches!(result, Err(GameTestError::World(message)) if message.contains("no IP address")),
        "/ban-ip did not report that the simulated player has no IP address",
    )?;
    test.assert_true(ban_count() == before, "/ban-ip changed the ban list")?;
    test.succeed();
    Ok(())
}

pub(super) async fn test_commands_gamemode_give_setblock(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(5, 5, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;
    let player = test
        .spawn_simulated_player(
            "CommandTester",
            Vector3::new(2.5, 1.0, 2.5),
            GameMode::Survival,
        )
        .await?;
    player.set_permission_level(PermissionLvl::Four)?;

    for command in ["gamemode creative", "give @s minecraft:diamond 5"] {
        player.run_command(command)?;
    }
    let marker = BlockPos::new(3, 2, 3);
    let world_marker = test.absolute_pos(&marker);
    player.run_command(&format!(
        "setblock {} {} {} minecraft:emerald_block",
        world_marker.0.x, world_marker.0.y, world_marker.0.z
    ))?;

    test.assert_true(
        player.gamemode() == GameMode::Creative,
        "Player /gamemode did not change the simulated player's mode",
    )?;
    let diamond_count = player.inventory_count(&Item::DIAMOND);
    test.assert_true(
        diamond_count == 5,
        "Player /give @s did not add five diamonds",
    )?;
    test.assert_true(
        test.block_state_id(&marker).await == Block::EMERALD_BLOCK.default_state.id,
        "Player /setblock did not place the emerald block",
    )?;
    test.succeed();
    Ok(())
}

pub(super) async fn test_place_feature_rejects_invalid_position(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(5, 5, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;
    let marker = BlockPos::new(3, 2, 3);
    test.set_block_default(&marker, &Block::EMERALD_BLOCK)
        .await?;
    let absolute = test.absolute_pos(&marker);
    let player = test
        .spawn_simulated_player(
            "PlaceBoundTester",
            Vector3::new(2.5, 1.0, 2.5),
            GameMode::Creative,
        )
        .await?;
    player.set_permission_level(PermissionLvl::Four)?;

    // Acacia is a registered placed feature with a configured feature.
    // Reject before its synthetic chunk/generation path, including the
    // extreme Y that could overflow ground_y's signed subtraction.
    for [x, y, z] in [
        [absolute.0.x, i32::MIN, absolute.0.z],
        [absolute.0.x, i32::MAX, absolute.0.z],
        [absolute.0.x, -20_000_001, absolute.0.z],
        [absolute.0.x, 20_000_000, absolute.0.z],
        [-30_000_001, absolute.0.y, absolute.0.z],
        [30_000_000, absolute.0.y, absolute.0.z],
        [absolute.0.x, absolute.0.y, -30_000_001],
        [absolute.0.x, absolute.0.y, 30_000_000],
    ] {
        let result = player.run_command(&format!("place feature minecraft:acacia {x} {y} {z}"));
        test.assert_true(
            matches!(result, Err(GameTestError::World(message)) if message.contains("That position is outside the allowed boundaries")),
            format!("/place feature did not reject coordinates {x} {y} {z}"),
        )?;
        test.assert_true(
            test.block_state_id(&marker).await == Block::EMERALD_BLOCK.default_state.id,
            "/place feature changed the owned marker after rejecting coordinates",
        )?;
    }
    test.succeed();
    Ok(())
}

pub(super) async fn test_place_structure_rejects_invalid_position(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(5, 5, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;
    let marker = BlockPos::new(3, 2, 3);
    test.set_block_default(&marker, &Block::EMERALD_BLOCK)
        .await?;
    let absolute = test.absolute_pos(&marker);
    let player = test
        .spawn_simulated_player(
            "StructPosTester",
            Vector3::new(2.5, 1.0, 2.5),
            GameMode::Creative,
        )
        .await?;
    player.set_permission_level(PermissionLvl::Four)?;

    // Buried treasure is a registered non-jigsaw structure. Its command
    // path uses the synthetic ground_y subtraction after generating a piece.
    // Invalid origins must be refused before any such generation.
    for [x, y, z] in [
        [absolute.0.x, i32::MIN, absolute.0.z],
        [absolute.0.x, i32::MAX, absolute.0.z],
        [absolute.0.x, -20_000_001, absolute.0.z],
        [absolute.0.x, 20_000_000, absolute.0.z],
        [-30_000_001, absolute.0.y, absolute.0.z],
        [30_000_000, absolute.0.y, absolute.0.z],
        [absolute.0.x, absolute.0.y, -30_000_001],
        [absolute.0.x, absolute.0.y, 30_000_000],
    ] {
        let result = player.run_command(&format!(
            "place structure minecraft:buried_treasure {x} {y} {z}"
        ));
        test.assert_true(
            matches!(result, Err(GameTestError::World(message)) if message.contains("That position is outside the allowed boundaries")),
            format!("/place structure did not reject coordinates {x} {y} {z}"),
        )?;
        test.assert_true(
            test.block_state_id(&marker).await == Block::EMERALD_BLOCK.default_state.id,
            "/place structure changed the owned marker after rejecting coordinates",
        )?;
    }
    test.succeed();
    Ok(())
}

pub(super) async fn test_place_template_rejects_invalid_position(
    test: GameTestContext,
) -> GameTestResult<()> {
    use pumpkin_nbt::{NbtCompound, nbt_compress::write_gzip_compound_tag_to_bytes, tag::NbtTag};
    use pumpkin_world::generation::structure::template::{get_template, global_cache};

    const NAME: &str = "minecraft:dot_gametest/place_template_invalid_position";
    struct RegisteredTemplate(&'static str);
    impl Drop for RegisteredTemplate {
        fn drop(&mut self) {
            pumpkin_world::generation::structure::template::global_cache().remove_dynamic(self.0);
        }
    }

    // A unique authored template exercises the actual dynamic lookup and
    // nonzero local offset without loading any embedded structure asset.
    test.assert_true(
        !global_cache().has_dynamic(NAME) && get_template(NAME).is_none(),
        "place template test key already exists",
    )?;
    let mut template = NbtCompound::new();
    template.put_list("size", vec![NbtTag::Int(2), NbtTag::Int(2), NbtTag::Int(2)]);
    let mut palette = NbtCompound::new();
    palette.put_string("Name", "minecraft:stone".to_owned());
    template.put_list("palette", vec![NbtTag::Compound(palette)]);
    let mut block = NbtCompound::new();
    block.put_list("pos", vec![NbtTag::Int(1), NbtTag::Int(1), NbtTag::Int(1)]);
    block.put_int("state", 0);
    template.put_list("blocks", vec![NbtTag::Compound(block)]);
    template.put_list("entities", vec![]);
    let bytes = write_gzip_compound_tag_to_bytes(template)
        .map_err(|error| GameTestError::World(error.to_string()))?;
    global_cache().register_template(NAME, std::sync::Arc::from(bytes));
    let _registration = RegisteredTemplate(NAME);
    let parsed = get_template(NAME)
        .ok_or_else(|| GameTestError::World("missing authored place template".to_owned()))?;
    test.assert_true(
        parsed.size == Vector3::new(2, 2, 2)
            && parsed.blocks.len() == 1
            && parsed.blocks[0].pos == Vector3::new(1, 1, 1)
            && parsed
                .palette
                .get(parsed.blocks[0].state as usize)
                .is_some_and(|entry| entry.name == "minecraft:stone"),
        "authored place template did not preserve its actual block and offset",
    )?;

    test.set_dimensions(5, 5, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;
    let marker = BlockPos::new(3, 2, 3);
    test.set_block_default(&marker, &Block::EMERALD_BLOCK)
        .await?;
    let origin = test.absolute_pos(&BlockPos::new(2, 1, 2));
    let player = test
        .spawn_simulated_player(
            "TemplateTester",
            Vector3::new(2.5, 1.0, 2.5),
            GameMode::Creative,
        )
        .await?;
    player.set_permission_level(PermissionLvl::Four)?;

    // The authored offset is positive on every axis. Reject the invalid
    // origin before any local-position addition or world placement.
    for [x, y, z] in [
        [i32::MAX, origin.0.y, origin.0.z],
        [i32::MIN, origin.0.y, origin.0.z],
        [origin.0.x, i32::MAX, origin.0.z],
        [origin.0.x, i32::MIN, origin.0.z],
        [origin.0.x, origin.0.y, i32::MAX],
        [origin.0.x, origin.0.y, i32::MIN],
        [-30_000_001, origin.0.y, origin.0.z],
        [30_000_000, origin.0.y, origin.0.z],
        [origin.0.x, -20_000_001, origin.0.z],
        [origin.0.x, 20_000_000, origin.0.z],
        [origin.0.x, origin.0.y, -30_000_001],
        [origin.0.x, origin.0.y, 30_000_000],
    ] {
        let result = player.run_command(&format!("place template {NAME} {x} {y} {z}"));
        test.assert_true(
            matches!(result, Err(GameTestError::World(message)) if message.contains("That position is outside the allowed boundaries")),
            format!("/place template did not reject coordinates {x} {y} {z}"),
        )?;
        test.assert_true(
            test.block_state_id(&marker).await == Block::EMERALD_BLOCK.default_state.id,
            "/place template changed the owned marker after rejecting coordinates",
        )?;
    }
    player.run_command(&format!(
        "place template {NAME} {} {} {}",
        origin.0.x, origin.0.y, origin.0.z
    ))?;
    test.assert_true(
        test.block_state_id(&marker).await == Block::STONE.default_state.id,
        "valid place template did not write the authored stone at its local offset",
    )?;
    test.succeed();
    Ok(())
}

pub(super) async fn test_team_join_moves_membership(test: GameTestContext) -> GameTestResult<()> {
    test.set_dimensions(3, 3, 3).await?;
    test.build_floor(3, 3, &Block::STONE).await?;
    let player = test
        .spawn_simulated_player(
            "TeamTester",
            Vector3::new(1.5, 1.0, 1.5),
            GameMode::Survival,
        )
        .await?;
    player.set_permission_level(PermissionLvl::Four)?;

    let red = format!("red_{}", player.name());
    let blue = format!("blue_{}", player.name());
    player.run_command(&format!("team add {red}"))?;
    player.run_command(&format!("team add {blue}"))?;
    player.run_command(&format!("team join {red} @s"))?;
    player.run_command(&format!("team join {blue} @s"))?;
    player.run_command(&format!("team join {blue} @s"))?;

    let world = server_world(&test)?;
    let (red_empty, blue_has_player_once) = {
        let scoreboard = world
            .scoreboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            scoreboard
                .get_team(&red)
                .is_some_and(|team| team.players.is_empty()),
            scoreboard.get_team(&blue).is_some_and(
                |team| matches!(team.players.as_slice(), [name] if name == player.name()),
            ),
        )
    };
    player.run_command(&format!("team remove {red}"))?;
    player.run_command(&format!("team remove {blue}"))?;

    test.assert_true(red_empty, "The previous team still has a member")?;
    test.assert_true(
        blue_has_player_once,
        "The destination should contain the player once",
    )?;
    test.succeed();
    Ok(())
}

pub(super) async fn test_spreadplayers_lands_under_height_limit(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(5, 4, 5).await?;
    test.build_floor(5, 5, &Block::STONE).await?;
    // The roof is above the limit. The floor below it has two blocks of clearance.
    for x in 2..=4 {
        for z in 2..=4 {
            test.set_block_default(&BlockPos::new(x, 3, z), &Block::STONE)
                .await?;
        }
    }
    let player = test
        .spawn_simulated_player(
            "SpreadTester",
            Vector3::new(1.5, 1.0, 1.5),
            GameMode::Creative,
        )
        .await?;
    player.set_permission_level(PermissionLvl::Four)?;
    let start = BlockPos::floored_v(player.position());
    let landing = test.absolute_pos(&BlockPos::new(3, 1, 3));
    let world = server_world(&test)?;
    let floor_limit = player.run_command(&format!(
        "spreadplayers {} {} 0 1 under {} false @s",
        landing.0.x, landing.0.z, world.min_y
    ));
    test.assert_true(
        matches!(floor_limit, Err(GameTestError::World(message)) if message.contains("Could not spread")),
        "Spreading at the world-floor limit did not immediately report a spread failure",
    )?;

    player.run_command(&format!(
        "spreadplayers {} {} 0 1 under {} false @s",
        landing.0.x, landing.0.z, landing.0.y
    ))?;

    // The headless GameTest server can exhaust its tick budget while chunk generation runs.
    let feet = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let feet = BlockPos::floored_v(player.position());
            if feet != start {
                break feet;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| GameTestError::World("Spread did not teleport the player within 30s".into()))?;

    test.assert_true(
        feet.0.x.abs_diff(landing.0.x) <= 1 && feet.0.z.abs_diff(landing.0.z) <= 1,
        format!("The player landed outside the spread area at {feet:?}"),
    )?;
    test.assert_true(
        feet.0.y == landing.0.y,
        format!("The player landed at {feet:?}; expected Y={}", landing.0.y),
    )?;

    let ground = BlockPos::new(feet.0.x, feet.0.y - 1, feet.0.z);
    test.assert_true(
        world.get_block_state_id_async(&ground).await == Block::STONE.default_state.id,
        format!("The player landed without ground below their feet at {feet:?}"),
    )?;
    test.assert_true(
        is_air(world.get_block_state_id_async(&feet).await)
            && is_air(world.get_block_state_id_async(&feet.up()).await),
        format!("The player landed without clearance at {feet:?}"),
    )?;
    test.succeed();
    Ok(())
}

pub(super) async fn test_spreadplayers_respects_teams(test: GameTestContext) -> GameTestResult<()> {
    test.set_dimensions(9, 4, 9).await?;
    test.build_floor(9, 9, &Block::STONE).await?;
    // The corners are outside the spread area, so every target has to move.
    let mut players = Vec::new();
    for (name, x, z) in [
        ("SpreadRedA", 0.5, 0.5),
        ("SpreadRedB", 8.5, 0.5),
        ("SpreadBlue", 0.5, 8.5),
    ] {
        players.push(
            test.spawn_simulated_player(name, Vector3::new(x, 1.0, z), GameMode::Creative)
                .await?,
        );
    }
    let [red_a, red_b, blue] = players.as_slice() else {
        return Err(GameTestError::World("Expected three players".into()));
    };
    red_a.set_permission_level(PermissionLvl::Four)?;

    let tag = format!("spread_{}", red_a.name());
    let red = format!("red_{}", red_a.name());
    let blue_team = format!("blue_{}", red_a.name());
    for command in [
        format!("team add {red}"),
        format!("team add {blue_team}"),
        format!("team join {red} {}", red_a.name()),
        format!("team join {red} {}", red_b.name()),
        format!("team join {blue_team} {}", blue.name()),
    ] {
        red_a.run_command(&command)?;
    }
    for player in &players {
        red_a.run_command(&format!("tag {} add {tag}", player.name()))?;
    }
    let starts: Vec<_> = players
        .iter()
        .map(|player| BlockPos::floored_v(player.position()))
        .collect();

    let center = test.absolute_pos(&BlockPos::new(4, 1, 4));
    let spread = red_a.run_command(&format!(
        "spreadplayers {} {} 2 3 under {} true @a[tag={tag}]",
        center.0.x, center.0.z, center.0.y
    ));
    red_a.run_command(&format!("team remove {red}"))?;
    red_a.run_command(&format!("team remove {blue_team}"))?;
    spread?;

    let feet = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let feet: Vec<_> = players
                .iter()
                .map(|player| BlockPos::floored_v(player.position()))
                .collect();
            if feet.iter().zip(&starts).all(|(feet, start)| feet != start) {
                break feet;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| GameTestError::World("Spread did not teleport every player within 30s".into()))?;

    test.assert_true(
        feet[0] == feet[1],
        format!("Teammates landed apart at {:?} and {:?}", feet[0], feet[1]),
    )?;
    // Piles at least 2 apart can't share a block.
    test.assert_true(
        feet[2] != feet[0],
        format!("Both teams landed at {:?}", feet[0]),
    )?;
    test.succeed();
    Ok(())
}

pub(super) async fn test_list_counts_visible_simulated_players(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(3, 3, 3).await?;
    test.build_floor(3, 3, &Block::STONE).await?;
    let player = test
        .spawn_simulated_player(
            "ListTester",
            Vector3::new(1.5, 1.0, 1.5),
            GameMode::Survival,
        )
        .await?;
    let server = server_world(&test)?
        .server
        .upgrade()
        .ok_or_else(|| GameTestError::World("Server stopped".to_string()))?;
    let source = CommandSender::Dummy.into_source(&server);
    let dispatcher = server.command_dispatcher.load();
    let list_count = || {
        dispatcher
            .execute_input("list", &source)
            .map_err(|error| GameTestError::World(error.message.get_text()))
    };

    player.set_visible_in_list(false);
    let hidden_count = list_count()?;
    player.set_visible_in_list(true);
    let visible_count = list_count();
    player.set_visible_in_list(false);
    test.assert_true(
        visible_count? == hidden_count + 1,
        "/list did not count a simulated player marked visible",
    )?;
    test.succeed();
    Ok(())
}
