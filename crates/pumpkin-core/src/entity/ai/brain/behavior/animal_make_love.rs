use std::sync::Arc;

use pumpkin_data::entity::EntityType;

use super::super::memory::{MemoryModuleId, MemoryStatus, types};
use super::super::{BrainState, BrainTick};
use super::timed::Behavior;
use super::utils;
use crate::entity::EntityBase;
use crate::entity::ai::goal::breed::BreedGoal;
use crate::entity::mob::Mob;

const BREED_RANGE: f64 = 3.0;
const DEFAULT_SPEED_MODIFIER: f32 = 1.0;
const DEFAULT_CLOSE_ENOUGH_DISTANCE: i32 = 2;
const DURATION: i32 = 110;
const MIN_CHILD_DELAY: i32 = 60;
const CHILD_DELAY_SPREAD: i32 = 50;

/// Vanilla `Animal.canMate`: another animal, both in love, and the species' own check.
fn can_mate(mob: &dyn Mob, partner: &dyn EntityBase) -> bool {
    mob.as_animal().is_some_and(|animal| {
        partner.get_entity().entity_id != mob.get_entity().entity_id
            && mob.is_in_love()
            && partner.is_in_love()
            && animal.can_mate(partner)
    })
}

const ENTRY_CONDITIONS: [(MemoryModuleId, MemoryStatus); 5] = [
    (
        types::NEAREST_VISIBLE_LIVING_ENTITIES.id(),
        MemoryStatus::ValuePresent,
    ),
    (types::BREED_TARGET.id(), MemoryStatus::ValueAbsent),
    (types::WALK_TARGET.id(), MemoryStatus::Registered),
    (types::LOOK_TARGET.id(), MemoryStatus::Registered),
    (types::IS_PANICKING.id(), MemoryStatus::ValueAbsent),
];

pub struct AnimalMakeLove {
    partner_type: &'static EntityType,
    speed_modifier: f32,
    close_enough_distance: i32,
    spawn_child_at_time: i64,
}

impl AnimalMakeLove {
    #[must_use]
    pub const fn new(partner_type: &'static EntityType) -> Self {
        Self::with_speed_and_distance(
            partner_type,
            DEFAULT_SPEED_MODIFIER,
            DEFAULT_CLOSE_ENOUGH_DISTANCE,
        )
    }

    #[must_use]
    pub const fn with_speed_and_distance(
        partner_type: &'static EntityType,
        speed_modifier: f32,
        close_enough_distance: i32,
    ) -> Self {
        Self {
            partner_type,
            speed_modifier,
            close_enough_distance,
            spawn_child_at_time: 0,
        }
    }

    fn find_valid_breed_partner(&self, tick: &BrainTick<'_>) -> Option<Arc<dyn EntityBase>> {
        tick.state
            .get(types::NEAREST_VISIBLE_LIVING_ENTITIES)?
            .find_closest(&tick.visibility(), |entity| {
                entity.get_entity().entity_type == self.partner_type
                    && entity.get_mob().and_then(|mob| mob.as_animal()).is_some()
                    && can_mate(tick.mob, entity.as_ref())
                    && !entity.is_panicking()
            })
    }

    fn breed_target(&self, state: &BrainState) -> Option<Arc<dyn EntityBase>> {
        state
            .get(types::BREED_TARGET)
            .filter(|target| target.get_entity().entity_type == self.partner_type)
            .cloned()
    }
}

impl Behavior for AnimalMakeLove {
    fn entry_conditions(&self) -> &[(MemoryModuleId, MemoryStatus)] {
        &ENTRY_CONDITIONS
    }

    fn min_duration(&self) -> i32 {
        DURATION
    }

    fn max_duration(&self) -> i32 {
        DURATION
    }

    fn check_extra_start_conditions(&mut self, tick: &mut BrainTick<'_>) -> bool {
        tick.mob.get_mob_entity().is_in_love() && self.find_valid_breed_partner(tick).is_some()
    }

