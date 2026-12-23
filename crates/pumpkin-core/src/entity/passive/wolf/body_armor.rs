//! Wolf body equipment and the released whole-hit absorption behavior.

use std::sync::{Arc, PoisonError};

use pumpkin_data::{
    damage::DamageType,
    data_component_impl::{EquipmentSlot, EquippableImpl, RepairableImpl},
    item::Item,
    item_stack::{DamageResult, ItemStack},
    sound::{Sound, SoundCategory},
    tag::{self, Taggable},
};
use pumpkin_protocol::bedrock::server::actor_event::ActorEventID;
use pumpkin_util::math::vector3::Vector3;

use super::WolfEntity;
use crate::entity::{
    EntityBase, ageable::AgeableMob, mob::Mob, passive::tamable::TamableAnimal, player::Player,
};

enum GearEdit {
    Equip(ItemStack),
    Repair(ItemStack),
}

impl WolfEntity {
    pub(super) fn interact_body_equipment(
        &self,
        player: &Arc<Player>,
        held: &mut ItemStack,
    ) -> bool {
        if held.is_empty() || !self.is_owned_by(&player.gameprofile.id) {
            return false;
        }
        let living = &self.mob_entity.living_entity;
        let mode = player.gamemode.load();
        let changed = {
            let mut equipment = living
                .entity_equipment
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut body = equipment.get(&EquipmentSlot::BODY);
            if body.is_empty()
                && !self.is_baby()
                && self.is_equippable_in_slot(held, &EquipmentSlot::BODY)
            {
                // A second action cannot swap this exact occupied slot after the admission.
                let equipped = held.split_unless_creative(mode, 1);
                equipment.put(&EquipmentSlot::BODY, equipped.clone());
                GearEdit::Equip(equipped)
            } else if self.is_in_sitting_pose()
                && body.get_damage() > 0
                && body
                    .get_data_component::<RepairableImpl>()
                    .is_some_and(|repair| repair.is_valid_repair_item(held))
                && let Some(maximum) = body.get_max_damage()
            {
                // The repair follows the item's repair tag and released one-eighth amount.
                held.decrement(1);
                body.set_damage((body.get_damage() - maximum / 8).max(0));
                equipment.put(&EquipmentSlot::BODY, body.clone());
                GearEdit::Repair(body)
            } else {
                return false;
            }
        };

        let entity = self.get_entity();
        let world = entity.world.load();
        let pos = entity.pos.load();
        match changed {
            GearEdit::Equip(armor) => {
                self.mob_entity.set_guaranteed_drop(&EquipmentSlot::BODY);
                if !entity.is_silent()
                    && let Some(shape) = armor.get_data_component::<EquippableImpl>()
                {
                    world.play_sound_event(&shape.equip_sound, SoundCategory::Neutral, &pos);
                }
                living.send_equipment_changes(&[(EquipmentSlot::BODY, armor)]);
            }
            GearEdit::Repair(armor) => {
                living.make_sound(Sound::ItemWolfArmorRepair, SoundCategory::Neutral, 1., 1.);
                living.send_equipment_changes(&[(EquipmentSlot::BODY, armor)]);
            }
        }
        true
    }

    pub(super) fn wolf_armor_absorbs(&self, damage_type: &DamageType) -> bool {
        !damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_WOLF_ARMOR)
            && self
                .mob_entity
                .living_entity
                .entity_equipment
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&EquipmentSlot::BODY)
                .item
                == &Item::WOLF_ARMOR
    }

    pub(super) fn absorb_hit_with_armor(&self, damage_type: &DamageType, damage: f32) -> bool {
        if damage_type.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_WOLF_ARMOR) {
            return false;
        }
        let living = &self.mob_entity.living_entity;
        let (after, broke, cracked) = {
            let mut equipment = living
                .entity_equipment
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut armor = equipment.get(&EquipmentSlot::BODY);
            if armor.item != &Item::WOLF_ARMOR || armor.is_empty() {
                return false;
            }
            let max = armor.get_max_damage().unwrap_or(0);
            let old = crack_level(armor.get_damage(), max);
            let broke = armor.damage_item(damage.ceil() as i32) == DamageResult::Broken;
            let new = armor
                .get_max_damage()
                .filter(|_| !armor.is_empty())
                .map_or(0, |max| crack_level(armor.get_damage(), max));
            let cracked = new != old;
            equipment.put(&EquipmentSlot::BODY, armor.clone());
            (armor, broke, cracked)
        };
        let entity = self.get_entity();
        let world = entity.world.load();
        living.send_equipment_changes(&[(EquipmentSlot::BODY, after)]);
        if broke {
            world.send_entity_status(
                entity,
                crate::entity::equipment_break_status(&EquipmentSlot::BODY),
                ActorEventID::None,
            );
        }
        if cracked {
            living.make_sound(Sound::ItemWolfArmorCrack, SoundCategory::Neutral, 1., 1.);
            let pos = entity.pos.load();
            world.spawn_item_particle(
                Vector3::new(pos.x, pos.y + 1., pos.z),
                Vector3::new(0.2, 0.1, 0.2),
                0.1,
                20,
                &ItemStack::new(1, &Item::ARMADILLO_SCUTE),
            );
        }
        true
    }
}

fn crack_level(damage: i32, max: i32) -> u8 {
    if max <= 0 {
        return 0;
    }
    let remaining = (max - damage) as f32 / max as f32;
    if remaining < 0.32 {
        3
    } else if remaining < 0.69 {
        2
    } else {
        u8::from(remaining < 0.95)
    }
}

#[test]
fn wolf_armor_crack_bands_follow_remaining_durability() {
    assert_eq!(
        [0, 4, 20, 44].map(|wear| crack_level(wear, 64)),
        [0, 1, 2, 3]
    );
}
