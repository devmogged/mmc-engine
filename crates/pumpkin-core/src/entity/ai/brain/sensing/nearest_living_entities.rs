use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

use pumpkin_data::attributes::Attributes;
use pumpkin_data::entity::EntityType;

use super::super::BrainTick;
use super::super::memory::{MemoryModuleId, NearestVisibleLivingEntities, types};
use super::{Sensor, is_living_alive};
use crate::entity::EntityBase;

const REQUIRES: [MemoryModuleId; 2] = [
    types::NEAREST_LIVING_ENTITIES.id(),
    types::NEAREST_VISIBLE_LIVING_ENTITIES.id(),
];
const MAX_RETAINED_LIVING_SCRATCH: usize = 128;

static EMPTY_LIVING: OnceLock<Arc<[Arc<dyn EntityBase>]>> = OnceLock::new();

#[inline]
fn empty_living() -> Arc<[Arc<dyn EntityBase>]> {
    Arc::clone(EMPTY_LIVING.get_or_init(|| Arc::from([])))
}

thread_local! {
    static NEAREST_LIVING_CANDIDATES: RefCell<Vec<Arc<dyn EntityBase>>> =
        const { RefCell::new(Vec::new()) };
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
        let nearby = NEAREST_LIVING_CANDIDATES.with(|cand_cell| {
            let mut candidates = cand_cell.borrow_mut();
            candidates.clear();
            tick.world.collect_all_at_box_filtered_into(
                &search,
                |ty| {
                    const SKIP_IDS: [u16; 10] = [
                        EntityType::ITEM.id,
                        EntityType::EXPERIENCE_ORB.id,
                        EntityType::BLOCK_DISPLAY.id,
                        EntityType::ITEM_DISPLAY.id,
                        EntityType::TEXT_DISPLAY.id,
                        EntityType::ARROW.id,
                        EntityType::SPECTRAL_ARROW.id,
                        EntityType::ITEM_FRAME.id,
                        EntityType::GLOW_ITEM_FRAME.id,
                        EntityType::PAINTING.id,
                    ];
                    !SKIP_IDS.contains(&ty.id)
                },
                |entity| entity.get_entity().entity_id != body.entity_id && is_living_alive(entity),
                &mut candidates,
            );
            if candidates.is_empty() {
                return empty_living();
            }
            let result = if candidates.len() == 1 {
                candidates.drain(..).collect()
            } else {
                NEAREST_LIVING_SCRATCH.with(|cell| {
                    let mut keyed = cell.borrow_mut();
                    keyed.clear();
                    for entity in candidates.drain(..) {
                        let d2 = position.squared_distance_to_vec(&entity.get_entity().pos.load());
                        keyed.push((d2, entity));
                    }
                    keyed.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
                    let out = keyed.drain(..).map(|(_, e)| e).collect();
                    if keyed.capacity() > MAX_RETAINED_LIVING_SCRATCH {
                        keyed.shrink_to(MAX_RETAINED_LIVING_SCRATCH);
                    }
                    out
                })
            };
            if candidates.capacity() > MAX_RETAINED_LIVING_SCRATCH {
                candidates.shrink_to(MAX_RETAINED_LIVING_SCRATCH);
            }
            result
        });
        tick.state
            .set(types::NEAREST_LIVING_ENTITIES, Arc::clone(&nearby));
        tick.state.set(
            types::NEAREST_VISIBLE_LIVING_ENTITIES,
            NearestVisibleLivingEntities::new(nearby),
        );
    }
}
