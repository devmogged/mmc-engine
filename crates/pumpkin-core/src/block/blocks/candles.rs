use std::sync::Arc;

use pumpkin_data::{
    Block, BlockDirection, BlockStateId, Property, PropertyKey,
    entity::EntityPose,
    fluid::Fluid,
    game_event::GameEvent,
    particle::Particle,
    sound::{Sound, SoundCategory},
    tag::{self, Taggable},
};
use pumpkin_macros::pumpkin_block_from_tag;
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::BlockAccessor;
use pumpkin_world::world::BlockFlags;

use crate::{
    block::{
        BlockBehaviour, BlockIsReplacing, CanPlaceAtArgs, CanUpdateAtArgs, ExplodeArgs,
        GetStateForNeighborUpdateArgs, OnPlaceArgs, OnProjectileHitArgs, UseWithItemArgs,
        can_support_center, registry::BlockActionResult,
    },
    entity::EntityBase,
    world::World,
};

#[pumpkin_block_from_tag("minecraft:candles")]
pub struct CandleBlock;

impl CandleBlock {
    /// Shared by native candles and content blocks in the candles tag.
    pub fn extinguish(world: &Arc<World>, pos: &BlockPos) -> bool {
        let (block, state) = world.get_block_and_state(pos);
        let Some(next) = extinguished_state(block, state.id) else {
            return false;
        };
        world.set_block_state(pos, next, BlockFlags::NOTIFY_ALL);
        Self::extinguish_effects(world, pos, block, state.id);
        true
    }

    /// Effects shared with bucket waterlogging, which changes both properties at once.
    pub fn extinguish_effects(world: &World, pos: &BlockPos, block: &Block, state: BlockStateId) {
        if let Some(Property::Candles(count)) = block.get_property(state, PropertyKey::Candles) {
            world.spawn_particles(
                Particle::Smoke,
                pos.to_centered_f64(),
                u32::from(count),
                Vector3::new(0.1, 0.05, 0.1),
                0.01,
            );
        }
        world.play_sound(
            Sound::BlockCandleExtinguish,
            SoundCategory::Blocks,
            &pos.to_centered_f64(),
        );
        world.emit_game_event(GameEvent::BlockChange.name(), pos.to_centered_f64());
    }
}

fn extinguished_state(block: &Block, state: BlockStateId) -> Option<BlockStateId> {
    if !block.has_tag(&tag::Block::MINECRAFT_CANDLES)
        || block.get_property(state, PropertyKey::Lit) != Some(Property::Lit(true))
    {
        return None;
    }
    block.with_property(state, Property::Lit(false))
}

impl BlockBehaviour for CandleBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        if let BlockIsReplacing::Itself(state_id) = args.replacing {
            if let Some(Property::Candles(count)) =
                args.block.get_property(state_id, PropertyKey::Candles)
                && count < 4
            {
                return args
                    .block
                    .with_property(state_id, Property::Candles(count + 1))
                    .unwrap_or(state_id);
            }
            return state_id;
        }

        let default = args.block.default_state.id;
        args.block
            .with_property(
                default,
                Property::Waterlogged(args.replacing.water_source()),
            )
            .unwrap_or(default)
    }

    fn use_with_item(&self, args: UseWithItemArgs<'_>) -> BlockActionResult {
        if args.item_stack.is_empty()
            && args.player.may_build()
            && Self::extinguish(args.world, args.position)
        {
            return BlockActionResult::Success;
        }

        BlockActionResult::PassToDefaultBlockAction
    }

    fn on_projectile_hit(&self, args: OnProjectileHitArgs<'_>) {
        if args.projectile.get_entity().is_on_fire()
            && !args.state.id.is_waterlogged()
            && args.block.get_property(args.state.id, PropertyKey::Lit)
                == Some(Property::Lit(false))
            && let Some(next) = args.block.with_property(args.state.id, Property::Lit(true))
        {
            args.world
                .set_block_state(args.position, next, BlockFlags::NOTIFY_ALL);
        }
    }

    fn explode(&self, args: ExplodeArgs<'_>) {
        if !args.explosion.can_trigger_blocks(args.world) {
            return;
        }
        let current_block = args.world.get_block(args.position);
        if current_block != args.block {
            return;
        }
        Self::extinguish(args.world, args.position);
    }

    fn can_place_at(&self, args: CanPlaceAtArgs<'_>) -> bool {
        can_place_at(args.block_accessor, args.position)
    }

    fn can_update_at(&self, args: CanUpdateAtArgs<'_>) -> bool {
        let b = BlockAccessor::get_block(args.world, args.position);
        args.player.get_entity().pose.load() != EntityPose::Crouching
            && args.block.id == b.id
            && matches!(args.block.get_property(args.state_id, PropertyKey::Candles),
                Some(Property::Candles(count)) if count < 4)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        if args.state_id.is_waterlogged() {
            args.world.schedule_fluid_tick(
                &Fluid::WATER,
                *args.position,
                pumpkin_data::fluid::Fluid::WATER.flow.tick_delay,
                TickPriority::Normal,
            );
        }
        args.state_id
    }
}

fn can_place_at(block_accessor: &dyn BlockAccessor, position: &BlockPos) -> bool {
    can_support_center(block_accessor, &position.down(), BlockDirection::Up)
}
