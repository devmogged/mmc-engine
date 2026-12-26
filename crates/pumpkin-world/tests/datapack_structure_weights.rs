#![allow(clippy::unwrap_used)]

//! Validate the real datapack installation entry point in its own process:
//! a successful structure registry installation changes global generation state.

use std::fs;

use pumpkin_data::structures::{StructureKeys, StructureSet};
use pumpkin_world::generation::worldgen_overrides::WorldgenOverrides;
use serde_json::{Value, json};

const MAX_WEIGHT: u32 = 2_147_483_647;

fn install(structures: &Value) -> Result<(), String> {
    let pack = tempfile::tempdir().unwrap();
    let path = pack
        .path()
        .join("data/fixture/worldgen/structure_set/weighted.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        json!({
            "placement": {
                "type": "minecraft:random_spread",
                "spacing": 30,
                "separation": 8,
                "salt": 1
            },
            "structures": structures
        })
        .to_string(),
    )
    .unwrap();
    WorldgenOverrides::from_packs([pack.path()]).install_structures()
}

#[test]
fn datapack_structure_set_weights_require_a_positive_signed_total() {
    let vanilla_villages: Vec<_> = StructureSet::get("villages")
        .unwrap()
        .structures
        .iter()
        .map(|entry| (entry.structure, entry.weight))
        .collect();

    for (structures, message) in [
        (json!([]), Some("has no structures")),
        (
            json!([{"structure": "minecraft:village_plains", "weight": 0}]),
            Some("weight must be positive"),
        ),
        (
            json!([
                {"structure": "minecraft:village_plains", "weight": MAX_WEIGHT},
                {"structure": "minecraft:village_desert", "weight": 1}
            ]),
            Some("total weight exceeds"),
        ),
        (
            json!([{"structure": "minecraft:village_plains", "weight": u32::MAX}]),
            Some("total weight exceeds"),
        ),
        (json!([{"structure": "minecraft:village_plains"}]), None),
        (
            json!([{"structure": "minecraft:village_plains", "weight": -1}]),
            None,
        ),
        (
            json!([{"structure": "minecraft:village_plains", "weight": 1.5}]),
            None,
        ),
        (
            json!([{"structure": "minecraft:village_plains", "weight": true}]),
            None,
        ),
    ] {
        let error = install(&structures).unwrap_err();
        assert!(error.contains("structure set fixture:weighted:"), "{error}");
        if let Some(message) = message {
            assert!(error.contains(message), "{error}");
        }
        assert!(StructureSet::get("fixture:weighted").is_none());
    }

    // Larger structure-set weights are valid, unlike Jigsaw pool weights.
    // Reaching exactly i32::MAX is also safe for the bounded selection RNG.
    install(&json!([
        {"structure": "minecraft:village_plains", "weight": 151},
        {"structure": "minecraft:village_desert", "weight": MAX_WEIGHT - 151}
    ]))
    .unwrap();
    let selection = StructureSet::get("fixture:weighted").unwrap().structures;
    assert_eq!(selection.len(), 2);
    assert_eq!(selection[0].structure, StructureKeys::VillagePlains);
    assert_eq!(selection[0].weight, 151);
    assert_eq!(selection[1].structure, StructureKeys::VillageDesert);
    assert_eq!(selection[1].weight, MAX_WEIGHT - 151);

    let current_villages: Vec<_> = StructureSet::get("villages")
        .unwrap()
        .structures
        .iter()
        .map(|entry| (entry.structure, entry.weight))
        .collect();
    assert_eq!(current_villages, vanilla_villages);
}
