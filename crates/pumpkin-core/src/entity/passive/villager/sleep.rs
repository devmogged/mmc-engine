use pumpkin_util::math::position::BlockPos;

use crate::entity::EntityBase;
use crate::entity::ai::brain::memory::types;

use super::VillagerEntity;

impl VillagerEntity {
    #[must_use]
    pub fn is_sleeping(&self) -> bool {
        self.mob_entity.is_bed_sleeping()
    }

    pub fn start_sleeping(&self, bed_pos: BlockPos) -> bool {
        self.mob_entity.start_sleeping(self, bed_pos, false)
    }

    pub fn stop_sleeping(&self) {
        self.mob_entity.stop_bed_sleep(self);
    }

    pub fn wake_up(&self) {
        self.stop_sleeping();
        let time = self
            .get_entity()
            .world
            .load()
            .level_time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .world_age;
        self.mob_entity
            .with_brain(self, |brain| brain.set(types::LAST_WOKEN, time));
    }

    #[must_use]
    pub fn check_bed_exists(&self) -> bool {
        self.mob_entity.check_bed_exists()
    }
}
