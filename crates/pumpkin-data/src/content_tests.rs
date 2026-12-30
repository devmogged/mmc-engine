use super::{
    Block, BlockDefinition, BlockMaterial, Item, ItemDefinition, Registry, StateDefinition,
    pane_state_template,
};
use std::{collections::BTreeMap, sync::Arc};

#[test]
fn mixed_sound_profile_is_scoped_to_the_registered_block() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::{block_state::SoundType, sound::Sound};
    let dir = tempfile::tempdir()?;
    let mut registry = Registry::open(
        &dir.path().join("registry.dat"),
        &[definition("test:iron_ladder"), definition("test:control")],
        &[],
    )?;
    let profile = SoundType {
        name: "CUSTOM",
        volume: 1.0,
        pitch: 1.0,
        break_sound: Some(Sound::BlockMetalBreak),
        step_sound: Some(Sound::BlockLadderStep),
        place_sound: Some(Sound::BlockMetalPlace),
        hit_sound: Some(Sound::BlockMetalHit),
        fall_sound: Some(Sound::BlockLadderFall),
    };
    assert!(
        registry
            .set_sound_profile(
                "test:iron_ladder",
                SoundType {
                    volume: f32::NAN,
                    ..profile.clone()
                }
            )
            .is_err()
    );
    assert!(
        registry
            .set_sound_profile("minecraft:ladder", profile.clone())
            .is_err()
    );
    registry.set_sound_profile("test:iron_ladder", profile.clone())?;
    let ladder = registry.block("test:iron_ladder").ok_or("missing ladder")?;
    for state in ladder.states {
        let actual = registry
            .state(state.id.as_u32())
            .and_then(|entry| entry.sound_profile)
            .ok_or("missing sound profile")?;
        assert_eq!(actual.break_sound, profile.break_sound);
        assert_eq!(actual.step_sound, profile.step_sound);
        assert_eq!(actual.place_sound, profile.place_sound);
        assert_eq!(actual.hit_sound, profile.hit_sound);
        assert_eq!(actual.fall_sound, profile.fall_sound);
        assert_eq!(actual.volume, profile.volume);
        assert_eq!(actual.pitch, profile.pitch);
    }
    let control = registry.block("test:control").ok_or("missing control")?;
    assert!(
        registry
            .state(control.default_state.id.as_u32())
            .is_some_and(|entry| entry.sound_profile.is_none())
    );
    assert_eq!(
        Block::LADDER.default_state.get_sound_type().break_sound,
        Some(Sound::BlockLadderBreak)
    );
    assert!(
        registry
            .set_sound_profile("test:iron_ladder", profile)
            .is_err()
    );
    Ok(())
}

