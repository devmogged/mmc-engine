use pumpkin_data::environment_attribute::Activity;

use super::super::super::BrainTick;
use super::super::super::memory::types;
use super::super::OneShot;
use crate::entity::passive::villager::VillagerEntity;

#[must_use]
pub fn create() -> OneShot {
    OneShot::new("WakeUp", Vec::new(), |tick| {
        if !tick.state.is_active(Activity::Rest) && is_sleeping(tick) {
            defer_wake_up(tick);
            true
        } else {
            false
        }
    })
}

pub(super) fn is_sleeping(tick: &BrainTick<'_>) -> bool {
    tick.mob
        .cast_any()
        .downcast_ref::<VillagerEntity>()
        .is_some_and(VillagerEntity::is_sleeping)
}

pub(super) fn defer_wake_up(tick: &mut BrainTick<'_>) {
    let time = tick.time;
    tick.defer_with_update(
        |mob| {
            mob.cast_any()
                .downcast_ref::<VillagerEntity>()
                .is_some_and(|villager| {
                    villager.stop_sleeping();
                    true
                })
        },
        move |tick, woke| {
            if woke {
                tick.state.set(types::LAST_WOKEN, time);
            }
        },
    );
}
