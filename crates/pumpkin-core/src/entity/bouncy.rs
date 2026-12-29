//! Bouncing off blocks after a move: vanilla `Entity.restituteMovementAfterCollisions`.
//!
//! Beds and slime blocks bounce through their `bounce_restitution`, walls and ceilings through
//! the `BOUNCINESS` attribute. Players bounce on their own client, so this only runs for
//! entities the server moves.

use std::sync::atomic::Ordering;

use pumpkin_data::attributes::Attributes;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{Block, BlockState};
use pumpkin_util::math::vector3::Vector3;

use super::EntityBase;

/// Vanilla `getBlockBounciness`: entities that aren't living keep 80% of a block's bounce.
const NON_LIVING_BLOCK_BOUNCE_SCALE: f32 = 0.8;

/// Vanilla `getEntityBounciness`: the `BOUNCINESS` attribute for living entities, else none.
pub fn entity_bounciness(entity: &dyn EntityBase) -> f64 {
    entity.get_living_entity().map_or(0.0, |living| {
        living.get_attribute_value(&Attributes::BOUNCINESS)
    })
}

/// Vanilla `getBlockBounciness`.
fn block_bounciness(entity: &dyn EntityBase, block: &Block) -> f64 {
    let living = entity.get_living_entity().is_some();
    let restitution = entity
        .get_entity()
        .world
        .load()
        .block_registry
        .bounce_restitution(block, living);
    let bounciness = if living {
        restitution
    } else {
        restitution * NON_LIVING_BLOCK_BOUNCE_SCALE
    };
    f64::from(bounciness)
}

/// Vanilla `getEffectiveGravity`.
fn effective_gravity(entity: &dyn EntityBase) -> f64 {
    entity.get_living_entity().map_or_else(
        || {
            if entity.get_entity().has_no_gravity() {
                0.0
            } else {
                entity.get_gravity()
            }
        },
        |living| living.get_effective_gravity(entity),
    )
}

/// Vanilla `getAirDrag`.
fn air_drag(entity: &dyn EntityBase) -> f64 {
    entity.get_living_entity().map_or_else(
        || entity.get_air_drag(),
        |living| living.get_air_drag(entity),
    )
}

/// Vanilla `Entity.restituteMovementAfterCollisions`.
///
/// `movement` is what the entity actually moved this step, `effect_block` / `effect_state` the
/// block under its feet (`getOnPosLegacy`). The vertical collision is read from the entity,
/// `vertical_collision_below` says it was a landing.
pub fn restitute_movement_after_collisions(
    entity: &dyn EntityBase,
    effect_block: &'static Block,
    effect_state: &'static BlockState,
    x_collision: bool,
    z_collision: bool,
    vertical_collision_below: bool,
    movement: Vector3<f64>,
) {
    let base = entity.get_entity();
    let suppressing_bounce = entity.is_suppressing_bounce();
    let mut restitution = if suppressing_bounce {
        0.0
    } else {
        entity_bounciness(entity)
    };
    let current = base.velocity.load();
    let mut after = current;
    if x_collision {
        after.x = -current.x * restitution;
    }
    if z_collision {
        after.z = -current.z * restitution;
    }

    let mut bounced = restitution > 0.0 && (x_collision || z_collision);
    if base.vertical_collision.load(Ordering::Relaxed) {
        let gravity = effective_gravity(entity);
        if vertical_collision_below {
            restitution = if -current.y > gravity
                && !suppressing_bounce
                && !effect_block.has_tag(&tag::Block::MINECRAFT_SUPPRESSES_BOUNCE)
            {
                restitution.max(block_bounciness(entity, effect_block))
            } else {
                0.0
            };
        }

        let (gravity_compensation, effective_drag) = if restitution > 0.0 {
            bounced = true;
            let portion_with_movement = movement.y / current.y;
            (
                portion_with_movement * gravity,
                (air_drag(entity) - 1.0).mul_add(portion_with_movement, 1.0),
            )
        } else {
            (0.0, 1.0)
        };
        after.y = (gravity_compensation - current.y) * effective_drag * restitution;

        // Keep the current vanilla collision/event admission and horizontal
        // restitution. A content block with an explicit legacy registration
        // owns only the final Y reflection on a downward contact.
        if vertical_collision_below {
            let legacy = base
                .world
                .load()
                .block_registry
                .legacy_landing_restitution(effect_block, entity.get_living_entity().is_some());
            after.y = legacy_landing_velocity(current.y, after.y, suppressing_bounce, legacy);
        }
    }

    if bounced {
        let world = base.world.load_full();
        let pos = base.get_block_pos_below_that_affects_my_movement();
        world.block_registry.bounce_on(
            &world,
            effect_block,
            effect_state,
            &pos,
            entity,
            base.fall_distance.load(),
        );
        base.emit_own_game_event(entity, GameEvent::Bounce);
        base.velocity_dirty.store(true, Ordering::Relaxed);
    }

    // Vanilla `setDeltaMovement` drops a non-finite vector. A piston pushing a bouncy entity
    // without vertical speed into a ceiling divides by zero above.
    if after.y.is_finite() {
        base.velocity.store(after);
    }
}

// The old registered block callback directly reflected the incoming motion,
// rather than the fraction-adjusted vanilla motion of the current release.
fn legacy_landing_velocity(
    incoming: f64,
    vanilla: f64,
    suppressing: bool,
    restitution: Option<f64>,
) -> f64 {
    let Some(restitution) = restitution else {
        return vanilla;
    };
    if suppressing {
        0.0
    } else if incoming < 0.0 {
        -incoming * restitution
    } else {
        incoming
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_legacy_landing_reflects_exact_incoming_motion_only() {
        let living = f64::from(0.66f32);
        let nonliving = living * 0.8;
        let incoming = -0.651_708_834_162_617_3;
        let vanilla = 0.363_197_859_652_138_7 / f64::from(0.98f32) + 0.08;
        let reflected = legacy_landing_velocity(incoming, vanilla, false, Some(living));
        assert_eq!(reflected.to_bits(), (-incoming * living).to_bits());
        assert_eq!(
            ((reflected - 0.08) * f64::from(0.98f32)).to_bits(),
            0.343_125_297_364_449f64.to_bits()
        );

        let item_incoming = -0.461_955_221_479_791_75;
        let item = legacy_landing_velocity(item_incoming, 0.25, false, Some(nonliving));
        assert_eq!(item.to_bits(), (-item_incoming * nonliving).to_bits());
        assert_eq!(
            (item * 0.98).to_bits(),
            0.239_034_119_300_865_57f64.to_bits()
        );

        // Explicit legacy bounces had no vanilla gravity threshold.
        assert_eq!(legacy_landing_velocity(-0.01, 0.0, false, Some(0.6)), 0.006);
        assert_eq!(
            legacy_landing_velocity(incoming, vanilla, true, Some(living)),
            0.0
        );
        assert_eq!(
            legacy_landing_velocity(0.01, vanilla, false, Some(living)),
            0.01
        );
        assert_eq!(
            legacy_landing_velocity(0.01, vanilla, true, Some(living)),
            0.0
        );
        assert_eq!(
            legacy_landing_velocity(incoming, vanilla, false, Some(0.0)),
            0.0
        );

        // Without an explicit registration, preserve the entire vanilla result.
        assert_eq!(
            legacy_landing_velocity(incoming, vanilla, false, None),
            vanilla
        );
        assert_eq!(
            legacy_landing_velocity(incoming, vanilla, true, None),
            vanilla
        );
    }
}
