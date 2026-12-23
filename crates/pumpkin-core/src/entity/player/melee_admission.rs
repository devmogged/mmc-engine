//! Admission for native player melee attempts and arm swings.

use super::{EntityBase, Hand, Player, StatusEffect};
use crate::net::ClientPlatform;
use std::sync::{OnceLock, PoisonError};

type PlayerAttackPermission = fn(&Player, &dyn EntityBase) -> bool;
static ATTACK_PERMISSION: OnceLock<PlayerAttackPermission> = OnceLock::new();

type PlayerSwingPolicy = fn(&Player, Hand) -> SwingDecision;
static SWING_POLICY: OnceLock<PlayerSwingPolicy> = OnceLock::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SwingDecision {
    Vanilla,
    Suppress,
    Restart,
}

/// Install a read-only check before a direct melee attempt can perform any native effects.
pub fn install_player_attack_permission(hook: PlayerAttackPermission) -> bool {
    ATTACK_PERMISSION.set(hook).is_ok()
}

/// Install a read-only check for native swings. Restart requests the item's own timing.
pub fn install_player_swing_policy(hook: PlayerSwingPolicy) -> bool {
    SWING_POLICY.set(hook).is_ok()
}

pub(super) fn permits_attack(player: &Player, target: &dyn EntityBase) -> bool {
    ATTACK_PERMISSION
        .get()
        .is_none_or(|hook| hook(player, target))
}

fn tracking(player: &Player) -> bool {
    // Java's native torso uses the vanilla swing even without a custom melee policy.
    matches!(player.client.as_ref(), ClientPlatform::Java(_))
        || ATTACK_PERMISSION.get().is_some()
        || SWING_POLICY.get().is_some()
}

#[derive(Default)]
pub(super) struct SwingAnimation {
    swinging: bool,
    time: i32,
    progress: f32,
}

impl SwingAnimation {
    const fn start(&mut self, duration: i32, restart: bool) {
        if restart || !self.swinging || self.time >= duration / 2 || self.time < 0 {
            self.time = -1;
            self.swinging = true;
        }
    }

    fn tick(&mut self, duration: i32) {
        if self.swinging {
            self.time += 1;
            if self.time >= duration {
                self.time = 0;
                self.swinging = false;
            }
        } else {
            self.time = 0;
        }
        self.progress = self.time as f32 / duration as f32;
    }
}

fn swing_duration(player: &Player) -> i32 {
    if player.living_entity.has_effect(&StatusEffect::HASTE)
        || player
            .living_entity
            .has_effect(&StatusEffect::CONDUIT_POWER)
    {
        6 - (1 + player.get_haste_amplifier() as i32)
    } else if let Some(fatigue) = player
        .living_entity
        .get_effect(&StatusEffect::MINING_FATIGUE)
    {
        6 + (1 + i32::from(fatigue.amplifier)) * 2
    } else {
        6
    }
}

/// The current native arm animation sample. A new swing starts at zero progress.
#[must_use]
pub fn player_swing_progress(player: &Player) -> f32 {
    player
        .swing_animation
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .progress
}

pub(super) fn begin_swing(player: &Player, hand: Hand) -> bool {
    if !tracking(player) {
        return true;
    }
    let decision = SWING_POLICY
        .get()
        .map_or(SwingDecision::Vanilla, |hook| hook(player, hand));
    if decision == SwingDecision::Suppress {
        return false;
    }
    let duration = swing_duration(player);
    player
        .swing_animation
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .start(duration, decision == SwingDecision::Restart);
    true
}

pub(super) fn tick(player: &Player) -> bool {
    if !tracking(player) {
        return false;
    }
    let animation = &mut *player
        .swing_animation
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if animation.swinging || animation.progress != 0. {
        animation.tick(swing_duration(player));
    }
    animation.progress > 0.0
}

#[cfg(test)]
mod tests {
    use super::SwingAnimation;

    #[test]
    fn vanilla_timing_distinguishes_a_new_swing_from_an_in_progress_swing() {
        let mut swing = SwingAnimation::default();
        swing.start(6, false);
        assert_eq!(swing.time, -1);
        assert_eq!(swing.progress, 0.);
        swing.tick(6);
        assert_eq!(swing.progress, 0.);
        swing.tick(6);
        assert!(swing.progress > 0.);
        swing.start(6, false);
        assert_eq!(swing.time, 1);
        swing.start(6, true);
        assert_eq!(swing.time, -1);
        assert!(swing.progress > 0.);
        for _ in 0..=6 {
            swing.tick(6);
        }
        assert!(!swing.swinging);
        assert_eq!(swing.progress, 0.);
    }
}
