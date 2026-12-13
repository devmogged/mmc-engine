use super::EnderDragonPhase;
use crate::entity::boss::ender_dragon::EnderDragonEntity;

pub struct SitAttackingPhase;

impl super::Phase for SitAttackingPhase {
    fn get_type(&self) -> EnderDragonPhase {
        EnderDragonPhase::SitAttacking
    }

    fn begin(&self, dragon: &EnderDragonEntity) {
        *dragon
            .target_location
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn tick(&self, dragon: &EnderDragonEntity) {
        let timer = dragon
            .sit_attack_timer
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;

        if timer > 40 {
            dragon
                .sit_attack_timer
                .store(0, std::sync::atomic::Ordering::Relaxed);
            let should_breathe = rand::random_bool(0.5);
            let should_take_off = dragon
                .ticks_sitting
                .load(std::sync::atomic::Ordering::Relaxed)
                > 200;

            if should_breathe {
                dragon.set_phase(EnderDragonPhase::SitBreathing);
                dragon
                    .breathing_timer
                    .store(0, std::sync::atomic::Ordering::Relaxed);
            } else if should_take_off {
                dragon.set_phase(EnderDragonPhase::TakingOff);
            }
        }
    }
}
