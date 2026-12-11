use std::sync::Arc;

use super::super::memory::{MemoryStatus, types};
use super::{OneShot, utils};
use crate::entity::{EntityBase, mob::Mob};
use crate::world::World;

fn perform(world: &Arc<World>, mob: &dyn Mob, target: &dyn EntityBase) {
    let attacker = mob.get_entity();
    let victim = target.get_entity();
    let still_present = || {
        !attacker.is_removed()
            && !victim.is_removed()
            && Arc::ptr_eq(&attacker.world.load(), world)
            && Arc::ptr_eq(&victim.world.load(), world)
    };
    // Validation at effect entry is handled by the dispatcher. The swing packet
    // can synchronously call plugins, so validate both participants after it.
    mob.get_mob_entity().living_entity.swing_hand();
    if still_present()
        && mob.do_hurt_target(target)
        && !attacker.is_removed()
        && Arc::ptr_eq(&attacker.world.load(), world)
    {
        mob.on_attack(target);
    }
}

// The attack sound plays from `Mob::on_attack` after a damaging hit, not inside `do_hurt_target`.
#[must_use]
pub fn create(cooldown_between_attacks: i32) -> OneShot {
    create_with(|_| true, cooldown_between_attacks)
}

#[must_use]
pub fn create_with(
    can_attack: impl Fn(&dyn Mob) -> bool + Send + Sync + 'static,
    cooldown_between_attacks: i32,
) -> OneShot {
    OneShot::new(
        "MeleeAttack",
        vec![
            (types::LOOK_TARGET.id(), MemoryStatus::Registered),
            (types::ATTACK_TARGET.id(), MemoryStatus::ValuePresent),
            (types::ATTACK_COOLING_DOWN.id(), MemoryStatus::ValueAbsent),
            (
                types::NEAREST_VISIBLE_LIVING_ENTITIES.id(),
                MemoryStatus::ValuePresent,
            ),
        ],
        move |tick| {
            let Some(target) = tick.state.get(types::ATTACK_TARGET).cloned() else {
                return false;
            };
            if !can_attack(tick.mob)
                || is_holding_usable_non_melee_weapon(tick.mob)
                || !utils::is_within_attack_range(tick.mob, target.as_ref())
                || !utils::entity_is_visible(&tick.visibility(), target.as_ref())
            {
                return false;
            }
            utils::look_at_entity(tick.state, target.clone());
            let world = tick.world.clone();
            tick.defer_with_update(
                move |mob| perform(&world, mob, target.as_ref()),
                move |tick, ()| {
                    tick.state.set_with_expiry(
                        types::ATTACK_COOLING_DOWN,
                        true,
                        i64::from(cooldown_between_attacks),
                    );
                },
            );
            true
        },
    )
}

fn is_holding_usable_non_melee_weapon(mob: &dyn Mob) -> bool {
    let living = &mob.get_mob_entity().living_entity;
    mob.can_use_non_melee_weapon(&living.held_item(mob))
        || mob.can_use_non_melee_weapon(&living.off_hand_item(mob))
}