#[test]
fn custom_physics_overrides_template_without_mutating_vanilla()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("registry.dat");
    let properties = super::BlockPhysics {
        hardness: 50.0,
        blast_resistance: 50.0,
        tool_required: true,
        sound_type: Block::NETHERITE_BLOCK.default_state.sound_type,
    };
    let registry = Registry::open_with_properties(
        &file,
        &[definition("test:alloy")],
        &[],
        |_, _| None,
        |_| Some(properties),
    )?;
    let block = registry.block("test:alloy").ok_or("missing alloy")?;
    assert_eq!(block.hardness, 50.0);
    assert_eq!(block.blast_resistance, 50.0);
    assert_eq!(block.hardness, 50.0);
    assert!(block.default_state.tool_required());
    assert_eq!(block.default_state.sound_type, properties.sound_type);
    assert_eq!(Block::NETHERITE_BLOCK.blast_resistance, 1200.0);
    let invalid = super::BlockPhysics {
        hardness: f32::NAN,
        ..properties
    };
    assert!(
        Registry::open_with_properties(
            &file,
            &[definition("test:alloy")],
            &[],
            |_, _| None,
            |_| Some(invalid),
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn custom_luminance_is_per_state_and_survives_registry_reopen()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("registry.dat");
    let mut block = definition("test:lamp");
    Arc::make_mut(&mut block.states[0].properties).insert("lit".into(), "false".into());
    block.states[0].physical = Block::GLOWSTONE.default_state;
    block.states[0].luminance = Some(0);
    block.states.push(StateDefinition {
        properties: Arc::new([("lit".into(), "true".into())].into()),
        physical: Block::STONE.default_state,
        luminance: Some(14),
        face_support: None,
        connections: None,
        predicates: super::StatePredicates::default(),
        water_fill: None,
        random_ticks: false,
        carrier: Block::NOTE_BLOCK.default_state.id,
        carrier_replacement: None,
        shape: Vec::new(),
    });
    let registry = Registry::open(&file, std::slice::from_ref(&block), &[])?;
    let first = registry.block("test:lamp").ok_or("missing lamp")?;
    assert_eq!(first.states[0].luminance, 0);
    assert_eq!(first.states[1].luminance, 14);
    let reopened = Registry::open(&file, std::slice::from_ref(&block), &[])?;
    let second = reopened.block("test:lamp").ok_or("missing lamp")?;
    assert_eq!(second.states[1].id, first.states[1].id);
    assert_eq!(second.states[1].luminance, 14);
    assert_eq!(Block::GLOWSTONE.default_state.luminance, 15);
    assert_eq!(Block::STONE.default_state.luminance, 0);
    block.states[1].luminance = Some(16);
    assert!(Registry::open(&file, &[block], &[]).is_err());
    Ok(())
}

#[test]
fn native_face_support_and_water_fill_are_exact_per_state() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::BlockDirection;

    let dir = tempfile::tempdir()?;
    let file = dir.path().join("registry.dat");
    let mut block = definition("test:directional");
    Arc::make_mut(&mut block.states[0].properties).insert("variant".into(), "a".into());
    block.states[0].face_support = Some(1 << 3);
    block.states[0].predicates = super::StatePredicates {
        piston: Some(crate::block_state::PistonBehavior::Destroy),
        opacity: Some(15),
        solid: Some(true),
        conductor: Some(false),
        solid_render: Some(true),
        can_occlude: Some(true),
        ..super::StatePredicates::default()
    };
    block.states[0].water_fill = Some(false);
    block.states.push(StateDefinition {
        properties: Arc::new([("variant".into(), "b".into())].into()),
        physical: Block::STONE.default_state,
        luminance: None,
        face_support: Some(1 << 4),
        connections: None,
        predicates: super::StatePredicates {
            opacity: Some(0),
            solid_render: Some(false),
            can_occlude: Some(false),
            ..super::StatePredicates::default()
        },
        water_fill: Some(true),
        random_ticks: false,
        carrier: Block::NOTE_BLOCK.default_state.id,
        carrier_replacement: None,
        shape: Vec::new(),
    });
    let registry = Registry::open(&file, &[block], &[])?;
    let block = registry.block("test:directional").ok_or("missing block")?;
    let opaque = &block.states[0];
    assert!(opaque.is_full_cube());
    assert!(opaque.is_solid());
    assert!(!opaque.is_solid_block());
    assert!(opaque.is_solid_render());
    assert!(opaque.can_occlude());
    assert_eq!(opaque.opacity, 15);
    // 26.4 keeps the push reaction per block, as vanilla does; the first state sets it.
    assert_eq!(
        block.piston_behavior,
        crate::block_state::PistonBehavior::Destroy
    );
    let transparent = &block.states[1];
    assert!(!transparent.is_solid_render());
    assert!(!transparent.can_occlude());
    assert_eq!(transparent.opacity, 0);
    assert!(transparent.is_solid_block());
    for (index, solid_face, allowed) in [
        (0, BlockDirection::South, false),
        (1, BlockDirection::West, true),
    ] {
        let state = &block.states[index];
        for face in BlockDirection::all() {
            assert_eq!(state.is_side_solid(face), face == solid_face);
        }
        assert_eq!(
            registry
                .state(state.id.as_u32())
                .and_then(|entry| entry.water_fill),
            Some(allowed)
        );
    }
    assert!(
        Block::STONE
            .default_state
            .is_side_solid(BlockDirection::North)
    );
    Ok(())
}

#[test]
fn native_connections_are_independent_and_survive_registry_reopen()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::BlockDirection::{East, North, South, West};

    let dir = tempfile::tempdir()?;
    let file = dir.path().join("registry.dat");
    let mut block = definition("test:connections");
    Arc::make_mut(&mut block.states[0].properties).insert("variant".into(), "override".into());
    block.states[0].face_support = Some(1 << 2);
    block.states[0].connections = super::ConnectionOverrides::new(15, 10, 7, 4);
    block.states.push(StateDefinition {
        properties: Arc::new([("variant".into(), "inherit".into())].into()),
        physical: Block::STONE.default_state,
        luminance: None,
        face_support: Some(1 << 2),
        connections: None,
        predicates: super::StatePredicates::default(),
        water_fill: None,
        random_ticks: false,
        carrier: Block::NOTE_BLOCK.default_state.id,
        carrier_replacement: None,
        shape: Vec::new(),
    });
    let definitions = [block];
    for _ in 0..2 {
        let registry = Registry::open(&file, &definitions, &[])?;
        let block = registry.block("test:connections").ok_or("missing block")?;
        let state = &block.states[0];
        let inherited = registry
            .state(block.states[1].id.as_u32())
            .ok_or("missing inherited state")?;
        assert!(inherited.connections.is_none());
        assert!(inherited.state.is_side_solid(North));
        let overrides = registry
            .state(state.id.as_u32())
            .and_then(|entry| entry.connections)
            .ok_or("missing connections")?;
        for (face, pane, wall) in [
            (North, Some(false), Some(false)),
            (South, Some(true), Some(false)),
            (West, Some(false), Some(true)),
            (East, Some(true), None),
        ] {
            assert_eq!(overrides.pane(face), pane);
            assert_eq!(overrides.wall(face), wall);
            assert_eq!(state.is_side_solid(face), face == North);
        }
    }
    assert!(super::ConnectionOverrides::new(16, 0, 0, 0).is_none());
    assert!(super::ConnectionOverrides::new(0, 1, 0, 0).is_none());
    Ok(())
}

