use std::sync::atomic::{AtomicBool, Ordering};

use crate::entity::ai::control::Control;
use crate::entity::mob::Mob;

#[derive(Default)]
pub struct JumpControl {
    jump: AtomicBool,
}

impl Control for JumpControl {}

impl JumpControl {
    pub fn jump(&self) {
        self.jump.store(true, Ordering::Relaxed);
    }

    #[must_use]
    pub fn wants_jump(&self) -> bool {
        self.jump.load(Ordering::Relaxed)
    }

    pub fn tick(&self, mob: &dyn Mob) {
        mob.tick_jump_control(self.jump.swap(false, Ordering::Relaxed));
    }
}
