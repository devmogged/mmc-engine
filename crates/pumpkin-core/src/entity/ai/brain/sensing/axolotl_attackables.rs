use pumpkin_data::tag::{self, Taggable};

use super::super::BrainTick;
use super::super::memory::{MemoryModuleId, types};
use super::{Sensor, is_entity_attackable};
use crate::entity::EntityBase;

const REQUIRES: [MemoryModuleId; 3] = [
    types::NEAREST_ATTACKABLE.id(),
    types::NEAREST_VISIBLE_LIVING_ENTITIES.id(),
    types::HAS_HUNTING_COOLDOWN.id(),
];

const TARGET_DETECTION_DISTANCE_SQR: f64 = 8.0 * 8.0;

pub struct AxolotlAttackablesSensor;

impl Sensor for AxolotlAttackablesSensor {
    fn requires(&self) -> &'static [MemoryModuleId] {
        &REQUIRES
    }

    fn do_tick(&mut self, tick: &mut BrainTick<'_>) {
        let position = tick.mob.get_entity().pos.load();
        let hunting = !tick
            .state
            .has_memory_value(types::HAS_HUNTING_COOLDOWN.id());
        let ctx = tick.visibility();
        let nearest = tick
            .state
            .get(types::NEAREST_VISIBLE_LIVING_ENTITIES)
            .and_then(|visible| {
                visible.find_closest(&ctx, |entity| {
                    let squared_distance =
                        position.squared_distance_to_vec(&entity.get_entity().pos.load());
                    is_matching_entity(squared_distance, entity.as_ref(), hunting)
                        && is_entity_attackable(&ctx, entity.as_ref())
                })
            });
        tick.state.set_optional(types::NEAREST_ATTACKABLE, nearest);
    }
}

fn is_matching_entity(squared_distance: f64, entity: &dyn EntityBase, hunting: bool) -> bool {
    let entity = entity.get_entity();
    squared_distance <= TARGET_DETECTION_DISTANCE_SQR
        && entity.is_in_water()
        && (entity
            .entity_type
            .has_tag(&tag::EntityType::MINECRAFT_AXOLOTL_ALWAYS_HOSTILES)
            || (hunting
                && entity
                    .entity_type
                    .has_tag(&tag::EntityType::MINECRAFT_AXOLOTL_HUNT_TARGETS)))
}