#[test]
fn custom_fire_properties_keep_wide_rates_and_independent_lava_ignition()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("registry.dat");
    let mut flammable = definition("test:flammable");
    let fire = super::BlockFire {
        spread_chance: 5,
        burn_chance: 300,
        ignited_by_lava: true,
        infinite_burn: false,
    };
    flammable.fire = Some(fire);
    let mut fireproof = definition("test:fireproof");
    fireproof.states[0].physical = Block::OAK_PLANKS.default_state;
    fireproof.fire = Some(super::BlockFire {
        spread_chance: 0,
        burn_chance: 0,
        ignited_by_lava: false,
        infinite_burn: true,
    });
    let registry = Registry::open(&file, &[flammable, fireproof], &[])?;
    let block = registry
        .block("test:flammable")
        .ok_or("missing flammable")?;
    assert!(block.default_state.burnable());
    assert_eq!(registry.fire(block.id), Some(fire));
    let block = registry
        .block("test:fireproof")
        .ok_or("missing fireproof")?;
    assert!(!block.default_state.burnable());
    assert!(
        registry
            .fire(block.id)
            .is_some_and(|fire| fire.infinite_burn)
    );
    assert!(Block::OAK_PLANKS.default_state.burnable());
    assert!(!Block::STONE.default_state.burnable());
    assert_eq!(registry.fire(Block::OAK_PLANKS.id), None);
    Ok(())
}

#[test]
fn removed_slots_remain_reserved_after_restart() -> Result<(), Box<dyn std::error::Error>> {
    let world = tempfile::tempdir()?;
    let file = world.path().join("moddedmc/registry.dat");
    let first = Registry::open(
        &file,
        &[definition("test:shaft"), definition("test:cog")],
        &[],
    )?;
    let old_shaft = first
        .block("test:shaft")
        .ok_or("missing shaft")?
        .default_state
        .id;
    let old_cog = first
        .block("test:cog")
        .ok_or("missing cog")?
        .default_state
        .id;
    let second = Registry::open(
        &file,
        &[definition("test:motor"), definition("test:cog")],
        &[],
    )?;
    assert!(second.state(old_shaft.as_u32()).is_none());
    assert_eq!(
        second.state(old_cog.as_u32()).map(|s| s.state.id),
        Some(old_cog)
    );
    assert!(
        second
            .block("test:motor")
            .ok_or("missing motor")?
            .default_state
            .id
            > old_cog
    );
    let third = Registry::open(&file, &[definition("test:shaft")], &[])?;
    assert_eq!(
        third.state(old_shaft.as_u32()).map(|s| s.state.id),
        Some(old_shaft)
    );
    Ok(())
}

#[test]
fn registered_sign_keeps_its_vanilla_block_entity_type() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let mut standing = definition("test:standing");
    standing.entity = Some("minecraft:sign".into());
    standing.states[0].physical = Block::SPRUCE_SIGN.default_state;
    let mut hanging = definition("test:hanging");
    hanging.entity = Some("minecraft:hanging_sign".into());
    hanging.states[0].physical = Block::SPRUCE_HANGING_SIGN.default_state;

    let registry = Registry::open(&dir.path().join("registry.dat"), &[standing, hanging], &[])?;
    for (name, template, entity) in [
        ("test:standing", &Block::SPRUCE_SIGN, "minecraft:sign"),
        (
            "test:hanging",
            &Block::SPRUCE_HANGING_SIGN,
            "minecraft:hanging_sign",
        ),
    ] {
        let block = registry.block(name).ok_or("missing sign")?;
        let state = block.default_state;
        assert_eq!(block.block_entity_type, template.block_entity_type);
        assert_eq!(
            registry
                .state(state.id.as_u32())
                .and_then(|state| state.entity),
            Some(entity)
        );
        assert!(!registry.entity_names.contains_key(entity));
    }
    Ok(())
}

fn definition(name: &str) -> BlockDefinition {
    BlockDefinition {
        name: name.into(),
        display_name: name.into(),
        entity: None,
        lazy_entity: false,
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
            predicates: super::StatePredicates::default(),
            water_fill: None,
            carrier: Block::NOTE_BLOCK.default_state.id,
            carrier_replacement: None,
            shape: Vec::new(),
        }],
    }
}

#[test]
fn native_blocks_use_only_their_registered_mining_experience()
-> Result<(), Box<dyn std::error::Error>> {
    use pumpkin_util::{
        math::{experience::Experience, int_provider::IntProvider},
        random::{RandomGenerator, xoroshiro128::Xoroshiro},
    };

    let world = tempfile::tempdir()?;
    let mut ore = definition("test:ore");
    ore.experience = Some(Experience {
        experience: IntProvider::Constant(3),
    });
    let registry = Registry::open(
        &world.path().join("registry.dat"),
        &[ore, definition("test:stone")],
        &[],
    )?;
    let ore = registry.block("test:ore").ok_or("missing ore")?;
    let xp = ore.experience.as_ref().ok_or("missing ore experience")?;
    let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(0));
    assert_eq!(xp.experience.get(&mut random), 3);
    let stone = registry.block("test:stone").ok_or("missing stone")?;
    assert!(stone.experience.is_none());
    Ok(())
}

