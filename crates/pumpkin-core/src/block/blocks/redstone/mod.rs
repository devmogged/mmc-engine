use pumpkin_data::{
    Block, BlockDirection, BlockState, FacingExt, HorizontalFacingExt,
    block_properties::{
        FurnaceLikeProperties, ObserverLikeProperties, RedstoneOreLikeProperties,
        RedstoneWireLikeProperties, RepeaterLikeProperties,
    },
};
use pumpkin_util::math::position::BlockPos;

use crate::world::World;

pub mod bell;
pub mod buttons;
pub mod comparator;
pub mod copper_bulb;
pub mod crafter;
pub mod daylight_detector;
pub mod dropper;
pub mod lever;
pub mod lightning_rod;
pub mod observer;
pub mod pressure_plate;
pub mod rails;
pub mod redstone_block;
pub mod redstone_lamp;
pub mod redstone_ore;
pub mod redstone_torch;
pub mod redstone_wire;
pub mod repeater;
pub mod sculk_sensor;
pub mod target_block;
pub mod tripwire;
pub mod tripwire_hook;

// abstract
pub mod abstract_redstone_gate;
pub mod dispenser;

/// Strongest redstone signal (`Redstone.SIGNAL_MAX`).
pub const SIGNAL_MAX: u8 = 15;

pub fn is_emitting_redstone_power(
    block: &Block,
    state: &BlockState,
    world: &World,
    pos: &BlockPos,
    facing: BlockDirection,
) -> bool {
    if state.is_air() {
        return false;
    }
    // Check local weak power (1 cheap check) before scanning 6 neighbors for strong power.
    if get_weak_power(block, state, world, pos, facing, true) > 0 {
        return true;
    }
    state.is_solid_block() && has_strong_power(world, pos, true)
}

pub fn get_redstone_power(
    block: &Block,
    state: &BlockState,
    world: &World,
    pos: &BlockPos,
    facing: BlockDirection,
) -> u8 {
    if state.is_air() {
        return 0;
    }
    let weak = get_weak_power(block, state, world, pos, facing, true);
    if weak >= SIGNAL_MAX || !state.is_solid_block() {
        return weak;
    }
    std::cmp::max(weak, get_max_strong_power(world, pos, true))
}

pub fn get_redstone_power_no_dust(
    block: &Block,
    state: &BlockState,
    world: &World,
    pos: BlockPos,
    facing: BlockDirection,
) -> u8 {
    get_redstone_power_no_dust_inner(block, state, world, pos, facing, None)
}

/// Like [`get_redstone_power_no_dust`], when `pos` is a neighbor of a `REDSTONE_WIRE`
/// reached in direction `facing`, so the wire itself at `pos.offset(facing.opposite())`
/// cannot contribute strong power (`dust_power == false`) and can be skipped.
pub(crate) fn get_redstone_power_no_dust_from_wire(
    block: &Block,
    state: &BlockState,
    world: &World,
    pos: BlockPos,
    facing: BlockDirection,
) -> u8 {
    get_redstone_power_no_dust_inner(block, state, world, pos, facing, Some(facing.opposite()))
}

fn get_redstone_power_no_dust_inner(
    block: &Block,
    state: &BlockState,
    world: &World,
    pos: BlockPos,
    facing: BlockDirection,
    skip_strong_side: Option<BlockDirection>,
) -> u8 {
    if state.is_air() {
        return 0;
    }
    let weak = get_weak_power(block, state, world, &pos, facing, false);
    if weak >= SIGNAL_MAX || !state.is_solid_block() {
        return weak;
    }
    std::cmp::max(
        weak,
        get_max_strong_power_except(world, &pos, false, skip_strong_side),
    )
}

fn has_strong_power(world: &World, pos: &BlockPos, dust_power: bool) -> bool {
    if let Some(ids) = world.get_cardinal_neighbor_state_ids(pos) {
        for (i, side) in BlockDirection::all().iter().enumerate() {
            let id = ids[i];
            let state = id.to_state();
            if state.is_air() {
                continue;
            }
            let block = Block::from_state_id(id);
            let side_pos = pos.offset(side.to_offset());
            if get_strong_power(block, state, world, &side_pos, *side, dust_power) > 0 {
                return true;
            }
        }
        return false;
    }
    for side in BlockDirection::all() {
        let side_pos = pos.offset(side.to_offset());
        let (block, state) = world.get_block_and_state(&side_pos);
        if get_strong_power(block, state, world, &side_pos, side, dust_power) > 0 {
            return true;
        }
    }
    false
}

pub fn get_max_strong_power(world: &World, pos: &BlockPos, dust_power: bool) -> u8 {
    get_max_strong_power_except(world, pos, dust_power, None)
}

fn get_max_strong_power_except(
    world: &World,
    pos: &BlockPos,
    dust_power: bool,
    except: Option<BlockDirection>,
) -> u8 {
    let mut max_power = 0;
    if let Some(ids) = world.get_cardinal_neighbor_state_ids(pos) {
        for (i, side) in BlockDirection::all().iter().enumerate() {
            if except == Some(*side) {
                continue;
            }
            let id = ids[i];
            let state = id.to_state();
            if state.is_air() {
                continue;
            }
            let block = Block::from_state_id(id);
            let side_pos = pos.offset(side.to_offset());
            max_power = max_power.max(get_strong_power(
                block, state, world, &side_pos, *side, dust_power,
            ));
            if max_power >= SIGNAL_MAX {
                return SIGNAL_MAX;
            }
        }
        return max_power;
    }
    for side in BlockDirection::all() {
        if except == Some(side) {
            continue;
        }
        let side_pos = pos.offset(side.to_offset());
        let (block, state) = world.get_block_and_state(&side_pos);
        max_power = max_power.max(get_strong_power(
            block, state, world, &side_pos, side, dust_power,
        ));
        if max_power >= SIGNAL_MAX {
            return SIGNAL_MAX;
        }
    }
    max_power
}

