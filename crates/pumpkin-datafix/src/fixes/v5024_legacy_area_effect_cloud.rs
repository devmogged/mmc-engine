//! The 26.3 server saved ordinary area effect clouds with just the base entity
//! fields. Their old constructor supplied the missing finite lifetime and decay.
//! Modern clouds intentionally default to infinite duration when summoned.

use pumpkin_nbt::compound::NbtCompound;

use super::util::visit_entities;
use crate::{DataFixType, FixContext};

const BASE_FIELDS: &[&str] = &[
    "id",
    "UUID",
    "Pos",
    "Motion",
    "Rotation",
    "Air",
    "fall_distance",
    "Fire",
    "OnGround",
    "Invulnerable",
    "PortalCooldown",
];

fn bare_cloud(entity: &NbtCompound) -> bool {
    entity.get_string("id") == Some("minecraft:area_effect_cloud")
        && BASE_FIELDS.iter().all(|key| entity.has(key))
        // Only accept fields the old base writer could emit. This excludes
        // registered clouds, partial vanilla settings and unknown extensions.
        && entity.child_tags.keys().all(|key| {
            BASE_FIELDS.contains(&key.as_ref())
                || matches!(
                    key.as_ref(),
                    "CustomName" | "CustomNameVisible" | "Silent" | "NoGravity" | "Glowing"
                    | "TicksFrozen" | "PumpkinControlledProjectile" | "HasVisualFire" | "Tags"
                    | "data" | "Passengers"
                )
        })
}

pub fn apply(fix_type: DataFixType, nbt: &mut NbtCompound, _ctx: &FixContext<'_>) {
    if fix_type != DataFixType::EntityChunk || nbt.get_int("DataVersion") != Some(5023) {
        return;
    }

    visit_entities(fix_type, nbt, &mut |entity| {
        if bare_cloud(entity) {
            entity.put_int("Duration", 600);
            entity.put_float("RadiusPerTick", -3.0 / 600.0);
        }
    });
}

#[cfg(test)]
mod tests {
    use pumpkin_nbt::tag::NbtTag;

    use super::*;
    use crate::{CURRENT_DATA_VERSION, update_to_current};

    fn cloud() -> NbtCompound {
        let mut entity = NbtCompound::new();
        entity.put_string("id", "minecraft:area_effect_cloud".into());
        entity.put("UUID", NbtTag::IntArray(vec![1, 2, 3, 4]));
        entity.put_list("Pos", vec![NbtTag::Double(5.0); 3]);
        entity.put_list("Motion", vec![NbtTag::Double(0.0); 3]);
        entity.put_list("Rotation", vec![NbtTag::Float(0.0); 2]);
        entity.put_short("Air", 300);
        entity.put_double("fall_distance", 0.0);
        entity.put_short("Fire", -1);
        entity.put_bool("OnGround", false);
        entity.put_bool("Invulnerable", false);
        entity.put_int("PortalCooldown", 0);
        entity.put_list("Tags", vec![NbtTag::String("retained".into())]);
        entity
    }

    fn chunk(entities: Vec<NbtTag>) -> NbtCompound {
        let mut root = NbtCompound::new();
        root.put_int("DataVersion", 5023);
        root.put_list("Entities", entities);
        root
    }

    #[test]
    fn restores_only_the_missing_cloud_lifetime_and_decay_including_passengers() {
        let mut passenger = cloud();
        passenger.put("UUID", NbtTag::IntArray(vec![5, 6, 7, 8]));
        let mut vehicle = NbtCompound::new();
        vehicle.put_string("id", "minecraft:minecart".into());
        vehicle.put_list("Passengers", vec![NbtTag::Compound(passenger.clone())]);
        let mut root = chunk(vec![
            NbtTag::Compound(cloud()),
            NbtTag::Compound(vehicle.clone()),
        ]);
        assert!(update_to_current(
            DataFixType::EntityChunk,
            &mut root,
            5023,
            &FixContext::default()
        ));

        let mut expected = cloud();
        for entity in [&mut expected, &mut passenger] {
            entity.put_int("Duration", 600);
            entity.put_float("RadiusPerTick", -0.005);
        }
        vehicle.put_list("Passengers", vec![NbtTag::Compound(passenger)]);
        let mut upgraded = chunk(vec![NbtTag::Compound(expected), NbtTag::Compound(vehicle)]);
        upgraded.put_int("DataVersion", CURRENT_DATA_VERSION);
        assert_eq!(root, upgraded);
        assert!(!update_to_current(
            DataFixType::EntityChunk,
            &mut root,
            CURRENT_DATA_VERSION,
            &FixContext::default()
        ));
        assert_eq!(root, upgraded);
    }

    #[test]
    fn preserves_explicit_cloud_settings_registered_effects_and_partial_records() {
        let mut records = Vec::new();
        for (key, value) in [
            ("Duration", NbtTag::Int(-1)),
            ("RadiusPerTick", NbtTag::Float(0.0)),
            ("Age", NbtTag::Int(7)),
            (
                "moddedmc:registered_cloud",
                NbtTag::Compound(NbtCompound::new()),
            ),
            ("example:custom", NbtTag::Int(1)),
            ("id", NbtTag::String("minecraft:marker".into())),
        ] {
            let mut entity = cloud();
            entity.put(key, value);
            records.push(NbtTag::Compound(entity));
        }
        let mut partial = cloud();
        partial.child_tags.remove("Air");
        records.push(NbtTag::Compound(partial));
        let mut root = chunk(records.clone());
        assert!(update_to_current(
            DataFixType::EntityChunk,
            &mut root,
            5023,
            &FixContext::default()
        ));
        assert_eq!(root.get_list("Entities"), Some(records.as_slice()));
    }

    #[test]
    fn requires_an_explicit_26_3_entity_chunk() {
        for version in [None, Some(5022), Some(5024), Some(CURRENT_DATA_VERSION)] {
            let mut root = chunk(vec![NbtTag::Compound(cloud())]);
            root.child_tags.remove("DataVersion");
            if let Some(version) = version {
                root.put_int("DataVersion", version);
            }
            let before = root.clone();
            apply(DataFixType::EntityChunk, &mut root, &FixContext::default());
            assert_eq!(root, before);
        }
        let mut player = cloud();
        player.put_int("DataVersion", 5023);
        let before = player.clone();
        apply(DataFixType::Player, &mut player, &FixContext::default());
        assert_eq!(player, before);
    }
}