#[test]
fn itemless_blocks_keep_states_and_resolve_only_live_item_aliases()
-> Result<(), Box<dyn std::error::Error>> {
    let world = tempfile::tempdir()?;
    let file = world.path().join("registry.dat");
    let mut empty = definition("test:empty");
    empty.item_alias = Some(String::new());
    let mut alias = definition("test:alias");
    alias.item_alias = Some("test:normal".into());
    let definitions = [empty, alias, definition("test:normal")];
    let first = Registry::open(&file, &definitions, &[])?;
    let second = Registry::open(&file, &definitions, &[])?;
    for registry in [&first, &second] {
        let empty = registry.block("test:empty").ok_or("missing block")?;
        let alias = registry.block("test:alias").ok_or("missing alias block")?;
        let normal = registry
            .block("test:normal")
            .ok_or("missing normal block")?;
        assert_eq!(empty.item_id, Item::AIR.id);
        assert_eq!(alias.item_id, normal.item_id);
        assert!(!registry.item_names.contains_key("test:empty"));
        assert!(!registry.item_names.contains_key("test:alias"));
        assert_eq!(registry.items.len(), 1);
        assert_eq!(registry.items[&normal.item_id].block, Some(normal));
        assert!(registry.state(empty.default_state.id.as_u32()).is_some());
        assert!(registry.state(alias.default_state.id.as_u32()).is_some());
        assert_eq!(
            empty.id,
            first.block("test:empty").ok_or("missing first block")?.id
        );
    }
    Ok(())
}

#[test]
fn pane_family_uses_physical_templates_not_wire_carriers() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::block_properties::{BlockProperties, OakFenceLikeProperties};
    let world = tempfile::tempdir()?;
    let file = world.path().join("registry.dat");
    let mut pane = definition("test:paper_pane");
    let pane_states = |template: &'static Block| {
        template
            .states
            .iter()
            .map(|physical| StateDefinition {
                properties: OakFenceLikeProperties::from_state_id(physical.id)
                    .to_props()
                    .iter()
                    .map(|prop| (prop.key_str().to_owned(), prop.value_str().to_owned()))
                    .collect::<BTreeMap<_, _>>()
                    .into(),
                physical,
                luminance: None,
                face_support: None,
                connections: None,
                predicates: super::StatePredicates::default(),
                water_fill: None,
                random_ticks: false,
                carrier: Block::NOTE_BLOCK.default_state.id,
                carrier_replacement: None,
                shape: Vec::new(),
            })
            .collect::<Vec<_>>()
    };
    pane.states = pane_states(&Block::GLASS_PANE);
    let mut bars = definition("test:metal_bars");
    bars.states = pane_states(&Block::IRON_BARS);
    assert_eq!(bars.states.len(), 32);
    for state in &bars.states {
        assert!(pane_state_template(
            state.physical.id,
            &state.properties,
            true
        ));
        assert!(!pane_state_template(
            state.physical.id,
            &state.properties,
            false
        ));
        let mut wrong = (*state.properties).clone();
        let north = wrong.get_mut("north").ok_or("missing north property")?;
        *north = (north.as_str() != "true").to_string();
        assert!(!pane_state_template(state.physical.id, &wrong, true));
    }
    let mut nonpane = definition("test:nonpane");
    nonpane.states[0].carrier = Block::GLASS_PANE.default_state.id;
    let mut partial = definition("test:partial");
    let first = &pane.states[0];
    partial.states[0].physical = first.physical;
    partial.states[0].properties = first.properties.clone();
    let registry = Registry::open(&file, &[pane, bars, nonpane, partial], &[])?;
    for name in ["test:paper_pane", "test:metal_bars"] {
        let pane = registry.block(name).ok_or("missing pane")?;
        assert!(pane.states.iter().all(|state| {
            registry
                .state(state.id.as_u32())
                .is_some_and(|entry| entry.pane)
        }));
    }
    for name in ["test:nonpane", "test:partial"] {
        let block = registry.block(name).ok_or("missing negative control")?;
        assert!(
            registry
                .state(block.default_state.id.as_u32())
                .is_some_and(|entry| !entry.pane)
        );
    }
    Ok(())
}

#[test]
fn registered_properties_handle_noncontiguous_state_ids() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::{Property, PropertyKey};

    let world = tempfile::tempdir()?;
    let file = world.path().join("registry.dat");
    std::fs::write(
        &file,
        r#"{"blocks":{},"states":{"test:removed{}":425981},"items":{}}"#,
    )?;
    let mut block = definition("test:property_block");
    Arc::make_mut(&mut block.states[0].properties).insert("waterlogged".into(), "false".into());
    let first = Registry::open(&file, &[block], &[])?;
    let first_id = first
        .block("test:property_block")
        .ok_or("missing block")?
        .default_state
        .id;
    let _ = Registry::open(&file, &[definition("test:interleaved")], &[])?;

    let mut block = definition("test:property_block");
    Arc::make_mut(&mut block.states[0].properties).insert("waterlogged".into(), "false".into());
    block.states.push(StateDefinition {
        properties: Arc::new([("waterlogged".into(), "true".into())].into()),
        physical: Block::STONE.default_state,
        luminance: None,
        face_support: None,
        connections: None,
        predicates: super::StatePredicates::default(),
        water_fill: None,
        carrier: Block::NOTE_BLOCK.default_state.id,
        random_ticks: false,
        carrier_replacement: None,
        shape: Vec::new(),
    });
    let registry = Registry::open(&file, &[block], &[])?;
    let block = registry
        .block("test:property_block")
        .ok_or("missing block")?;
    let second_id = block.states[1].id;
    assert_eq!(block.default_state.id, first_id);
    assert_eq!(first_id.as_u32(), 425982);
    assert!(second_id.as_u32() > first_id.as_u32() + 1);
    registry.install()?;
    #[cfg(feature = "fluid")]
    assert_eq!(
        crate::fluid::FlowingFluidProperties::from_state_id(first_id, &crate::fluid::Fluid::WATER),
        None
    );
    assert_eq!(
        second_id.legacy_id(),
        Block::NOTE_BLOCK.default_state.id.as_u16()
    );
    assert_ne!(
        u32::from(second_id.legacy_id()),
        second_id.as_u32() & 0xffff
    );
    assert_eq!(
        Block::OAK_SLAB.property_index(first_id, PropertyKey::Waterlogged),
        None
    );
    assert_eq!(
        block.property_index(first_id, PropertyKey::Waterlogged),
        None
    );
    assert!(block.has_property("waterlogged"));
    assert_eq!(
        block.get_property(first_id, PropertyKey::Waterlogged),
        Some(Property::Waterlogged(false))
    );
    assert_eq!(
        block.with_property(first_id, Property::Waterlogged(true)),
        Some(second_id)
    );
    assert_eq!(
        block.with_property(second_id, Property::Waterlogged(false)),
        Some(first_id)
    );
    Ok(())
}