pub fn get_max_weak_power(world: &World, pos: &BlockPos, dust_power: bool) -> u8 {
    let mut max_power = 0;
    if let Some(ids) = world.get_cardinal_neighbor_state_ids(pos) {
        for (i, side) in BlockDirection::all().iter().enumerate() {
            let id = ids[i];
            let state = id.to_state();
            if state.is_air() {
                continue;
            }
            let block = Block::from_state_id(id);
            let side_pos = pos.offset(side.to_offset());
            max_power = max_power.max(get_weak_power(
                block, state, world, &side_pos, *side, dust_power,
            ));
            if max_power >= SIGNAL_MAX {
                return SIGNAL_MAX;
            }
        }
        return max_power;
    }
    for side in BlockDirection::all() {
        let side_pos = pos.offset(side.to_offset());
        let (block, state) = world.get_block_and_state(&side_pos);
        max_power = max_power.max(get_weak_power(
            block, state, world, &side_pos, side, dust_power,
        ));
        if max_power >= SIGNAL_MAX {
            return SIGNAL_MAX;
        }
    }
    max_power
}

fn get_weak_power(
    block: &Block,
    state: &BlockState,
    world: &World,
    pos: &BlockPos,
    side: BlockDirection,
    dust_power: bool,
) -> u8 {
    if state.is_air() || (!dust_power && block == &Block::REDSTONE_WIRE) {
        return 0;
    }
    if block == &Block::REDSTONE_BLOCK {
        return SIGNAL_MAX;
    }
    if block == &Block::REPEATER {
        let props = RepeaterLikeProperties::from_state_id(state.id);
        return if props.powered && props.facing.to_block_direction() == side {
            SIGNAL_MAX
        } else {
            0
        };
    }
    if block == &Block::OBSERVER {
        let props = ObserverLikeProperties::from_state_id(state.id);
        return if props.powered && props.facing.to_block_direction() == side {
            SIGNAL_MAX
        } else {
            0
        };
    }
    if block == &Block::REDSTONE_TORCH {
        let props = RedstoneOreLikeProperties::from_state_id(state.id);
        return if props.lit && side != BlockDirection::Up {
            SIGNAL_MAX
        } else {
            0
        };
    }
    if block == &Block::REDSTONE_WALL_TORCH {
        let props = FurnaceLikeProperties::from_state_id(state.id);
        return if props.lit && side != props.facing.to_block_direction() {
            SIGNAL_MAX
        } else {
            0
        };
    }
    world
        .block_registry
        .get_weak_redstone_power(block, world, pos, state, side)
}

fn get_strong_power(
    block: &Block,
    state: &BlockState,
    world: &World,
    pos: &BlockPos,
    side: BlockDirection,
    dust_power: bool,
) -> u8 {
    if state.is_air()
        || block == &Block::REDSTONE_BLOCK
        || (!dust_power && block == &Block::REDSTONE_WIRE)
    {
        return 0;
    }
    if block == &Block::REPEATER {
        let props = RepeaterLikeProperties::from_state_id(state.id);
        return if props.powered && props.facing.to_block_direction() == side {
            SIGNAL_MAX
        } else {
            0
        };
    }
    if block == &Block::OBSERVER {
        let props = ObserverLikeProperties::from_state_id(state.id);
        return if props.powered && props.facing.to_block_direction() == side {
            SIGNAL_MAX
        } else {
            0
        };
    }
    if block == &Block::REDSTONE_TORCH {
        if side != BlockDirection::Down {
            return 0;
        }
        return if RedstoneOreLikeProperties::from_state_id(state.id).lit {
            SIGNAL_MAX
        } else {
            0
        };
    }
    if block == &Block::REDSTONE_WALL_TORCH {
        if side != BlockDirection::Down {
            return 0;
        }
        return if FurnaceLikeProperties::from_state_id(state.id).lit {
            SIGNAL_MAX
        } else {
            0
        };
    }
    world
        .block_registry
        .get_strong_redstone_power(block, world, pos, state, side)
}

pub fn block_receives_redstone_power(world: &World, pos: &BlockPos) -> bool {
    for facing in BlockDirection::all() {
        let neighbor_pos = pos.offset(facing.to_offset());
        let (block, state) = world.get_block_and_state(&neighbor_pos);
        if is_emitting_redstone_power(block, state, world, &neighbor_pos, facing) {
            return true;
        }
    }
    false
}

#[must_use]
pub fn is_diode(block: &Block) -> bool {
    block == &Block::REPEATER || block == &Block::COMPARATOR
}

pub fn diode_get_input_strength(world: &World, pos: &BlockPos, facing: BlockDirection) -> u8 {
    let input_pos = pos.offset(facing.to_offset());
    let (input_block, input_state) = world.get_block_and_state(&input_pos);
    let power: u8 = get_redstone_power(input_block, input_state, world, &input_pos, facing);
    if power >= 15 {
        return power;
    }
    power.max(if input_block == &Block::REDSTONE_WIRE {
        RedstoneWireLikeProperties::from_state_id(input_state.id).power
    } else {
        0
    })
}
