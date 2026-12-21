use super::{FluidBehaviour, flowing_trait::FlowingFluid, resident_reactions::Resident};
use crate::world::World;
use pumpkin_data::{
    BlockStateId,
    content::{FluidFamily, fluid_family},
    fluid::Fluid,
};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::tick::TickPriority;
use std::sync::{Arc, LazyLock};

struct RegisteredBehaviour;

pub(in crate::block) static BEHAVIOUR: LazyLock<Arc<dyn FluidBehaviour>> =
    LazyLock::new(|| Arc::new(RegisteredBehaviour));

impl FluidBehaviour for RegisteredBehaviour {
    fn placed(
        &self,
        world: &Arc<World>,
        fluid: &'static Fluid,
        state: BlockStateId,
        pos: &BlockPos,
        old: BlockStateId,
        notify: bool,
    ) {
        if state != old {
            self.on_neighbor_update(world, fluid, pos, notify);
        }
    }

    fn on_neighbor_update(
        &self,
        world: &Arc<World>,
        fluid: &'static Fluid,
        pos: &BlockPos,
        _notify: bool,
    ) {
        let resident = Resident::at(world, pos, fluid);
        let reacted = resident.as_ref().is_some_and(|cell| cell.react(world));
        let flowing = fluid.to_flowing();
        if !reacted && !world.is_fluid_tick_scheduled(pos, flowing) {
            world.schedule_fluid_tick(flowing, *pos, flowing.flow.tick_delay, TickPriority::Normal);
        }
        if let Some(cell) = resident {
            cell.after_update(world);
        }
    }

    fn on_scheduled_tick(&self, world: &Arc<World>, fluid: &'static Fluid, pos: &BlockPos) {
        if let Some(family) = fluid_family(fluid.id) {
            family.on_scheduled_tick_internal(world, family.flowing, pos);
        }
    }
}

impl FlowingFluid for FluidFamily {
    fn fluid(&self) -> &'static Fluid {
        self.flowing
    }

    fn can_convert_to_source(&self, _world: &Arc<World>) -> bool {
        self.source_conversion
    }
}
