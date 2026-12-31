use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crossbeam::atomic::AtomicCell;
use pumpkin_data::data_component_impl::FoodImpl;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use uuid::Uuid;

use crate::entity::EntityBase;
use crate::entity::mob::Mob;
use crate::entity::passive::animal::Animal;
use crate::entity::player::Player;
use crate::plugin::api::events::entity::entity_toggle_sit::EntityToggleSitEvent;

/// Gate for goals vanilla runs only on wild animals.
pub fn is_untamed(mob: &dyn Mob) -> bool {
    !mob.is_tamed()
}

pub const SITTING_FLAG: u8 = 1;
pub const TAME_FLAG: u8 = 4;
pub const TELEPORT_WHEN_DISTANCE_IS_SQ: f64 = 144.0;

pub(crate) const fn tamable_flags(tamed: bool, sitting: bool) -> i8 {
    let tame = if tamed { TAME_FLAG } else { 0 };
    let pose = if sitting { SITTING_FLAG } else { 0 };
    (tame | pose).cast_signed()
}

pub struct TamableData {
    pub is_tame: AtomicBool,
    /// The owner's command, saved as `Sitting`.
    pub ordered_to_sit: AtomicBool,
    /// The synced pose, driven by the sit goals.
    pub in_sitting_pose: AtomicBool,
    pub owner: AtomicCell<Option<Uuid>>,
}

impl Default for TamableData {
    fn default() -> Self {
        Self {
            is_tame: AtomicBool::new(false),
            ordered_to_sit: AtomicBool::new(false),
            in_sitting_pose: AtomicBool::new(false),
            owner: AtomicCell::new(None),
        }
    }
}

// Match the last installed max-health row, in the same order as attribute hydration.
// A missing or malformed base must retain the existing untamed-wolf default.
fn has_saved_max_health(nbt: &NbtCompound) -> bool {
    nbt.get_list("attributes")
        .and_then(|attributes| {
            attributes
                .iter()
                .rev()
                .filter_map(NbtTag::extract_compound)
                .find(|packed| {
                    matches!(
                        packed.get_string("id"),
                        Some("minecraft:max_health" | "max_health")
                    )
                })
        })
        .and_then(|packed| packed.get_double("base"))
        .is_some_and(f64::is_finite)
}

pub trait TamableAnimal: Animal {
    fn get_tamable_data(&self) -> &TamableData;

    fn is_tame(&self) -> bool {
        self.get_tamable_data().is_tame.load(Relaxed)
    }

    fn set_tame(&self, tame: bool) {
        self.set_tame_flag(tame);
        self.apply_taming_side_effects();
    }

    fn apply_taming_side_effects(&self) {}

    fn set_tame_flag(&self, tame: bool) {
        self.get_tamable_data().is_tame.store(tame, Relaxed);
        self.sync_tame_flags();
    }

    fn tame_flags(&self) -> i8 {
        tamable_flags(self.is_tame(), self.is_in_sitting_pose())
    }

    fn sync_tame_flags(&self) {
        let entity = self.get_entity();
        entity.set_synced_data(
            pumpkin_data::tracked_data::tamable_animal::DATA_FLAGS_ID,
            self.tame_flags(),
        );
        if let Some(meta) = self.mob_metadata() {
            entity.send_bedrock_actor_data(&meta.to_bedrock_actor_data());
        }
    }

    fn is_in_sitting_pose(&self) -> bool {
        self.get_tamable_data().in_sitting_pose.load(Relaxed)
    }

    fn set_in_sitting_pose(&self, sitting: bool) {
        self.get_tamable_data()
            .in_sitting_pose
            .store(sitting, Relaxed);
        self.sync_tame_flags();
    }

    fn is_ordered_to_sit(&self) -> bool {
        self.get_tamable_data().ordered_to_sit.load(Relaxed)
    }

    fn set_ordered_to_sit(&self, ordered_to_sit: bool) {
        self.get_tamable_data()
            .ordered_to_sit
            .store(ordered_to_sit, Relaxed);
    }

    /// Owner's sit or stand order, through `EntityToggleSitEvent`. `false`: a plugin cancelled.
    fn order_to_sit(&self, sitting: bool) -> bool {
        if self.is_ordered_to_sit() == sitting {
            return true;
        }
        let entity = &self.get_mob_entity().living_entity.entity;
        if let Some(server) = entity.world.load().server.upgrade() {
            let mut event = EntityToggleSitEvent::new(entity.entity_id, sitting);
            event = server.plugin_manager.fire_blocking(&server, event);
            if event.cancelled {
                return false;
            }
        }
        self.set_ordered_to_sit(sitting);
        true
    }

    fn get_owner(&self) -> Option<Uuid> {
        self.get_tamable_data().owner.load()
    }

