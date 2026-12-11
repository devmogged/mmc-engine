use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

use pumpkin_data::attributes::Attributes;

use super::super::BrainTick;
use super::super::memory::{MemoryModuleId, NearestVisibleLivingEntities, types};
use super::{Sensor, is_living_alive};
use crate::entity::EntityBase;

const REQUIRES: [MemoryModuleId; 2] = [
    types::NEAREST_LIVING_ENTITIES.id(),
    types::NEAREST_VISIBLE_LIVING_ENTITIES.id(),
];

static EMPTY_LIVING: OnceLock<Arc<[Arc<dyn EntityBase>]>> = OnceLock::new();

#[inline]
fn empty_living() -> Arc<[Arc<dyn EntityBase>]> {
    Arc::clone(EMPTY_LIVING.get_or_init(|| Arc::from([])))
}

thread_local! {
    static NEAREST_LIVING_SCRATCH: RefCell<Vec<(f64, Arc<dyn EntityBase>)>> =
        const { RefCell::new(Vec::new()) };
}

pub struct NearestLivingEntitySensor;

impl Sensor for NearestLivingEntitySensor {
    fn requires(&self) -> &'static [MemoryModuleId] {
        &REQUIRES
    }

    fn do_tick(&mut self, tick: &mut BrainTick<'_>) {
        let living = &tick.mob.get_mob_entity().living_entity;
        let body = &living.entity;
        let follow_range = living.get_attribute_value(&Attributes::FOLLOW_RANGE);
        let search = body
            .bounding_box
            .load()
            .expand(follow_range, follow_range, follow_range);
        let position = body.pos.load();
        let nearby = NEAREST_LIVING_SCRATCH.with(|cell| {
            let mut keyed = cell.borrow_mut();
            keyed.clear();
            for entity in tick.world.get_all_at_box(&search) {
                if entity.get_entity().entity_id != body.entity_id
                    && is_living_alive(entity.as_ref())
                {
                    let d2 = position.squared_distance_to_vec(&entity.get_entity().pos.load());
                    keyed.push((d2, entity));
                }
            }
            if keyed.is_empty() {
                return empty_living();
            }
            if keyed.len() > 1 {
                keyed.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            }
            keyed.drain(..).map(|(_, e)| e).collect()
        });
        tick.state
            .set(types::NEAREST_LIVING_ENTITIES, Arc::clone(&nearby));
        tick.state.set(
            types::NEAREST_VISIBLE_LIVING_ENTITIES,
            NearestVisibleLivingEntities::new(nearby),
        );
    }
}
