use std::sync::Arc;

use crate::block::blocks::redstone::block_receives_redstone_power;
use crate::block::registry::BlockActionResult;
use crate::block::{
    BlockBehaviour, ExplodeArgs, GetStateForNeighborUpdateArgs, NormalUseArgs,
    OnNeighborUpdateArgs, OnPlaceArgs, PathComputationType,
};
use crate::entity::EntityBase;
use crate::entity::player::Player;
use crate::world::World;
use pumpkin_data::block_properties::{BlockProperties, HorizontalFacing};
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tag;
use pumpkin_data::tag::Taggable;
use pumpkin_data::{Block, BlockState, BlockStateId, content::physical_state};
use pumpkin_macros::pumpkin_block_from_tag;
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::world::BlockFlags;

type FenceGateProperties = pumpkin_data::block_properties::OakFenceGateLikeProperties;

/// Whether a block uses the native fence gate state layout.
#[must_use]
pub fn has_gate_properties(block: &Block) -> bool {
    FenceGateProperties::handles_block_id(physical_state(block.default_state.id).to_block().id)
}

pub(super) fn gate_properties(state: BlockStateId) -> FenceGateProperties {
    FenceGateProperties::from_state_id(physical_state(state))
}

fn state_with_properties(block: &Block, properties: FenceGateProperties) -> BlockStateId {
    let template = physical_state(block.default_state.id).to_block();
    let state = properties.to_state_id(template);
    if block == template {
        state
    } else {
        block.with_properties_of(template, state)
    }
}

fn get_sound(block: &Block, open: bool) -> Sound {
    match (physical_state(block.default_state.id).to_block(), open) {
        (b, true) if b == &Block::BAMBOO_FENCE_GATE => Sound::BlockBambooWoodFenceGateOpen,
        (b, false) if b == &Block::BAMBOO_FENCE_GATE => Sound::BlockBambooWoodFenceGateClose,
        (b, true) if b == &Block::CHERRY_FENCE_GATE => Sound::BlockCherryWoodFenceGateOpen,
        (b, false) if b == &Block::CHERRY_FENCE_GATE => Sound::BlockCherryWoodFenceGateClose,
        (b, true) if b == &Block::CRIMSON_FENCE_GATE || b == &Block::WARPED_FENCE_GATE => {
            Sound::BlockNetherWoodFenceGateOpen
        }
        (b, false) if b == &Block::CRIMSON_FENCE_GATE || b == &Block::WARPED_FENCE_GATE => {
            Sound::BlockNetherWoodFenceGateClose
        }
        (_, true) => Sound::BlockFenceGateOpen,
        (_, false) => Sound::BlockFenceGateClose,
    }
}

pub fn toggle_fence_gate(
    world: &Arc<World>,
    block_pos: &BlockPos,
    player: &Player,
) -> BlockStateId {
    let (block, state) = world.get_block_and_state_id(block_pos);

    let mut fence_gate_props = gate_properties(state);
    if fence_gate_props.open {
        fence_gate_props.open = false;
    } else {
        if fence_gate_props.facing
            == player
                .living_entity
                .entity
                .get_horizontal_facing()
                .opposite()
        {
            fence_gate_props.facing = player.get_entity().get_horizontal_facing();
        }
        fence_gate_props.open = true;
    }

    let sound = get_sound(block, fence_gate_props.open);
    if has_gate_properties(state.vanilla_view().to_block()) {
        world.play_block_sound_expect(player, sound, SoundCategory::Blocks, *block_pos);
    } else {
        world.play_block_sound(sound, SoundCategory::Blocks, *block_pos);
    }

    let game_event = if fence_gate_props.open {
        pumpkin_data::game_event::GameEvent::BlockOpen
    } else {
        pumpkin_data::game_event::GameEvent::BlockClose
    };
    world.emit_game_event(game_event.name(), block_pos.to_centered_f64());

    let state = state_with_properties(block, fence_gate_props);
    world.set_block_state(block_pos, state, BlockFlags::NOTIFY_LISTENERS);
    state
}

#[pumpkin_block_from_tag("minecraft:fence_gates")]
pub struct FenceGateBlock;

