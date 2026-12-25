#![allow(clippy::unwrap_used)]

//! Exercise the actual datapack structure-set installer in a separate process.
//! A failed replacement must leave the already installed registry intact.

use std::{fs, path::Path, ptr};

use pumpkin_data::structures::StructureSet;
use pumpkin_world::generation::worldgen_overrides::WorldgenOverrides;
use serde_json::{Value, json};

fn write_set(root: &Path, id: &str, other_set: &Value) {
    let path = root.join(format!("data/fixture/worldgen/structure_set/{id}.json"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        json!({
            "placement": {
                "type": "minecraft:random_spread",
                "spacing": 30,
                "separation": 8,
                "salt": 1,
                "exclusion_zone": {"other_set": other_set, "chunk_count": 3}
            },
            "structures": [{"structure": "minecraft:village_plains", "weight": 1}]
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn datapack_structure_set_exclusions_require_resolved_literal_targets() {
    let builtin_outposts = StructureSet::get("pillager_outposts").unwrap();
    let good = tempfile::tempdir().unwrap();
    // A bare vanilla ID and an explicit list containing namespaced vanilla
    // and a forward reference to another custom set must all resolve.
    write_set(good.path(), "z_anchor", &json!("villages"));
    write_set(
        good.path(),
        "a_sentinel",
        &json!(["minecraft:villages", "fixture:z_anchor"]),
    );
    WorldgenOverrides::from_packs([good.path()])
        .install_structures()
        .unwrap();
    let sentinel = StructureSet::get("fixture:a_sentinel").unwrap();
    let anchor = StructureSet::get("fixture:z_anchor").unwrap();
    let expected = ["minecraft:villages", "fixture:z_anchor"];
    let sentinel_zone = sentinel.placement.exclusion_zone.as_ref().unwrap();
    let anchor_zone = anchor.placement.exclusion_zone.as_ref().unwrap();
    assert_eq!(sentinel_zone.other_sets, &expected);
    assert_eq!(anchor_zone.other_sets, &["villages"]);
    // The generated vanilla const may have distinct promoted addresses before
    // and after registry install. Compare its actual exclusion and selection.
    let outposts = StructureSet::get("pillager_outposts").unwrap();
    let builtin_zone = builtin_outposts.placement.exclusion_zone.as_ref().unwrap();
    let outposts_zone = outposts.placement.exclusion_zone.as_ref().unwrap();
    assert_eq!(outposts_zone.other_sets, builtin_zone.other_sets);
    assert_eq!(outposts_zone.chunk_count, builtin_zone.chunk_count);
    assert_eq!(outposts.placement.salt, builtin_outposts.placement.salt);
    let expected_entries: Vec<_> = builtin_outposts
        .structures
        .iter()
        .map(|entry| (entry.structure, entry.weight))
        .collect();
    let entries: Vec<_> = outposts
        .structures
        .iter()
        .map(|entry| (entry.structure, entry.weight))
        .collect();
    assert_eq!(entries, expected_entries);

    // A known member in the same list must not mask an unsupported selector.
    // Tags are parsed by the common holder shape, but placement cannot resolve
    // structure-set tags; rejecting them avoids silently weakening placement.
    for (other_set, message) in [
        (
            json!("fixture:missing"),
            "unknown exclusion set fixture:missing",
        ),
        (
            json!(["minecraft:villages", "fixture:missing"]),
            "unknown exclusion set fixture:missing",
        ),
        (
            json!("#fixture:any"),
            "unsupported exclusion tag #fixture:any",
        ),
        (
            json!(["minecraft:villages", "#minecraft:any"]),
            "unsupported exclusion tag #minecraft:any",
        ),
    ] {
        let bad = tempfile::tempdir().unwrap();
        write_set(bad.path(), "uninstalled", &other_set);
        let error = WorldgenOverrides::from_packs([bad.path()])
            .install_structures()
            .unwrap_err();
        assert!(
            error.contains("structure set fixture:uninstalled"),
            "{error}"
        );
        assert!(error.contains(message), "{error}");
        assert!(StructureSet::get("fixture:uninstalled").is_none());
        assert!(ptr::eq(
            StructureSet::get("fixture:a_sentinel").unwrap(),
            sentinel
        ));
        assert!(ptr::eq(
            StructureSet::get("fixture:z_anchor").unwrap(),
            anchor
        ));
    }
}