#[test]
fn state_allocator_crosses_u16_and_preserves_saved_ids() -> Result<(), Box<dyn std::error::Error>> {
    let world = tempfile::tempdir()?;
    let file = world.path().join("registry.dat");
    std::fs::write(
        &file,
        r#"{"blocks":{},"states":{"test:old{}":65535},"items":{}}"#,
    )?;
    let definitions = [definition("test:old"), definition("test:wide")];
    let first = Registry::open(&file, &definitions, &[])?;
    let old = first
        .block("test:old")
        .ok_or("old state missing")?
        .default_state
        .id;
    let wide = first
        .block("test:wide")
        .ok_or("wide state missing")?
        .default_state
        .id;
    assert_eq!(old.as_u32(), 65535);
    assert_eq!(wide.as_u32(), 65536);
    assert_eq!(
        first
            .state(wide.as_u32())
            .ok_or("wide lookup missing")?
            .state
            .id,
        wide
    );
    let second = Registry::open(&file, &[definition("test:wide")], &[])?;
    assert!(second.state(old.as_u32()).is_none());
    assert_eq!(
        second
            .block("test:wide")
            .ok_or("wide state lost")?
            .default_state
            .id,
        wide
    );
    let third = Registry::open(&file, &definitions, &[])?;
    assert_eq!(
        third
            .block("test:old")
            .ok_or("old state lost")?
            .default_state
            .id,
        old
    );
    assert_eq!(
        third
            .block("test:wide")
            .ok_or("wide state lost")?
            .default_state
            .id,
        wide
    );
    Ok(())
}

#[test]
fn state_allocator_reserves_unloaded_sentinel() -> Result<(), Box<dyn std::error::Error>> {
    let world = tempfile::tempdir()?;
    let file = world.path().join("registry.dat");
    std::fs::write(
        &file,
        r#"{"blocks":{},"states":{"test:removed{}":4294967293},"items":{}}"#,
    )?;
    let registry = Registry::open(&file, &[definition("test:last")], &[])?;
    let last = registry
        .block("test:last")
        .ok_or("last state missing")?
        .default_state
        .id;
    assert_eq!(last.as_u32(), u32::MAX - 1);
    assert!(registry.state(u32::MAX).is_none());
    let saved = std::fs::read(&file)?;
    assert!(
        Registry::open(
            &file,
            &[definition("test:last"), definition("test:overflow")],
            &[]
        )
        .is_err()
    );
    assert_eq!(std::fs::read(&file)?, saved);
    let reopened = Registry::open(&file, &[definition("test:last")], &[])?;
    assert_eq!(
        reopened
            .block("test:last")
            .ok_or("last state lost")?
            .default_state
            .id,
        last
    );
    std::fs::write(
        &file,
        r#"{"blocks":{},"states":{"test:invalid{}":4294967295},"items":{}}"#,
    )?;
    assert!(Registry::open(&file, &[], &[]).is_err());
    Ok(())
}

#[test]
fn a_slab_can_copy_a_different_blocks_material() -> Result<(), Box<dyn std::error::Error>> {
    use crate::map_color::MapColor;

    let world = tempfile::tempdir()?;
    let mut slab = definition("test:calcite_slab");
    slab.states[0].physical = Block::STONE_SLAB.default_state;
    slab.material = Some(BlockMaterial {
        template: &Block::CALCITE,
        hardness: Some(1.25),
        map_color: Some(MapColor::TERRACOTTA_YELLOW.id),
    });
    let registry = Registry::open(&world.path().join("registry.dat"), &[slab], &[])?;
    let block = registry.block("test:calcite_slab").ok_or("missing slab")?;
    let state = block.default_state;
    assert_eq!(
        state.collision_shapes,
        Block::STONE_SLAB.default_state.collision_shapes
    );
    assert_eq!(state.get_sound_type().name, "minecraft:calcite");
    assert_eq!(block.hardness, 1.25);
    assert_eq!(block.blast_resistance, 0.75);
    assert_eq!(block.map_color, MapColor::TERRACOTTA_YELLOW.id);
    Ok(())
}

