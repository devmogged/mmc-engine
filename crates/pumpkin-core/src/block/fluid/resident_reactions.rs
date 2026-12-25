//! Directional reactions of a liquid block as it is placed or notified.

use std::sync::{Arc, OnceLock};

use pumpkin_data::{BlockDirection, BlockStateId, fluid::Fluid, world::WorldEvent};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockFlags;

use crate::world::World;

type AfterUpdate = fn(&Arc<World>, BlockPos, u16);

pub struct ResidentFluidHooks {
    /// Nonempty rule set for this canonical (flowing) family.
    pub has_rules: fn(u16) -> bool,
    /// The resident family and its source flag choose the product; the other cell is untouched.
    pub product: fn(u16, u16, bool) -> Option<BlockStateId>,
    /// Run the registered fluid's own callback even if its resident was mixed.
    pub after_update: AfterUpdate,
}

static HOOKS: OnceLock<ResidentFluidHooks> = OnceLock::new();

pub fn install(hooks: ResidentFluidHooks) -> bool {
    HOOKS.set(hooks).is_ok()
}

pub(super) struct Resident<'a> {
    pos: &'a BlockPos,
    expected: BlockStateId,
    family: u16,
    source: bool,
    hooks: &'static ResidentFluidHooks,
    has_rules: bool,
}

impl<'a> Resident<'a> {
    pub(super) fn at(world: &World, pos: &'a BlockPos, fluid: &'static Fluid) -> Option<Self> {
        let hooks = HOOKS.get()?;
        let family = fluid.to_flowing().id;
        let expected = world.get_block_state_id_if_loaded(pos)?;
        let (resident, state) = Fluid::fluid_state_of(expected);
        // The resident must be a liquid block, not a waterlogged solid.
        (resident.to_flowing().id == family
            && !state.is_empty
            && state.block_state_id.to_block().id == expected.to_block().id)
            .then(|| Self {
                pos,
                expected,
                family,
                source: state.is_source,
                hooks,
                has_rules: (hooks.has_rules)(family),
            })
    }

    pub(super) fn react_with(&self, world: &Arc<World>, neighbor: &BlockPos) -> bool {
        if !self.has_rules {
            return false;
        }
        let Some(state) = world.get_block_state_id_if_loaded(neighbor) else {
            return false;
        };
        let other = Fluid::of_block_state(state).to_flowing().id;
        let Some(product) = (self.hooks.product)(self.family, other, self.source) else {
            return false;
        };
        if world
            .set_block_state_if(self.pos, product, BlockFlags::NOTIFY_ALL, |current| {
                current == self.expected
            })
            .is_none()
        {
            return false;
        }
        world.sync_world_event(WorldEvent::LavaFizz, *self.pos, 0);
        true
    }

    pub(super) fn react(&self, world: &Arc<World>) -> bool {
        self.has_rules
            && BlockDirection::all().into_iter().any(|direction| {
                direction != BlockDirection::Down
                    && self.react_with(world, &self.pos.offset(direction.to_offset()))
            })
    }

    pub(super) fn after_update(&self, world: &Arc<World>) {
        (self.hooks.after_update)(world, *self.pos, self.family);
    }
}
