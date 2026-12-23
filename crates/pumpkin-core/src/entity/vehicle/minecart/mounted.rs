//! Recover a newly constructed ordinary mounted cart, never a cart record supplied by an item.
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use uuid::Uuid;

use crate::world::DURABLE_ENTITY_MARKER;

const KEY: &str = "PumpkinMountedCargoKey";

// The marker is also the embedder's registered namespaced entity-data key.
fn namespaced(value: &str) -> bool {
    value.len() <= 256
        && value.split_once(':').is_some_and(|(ns, path)| {
            !ns.is_empty()
                && !path.is_empty()
                && ns
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
                && path
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"./_-".contains(&b))
        })
}

/// Stamp a freshly serialized ordinary passenger-free cart with the owner marker used for
/// unpacking its cargo. Its UUID comes from the newly constructed cart, not the portable item.
pub fn prepare_record(record: &mut NbtCompound, key: &str, dimension: &str) -> bool {
    if !namespaced(key)
        || !namespaced(dimension)
        || record.get("data").is_some()
        || record.get(KEY).is_some()
        || record.get(DURABLE_ENTITY_MARKER).is_some()
        || !ordinary(record)
    {
        return false;
    }
    let Some(id) = record.get_uuid("UUID").filter(|id| !id.is_nil()) else {
        return false;
    };
    let mut marker = NbtCompound::new();
    marker.put_string("Cart", id.to_string());
    marker.put_string("Dimension", dimension.to_owned());
    let mut data = NbtCompound::new();
    data.put_compound(key, marker);
    record.put_compound("data", data);
    record.put_bool(DURABLE_ENTITY_MARKER, true);
    record.put_string(KEY, key.to_owned());
    true
}

fn ordinary(record: &NbtCompound) -> bool {
    let no_furnace_state = || {
        ["Fuel", "PushX", "PushZ"]
            .iter()
            .all(|field| record.get(field).is_none())
    };
    let fresh_chassis = match record.get_string("id") {
        Some("minecraft:minecart") => record.get("Items").is_none() && no_furnace_state(),
        Some("minecraft:chest_minecart") => {
            record.get_list("Items").is_some_and(<[_]>::is_empty) && no_furnace_state()
        }
        Some("minecraft:furnace_minecart") => {
            record.get("Items").is_none()
                && record.get_short("Fuel") == Some(0)
                && record.get_double("PushX") == Some(0.0)
                && record.get_double("PushZ") == Some(0.0)
        }
        _ => false,
    };
    fresh_chassis
        && [
            "Passengers",
            "LootTable",
            "LootTableSeed",
            "PumpkinPrivateContainerOwner",
            "DisplayState",
            "DisplayOffset",
            "Tags",
            "PumpkinCustomData",
            "BukkitValues",
        ]
        .iter()
        .all(|field| record.get(field).is_none())
        && !record.get_bool("Invulnerable").unwrap_or(false)
        && !record.get_bool("NoGravity").unwrap_or(false)
        && record.get_list("Motion").is_some_and(|motion| {
            motion.len() == 3
                && motion
                    .iter()
                    .all(|tag| matches!(tag, NbtTag::Double(v) if *v == 0.0))
        })
}

/// The durable publication worker can admit only the saved native class and the marker of this
/// exact cart. The invoking world additionally checks its own dimension before publishing.
#[must_use]
pub fn matches_record(record: &NbtCompound, dimension: Option<&str>) -> bool {
    let (Some(id), Some(key), Some(data)) = (
        record.get_uuid("UUID"),
        record.get_string(KEY),
        record.get_compound("data"),
    ) else {
        return false;
    };
    if id.is_nil()
        || !namespaced(key)
        || !ordinary(record)
        || data.child_tags.len() != 1
        || record.get_bool(DURABLE_ENTITY_MARKER) != Some(true)
    {
        return false;
    }
    data.get_compound(key).is_some_and(|marker| {
        marker.child_tags.len() == 2
            && marker
                .get_string("Cart")
                .and_then(|text| Uuid::parse_str(text).ok())
                == Some(id)
            && marker.get_string("Dimension").is_some_and(|saved| {
                namespaced(saved) && dimension.is_none_or(|current| current == saved)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_uuid_marker_dimension_and_ordinary_class_must_agree() {
        let mut cart = NbtCompound::new();
        cart.put_string("id", "minecraft:minecart".into());
        cart.put_uuid("UUID", Uuid::from_u128(31));
        cart.put_list("Motion", vec![NbtTag::Double(0.0); 3]);
        assert!(!matches_record(&cart, None));
        assert!(prepare_record(
            &mut cart,
            "test:cargo",
            "minecraft:overworld"
        ));
        assert!(matches_record(&cart, Some("minecraft:overworld")));
        assert!(!matches_record(&cart, Some("minecraft:the_nether")));
        assert!(!prepare_record(
            &mut cart,
            "test:cargo",
            "minecraft:overworld"
        ));
        let mut wrong = cart.clone();
        wrong.put_uuid("UUID", Uuid::from_u128(32));
        assert!(!matches_record(&wrong, None));
        let mut occupied = cart.clone();
        occupied.put_list("Passengers", vec![NbtTag::Compound(NbtCompound::new())]);
        assert!(!matches_record(&occupied, None));
        cart.put_string("id", "minecraft:chest_minecart".into());
        assert!(!matches_record(&cart, None));
    }

    #[test]
    fn fresh_chassis_admits_empty_chest_and_unlit_furnace_only() {
        let mut base = NbtCompound::new();
        base.put_uuid("UUID", Uuid::from_u128(77));
        base.put_list("Motion", vec![NbtTag::Double(0.0); 3]);

        let mut chest = base.clone();
        chest.put_string("id", "minecraft:chest_minecart".into());
        chest.put_list("Items", vec![]);
        assert!(prepare_record(
            &mut chest,
            "test:cargo",
            "minecraft:overworld"
        ));
        assert!(matches_record(&chest, Some("minecraft:overworld")));
        let mut seeded = chest.clone();
        seeded.put_string("LootTable", "minecraft:chests/simple_dungeon".into());
        assert!(!matches_record(&seeded, None));
        chest.put_list("Items", vec![NbtTag::Compound(NbtCompound::new())]);
        assert!(!matches_record(&chest, None));

        let mut furnace = base;
        furnace.put_string("id", "minecraft:furnace_minecart".into());
        furnace.put_short("Fuel", 0);
        furnace.put_double("PushX", 0.0);
        furnace.put_double("PushZ", 0.0);
        assert!(prepare_record(
            &mut furnace,
            "test:cargo",
            "minecraft:overworld"
        ));
        assert!(matches_record(&furnace, Some("minecraft:overworld")));
        furnace.put_short("Fuel", 3600);
        assert!(!matches_record(&furnace, None));
        furnace.put_short("Fuel", 0);
        furnace.put_double("PushX", 1.0);
        assert!(!matches_record(&furnace, None));
    }
}