#[test]
fn explicit_physics_preserve_material_and_collision() -> Result<(), Box<dyn std::error::Error>> {
    use crate::map_color::MapColor;

    let world = tempfile::tempdir()?;
    let mut slab = definition("test:alloy_slab");
    slab.states[0].physical = Block::STONE_SLAB.default_state;
    slab.material = Some(BlockMaterial {
        template: &Block::CALCITE,
        hardness: Some(1.25),
        map_color: Some(MapColor::TERRACOTTA_YELLOW.id),
    });
    let properties = super::BlockPhysics {
        hardness: 50.0,
        blast_resistance: 50.0,
        tool_required: true,
        sound_type: Block::NETHERITE_BLOCK.default_state.sound_type,
    };
    let registry = Registry::open_with_properties(
        &world.path().join("registry.dat"),
        &[slab],
        &[],
        |_, _| None,
        |_| Some(properties),
    )?;
    let block = registry.block("test:alloy_slab").ok_or("missing slab")?;
    assert_eq!(
        block.default_state.collision_shapes,
        Block::STONE_SLAB.default_state.collision_shapes
    );
    assert_eq!(block.default_state.sound_type, properties.sound_type);
    assert_eq!(block.hardness, 50.0);
    assert!(block.default_state.tool_required());
    assert_eq!(block.hardness, 50.0);
    assert_eq!(block.blast_resistance, 50.0);
    assert_eq!(block.map_color, MapColor::TERRACOTTA_YELLOW.id);
    Ok(())
}

#[test]
fn empty_hand_mining_identity_marks_only_reviewed_native_states()
-> Result<(), Box<dyn std::error::Error>> {
    let world = tempfile::tempdir()?;
    let replacement = Block::NOTE_BLOCK.default_state.id;
    let carriers: Vec<_> = Block::NOTE_BLOCK
        .states
        .iter()
        .filter(|state| state.id != replacement)
        .take(2)
        .map(|state| state.id)
        .collect();
    assert_eq!(carriers.len(), 2);
    let mut defs = [definition("test:marked"), definition("test:unmarked")];
    for (def, carrier) in defs.iter_mut().zip(carriers) {
        def.states[0].carrier = carrier;
        def.states[0].carrier_replacement = Some(replacement);
        def.states[0].physical = Block::BARREL.default_state;
        def.material = Some(BlockMaterial {
            template: &Block::BARREL,
            hardness: Some(0.5),
            map_color: None,
        });
    }
    let mut registry = Registry::open(&world.path().join("registry.dat"), &defs, &[])?;
    let marked_block = registry.block("test:marked").ok_or("missing marked")?;
    let marked = marked_block.default_state.id;
    let unmarked = registry
        .block("test:unmarked")
        .ok_or("missing unmarked")?
        .default_state
        .id;
    assert_eq!(
        registry.mining_material_id(marked_block.id),
        Some(Block::BARREL.id.as_u16())
    );
    assert!(!registry.has_client_empty_hand_mining_identity(marked));
    assert!(!registry.has_client_empty_hand_mining_identity(unmarked));
    assert!(
        registry
            .set_client_empty_hand_mining_identities(&[Block::STONE.default_state.id])
            .is_err()
    );
    assert!(!registry.has_client_empty_hand_mining_identity(marked));
    registry.set_client_empty_hand_mining_identities(&[marked])?;
    assert!(registry.has_client_empty_hand_mining_identity(marked));
    assert!(!registry.has_client_empty_hand_mining_identity(unmarked));
    assert!(registry.set_client_empty_hand_mining_identities(&[unmarked]).is_err());
    assert!(!registry.has_client_empty_hand_mining_identity(unmarked));
    Ok(())
}

#[test]
fn recipe_ids_match_mod_and_vanilla_items() -> Result<(), Box<dyn std::error::Error>> {
    let world = tempfile::tempdir()?;
    let registry = Registry::open(
        &world.path().join("moddedmc/registry.dat"),
        &[definition("test:stone")],
        &[],
    )?;
    let block = registry.block("test:stone").ok_or("missing block")?;
    let item = registry
        .items
        .get(&block.item_id)
        .ok_or("missing item")?
        .item;
    assert!(item.has_id("test:stone"));
    assert!(!item.has_id("minecraft:stone"));
    assert!(!Item::STONE.has_id("test:stone"));
    assert!(Item::STONE.has_id("minecraft:stone"));
    assert_eq!(block.loot_table, Some("test:blocks/stone"));
    Ok(())
}

