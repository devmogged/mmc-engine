//! Opt-in direct flight using acceleration and a body-size arrival threshold.
use crate::entity::ai::control::{Control, MoveControlTrait, move_control::MoveControl};
use crate::entity::mob::Mob;
use pumpkin_util::math::vector3::Vector3;

pub struct AccelerationFlightControl {
    inner: MoveControl,
    multiplier: f64,
    look_at_target: bool,
}

impl AccelerationFlightControl {
    #[must_use]
    pub fn new(multiplier: f64, look_at_target: bool) -> Self {
        Self {
            inner: MoveControl::default(),
            multiplier,
            look_at_target,
        }
    }
}

impl Control for AccelerationFlightControl {}

impl MoveControlTrait for AccelerationFlightControl {
    fn tick(&mut self, mob: &dyn Mob) {
        if !self.inner.has_wanted() {
            return;
        }
        let native = mob.get_mob_entity();
        let entity = &native.living_entity.entity;
        let position = entity.pos.load();
        let delta = self.inner.get_wanted_position() - position;
        let distance = delta.length();
        let size = (2. * f64::from(entity.width()) + f64::from(entity.height())) / 3.;
        let velocity = entity.velocity.load();
        if distance < size || distance <= f64::EPSILON {
            self.inner.set_wait();
            entity.set_velocity(velocity * 0.5);
            return;
        }
        let velocity = velocity
            + delta * (self.inner.get_speed_modifier() * self.multiplier * 0.05 / distance);
        entity.set_velocity(velocity);
        let facing = if self.look_at_target {
            native
                .get_target()
                .map_or(velocity, |target| target.get_entity().pos.load() - position)
        } else {
            velocity
        };
        let yaw = -facing.x.atan2(facing.z).to_degrees() as f32;
        entity.yaw.store(yaw);
        entity.body_yaw.store(yaw);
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
