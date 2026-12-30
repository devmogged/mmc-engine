//! Exact fresh, ownerless dispenser outputs admitted after a paid machine handoff.
use pumpkin_data::{item::Item, item_stack::ItemStack};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};

pub const DURABLE_MOUNTED_MARKER: &str = "PumpkinMountedDispensePayload";

#[must_use]
pub fn is_durable_mounted_record(record: &NbtCompound) -> bool {
    if record.get_bool(DURABLE_MOUNTED_MARKER) != Some(true)
        || record.get_bool(crate::world::DURABLE_ENTITY_MARKER) != Some(true)
        || [
            "Owner",
            "owner",
            "Passengers",
            "PumpkinControlledProjectile",
            "PumpkinControlledLaunchBatch",
            "PumpkinControlledLaunchOrder",
            "PumpkinMachineFirework",
        ]
        .iter()
        .any(|key| record.get(key).is_some())
        || !record.get_list("Motion").is_some_and(|motion| {
            motion.len() == 3 && motion.iter().all(|value| {
                matches!(value, NbtTag::Double(speed) if speed.abs() <= crate::entity::MAX_LOADED_MOTION)
            })
        })
    {
        return false;
    }
    let expected = match record.get_string("id") {
        Some("minecraft:splash_potion") => {
            if record.get("moddedmc:fixed_splash_impact").is_some() {
                return false;
            }
            &Item::SPLASH_POTION
        }
        Some("minecraft:lingering_potion") => &Item::LINGERING_POTION,
        Some("minecraft:snowball") => &Item::SNOWBALL,
        Some("minecraft:small_fireball")
            if record.get_double("acceleration_power")
                == Some(
                    crate::entity::projectile::HurtingProjectile::DEFAULT_ACCELERATION_POWER,
                ) =>
        {
            &Item::FIRE_CHARGE
        }
        Some("minecraft:tnt") => {
            return record.get_numeric_short("fuse")
                == i16::try_from(crate::entity::tnt::TNTEntity::DEFAULT_FUSE).ok()
                && record.get("Item").is_none()
                && record.get("explosion_power").is_none();
        }
        _ => return false,
    };
    record
        .get_compound("Item")
        .and_then(ItemStack::read_item_stack)
        .is_some_and(|stack| stack.item == expected && stack.item_count == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, stack: &'static Item) -> NbtCompound {
        let mut record = NbtCompound::new();
        record.put_string("id", id.to_owned());
        record.put_bool(DURABLE_MOUNTED_MARKER, true);
        record.put_bool(crate::world::DURABLE_ENTITY_MARKER, true);
        record.put(
            "Motion",
            NbtTag::List(vec![0.1f64.into(), 0.0f64.into(), 1.0f64.into()]),
        );
        record.put_compound("Item", ItemStack::new(1, stack).to_nbt().unwrap());
        record
    }

    #[test]
    fn only_an_exact_fresh_ownerless_machine_payload_can_publish() {
        let mut charge = record("minecraft:small_fireball", &Item::FIRE_CHARGE);
        charge.put_double(
            "acceleration_power",
            crate::entity::projectile::HurtingProjectile::DEFAULT_ACCELERATION_POWER,
        );
        assert!(is_durable_mounted_record(&charge));
        assert!(is_durable_mounted_record(&record(
            "minecraft:splash_potion",
            &Item::SPLASH_POTION
        )));
        assert!(is_durable_mounted_record(&record(
            "minecraft:lingering_potion",
            &Item::LINGERING_POTION
        )));
        assert!(!is_durable_mounted_record(&record(
            "minecraft:lingering_potion",
            &Item::SPLASH_POTION
        )));
        assert!(!is_durable_mounted_record(&record(
            "minecraft:arrow",
            &Item::ARROW
        )));
        charge.put_uuid("Owner", uuid::Uuid::new_v4());
        assert!(!is_durable_mounted_record(&charge));
    }

    #[test]
    fn mounted_snowball_admits_only_one_native_snowball_without_an_owner() {
        let mut snowball = record("minecraft:snowball", &Item::SNOWBALL);
        assert!(is_durable_mounted_record(&snowball));
        assert!(!crate::world::is_durable_native_projectile(&snowball));
        assert!(!is_durable_mounted_record(&record(
            "minecraft:snowball",
            &Item::EGG
        )));
        let mut multiple = snowball.clone();
        multiple.put_compound("Item", ItemStack::new(2, &Item::SNOWBALL).to_nbt().unwrap());
        assert!(!is_durable_mounted_record(&multiple));
        snowball.put_uuid("Owner", uuid::Uuid::new_v4());
        assert!(!is_durable_mounted_record(&snowball));
    }

    #[tokio::test]
    async fn mounted_snowball_reloads_exact_native_flight_payload_without_fake_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::entity::{
            Entity, EntityBase, ai::test_support, projectile::snowball::SnowballEntity,
            r#type::load_entity_from_nbt,
        };
        use pumpkin_data::entity::EntityType;
        use pumpkin_util::math::vector3::Vector3;

        let folder = tempfile::tempdir()?;
        let world = test_support::world(&folder);
        let id = uuid::Uuid::new_v4();
        let pos = Vector3::new(4.5, 64.5, 4.5);
        let motion = Vector3::new(0.2, 0.1, -0.4);
        let mut paid = ItemStack::new(1, &Item::SNOWBALL);
        paid.set_custom_name("Mounted snowball".to_owned());
        let snowball = SnowballEntity::new(Entity::from_uuid(
            id,
            world.clone(),
            pos,
            &EntityType::SNOWBALL,
        ));
        assert!(snowball.set_flight_item(paid.clone()));
        snowball.get_entity().velocity.store(motion);
        let mut saved = NbtCompound::new();
        snowball.write_nbt(&mut saved);
        saved.put_bool(crate::world::DURABLE_ENTITY_MARKER, true);
        saved.put_bool(DURABLE_MOUNTED_MARKER, true);
        assert!(is_durable_mounted_record(&saved));
        assert!(saved.get("Owner").is_none());
        assert_eq!(saved.get_compound("Item"), paid.to_nbt().as_ref());

        let loaded = load_entity_from_nbt(&saved, Vector3::default(), &world)
            .ok_or("could not reload mounted snowball")?;
        let native = loaded
            .cast_any()
            .downcast_ref::<SnowballEntity>()
            .ok_or("expected native snowball")?;
        assert_eq!(native.get_entity().entity_uuid, id);
        assert_eq!(native.get_entity().velocity.load(), motion);
        assert_eq!(native.item().to_nbt(), paid.to_nbt());
        assert!(
            native
                .get_projectile_owner()
                .is_some_and(|owner| owner.uuid().is_none())
        );

        world.level.shutdown().await;
        Ok(())
    }
}