#[test]
fn standalone_items_keep_their_ids_and_carrier_components() -> Result<(), Box<dyn std::error::Error>>
{
    let world = tempfile::tempdir()?;
    let file = world.path().join("moddedmc/registry.dat");
    let alloy = || ItemDefinition {
        name: "test:alloy".into(),
        display_name: "Alloy".into(),
        carrier: &Item::IRON_INGOT,
        components: Vec::new(),
        removed_components: Vec::new(),
        client_components: Vec::new(),
        crafting_remainder: None,
    };
    let first = Registry::open(&file, &[definition("test:shaft")], &[alloy()])?;
    let id = first
        .item_names
        .get("test:alloy")
        .ok_or("missing alloy")?
        .id;
    let nugget = ItemDefinition {
        name: "test:nugget".into(),
        display_name: "Nugget".into(),
        carrier: &Item::IRON_NUGGET,
        components: Vec::new(),
        removed_components: Vec::new(),
        client_components: Vec::new(),
        crafting_remainder: None,
    };
    let second = Registry::open(&file, &[definition("test:shaft")], &[nugget, alloy()])?;
    let item = *second.item_names.get("test:alloy").ok_or("missing alloy")?;
    assert_eq!(item.id, id);
    let entry = second.items.get(&id).ok_or("missing entry")?;
    assert!(entry.block.is_none());
    let ids = |item: &Item| item.iter_components().map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(ids(item), ids(&Item::IRON_INGOT));

    let clash = ItemDefinition {
        name: "test:shaft".into(),
        display_name: "Shaft".into(),
        carrier: &Item::STICK,
        components: Vec::new(),
        removed_components: Vec::new(),
        client_components: Vec::new(),
        crafting_remainder: None,
    };
    assert!(Registry::open(&file, &[definition("test:shaft")], &[clash]).is_err());
    Ok(())
}

#[test]
fn block_item_defaults_preserve_carrier_and_registry_identity()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        data_component::DataComponent, data_component_impl::CookingFuelImpl, item_stack::ItemStack,
    };
    use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};

    let dir = tempfile::tempdir()?;
    let file = dir.path().join("registry.dat");
    let mut fuel = definition("test:fuel_block");
    let mut nbt = NbtCompound::new();
    nbt.put_int("burn_time", 57_600);
    let component = CookingFuelImpl::read_data(&NbtTag::Compound(nbt)).ok_or("invalid fuel")?;
    fuel.item_components
        .push((DataComponent::CookingFuel, Box::new(component)));
    let definitions = [fuel, definition("test:plain_block")];
    let first = Registry::open(&file, &definitions, &[])?;
    let block = first.block("test:fuel_block").ok_or("missing block")?;
    let entry = first.items.get(&block.item_id).ok_or("missing item")?;
    let stack = ItemStack::new(1, entry.item);
    assert_eq!(
        stack
            .get_data_component::<CookingFuelImpl>()
            .map(|c| c.get_burn_ticks(false)),
        Some(57_600)
    );
    assert_eq!(entry.carrier, &Item::PAPER);
    assert_eq!(entry.wire_defaults.len(), 1);
    assert_eq!(entry.wire_defaults[0].0, DataComponent::CookingFuel);
    assert_eq!(entry.block, Some(block));
    let plain = first
        .block("test:plain_block")
        .ok_or("missing plain block")?;
    let plain_item = first
        .items
        .get(&plain.item_id)
        .ok_or("missing plain item")?;
    assert!(plain_item.wire_defaults.is_empty());
    assert!(
        ItemStack::new(1, plain_item.item)
            .get_data_component::<CookingFuelImpl>()
            .is_none()
    );
    assert!(
        ItemStack::new(1, &Item::PAPER)
            .get_data_component::<CookingFuelImpl>()
            .is_none()
    );
    let second = Registry::open(&file, &definitions, &[])?;
    let restored = second
        .block("test:fuel_block")
        .ok_or("missing restored block")?;
    assert_eq!(restored.item_id, block.item_id);
    let restored_item = second
        .items
        .get(&restored.item_id)
        .ok_or("missing restored item")?;
    assert_eq!(
        ItemStack::new(1, restored_item.item)
            .get_data_component::<CookingFuelImpl>()
            .map(|c| c.get_burn_ticks(false)),
        Some(57_600)
    );
    Ok(())
}

#[test]
fn inline_fuel_preserves_the_complete_signed_int_range() -> Result<(), Box<dyn std::error::Error>> {
    use crate::{data_component_impl::CookingFuelImpl, item_stack::ItemStack};
    use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};

    let mut stack = ItemStack::new(1, &Item::PAPER);
    for duration in [0, 32_767, 57_600, 65_535, 65_536, i32::MAX] {
        let mut nbt = NbtCompound::new();
        nbt.put_int("burn_time", duration);
        let component = CookingFuelImpl::read_data(&NbtTag::Compound(nbt)).ok_or("invalid fuel")?;
        stack.set_data_component(component);
        assert_eq!(stack.cooking_fuel_ticks(false), Some(duration as u32));
        assert_eq!(stack.cooking_fuel_ticks(true), Some((duration / 2) as u32));
    }
    Ok(())
}

#[test]
fn vanilla_fuel_overrides_are_independent_and_preserve_defaults() {
    use crate::item_stack::{ItemStack, VanillaItemOverride, register_vanilla_item_override};

    let torch = ItemStack::new(1, &Item::TORCH);
    let soul_torch = ItemStack::new(1, &Item::SOUL_TORCH);
    let coal = ItemStack::new(1, &Item::COAL);
    assert!(!torch.is_cooking_fuel());
    assert!(!soul_torch.is_cooking_fuel());
    register_vanilla_item_override(&Item::TORCH, VanillaItemOverride::Fuel(200));
    register_vanilla_item_override(&Item::TORCH, VanillaItemOverride::Fuel(400));
    register_vanilla_item_override(&Item::SOUL_TORCH, VanillaItemOverride::Fuel(400));
    assert!(torch.is_cooking_fuel());
    assert_eq!(torch.cooking_fuel_ticks(false), Some(400));
    assert_eq!(soul_torch.cooking_fuel_ticks(false), Some(400));
    assert_eq!(torch.cooking_fuel_ticks(true), Some(200));
    assert_eq!(coal.cooking_fuel_ticks(false), Some(1600));
    register_vanilla_item_override(&Item::SOUL_TORCH, VanillaItemOverride::Fuel(0));
    assert!(!soul_torch.is_cooking_fuel());
    assert_eq!(torch.cooking_fuel_ticks(false), Some(400));
}