    fn start(&mut self, tick: &mut BrainTick<'_>) {
        let Some(partner) = self.find_valid_breed_partner(tick) else {
            return;
        };
        tick.state.set(types::BREED_TARGET, partner.clone());
        if let (Some(partner_mob), Some(body)) = (
            partner.get_mob(),
            tick.world.get_entity_by_id(tick.mob.get_entity().entity_id),
        ) {
            partner_mob
                .get_mob_entity()
                .with_brain(partner_mob, |brain| brain.set(types::BREED_TARGET, body));
        }
        utils::lock_gaze_and_walk_to_each_other(
            tick,
            &partner,
            self.speed_modifier,
            self.close_enough_distance,
        );
        let delay = MIN_CHILD_DELAY
            + rand::RngExt::random_range(&mut tick.mob.get_random(), 0..CHILD_DELAY_SPREAD);
        self.spawn_child_at_time = tick.time + i64::from(delay);
    }

    fn can_still_use(&mut self, tick: &mut BrainTick<'_>) -> bool {
        let Some(partner) = self.breed_target(tick.state) else {
            return false;
        };
        partner.get_entity().is_alive()
            && can_mate(tick.mob, partner.as_ref())
            && utils::entity_is_visible(&tick.visibility(), partner.as_ref())
            && tick.time <= self.spawn_child_at_time
            && !tick.state.has_memory_value(types::IS_PANICKING.id())
            && !partner.is_panicking()
    }

    fn tick(&mut self, tick: &mut BrainTick<'_>) {
        let Some(partner) = self.breed_target(tick.state) else {
            return;
        };
        utils::lock_gaze_and_walk_to_each_other(
            tick,
            &partner,
            self.speed_modifier,
            self.close_enough_distance,
        );
        let distance = tick
            .mob
            .get_entity()
            .pos
            .load()
            .squared_distance_to_vec(&partner.get_entity().pos.load());
        if distance < BREED_RANGE * BREED_RANGE && tick.time >= self.spawn_child_at_time {
            let parent_id = tick.mob.get_entity().entity_id;
            let partner_id = partner.get_entity().entity_id;
            let partner_brain = partner.get_mob().map(|mate| {
                mate.get_mob_entity()
                    .with_brain(mate, super::super::Brain::identity)
            });
            tick.defer_with_update(
                move |mob| {
                    let mut update_brain = false;
                    BreedGoal::breed(mob, partner.as_ref(), |animal| {
                        // Species whose hook writes Brain memory run it in the guarded update so
                        // the event cannot redirect the write to a replacement Brain.
                        if animal.bred_without_offspring_updates_brain() {
                            update_brain = true;
                        } else {
                            animal.on_bred_without_offspring(None);
                        }
                    });
                    if let (Some(mate), Some(identity)) = (partner.get_mob(), partner_brain) {
                        mate.get_mob_entity().with_brain(mate, |brain| {
                            if brain.has_identity(&identity)
                                && brain.get(types::BREED_TARGET).is_some_and(|target| {
                                    target.get_entity().entity_id == parent_id
                                })
                            {
                                brain.erase(types::BREED_TARGET.id());
                            }
                        });
                    }
                    update_brain
                },
                move |tick, update_brain| {
                    if update_brain && let Some(animal) = tick.mob.as_animal() {
                        animal.on_bred_without_offspring(Some(tick.state));
                    }
                    if tick
                        .state
                        .get(types::BREED_TARGET)
                        .is_some_and(|target| target.get_entity().entity_id == partner_id)
                    {
                        tick.state.erase(types::BREED_TARGET.id());
                    }
                },
            );
        }
    }

    fn stop(&mut self, tick: &mut BrainTick<'_>, _timed_out: bool) {
        tick.state.erase(types::BREED_TARGET.id());
        tick.state.erase(types::WALK_TARGET.id());
        tick.state.erase(types::LOOK_TARGET.id());
        self.spawn_child_at_time = 0;
    }

    fn debug_name(&self) -> &'static str {
        "AnimalMakeLove"
    }
}
