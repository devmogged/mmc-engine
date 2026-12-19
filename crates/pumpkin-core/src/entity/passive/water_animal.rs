use pumpkin_data::damage::DamageType;

use crate::entity::mob::spawn::SpawnRuleLevel;
use crate::entity::{
    EntityBase, breath::DROWNING_DAMAGE, mob::Mob, passive::animal::experience_reward,
};

pub const AMBIENT_SOUND_INTERVAL: i32 = 120;

pub trait WaterAnimal: Mob {
    fn water_animal_spawn_obstruction(&self, level: &dyn SpawnRuleLevel) -> bool {
        check_spawn_obstruction(self, level)
    }

    fn handle_air_supply(&self, pre_tick_air_supply: i32, caller: &dyn EntityBase) {
        handle_air_supply(
            self,
            pre_tick_air_supply,
            caller,
            self.get_entity().is_in_water(),
            self.mob_max_air_supply(),
            DROWNING_DAMAGE,
            DamageType::DROWN,
        );
    }

    fn water_animal_experience_reward(&self) -> u32 {
        experience_reward(self)
    }
}

pub(super) fn check_spawn_obstruction<M: Mob + ?Sized>(
    mob: &M,
    level: &dyn SpawnRuleLevel,
) -> bool {
    level.world().is_unobstructed(mob.get_entity())
}

pub(super) fn handle_air_supply<M: Mob + ?Sized>(
    mob: &M,
    pre_tick_air_supply: i32,
    caller: &dyn EntityBase,
    wet: bool,
    max_air_supply: i32,
    dry_out_damage: f32,
    dry_out_damage_type: DamageType,
) {
    let entity = mob.get_entity();
    let living = &mob.get_mob_entity().living_entity;
    if living.is_alive() && !wet {
        entity.set_air_supply(pre_tick_air_supply - 1);
        if living.should_take_drowning_damage() {
            entity.set_air_supply(0);
            caller.damage(caller, dry_out_damage, dry_out_damage_type);
        }
    } else {
        entity.set_air_supply(max_air_supply);
    }
}
