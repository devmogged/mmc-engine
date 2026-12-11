use pumpkin_data::Block;
use pumpkin_data::fluid::Fluid;
use pumpkin_data::tag::{Tag, Taggable};
use pumpkin_util::math::position::BlockPos;

use super::super::BrainTick;
use super::super::memory::{MemoryStatus, types};
use super::{OneShot, utils};
use crate::world::World;

const SEARCH_INTERVAL: i64 = 40;
const RETRY_DELAY: i64 = 20 + 2;
const TOO_CLOSE_DISTANCE: f64 = 1.5;
const CLOSE_ENOUGH_DISTANCE: i32 = 0;

fn fluid_type_at(world: &World, pos: &BlockPos) -> &'static Fluid {
    let (family, state) = world.get_fluid_and_fluid_state(pos);
    if family.matches_type(&Fluid::WATER) {
        if state.is_still {
            &Fluid::WATER
        } else {
            &Fluid::FLOWING_WATER
        }
    } else if family.matches_type(&Fluid::LAVA) {
        if state.is_still {
            &Fluid::LAVA
        } else {
            &Fluid::FLOWING_LAVA
        }
    } else {
        &Fluid::EMPTY
    }
}

fn find_liquid(
    tick: &BrainTick<'_>,
    origin: BlockPos,
    range: i32,
    fluid_tag: &'static Tag,
) -> Option<BlockPos> {
    let world = tick.world;
    let position = tick.mob.get_entity().pos.load();
    let mut covered = None;
    for pos in BlockPos::iterate_outwards(origin, range, range, range) {
        let (block, _) = world.get_block_and_state_id(&pos);
        let is_liquid_block = block == &Block::WATER || block == &Block::LAVA;
        if (pos.0.x == origin.0.x && pos.0.z == origin.0.z)
            || !is_liquid_block
            || !fluid_type_at(world, &pos).has_tag(fluid_tag)
        {
            continue;
        }
        if world.get_block_state(&pos.up()).is_air() {
            return Some(pos);
        }
        if covered.is_none()
            && pos.dist_to_center_sqr(position.x, position.y, position.z)
                >= TOO_CLOSE_DISTANCE * TOO_CLOSE_DISTANCE
        {
            covered = Some(pos);
        }
    }
    covered
}

#[must_use]
pub fn create(range: i32, speed_modifier: f32, fluid_tag: &'static Tag) -> OneShot {
    let mut next_ok_start_time = 0i64;
    OneShot::new(
        "TryFindLiquid",
        vec![
            (types::ATTACK_TARGET.id(), MemoryStatus::ValueAbsent),
            (types::WALK_TARGET.id(), MemoryStatus::ValueAbsent),
            (types::LOOK_TARGET.id(), MemoryStatus::Registered),
        ],
        move |tick| {
            let origin = tick.mob.get_entity().block_pos.load();
            if fluid_type_at(tick.world, &origin).has_tag(fluid_tag) {
                return false;
            }
            if tick.time < next_ok_start_time {
                next_ok_start_time = tick.time + RETRY_DELAY;
                return true;
            }
            if let Some(liquid) = find_liquid(tick, origin, range, fluid_tag) {
                utils::set_walk_and_look_target_memories_to_block(
                    tick.state,
                    liquid,
                    speed_modifier,
                    CLOSE_ENOUGH_DISTANCE,
                );
            }
            next_ok_start_time = tick.time + SEARCH_INTERVAL;
            true
        },
    )
}
