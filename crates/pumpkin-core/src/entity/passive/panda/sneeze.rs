//! Vanilla `Panda` sneezing: the sneeze counter flow of `Panda.tick`, `afterSneeze` and the
//! `PandaSneezeGoal` that starts it.

use std::sync::atomic::Ordering::Relaxed;

use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::Sound;
use pumpkin_protocol::codec::var_int::VarInt;
use rand::RngExt;

use super::{PandaEntity, as_panda};
use crate::entity::EntityBase;
use crate::entity::ageable::AgeableMob;
use crate::entity::ai::goal::{Goal, GoalReach, to_goal_ticks};
use crate::entity::mob::Mob;
use crate::world::loot::{LootContextParameters, generate_loot_from_handle};

/// `PandaSneezeGoal.canUse`: a weak baby sneezes on one in this many `nextInt` rolls.
const WEAK_BABY_SNEEZE_BOUND: i32 = 500;
/// `PandaSneezeGoal.canUse`: any baby sneezes on one in this many `nextInt` rolls.
const BABY_SNEEZE_BOUND: i32 = 6000;
/// `Panda.tick` ends the sneeze once the sneeze counter has passed this value.
const SNEEZE_COUNTER_END: i32 = 20;
/// `Panda.afterSneeze` makes the pandas inside the bounding box inflated by this much jump.
const SNEEZE_JUMP_RANGE: f64 = 10.0;
/// `BuiltInLootTables.PANDA_SNEEZE`.
const PANDA_SNEEZE_LOOT_TABLE: &str = "minecraft:gameplay/panda_sneeze";

/// Vanilla `PandaSneezeGoal.canUse` after the baby and `canPerformAction` checks. Both bounds go
/// through `reducedTickDelay` because the selector asks every second tick.
fn rolls_sneeze(weak: bool, mut next_int: impl FnMut(i32) -> i32) -> bool {
    (weak && next_int(to_goal_ticks(WEAK_BABY_SNEEZE_BOUND)) == 1)
        || next_int(to_goal_ticks(BABY_SNEEZE_BOUND)) == 1
}

impl PandaEntity {
    /// The condition of `PandaSneezeGoal.canUse` before the random roll.
    fn can_sneeze(&self) -> bool {
        self.is_baby() && self.can_perform_action()
    }

    /// Vanilla `Panda.sneeze`: starts or ends the sneeze flag; ending it resets the counter.
    pub fn sneeze(&self, value: bool) {
        self.set_flag(super::FLAG_SNEEZE, value);
        if !value {
            self.set_sneeze_counter(0);
        }
    }

    #[must_use]
    pub fn get_sneeze_counter(&self) -> i32 {
        self.sneeze_counter.load(Relaxed)
    }

    /// Vanilla `setSneezeCounter`; the counter is synched so the client can animate the sneeze.
    pub fn set_sneeze_counter(&self, value: i32) {
        self.sneeze_counter.store(value, Relaxed);
        self.get_entity().set_synced_data(
            pumpkin_data::tracked_data::panda::SNEEZE_COUNTER,
            VarInt(value),
        );
    }

    pub(super) fn tick_sneeze(&self) {
        if !self.is_sneezing() {
            return;
        }
        let counter = self.get_sneeze_counter() + 1;
        self.set_sneeze_counter(counter);
        if counter > SNEEZE_COUNTER_END {
            self.sneeze(false);
            self.after_sneeze();
        } else if counter == 1 {
            self.play_entity_sound(Sound::EntityPandaPreSneeze, 1.0, 1.0);
        }
    }

    /// Vanilla `Panda.afterSneeze`. The client adds the sneeze particle from the synched counter, so no
    /// particle packet is sent.
    ///
    /// This reads and changes other entities up to 10 blocks away from the panda's tick, which
    /// the conservative entity island reach covers only because `has_audited_tick` is false for
    /// pandas; audit it before ever setting that.
    fn after_sneeze(&self) {
        self.play_entity_sound(Sound::EntityPandaSneeze, 1.0, 1.0);

        let entity = self.get_entity();
        let world = entity.world.load_full();
        let area = entity.bounding_box.load().expand(
            SNEEZE_JUMP_RANGE,
            SNEEZE_JUMP_RANGE,
            SNEEZE_JUMP_RANGE,
        );
        world.visit_entities_of_type_at_box(
            &area,
            |ty| ty.id == pumpkin_data::entity::EntityType::PANDA.id,
            |other| {
                if let Some(panda) = other.cast_any().downcast_ref::<Self>()
                    && !panda.is_baby()
                    && panda.get_entity().on_ground.load(Relaxed)
                    && !panda.get_entity().is_in_water()
                    && panda.can_perform_action()
                {
                    panda
                        .mob_entity
                        .living_entity
                        .jump_from_ground(panda.jump_power_multiplier());
                }
                std::ops::ControlFlow::Continue(())
            },
        );

        self.drop_sneeze_gift(self.get_random().random());
    }

    fn roll_sneeze_gift(&self, seed: i64) -> Vec<ItemStack> {
        let world = self.get_entity().world.load_full();
        let Some(table) = world.get_loot_table(PANDA_SNEEZE_LOOT_TABLE) else {
            return Vec::new();
        };
        let params = LootContextParameters {
            world: Some(&world),
            position: Some(self.get_entity().pos.load()),
            this_entity: Some(self),
            ..Default::default()
        };
        generate_loot_from_handle(&table, seed, &params)
    }

    /// The end of vanilla `afterSneeze`. A plugin can cancel each stack through `EntityDropItemEvent`.
    /// Returns whether an item was dropped.
    fn drop_sneeze_gift(&self, seed: i64) -> bool {
        let entity = self.get_entity();
        let world = entity.world.load_full();
        if !world.level_info.load().game_rules.mob_drops {
            return false;
        }
        let mut dropped = false;
        for stack in self.roll_sneeze_gift(seed) {
            dropped |= self.spawn_stack_at_feet(stack);
        }
        dropped
    }
}

/// Vanilla `PandaSneezeGoal` (goal priority 8, no control flags): a baby that can act sneezes
/// now and then, a weak one much more often. The goal only raises the sneeze flag; the counter,
/// the sounds and the effects are driven by the panda tick.
#[derive(Default)]
pub struct PandaSneezeGoal;

impl Goal for PandaSneezeGoal {
    /// Vanilla `PandaSneezeGoal.canUse`: a baby that `canPerformAction` and wins the roll.
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        let Some(panda) = as_panda(mob) else {
            return false;
        };
        if !panda.can_sneeze() {
            return false;
        }
        let mut rng = mob.get_random();
        rolls_sneeze(panda.is_weak(), |bound| rng.random_range(0..bound))
    }

    /// Vanilla `PandaSneezeGoal.canContinueToUse`: never, the goal is over right after `start`.
    fn should_continue(&mut self, _mob: &dyn Mob) -> bool {
        false
    }

    /// Vanilla `PandaSneezeGoal.start`: `sneeze(true)`.
    fn start(&mut self, mob: &dyn Mob) {
        if let Some(panda) = as_panda(mob) {
            panda.sneeze(true);
        }
    }

    /// Reads the panda itself and raises its sneeze flag, so it reaches no other entity.
    fn tick_reach(&self, _mob: &dyn Mob, _running: bool) -> Option<GoalReach> {
        Some(GoalReach::default())
    }
}
