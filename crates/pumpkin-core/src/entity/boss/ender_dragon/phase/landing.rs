use super::EnderDragonPhase;
use crate::entity::boss::ender_dragon::EnderDragonEntity;

pub struct LandingPhase;

impl super::Phase for LandingPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::Landing
    }

    fn begin(&self, dragon: &EnderDragonEntity) {
        *dragon
            .target_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        dragon.set_phase(EnderDragonPhase::SitAttacking);
        dragon
            .ticks_sitting
            .store(0, std::sync::atomic::Ordering::Relaxed);
        dragon
            .sit_attack_timer
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }
}