#[cfg(feature = "flower_pot")]
#[test]
fn multi_state_pots_keep_one_plant_binding_and_the_first_default_state() -> std::io::Result<()> {
    use crate::block_state::BlockState;

    let pot_definition = |name: &str, second: &'static BlockState| {
        let mut pot = definition(name);
        Arc::make_mut(&mut pot.states[0].properties).insert("open".into(), "true".into());
        pot.states[0].physical = Block::POTTED_POPPY.default_state;
        pot.states.push(StateDefinition {
            random_ticks: true,
            properties: Arc::new([("open".into(), "false".into())].into()),
            physical: second,
            luminance: None,
            face_support: None,
            connections: None,
            predicates: super::StatePredicates::default(),
            water_fill: None,
            carrier: Block::NOTE_BLOCK.default_state.id,
            carrier_replacement: None,
            shape: Vec::new(),
        });
        pot
    };
    let mut entity_pot = pot_definition("test:entity_pot", Block::POTTED_POPPY.default_state);
    entity_pot.entity = Some("test:pot_entity".into());
    let dir = tempfile::tempdir()?;
    let mut registry = Registry::open(
        &dir.path().join("registry.dat"),
        &[
            pot_definition("test:pot", Block::POTTED_POPPY.default_state),
            pot_definition("test:mixed_pot", Block::STONE.default_state),
            entity_pot,
        ],
        &[],
    )?;
    assert!(
        registry
            .add_flower_pot("test:mixed_pot", "minecraft:potato")
            .is_err()
    );
    assert!(
        registry
            .add_flower_pot("test:entity_pot", "minecraft:potato")
            .is_err()
    );
    registry.add_flower_pot("test:pot", "minecraft:carrot")?;
    let pot = registry
        .block("test:pot")
        .ok_or_else(|| super::invalid("missing pot"))?;
    assert_eq!(pot.states.len(), 2);
    assert_eq!(pot.default_state.id, pot.states[0].id);
    assert_ne!(pot.states[0].id, pot.states[1].id);
    assert_eq!(registry.pots_by_item.get(&Item::CARROT.id), Some(&pot.id));
    assert_eq!(
        registry.plants_by_pot.get(&pot.id).map(|item| item.id),
        Some(Item::CARROT.id)
    );
    assert!(
        registry
            .add_flower_pot("test:pot", "minecraft:potato")
            .is_err()
    );
    Ok(())
}

#[cfg(feature = "flower_pot")]
#[test]
fn flower_pot_bindings_reject_ambiguous_plants_and_pots() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut registry = Registry::open(
        &dir.path().join("registry.dat"),
        &[definition("test:pot"), definition("test:other_pot")],
        &[],
    )?;
    assert!(
        registry
            .add_flower_pot("test:pot", "minecraft:poppy")
            .is_err()
    );
    assert!(registry.add_flower_pot("test:pot", "test:unknown").is_err());
    registry.add_flower_pot("test:pot", "minecraft:carrot")?;
    assert!(
        registry
            .add_flower_pot("test:other_pot", "minecraft:carrot")
            .is_err()
    );
    assert!(
        registry
            .add_flower_pot("test:pot", "minecraft:potato")
            .is_err()
    );
    registry.add_flower_pot("test:other_pot", "minecraft:potato")?;
    Ok(())
}

#[test]
fn offline_conversion_reuses_saved_ids_without_writing_or_allocating()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("registry.dat");
    let initial = Registry::open(&path, &[definition("test:ore")], &[])?;
    let saved = std::fs::read(&path)?;
    let reopen = |blocks: &[BlockDefinition]| {
        Registry::from_saved_ids(
            None,
            super::SavedIds::read(&path)?,
            blocks,
            &[],
            &[],
            |_, _| None,
            |_| None,
        )
    };
    let reopened = reopen(&[definition("test:ore")])?;
    let old = initial.block("test:ore").ok_or("missing initial ore")?;
    let new = reopened.block("test:ore").ok_or("missing reopened ore")?;
    assert_eq!(old.id, new.id);
    assert_eq!(old.default_state.id, new.default_state.id);
    assert!(reopen(&[definition("test:ore"), definition("test:new")]).is_err());
    assert_eq!(std::fs::read(&path)?, saved);
    assert!(!path.with_extension("tmp").exists());
    Ok(())
}

#[test]
fn saved_ids_list_every_saved_block_item_and_fluid_name() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("registry.dat");
    std::fs::write(
        &path,
        r#"{"blocks":{"test:ore":1},"states":{"test:ore[]":7},"items":{"test:gem":2},"fluids":{"test:goo":3}}"#,
    )?;
    let saved = super::SavedIds::read(&path)?;
    let mut names: Vec<&str> = saved.names().collect();
    names.sort_unstable();
    assert_eq!(names, ["test:gem", "test:goo", "test:ore"]);
    Ok(())
}
