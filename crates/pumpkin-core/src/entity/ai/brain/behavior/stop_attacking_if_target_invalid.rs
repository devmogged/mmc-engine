use std::sync::Arc;

use super::super::BrainTick;
use super::super::memory::{MemoryStatus, types};
use super::OneShot;
use crate::entity::EntityBase;
use crate::plugin::api::events::entity::entity_target::TargetReason;

const TIMEOUT_TO_GET_WITHIN_ATTACK_RANGE: i64 = 200;

/// Drops the attack target once it can no longer be attacked, died, left the world or
/// stayed out of reach for too long.
#[must_use]
pub fn create() -> OneShot {
    create_with_callback(|_, _| {})
}

#[must_use]
pub fn create_with_callback(
    on_target_erased: impl Fn(&BrainTick<'_>, &Arc<dyn EntityBase>) + Send + Sync + 'static,
) -> OneShot {
    create_with(
        |_, _| false,
        move |tick, target| on_target_erased(tick, target),
        false,
        true,
    )
}

/// Proposes forgetting the target through the plugin event.
/// The mob must opt into Brain-owned targets. This bypasses `Mob::apply_mob_target`.
#[must_use]
pub fn create_with_target_events(
    is_invalid_target: impl FnMut(&BrainTick<'_>, &Arc<dyn EntityBase>) -> bool + Send + Sync + 'static,
    on_target_erased: impl Fn(&BrainTick<'_>, &Arc<dyn EntityBase>) + Send + Sync + 'static,
) -> OneShot {
    create_with(
        is_invalid_target,
        move |tick, target| on_target_erased(tick, target),
        true,
        true,
    )
}

pub(crate) fn create_with(
    mut is_invalid_target: impl FnMut(&BrainTick<'_>, &Arc<dyn EntityBase>) -> bool
    + Send
    + Sync
    + 'static,
    on_target_erased: impl Fn(&mut BrainTick<'_>, &Arc<dyn EntityBase>) + Send + Sync + 'static,
    fire_target_event: bool,
    stop_if_tired: bool,
) -> OneShot {
    let on_target_erased = Arc::new(on_target_erased);
    OneShot::new(
        "StopAttackingIfTargetInvalid",
        vec![
            (types::ATTACK_TARGET.id(), MemoryStatus::ValuePresent),
            (
                types::CANT_REACH_WALK_TARGET_SINCE.id(),
                MemoryStatus::Registered,
            ),
        ],
        move |tick| {
            let Some(target) = tick.state.get(types::ATTACK_TARGET).cloned() else {
                return false;
            };
            let tired = stop_if_tired
                && tick
                    .state
                    .get(types::CANT_REACH_WALK_TARGET_SINCE)
                    .is_some_and(|since| tick.time - since > TIMEOUT_TO_GET_WITHIN_ATTACK_RANGE);
            let still_valid = tick.mob.can_attack(target.as_ref())
                && !tired
                && target
                    .get_living_entity()
                    .is_some_and(crate::entity::living::LivingEntity::is_alive)
                && Arc::ptr_eq(&target.get_entity().world.load_full(), tick.world)
                && !is_invalid_target(tick, &target);
            if !still_valid {
                if fire_target_event {
                    let on_target_erased = on_target_erased.clone();
                    tick.defer_target_change(
                        None,
                        TargetReason::ForgotTarget,
                        move |tick, approved| {
                            if !tick
                                .state
                                .get(types::ATTACK_TARGET)
                                .is_some_and(|current| Arc::ptr_eq(current, &target))
                            {
                                return;
                            }
                            if let Some(next) = &approved {
                                if !Arc::ptr_eq(next, &target) {
                                    tick.state.erase(types::CANT_REACH_WALK_TARGET_SINCE.id());
                                }
                            } else {
                                on_target_erased(tick, &target);
                            }
                            tick.state.attack_target_is_plugin_override = approved.is_some();
                            tick.state.set_optional(types::ATTACK_TARGET, approved);
                        },
                    );
                } else {
                    on_target_erased(tick, &target);
                    tick.state.erase(types::ATTACK_TARGET.id());
                }
            }
            true
        },
    )
}