    /// Returns `None` when the plain team rule should apply instead.
    fn tamable_considers_entity_as_ally(&self, other: &dyn EntityBase) -> Option<bool> {
        if !self.is_tame() {
            return None;
        }
        let owner_uuid = self.get_owner()?;
        if other.get_entity().entity_uuid == owner_uuid {
            return Some(true);
        }
        let world = self.get_mob_entity().living_entity.entity.world.load();
        let owner = world.get_player_by_uuid(owner_uuid)?;
        Some(owner.considers_entity_as_ally(other))
    }

    fn set_owner(&self, owner: Option<Uuid>) {
        let mob_entity = self.get_mob_entity();
        let entity = &mob_entity.living_entity.entity;
        self.get_tamable_data().owner.store(owner);
        entity.set_synced_data(
            pumpkin_data::tracked_data::tamable_animal::DATA_OWNERUUID_ID,
            owner,
        );
    }

    fn is_owned_by(&self, player_uuid: &Uuid) -> bool {
        self.get_owner().is_some_and(|id| id == *player_uuid)
    }

    fn tame(&self, player_id: Uuid) {
        self.set_tame(true);
        self.set_owner(Some(player_id));
        let mob_entity = self.get_mob_entity();
        let entity = &mob_entity.living_entity.entity;
        let world = entity.world.load();
        if let Some(player) = world.get_player_by_uuid(player_id) {
            player.trigger_advancement(
                crate::entity::player::advancement::trigger::AdvancementTrigger::TameAnimal {
                    entity_type: format!("minecraft:{}", entity.entity_type.resource_name),
                },
            );
        }
    }

    fn feed(
        &self,
        player: &Player,
        item_stack: &mut ItemStack,
        healing_factor: f32,
        default_heal: f32,
    ) {
        let heal = item_stack
            .get_data_component::<FoodImpl>()
            .map_or(default_heal, |food| healing_factor * food.nutrition as f32);
        item_stack.decrement_unless_creative(player.gamemode.load(), 1);
        self.get_mob_entity().living_entity.heal_naturally(heal);
        self.play_eating_sound();
    }

    fn spawn_taming_particles(&self, success: bool) {
        use pumpkin_data::entity::EntityStatus;
        use pumpkin_protocol::bedrock::server::actor_event::ActorEventID;

        let entity = self.get_entity();
        let (java, bedrock) = if success {
            (EntityStatus::TamingSucceeded, ActorEventID::TamingSucceeded)
        } else {
            (EntityStatus::TamingFailed, ActorEventID::TamingFailed)
        };
        entity
            .world
            .load()
            .send_entity_status(entity, java, bedrock);
    }

    fn write_tamable_nbt(&self, nbt: &mut NbtCompound) {
        if let Some(owner) = self.get_owner() {
            nbt.put_uuid("Owner", owner);
        }
        nbt.put_bool("Sitting", self.is_ordered_to_sit());
    }