impl BlockBehaviour for FenceGateBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        let mut fence_gate_props = gate_properties(args.block.default_state.id);
        fence_gate_props.facing = args.player.get_entity().get_horizontal_facing();

        let powered = block_receives_redstone_power(args.world, args.position);
        fence_gate_props.powered = powered;
        fence_gate_props.open = powered;
        fence_gate_props.in_wall = is_in_wall(args.world, args.position, fence_gate_props.facing);

        state_with_properties(args.block, fence_gate_props)
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        let mut fence_props = gate_properties(args.state_id);
        let side_offset_left = args
            .position
            .offset(fence_props.facing.rotate_clockwise().to_offset());
        let side_offset_right = args
            .position
            .offset(fence_props.facing.rotate_counter_clockwise().to_offset());
        if args.neighbor_position == &side_offset_left
            || args.neighbor_position == &side_offset_right
        {
            fence_props.in_wall = is_in_wall(args.world, args.position, fence_props.facing);
        }
        state_with_properties(args.block, fence_props)
    }

    fn normal_use(&self, args: NormalUseArgs<'_>) -> BlockActionResult {
        {
            toggle_fence_gate(args.world, args.position, args.player);

            BlockActionResult::Success
        }
    }

    fn explode(&self, args: ExplodeArgs<'_>) {
        if !args.explosion.can_trigger_blocks(args.world) {
            return;
        }
        let (block, state) = args.world.get_block_and_state_id(args.position);
        if block != args.block {
            return;
        }
        let mut props = FenceGateProperties::from_state_id(state);
        if props.powered {
            return;
        }
        props.open = !props.open;
        if args
            .world
            .set_block_state_if(
                args.position,
                props.to_state_id(block),
                BlockFlags::NOTIFY_ALL,
                |current| current == state,
            )
            .is_none()
        {
            return;
        }
        let position = args.position.to_centered_f64();
        args.world
            .play_block_toggle_sound(get_sound(block, props.open), *args.position);
        let event = if props.open {
            pumpkin_data::game_event::GameEvent::BlockOpen
        } else {
            pumpkin_data::game_event::GameEvent::BlockClose
        };
        args.world.emit_game_event(event.name(), position);
    }

    fn on_neighbor_update(&self, args: OnNeighborUpdateArgs<'_>) {
        {
            let block_state = args.world.get_block_state(args.position);
            let mut fence_gate_props = gate_properties(block_state.id);
            let powered = block_receives_redstone_power(args.world, args.position);

            if powered == fence_gate_props.powered {
                return;
            }

            let Some(powered) = crate::block::blocks::redstone::fire_block_redstone_event(
                args.world,
                *args.position,
                block_state.id,
                fence_gate_props.powered,
                powered,
            ) else {
                return;
            };
            if powered == fence_gate_props.powered {
                return;
            }

            let open_changed = powered != fence_gate_props.open;
            fence_gate_props.powered = powered;
            if open_changed {
                fence_gate_props.open = powered;
            }

            if args
                .world
                .set_block_state_if(
                    args.position,
                    fence_gate_props.to_state_id(args.block),
                    BlockFlags::NOTIFY_LISTENERS,
                    |current| current == block_state.id,
                )
                .is_none()
            {
                return;
            }

            if open_changed {
                args.world.play_block_sound(
                    get_sound(args.block, powered),
                    SoundCategory::Blocks,
                    *args.position,
                );
                let game_event = if powered {
                    pumpkin_data::game_event::GameEvent::BlockOpen
                } else {
                    pumpkin_data::game_event::GameEvent::BlockClose
                };
                args.world
                    .emit_game_event(game_event.name(), args.position.to_centered_f64());
            }
        }
    }

    fn is_pathfindable(&self, state: &BlockState, computation_type: PathComputationType) -> bool {
        match computation_type {
            PathComputationType::Land | PathComputationType::Air => gate_properties(state.id).open,
            PathComputationType::Water => false,
        }
    }
}

fn is_in_wall(world: &World, pos: &BlockPos, facing: HorizontalFacing) -> bool {
    let side_offset_left = pos.offset(facing.rotate_clockwise().to_offset());
    let side_offset_right = pos.offset(facing.rotate_counter_clockwise().to_offset());

    world
        .get_block(&side_offset_left)
        .has_tag(&tag::Block::MINECRAFT_WALLS)
        || world
            .get_block(&side_offset_right)
            .has_tag(&tag::Block::MINECRAFT_WALLS)
}
