use std::sync::Arc;
use std::sync::atomic::Ordering;

use pumpkin_data::damage::DamageType;
use pumpkin_data::effect::StatusEffect;
use pumpkin_data::potion::Effect;
use pumpkin_protocol::java::client::play::{CGameEvent, GameEvent};

use crate::entity::effect::add_effect_to_players_around;
use crate::entity::mob::guardian::{GuardianMovement, register_guardian_goals};
use crate::entity::{
    Entity, EntityBase,
    mob::{Mob, MobEntity},
};
use crate::world::World;

const EFFECT_INTERVAL: i32 = 1200;
const EFFECT_RADIUS: f64 = 50.0;

pub struct ElderGuardianEntity {
    pub mob_entity: MobEntity,
    movement: Arc<GuardianMovement>,
}

impl ElderGuardianEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mut mob_entity = MobEntity::new(entity);
        let movement = GuardianMovement::install(&mut mob_entity, 400);
        let guardian = Self {
            mob_entity,
            movement,
        };
        let mob_arc = Arc::new(guardian);
        register_guardian_goals(&mob_arc);
        mob_arc
    }
}

impl Mob for ElderGuardianEntity {
    fn conservative_writes_blocks(&self) -> bool {
        false
    }

    fn conservative_body_margin(&self) -> Option<f64> {
        Some(2.5)
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn check_spawn_obstruction(&self, world: &World) -> bool {
        world.is_unobstructed(self.get_entity())
    }

    fn custom_server_ai_step(&self, _caller: &dyn EntityBase) {
        let entity = &self.mob_entity.living_entity.entity;
        if !entity.is_alive() {
            return;
        }

        if (entity.tick_count.load(Ordering::Relaxed) + entity.entity_id) % EFFECT_INTERVAL == 0 {
            let mining_fatigue = Effect {
                effect_type: &StatusEffect::MINING_FATIGUE,
                duration: 6000,
                amplifier: 2,
                ambient: false,
                show_particles: true,
                show_icon: true,
                blend: false,
            };
            let players = add_effect_to_players_around(
                &entity.world.load(),
                Some(self),
                entity.pos.load(),
                EFFECT_RADIUS,
                &mining_fatigue,
                EFFECT_INTERVAL,
            );
            let packet = CGameEvent::new(
                GameEvent::PlayElderGuardianMobAppearance,
                if entity.is_silent() { 0.0 } else { 1.0 },
            );
            for player in players {
                player.try_send_client_packet(&packet);
            }
        }
    }

    fn travel_in_water(&self, caller: &dyn EntityBase, _gravity: f64, _falling: bool) {
        self.movement.travel_in_water(&self.mob_entity, caller);
    }

    fn on_damage(&self, _damage_type: DamageType, source: Option<&dyn EntityBase>) {
        self.movement.hurt(source);
    }
}
