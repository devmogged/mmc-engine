//! Opt-in swimming control for mobs using amphibious or liquid paths.
use crate::entity::ai::control::{Control, MoveControlTrait, move_control::MoveControl};
use crate::entity::mob::Mob;
use pumpkin_data::attributes::Attributes;
use pumpkin_util::math::vector3::Vector3;
use std::sync::atomic::Ordering;

pub struct AquaticMoveControl {
    inner: MoveControl,
    speed_multiplier: f32,
    yaw_limit: f32,
    lava: bool,
}

impl AquaticMoveControl {
    #[must_use]
    pub fn new(speed_multiplier: f32, yaw_limit: f32, lava: bool) -> Self {
        Self {
            inner: MoveControl::default(),
            speed_multiplier,
            yaw_limit,
            lava,
        }
    }
}

impl Control for AquaticMoveControl {}

impl MoveControlTrait for AquaticMoveControl {
    fn tick(&mut self, mob: &dyn Mob) {
        let native = mob.get_mob_entity();
        let living = &native.living_entity;
        let entity = &living.entity;
        if living.is_in_water() || (self.lava && entity.touching_lava.load(Ordering::Relaxed)) {
            let velocity = entity.velocity.load();
            entity.set_velocity(Vector3::new(velocity.x, velocity.y + 0.005, velocity.z));
        }
        if mob.is_sitting() || !self.inner.has_wanted() || native.steered().navigator().is_done() {
            native.set_speed(0.);
            return;
        }
        let delta = self.inner.get_wanted_position() - entity.pos.load();
        let length = delta.length();
        if length <= f64::EPSILON {
            native.set_speed(0.);
            return;
        }
        let yaw = delta.z.atan2(delta.x).to_degrees() as f32 - 90.;
        let yaw = MoveControl::rotlerp(entity.yaw.load(), yaw, self.yaw_limit);
        entity.yaw.store(yaw);
        entity.body_yaw.store(yaw);
        let speed = (self.inner.get_speed_modifier()
            * living.get_attribute_value(&Attributes::MOVEMENT_SPEED)
            * f64::from(self.speed_multiplier)) as f32
            * 0.4;
        native.set_speed(speed);
        let velocity = entity.velocity.load();
        entity.set_velocity(Vector3::new(
            velocity.x,
            velocity.y + f64::from(speed) * delta.y / length * 0.6,
            velocity.z,
        ));
    }

    fn set_wanted_position(&mut self, x: f64, y: f64, z: f64, speed_modifier: f64) {
        self.inner.set_wanted_position(x, y, z, speed_modifier);
    }
    fn has_wanted(&self) -> bool {
        self.inner.has_wanted()
    }
    fn get_speed_modifier(&self) -> f64 {
        self.inner.get_speed_modifier()
    }
    fn get_wanted_position(&self) -> Vector3<f64> {
        self.inner.get_wanted_position()
    }
    fn set_wait(&mut self) {
        self.inner.set_wait();
    }
}
