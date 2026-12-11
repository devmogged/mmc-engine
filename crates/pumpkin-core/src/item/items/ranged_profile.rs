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
