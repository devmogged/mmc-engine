#![allow(clippy::unwrap_used)]

//! Exercise random-spread parameter admission through the actual datapack
//! structure registry loader, separately from generation or other globals.

use std::{fs, path::Path, ptr};

use pumpkin_data::structures::{StructurePlacementType, StructureSet};
use pumpkin_world::generation::worldgen_overrides::WorldgenOverrides;
use serde_json::{Value, json};

const INVALID_CONTEXT: &str = "structure set fixture:invalid:";

fn write_set(root: &Path, id: &str, placement: &Value) {
    let path = root.join(format!("data/fixture/worldgen/structure_set/{id}.json"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        json!({
            "placement": placement,
            "structures": [{"structure": "minecraft:village_plains", "weight": 1}]
        })
        .to_string(),
    )
    .unwrap();
}

fn placement(spacing: i32, separation: i32) -> Value {
    json!({
        "type": "minecraft:random_spread",
        "spacing": spacing,
        "separation": separation,
        "salt": 1
    })
}

fn stored_pair(id: &str) -> Option<(i32, i32)> {
    let set = StructureSet::get(id)?;
    let StructurePlacementType::RandomSpread(spread) = &set.placement.placement_type else {
        return None;
    };
    Some((spread.spacing, spread.separation))
}

#[test]
fn datapack_random_spread_requires_positive_divisor_and_rng_bound() {
    let vanilla = stored_pair("villages").unwrap();
    let good = tempfile::tempdir().unwrap();
    let valid = [
        ("min", 1, 0),
        ("normal", 30, 8),
        ("wide", i32::MAX, 0),
        ("narrow", i32::MAX, i32::MAX - 1),
    ];
    for (id, spacing, separation) in valid {
        write_set(good.path(), id, &placement(spacing, separation));
    }
    WorldgenOverrides::from_packs([good.path()])
        .install_structures()
        .unwrap();
    for (id, spacing, separation) in valid {
        assert_eq!(
            stored_pair(&format!("fixture:{id}")),
            Some((spacing, separation))
        );
    }
    assert_eq!(stored_pair("villages"), Some(vanilla));
    let sentinel = StructureSet::get("fixture:normal").unwrap();

    // The first four cases formerly passed the strict-order check despite an
    // invalid divisor or difference. The final two stay rejected.
    for (spacing, separation, message) in [
        (0, -1, "spacing must be positive"),
        (-1, -2, "spacing must be positive"),
        (30, -1, "separation must be non-negative"),
        (i32::MAX, i32::MIN, "separation must be non-negative"),
        (1, 1, "spacing has to be larger"),
        (1, 2, "spacing has to be larger"),
    ] {
        let pack = tempfile::tempdir().unwrap();
        write_set(pack.path(), "invalid", &placement(spacing, separation));
        let error = WorldgenOverrides::from_packs([pack.path()])
            .install_structures()
            .unwrap_err();
        assert!(error.contains(INVALID_CONTEXT), "{error}");
        assert!(error.contains(message), "{error}");
        assert!(StructureSet::get("fixture:invalid").is_none());
        assert!(ptr::eq(
            StructureSet::get("fixture:normal").unwrap(),
            sentinel
        ));
    }

    // The actual deserializer requires both signed i32 fields; the guard
    // must not coerce other types or allow a wider integer before validation.
    for field in ["spacing", "separation"] {
        for invalid in [
            json!(i64::from(i32::MAX) + 1),
            json!(i64::from(i32::MIN) - 1),
            json!(true),
            json!(1.5),
            json!("1"),
            Value::Null,
        ] {
            let mut malformed = placement(30, 8);
            malformed[field] = invalid;
            refuse_malformed(&malformed, sentinel);
        }
        let mut missing = placement(30, 8);
        let removed = missing.as_object_mut().unwrap().remove(field);
        assert!(removed.is_some());
        refuse_malformed(&missing, sentinel);
    }
}

fn refuse_malformed(placement: &Value, sentinel: &StructureSet) {
    let pack = tempfile::tempdir().unwrap();
    write_set(pack.path(), "invalid", placement);
    let error = WorldgenOverrides::from_packs([pack.path()])
        .install_structures()
        .unwrap_err();
    assert!(error.contains(INVALID_CONTEXT), "{error}");
    assert!(StructureSet::get("fixture:invalid").is_none());
    assert!(ptr::eq(
        StructureSet::get("fixture:normal").unwrap(),
        sentinel
    ));
}
