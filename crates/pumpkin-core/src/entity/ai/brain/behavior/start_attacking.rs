use std::sync::Arc;

use super::super::memory::{MemoryStatus, types};
use super::super::{BrainTick, VetoBackoff};
use super::OneShot;
use crate::entity::EntityBase;
use crate::plugin::api::events::entity::entity_target::TargetReason;

/// Sets the attack target from `target_finder` while `can_attack` holds.
#[must_use]
pub fn create(
    can_attack: impl Fn(&BrainTick<'_>) -> bool + Send + Sync + 'static,
    target_finder: impl Fn(&BrainTick<'_>) -> Option<Arc<dyn EntityBase>> + Send + Sync + 'static,
) -> OneShot {
    create_with(can_attack, move |tick| target_finder(tick), None)
}

/// Starts an attack through the plugin event for mobs whose target is owned by the brain.
/// The mob must opt into Brain-owned targets. This bypasses `Mob::apply_mob_target`.
#[must_use]
pub fn create_with_reason(
    can_attack: impl Fn(&BrainTick<'_>) -> bool + Send + Sync + 'static,
    target_finder: impl Fn(&BrainTick<'_>) -> Option<Arc<dyn EntityBase>> + Send + Sync + 'static,
    reason: fn(&dyn EntityBase) -> TargetReason,
) -> OneShot {
    create_with(can_attack, move |tick| target_finder(tick), Some(reason))
}

/// Variant of [`create_with_reason`] for finders that update Brain state (such as cooldowns).
#[must_use]
pub fn create_with_mut_finder_and_reason(
    can_attack: impl Fn(&BrainTick<'_>) -> bool + Send + Sync + 'static,
    target_finder: impl Fn(&mut BrainTick<'_>) -> Option<Arc<dyn EntityBase>> + Send + Sync + 'static,
    reason: fn(&dyn EntityBase) -> TargetReason,
) -> OneShot {
    create_with(can_attack, target_finder, Some(reason))
}

fn create_with(
    can_attack: impl Fn(&BrainTick<'_>) -> bool + Send + Sync + 'static,
    target_finder: impl Fn(&mut BrainTick<'_>) -> Option<Arc<dyn EntityBase>> + Send + Sync + 'static,
    reason: Option<fn(&dyn EntityBase) -> TargetReason>,
) -> OneShot {
    from_finder(move |tick| {
        if !can_attack(tick) {
            return None;
        }
        let target = target_finder(tick).filter(|target| tick.mob.can_attack(target.as_ref()))?;
        let reason = reason.map(|reason| reason(target.as_ref()));
        Some((target, reason))
    })
}

/// Let a finder supply the acquisition reason and back off repeated plugin vetoes.
#[must_use]
pub(crate) fn create_with_retry(
    target_finder: impl Fn(&BrainTick<'_>) -> Option<(Arc<dyn EntityBase>, TargetReason)>
    + Send
    + Sync
    + 'static,
    retry_ticks: i32,
) -> OneShot {
    let mut backoff = VetoBackoff::default();
    from_finder(move |tick| {
        let Some((target, reason)) =
            target_finder(tick).filter(|(target, _)| tick.mob.can_attack(target.as_ref()))
        else {
            backoff.reset();
            return None;
        };
        // An approved change advances the revision. Retry a veto after the cooldown or a new hit.
        let attempt = (
            target.get_entity().entity_id,
            reason,
            tick.state.attack_target_revision(),
            tick.mob
                .get_mob_entity()
                .living_entity
                .get_last_hurt_by_mob_timestamp(),
        );
        backoff
            .try_attempt(attempt, tick.time, retry_ticks)
            .then_some((target, Some(reason)))
    })
}

fn from_finder(
    mut target_finder: impl FnMut(
        &mut BrainTick<'_>,
    ) -> Option<(Arc<dyn EntityBase>, Option<TargetReason>)>
    + Send
    + Sync
    + 'static,
) -> OneShot {
    OneShot::new(
        "StartAttacking",
        vec![
            (types::ATTACK_TARGET.id(), MemoryStatus::ValueAbsent),
            (
                types::CANT_REACH_WALK_TARGET_SINCE.id(),
                MemoryStatus::Registered,
            ),
        ],
        move |tick| {
            let Some((target, reason)) = target_finder(tick) else {
                return false;
            };
            if let Some(reason) = reason {
                let proposed_id = target.get_entity().entity_id;
                tick.defer_target_change(Some(target), reason, move |tick, target| {
                    if tick.state.has_memory_value(types::ATTACK_TARGET.id()) {
                        return;
                    }
                    tick.state.attack_target_is_plugin_override = target
                        .as_ref()
                        .is_some_and(|chosen| chosen.get_entity().entity_id != proposed_id);
                    if target.is_some() {
                        tick.state.erase(types::CANT_REACH_WALK_TARGET_SINCE.id());
                    }
                    tick.state.set_optional(types::ATTACK_TARGET, target);
                });
            } else if crate::entity::mob::has_target_veto_hook() {
                tick.defer_with_update(
                    move |mob| {
                        crate::entity::mob::target_veto_allows(
                            mob,
                            None,
                            Some(target.as_ref()),
                            TargetReason::Unknown,
                        )
                        .then_some(target)
                    },
                    |tick, target| {
                        if let Some(target) = target
                            && !tick.state.has_memory_value(types::ATTACK_TARGET.id())
                        {
                            tick.state.set(types::ATTACK_TARGET, target);
                            tick.state.erase(types::CANT_REACH_WALK_TARGET_SINCE.id());
                        }
                    },
                );
            } else {
                tick.state.attack_target_is_plugin_override = false;
                tick.state.set(types::ATTACK_TARGET, target);
                tick.state.erase(types::CANT_REACH_WALK_TARGET_SINCE.id());
            }
            true
        },
    )
}
