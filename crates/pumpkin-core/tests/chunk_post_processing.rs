use pumpkin_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
use pumpkin_core::{data::VanillaData, server::Server};
use pumpkin_util::{math::vector2::Vector2, world_seed::Seed};

/// Players only get chunks whose generation post-processing ran, so a chunk load the active-chunk
/// pass misses is never sent to anyone.
#[tokio::test(flavor = "multi_thread")]
async fn active_chunk_pass_releases_generated_chunks() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let basic = BasicConfiguration {
        default_level_name: dir.path().join("world").to_string_lossy().into_owned(),
        seed: Seed(1),
        allow_nether: false,
        allow_end: false,
        ..Default::default()
    };
    let mut advanced = AdvancedConfiguration::default();
    advanced.networking.bedrock.online_mode = false;
    let server = Server::new(
        basic,
        advanced,
        TelemetryConfig::default(),
        VanillaData::default(),
        vec![],
    )
    .await?;
    let world = server.worlds.load()[0].clone();

    let _tickets: Vec<_> = (-3..=3)
        .flat_map(|x| (-3..=3).map(move |z| Vector2::new(x, z)))
        .map(|pos| world.chunk_load_ticket(pos, false))
        .collect();
    for x in -3..=3 {
        for z in -3..=3 {
            world
                .level
                .get_or_fetch_chunk(Vector2::new(x, z), |_| ())
                .await;
        }
    }
    // The outer ring only supplies the neighbours post-processing needs.
    let waiting = || {
        (-2..=2)
            .flat_map(|x| (-2..=2).map(move |z| Vector2::new(x, z)))
            .filter(|pos| {
                world
                    .level
                    .read_chunk_sync(pos, |chunk| chunk.has_pending_post_processing())
                    .unwrap_or(true)
            })
            .collect::<Vec<_>>()
    };
    assert!(
        !waiting().is_empty(),
        "seed 1 generated nothing to post-process"
    );

    world.update_active_chunks();
    assert_eq!(waiting(), []);
    Ok(())
}
