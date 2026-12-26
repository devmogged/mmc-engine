#![allow(clippy::unwrap_used)]

use std::path::Path;

use pumpkin_data::structures::{RuinedPortalPlacement, Structure, StructureKeys};
use pumpkin_util::random::RandomImpl;
use pumpkin_world::generation::{
    structure::{
        generate_structure_position,
        structures::{
            StructureGeneratorContext, create_chunk_random, ruined_portal::RuinedPortalPiece,
        },
    },
    worldgen_overrides::WorldgenOverrides,
};

// A separate test binary because installing a structure registry affects the whole process.
#[test]
fn datapack_ruined_portal_uses_overridden_setups() {
    let pack = tempfile::tempdir().unwrap();
    let file = pack
        .path()
        .join("data/minecraft/worldgen/structure/ruined_portal_nether.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        &file,
        serde_json::json!({
            "type": "minecraft:ruined_portal",
            "biomes": "minecraft:nether_wastes",
            "step": "surface_structures",
            "setups": [
                {
                    "placement": "on_land_surface",
                    "air_pocket_probability": 1.0,
                    "mossiness": 0.75,
                    "overgrown": true,
                    "vines": true,
                    "can_be_cold": true,
                    "replace_with_blackstone": false,
                    "weight": 1.0
                },
                {
                    "placement": "on_ocean_floor",
                    "air_pocket_probability": 0.0,
                    "mossiness": 0.25,
                    "overgrown": false,
                    "vines": false,
                    "can_be_cold": false,
                    "replace_with_blackstone": true,
                    "weight": 3.0
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    WorldgenOverrides::from_packs([pack.path()])
        .install_structures()
        .unwrap();

    let key = StructureKeys::RuinedPortalNether;
    let structure = Structure::get(&key);
    assert_eq!(structure.setups.len(), 2);
    assert_eq!(structure.setups[0].weight, 1.0);
    assert_eq!(structure.setups[1].weight, 3.0);

    let mut seen = [false; 2];
    for seed in 0..32 {
        let random = create_chunk_random(seed, 5, 3);
        let mut expected_random = create_chunk_random(seed, 5, 3);
        let index = usize::from(expected_random.next_f32() >= 0.25);
        let position = generate_structure_position(
            &key,
            structure,
            StructureGeneratorContext {
                seed,
                chunk_x: 5,
                chunk_z: 3,
                random,
                sea_level: 32,
                min_y: 0,
                height: 128,
                height_sampler: None,
                structure_key: Some(key),
            },
        )
        .unwrap();
        let collector = position.collector.lock().unwrap();
        let piece = collector.pieces[0]
            .as_any()
            .downcast_ref::<RuinedPortalPiece>()
            .unwrap();
        let on_land = index == 0;
        assert_eq!(
            piece.vertical_placement,
            if on_land {
                RuinedPortalPlacement::OnLandSurface
            } else {
                RuinedPortalPlacement::OnOceanFloor
            }
        );
        assert_eq!(position.start_pos.0.y, if on_land { 64 } else { 32 });
        assert_eq!(piece.properties.air_pocket, on_land);
        assert_eq!(
            piece.properties.mossiness,
            if on_land { 0.75 } else { 0.25 }
        );
        assert_eq!(piece.properties.overgrown, on_land);
        assert_eq!(piece.properties.vines, on_land);
        assert_eq!(piece.properties.cold, on_land);
        assert_eq!(piece.properties.replace_with_blackstone, !on_land);
        seen[index] = true;
    }
    assert_eq!(seen, [true, true]);
    verify_weight_total(pack.path(), &file, &key);
}

fn verify_weight_total(pack: &Path, file: &Path, key: &StructureKeys) {
    // Individual large finite f32 values are valid, but the aggregate
    // must also remain finite in the generator's actual accumulator.
    let mut raw: serde_json::Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    let half_max = f32::MAX / 2.0;
    raw["setups"][0]["weight"] = serde_json::json!(f64::from(half_max));
    raw["setups"][1]["weight"] = serde_json::json!(f64::from(half_max));
    std::fs::write(file, raw.to_string()).unwrap();
    WorldgenOverrides::from_packs([pack])
        .install_structures()
        .unwrap();
    let valid = Structure::get(key);
    assert_eq!(valid.setups.len(), 2);
    assert!(
        valid
            .setups
            .iter()
            .all(|setup| setup.weight.to_bits() == half_max.to_bits())
    );
    assert_eq!(
        valid
            .setups
            .iter()
            .map(|setup| setup.weight)
            .sum::<f32>()
            .to_bits(),
        f32::MAX.to_bits()
    );

    raw["setups"][0]["weight"] = serde_json::json!(3.0e38f64);
    raw["setups"][1]["weight"] = serde_json::json!(3.0e38f64);
    std::fs::write(file, raw.to_string()).unwrap();
    let error = WorldgenOverrides::from_packs([pack])
        .install_structures()
        .unwrap_err();
    assert!(error.contains("invalid ruined portal setups"));
    assert!(std::ptr::eq(valid, Structure::get(key)));
}