    fn read_tamable_nbt(&self, nbt: &NbtCompound) {
        let owner = nbt.get_uuid("Owner");
        self.set_owner(owner);
        let tame = owner.is_some() || nbt.get_bool("IsTame").unwrap_or(false);
        if tame
            || (self.get_entity().entity_type == &EntityType::WOLF && has_saved_max_health(nbt))
        {
            // Hydration has already restored the explicit attributes and health.
            // Do not replay the wolf's gameplay tame/untame health side effects.
            self.set_tame_flag(tame);
        } else {
            self.set_tame(false);
        }
        let sitting = nbt
            .get_bool("Sitting")
            .or_else(|| nbt.get_byte("Sitting").map(|b| b != 0))
            .unwrap_or(false);
        self.set_ordered_to_sit(sitting);
        self.set_in_sitting_pose(sitting);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::ai::test_support::world;
    use crate::entity::r#type::from_type;
    use pumpkin_data::attributes::Attributes;
    use pumpkin_util::math::vector3::Vector3;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn assert_untamed_health(wolf: &dyn EntityBase, max: f32, health: f32, armor: f64) {
        let living = wolf.get_living_entity().unwrap();
        let tamable = wolf.get_mob().unwrap().as_tamable().unwrap();
        assert!(!tamable.is_tame());
        assert_eq!(tamable.get_owner(), None);
        assert_eq!(
            living.get_attribute_base(&Attributes::MAX_HEALTH).to_bits(),
            f64::from(max).to_bits()
        );
        assert_eq!(living.get_max_health().to_bits(), max.to_bits());
        assert_eq!(living.health.load().to_bits(), health.to_bits());
        assert_eq!(
            living.get_attribute_base(&Attributes::ARMOR).to_bits(),
            armor.to_bits()
        );
    }

    #[tokio::test]
    async fn untamed_wolf_nbt_hydration_preserves_saved_health_attributes() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        for (id, max, armor, wounded) in [(1, 28.0, 0.0, 24.0), (2, 32.0, 5.0, 28.48)] {
            let uuid = Uuid::from_u128(id);
            let pos = Vector3::new(0.5, 64.0, 0.5);
            let wolf = from_type(&EntityType::WOLF, pos, &world, uuid);
            let living = wolf.get_living_entity().unwrap();
            living.set_attribute_base(&Attributes::MAX_HEALTH, f64::from(max));
            living.set_attribute_base(&Attributes::ARMOR, armor);
            living.set_health(max);

            // The ordinary data merge path snapshots the entire live entity,
            // merges the two setup fields, then hydrates the resulting NBT.
            let mut saved = NbtCompound::new();
            wolf.write_nbt(&mut saved);
            assert!(has_saved_max_health(&saved));
            let mut patch = NbtCompound::new();
            patch.put_bool("NoAI", true);
            patch.put_bool("PersistenceRequired", true);
            saved.merge(&patch);
            wolf.read_nbt_non_mut(&saved);

            assert_untamed_health(wolf.as_ref(), max, max, armor);
            assert!(wolf.get_mob().unwrap().get_mob_entity().is_no_ai());

            // A distinct native wolf restores the wounded saved state without
            // real taming, a second spawn initialization, or a living tick.
            living.set_health(wounded);
            let mut wounded_nbt = NbtCompound::new();
            wolf.write_nbt(&mut wounded_nbt);
            assert_eq!(wounded_nbt.get_bool("PersistenceRequired"), Some(true));
            let restored = from_type(&EntityType::WOLF, pos, &world, uuid);
            restored.read_nbt_non_mut(&wounded_nbt);
            assert_untamed_health(restored.as_ref(), max, wounded, armor);
            assert!(restored.get_mob().unwrap().get_mob_entity().is_no_ai());
            assert_eq!(restored.get_entity().entity_uuid, uuid);
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn wolf_legacy_hydration_and_real_taming_keep_existing_defaults() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = world(&folder);
        let pos = Vector3::new(0.5, 64.0, 0.5);
        let uuid = Uuid::from_u128(3);
        let wolf = from_type(&EntityType::WOLF, pos, &world, uuid);
        let living = wolf.get_living_entity().unwrap();
        let tamable = wolf.get_mob().unwrap().as_tamable().unwrap();

        tamable.set_tame(true);
        assert!(tamable.is_tame());
        assert_eq!(living.get_max_health().to_bits(), 40.0_f32.to_bits());
        assert_eq!(living.health.load().to_bits(), 40.0_f32.to_bits());
        tamable.set_tame(false);
        assert!(!tamable.is_tame());
        assert_eq!(living.get_max_health().to_bits(), 8.0_f32.to_bits());

        // Old ownerless NBT with no saved max-health row retains the legacy
        // default restoration instead of keeping a stale tamed value.
        tamable.set_tame(true);
        tamable.read_tamable_nbt(&NbtCompound::new());
        assert!(!tamable.is_tame());
        assert_eq!(living.get_max_health().to_bits(), 8.0_f32.to_bits());

        // Loading an actual owned wolf still restores its flag and wounds
        // without replaying the ordinary tame healing side effect.
        let owner = Uuid::from_u128(4);
        tamable.set_tame(true);
        tamable.set_owner(Some(owner));
        living.set_health(17.0);
        let mut saved = NbtCompound::new();
        wolf.write_nbt(&mut saved);
        let restored = from_type(&EntityType::WOLF, pos, &world, uuid);
        restored.read_nbt_non_mut(&saved);
        let restored_tamable = restored.get_mob().unwrap().as_tamable().unwrap();
        let restored_living = restored.get_living_entity().unwrap();
        assert!(restored_tamable.is_tame());
        assert_eq!(restored_tamable.get_owner(), Some(owner));
        assert_eq!(
            restored_living.get_max_health().to_bits(),
            40.0_f32.to_bits()
        );
        assert_eq!(restored_living.health.load().to_bits(), 17.0_f32.to_bits());

        world.level.shutdown().await;
        Ok(())
    }

    #[test]
    fn saved_max_health_requires_the_last_explicit_finite_double() {
        let packed = |id: &str, base: NbtTag| {
            let mut tag = NbtCompound::new();
            tag.put_string("id", id.to_string());
            tag.put("base", base);
            NbtTag::Compound(tag)
        };
        let mut nbt = NbtCompound::new();
        assert!(!has_saved_max_health(&nbt));
        nbt.put_list(
            "attributes",
            vec![packed("minecraft:armor", NbtTag::Double(5.0))],
        );
        assert!(!has_saved_max_health(&nbt));
        nbt.put_list(
            "attributes",
            vec![packed("max_health", NbtTag::Double(28.0))],
        );
        assert!(has_saved_max_health(&nbt));
        nbt.put_list(
            "attributes",
            vec![
                packed("max_health", NbtTag::Double(28.0)),
                packed("minecraft:max_health", NbtTag::Float(32.0)),
            ],
        );
        assert!(!has_saved_max_health(&nbt));
        nbt.put_list(
            "attributes",
            vec![packed("minecraft:max_health", NbtTag::Double(f64::NAN))],
        );
        assert!(!has_saved_max_health(&nbt));
    }
}
