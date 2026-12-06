use crate::block::{OnNeighborUpdateArgs, OnPlaceArgs, OnScheduledTickArgs};
use pumpkin_data::{BlockStateId, Property, PropertyKey};
use pumpkin_macros::pumpkin_block;
use pumpkin_world::{tick::TickPriority, world::BlockFlags};

use crate::block::BlockBehaviour;

use super::block_receives_redstone_power;

#[pumpkin_block("minecraft:redstone_lamp")]
pub struct RedstoneLamp;

impl BlockBehaviour for RedstoneLamp {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let default = args.block.default_state.id;
        let powered = block_receives_redstone_power(args.world, args.position);
        args.block
            .with_property(default, Property::Lit(powered))
            .unwrap_or(default)
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        let state = args.world.get_block_state_id(args.position);
        let Some(Property::Lit(lit)) = args.block.get_property(state, PropertyKey::Lit) else {
            return;
        };
        if lit == block_receives_redstone_power(args.world, args.position) {
            return;
        }
        if lit {
            args.world
                .schedule_block_tick(args.block, *args.position, 4, TickPriority::Normal);
        } else if let Some(next) = args.block.with_property(state, Property::Lit(true)) {
            args.world
                .set_block_state(args.position, next, BlockFlags::NOTIFY_LISTENERS);
        }
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        let (block, state) = args.world.get_block_and_state_id(args.position);
        if block.get_property(state, PropertyKey::Lit) == Some(Property::Lit(true))
            && !block_receives_redstone_power(args.world, args.position)
            && let Some(next) = block.with_property(state, Property::Lit(false))
        {
            args.world
                .set_block_state(args.position, next, BlockFlags::NOTIFY_LISTENERS);
        }
    }
}
