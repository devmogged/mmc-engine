//! Resting items stop ticking until something can move them (`world/sleeping_entities.rs`). These
//! check that each kind of change still reaches an item that has gone to sleep.

use pumpkin_data::Block;
use pumpkin_gametest::{GameTestContext, GameTestResult};
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};

/// Long enough for a dropped item to land, come to rest and go to sleep.
const SETTLE_TICKS: u32 = 100;

pub(super) async fn test_resting_item_falls_when_support_removed(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(3, 5, 3).await?;
    test.build_floor(3, 3, &Block::STONE).await?;
    test.set_block_default(&BlockPos::new(1, 1, 1), &Block::STONE)
        .await?;
    test.set_block_default(&BlockPos::new(1, 2, 1), &Block::STONE)
        .await?;
    test.spawn_item_at("minecraft:diamond", 1, Vector3::new(1.5, 3.1, 1.5))
        .await?;

    test.start_sequence()
        .then_idle(SETTLE_TICKS)
        .then_execute(|test| async move {
            test.set_air(&BlockPos::new(1, 2, 1)).await?;
            test.set_air(&BlockPos::new(1, 1, 1)).await
        })
        .then_wait_until(|test| async move {
            test.assert_entity_present_in_box(
                "minecraft:item",
                BlockPos::new(0, 0, 0),
                BlockPos::new(3, 2, 3),
            )
            .await
        })
        .then_succeed();
    Ok(())
}

pub(super) async fn test_resting_item_enters_new_hopper_below(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(3, 4, 3).await?;
    test.build_floor(3, 3, &Block::STONE).await?;
    test.set_block_default(&BlockPos::new(1, 1, 1), &Block::STONE)
        .await?;
    test.spawn_item_at("minecraft:diamond", 1, Vector3::new(1.5, 2.1, 1.5))
        .await?;

    test.start_sequence()
        .then_idle(SETTLE_TICKS)
        .then_execute(|test| async move {
            test.set_block_default(&BlockPos::new(1, 1, 1), &Block::HOPPER)
                .await
        })
        .then_wait_until(|test| async move {
            test.assert_container_contains(&BlockPos::new(1, 1, 1), "minecraft:diamond")
                .await
        })
        .then_succeed();
    Ok(())
}

pub(super) async fn test_new_item_merges_with_resting_item(
    test: GameTestContext,
) -> GameTestResult<()> {
    test.set_dimensions(4, 4, 4).await?;
    test.build_floor(4, 4, &Block::STONE).await?;
    for x in 0..4 {
        for z in 0..4 {
            if x == 0 || x == 3 || z == 0 || z == 3 {
                test.set_block_default(&BlockPos::new(x, 1, z), &Block::STONE)
                    .await?;
            }
        }
    }
    test.spawn_item_at("minecraft:diamond", 10, Vector3::new(1.5, 1.1, 1.5))
        .await?;

    let center = BlockPos::new(1, 1, 1);
    test.start_sequence()
        .then_idle(SETTLE_TICKS)
        .then_execute(|test| async move {
            test.spawn_item_at("minecraft:diamond", 15, Vector3::new(1.5, 1.1, 1.5))
                .await
        })
        .then_wait_until(move |test| async move {
            test.assert_entities_present("minecraft:item", 1).await?;
            test.assert_item_entity_count("minecraft:diamond", &center, 2.0, 25)
                .await
        })
        .then_succeed();
    Ok(())
}
