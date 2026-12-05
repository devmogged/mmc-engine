//! Native bow/crossbow behavior for explicitly registered content items.
use crate::entity::player::Player;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_util::Hand;
use std::sync::atomic::Ordering;
use std::{collections::HashMap, sync::OnceLock};

#[derive(Clone, Copy, Debug)]
pub struct RangedProfile {
    pub crossbow: bool,
    pub pull_ticks: i32,
    pub projectile_speed: f32,
}

impl RangedProfile {
    #[must_use]
    pub fn valid(self) -> bool {
        self.pull_ticks > 0
            && self.pull_ticks <= i32::MAX - 3
            && self.projectile_speed.is_finite()
            && self.projectile_speed > 0.0
    }

    #[must_use]
    pub fn launch_speed(self, firework: bool) -> f32 {
        if self.crossbow && firework {
            self.projectile_speed / 2.0
        } else {
            self.projectile_speed
        }
    }
}

static PROFILES: OnceLock<HashMap<u16, RangedProfile>> = OnceLock::new();

pub fn install<S: std::hash::BuildHasher>(profiles: HashMap<u16, RangedProfile, S>) -> bool {
    profiles.values().all(|profile| profile.valid())
        && PROFILES.set(profiles.into_iter().collect()).is_ok()
}

#[must_use]
pub fn get(id: u16) -> Option<RangedProfile> {
    PROFILES.get()?.get(&id).copied()
}

/// Native timed use tracks the actual physical main-hand slot, so swapping
/// to an identical stack cannot transfer an already accumulated charge.
pub(super) fn start(player: &Player, hand: Hand, stack: ItemStack, duration: i32) {
    let custom = get(stack.item.id).is_some();
    player.living_entity.set_active_hand(hand, stack, duration);
    if custom && hand == Hand::Right {
        player
            .living_entity
            .content_use_slot
            .store(player.inventory().get_selected_slot(), Ordering::Relaxed);
    }
}

pub(super) fn matches(player: &Player, hand: Hand, original: &ItemStack, held: &ItemStack) -> bool {
    if held.item.id != original.item.id {
        return false;
    }
    if get(original.item.id).is_none() {
        return true;
    }
    held.are_items_and_components_equal(original)
        && (hand == Hand::Left
            || player
                .living_entity
                .content_use_slot
                .load(Ordering::Relaxed)
                == player.inventory().get_selected_slot())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::items::bow::BowItem;

    #[test]
    fn ranged_profile_draw_and_speed_match_release_values() {
        let bow = RangedProfile {
            crossbow: false,
            pull_ticks: 36,
            projectile_speed: 4.3,
        };
        assert!(bow.valid());
        assert!(BowItem::power_for_draw(5, bow.pull_ticks) < 0.1);
        assert!(BowItem::power_for_draw(6, bow.pull_ticks) >= 0.1);
        assert!((BowItem::power_for_draw(18, bow.pull_ticks) - 5.0 / 12.0).abs() < 1e-6);
        assert!((BowItem::power_for_draw(36, bow.pull_ticks) - 1.0).abs() < 1e-6);
        assert!((BowItem::power_for_draw(72, bow.pull_ticks) - 1.0).abs() < 1e-6);
        assert!((BowItem::get_power_for_time(20) - 1.0).abs() < 1e-6);
        let crossbow = RangedProfile {
            crossbow: true,
            pull_ticks: 50,
            projectile_speed: 4.3,
        };
        assert!((crossbow.launch_speed(false) - 4.3).abs() < 1e-6);
        assert!((crossbow.launch_speed(true) - 2.15).abs() < 1e-6);
        assert!(
            !RangedProfile {
                pull_ticks: 0,
                ..bow
            }
            .valid()
        );
        assert!(
            !RangedProfile {
                projectile_speed: f32::NAN,
                ..bow
            }
            .valid()
        );
    }
}
