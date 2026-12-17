use std::sync::Arc;

use pumpkin_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
use pumpkin_core::{data::VanillaData, server::Server, world::World};
use pumpkin_data::{
    Block, BlockStateId,
    content::{self, BlockDefinition, Registry, StateDefinition, StatePredicates},
    item::Item,
};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use pumpkin_world::{chunk::ChunkData, world::BlockFlags};

fn custom_block(name: &str, lazy_entity: bool, carrier: &Block) -> BlockDefinition {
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
            random_ticks: false,
            properties: Arc::default(),
            physical: Block::STONE.default_state,
            luminance: None,
            face_support: None,
            connections: None,
            predicates: StatePredicates::default(),
            water_fill: None,
            carrier: carrier.default_state.id,
            carrier_replacement: None,
            shape: Vec::new(),
        }],
    }
}

fn place(world: &Arc<World>, pos: &BlockPos, state: BlockStateId) {
    world.set_block_state(pos, state, BlockFlags::NOTIFY_ALL);
    assert_eq!(world.get_block_state_id_if_loaded(pos), Some(state));
}

#[tokio::test(flavor = "multi_thread")]
async fn lazy_content_block_entity_materializes_on_write_and_survives_roundtrip()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let registry_path = dir.path().join("registry.json");
    let definitions = vec![
        custom_block("testmod:lazy_block", true, &Block::NOTE_BLOCK),
        custom_block("testmod:eager_block", false, &Block::BROWN_MUSHROOM_BLOCK),
    ];
    Registry::open(&registry_path, &definitions, &[])?.install()?;

    let lazy_state = content::block("testmod:lazy_block")
        .ok_or("missing lazy_block")?
        .default_state
        .id;
    let eager_state = content::block("testmod:eager_block")
        .ok_or("missing eager_block")?
        .default_state
        .id;
    assert!(content::is_lazy_entity(lazy_state));
    assert!(!content::is_lazy_entity(eager_state));

    let basic = BasicConfiguration {
        default_level_name: dir.path().join("world").to_string_lossy().into_owned(),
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

    let chunk_pos = Vector2::new(0, 0);
    // A viewer count is not a loading ticket. Keep the chunk resident after
    // the one-shot fetch releases its own ticket, through the final snapshot.
    let _chunk_ticket = world.chunk_load_ticket(chunk_pos, false);
    world.level.get_or_fetch_chunk(chunk_pos, |_| ()).await;

    let lazy_untouched = BlockPos(Vector3::new(1, 64, 1));
    let lazy_custom_data = BlockPos(Vector3::new(2, 64, 2));
    let lazy_cas = BlockPos(Vector3::new(3, 64, 3));
    let eager_pos = BlockPos(Vector3::new(4, 64, 4));

    place(&world, &lazy_untouched, lazy_state);
    place(&world, &lazy_custom_data, lazy_state);
    place(&world, &lazy_cas, lazy_state);
    place(&world, &eager_pos, eager_state);

    // Lazy blocks must not eagerly allocate a live or pending block entity on placement.
    assert!(world.get_block_entity(&lazy_untouched).is_none());
    assert!(world.get_block_entity(&lazy_custom_data).is_none());
    assert!(world.get_block_entity(&lazy_cas).is_none());
    // Eager blocks keep immediate entity creation.
    assert!(world.get_block_entity(&eager_pos).is_some());

    // `load_block_entity_nbt` (used by /data merge, /setblock, /clone) materializes a lazy block.
    let lazy_nbt = BlockPos(Vector3::new(5, 64, 5));
    place(&world, &lazy_nbt, lazy_state);
    assert!(world.get_block_entity(&lazy_nbt).is_none());
    let mut merged = NbtCompound::new();
    merged.put_int("heat", 500);
    assert_eq!(world.load_block_entity_nbt(lazy_nbt, &merged), Some(true));
    assert_eq!(
        world
            .get_block_entity_nbt(&lazy_nbt)
            .and_then(|c| c.get_int("heat")),
        Some(500)
    );

    // Writing custom data materializes the lazy entity and persists it.
    assert!(!world.has_block_entity_custom_data(&lazy_custom_data, "testmod", "energy"));
    world.set_block_entity_custom_data(&lazy_custom_data, "testmod", "energy", NbtTag::Int(77));
    assert!(world.has_block_entity_custom_data(&lazy_custom_data, "testmod", "energy"));
    assert_eq!(
        world.get_block_entity_custom_data(&lazy_custom_data, "testmod", "energy"),
        Some(NbtTag::Int(77))
    );
    assert!(world.get_block_entity(&lazy_custom_data).is_some());

    // Snapshot + CAS materializes the lazy entity and persists mod NBT fields.
    let (state, incarnation, expected) = world
        .content_entity_snapshot(&lazy_cas)
        .ok_or("missing lazy snapshot")?;
    assert_eq!(state, lazy_state);
    let mut replacement = expected.clone();
    replacement.put_int("charge", 42);
    assert!(world.compare_content_entity(&lazy_cas, state, incarnation, &expected, &replacement));

    // Round-trip chunk serialization and verify only written + eager entities were saved.
    let bytes = world
        .level
        .read_chunk_sync(&chunk_pos, |chunk| chunk.internal_to_bytes())
        .ok_or("chunk missing")?;
    let reloaded = ChunkData::internal_from_bytes(&bytes, chunk_pos)?;
    let pending = reloaded
        .pending_block_entities
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(!pending.contains_key(&lazy_untouched));
    assert!(pending.contains_key(&eager_pos));
    let saved_custom = pending
        .get(&lazy_custom_data)
        .ok_or("missing saved custom data entity")?;
    assert_eq!(
        saved_custom
            .get_compound("PumpkinCustomData")
            .and_then(|c| c.get_compound("testmod"))
            .and_then(|c| c.get_int("energy")),
        Some(77)
    );
    let saved_cas = pending.get(&lazy_cas).ok_or("missing saved cas entity")?;
    assert_eq!(saved_cas.get_int("charge"), Some(42));
    Ok(())
}
