use super::super::{
    BrainTick,
    memory::{MemoryModuleId, types},
};
use super::Sensor;
use crate::entity::item::ItemEntity;

const XZ_RANGE: f64 = 32.0;
const Y_RANGE: f64 = 16.0;
const MAX_DISTANCE_TO_WANTED_ITEM_SQ: f64 = 32.0 * 32.0;

const REQUIRES: [MemoryModuleId; 1] = [types::NEAREST_VISIBLE_WANTED_ITEM.id()];

pub struct NearestItemSensor;

impl Sensor for NearestItemSensor {
    fn requires(&self) -> &'static [MemoryModuleId] {
        &REQUIRES
    }

    fn do_tick(&mut self, tick: &mut BrainTick<'_>) {
        if tick
            .world
            .entity_type_count(&pumpkin_data::entity::EntityType::ITEM)
            == 0
        {
            tick.state
                .set_optional(types::NEAREST_VISIBLE_WANTED_ITEM, None);
            return;
        }
        let entity = tick.mob.get_entity();
        let position = entity.pos.load();
        let mut wanted = Vec::new();
        tick.world.visit_entities_of_type_at_box(
            &entity
                .bounding_box
                .load()
                .expand(XZ_RANGE, Y_RANGE, XZ_RANGE),
            |ty| ty.id == pumpkin_data::entity::EntityType::ITEM.id,
            |candidate| {
                let Some(item) = candidate.cast_any().downcast_ref::<ItemEntity>() else {
                    return std::ops::ControlFlow::Continue(());
                };
                let d2 = position.squared_distance_to_vec(&candidate.get_entity().pos.load());
                if d2 >= MAX_DISTANCE_TO_WANTED_ITEM_SQ {
                    return std::ops::ControlFlow::Continue(());
                }
                let wants = {
                    let stack = item
                        .get_item_stack()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    tick.mob.wants_to_pick_up(&stack, Some(&*tick.state))
                };
                if wants {
                    wanted.push((d2, candidate));
                }
                std::ops::ControlFlow::Continue(())
            },
        );
        if wanted.len() > 1 {
            wanted.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        }
        let target = wanted
            .into_iter()
            .find(|(_, candidate)| tick.mob.has_line_of_sight(candidate.get_entity()))
            .map(|(_, candidate)| candidate);
        tick.state
            .set_optional(types::NEAREST_VISIBLE_WANTED_ITEM, target);
    }
}
