use std::sync::Arc;

use pumpkin_data::{
    BlockDirection, BlockStateId, HorizontalFacingExt,
    fluid::Fluid,
    tag::{self, Taggable},
};
use pumpkin_util::math::{
    position::{BlockPos, OutwardIterator},
    vector2::Vector2,
};
use pumpkin_world::chunk::palette::BlockPalette;

use super::super::BrainTick;
use super::super::memory::{
    MemoryModuleId, MemoryStatus,
    position_tracker::{BlockPosTracker, PositionTracker},
    types,
    walk_target::WalkTarget,
};
use super::OneShot;

const COOLDOWN_TICKS: i64 = 60;
const NEAR_LIQUID_COOLDOWN_TICKS: i64 = 40;

fn conditions() -> Vec<(MemoryModuleId, MemoryStatus)> {
    vec![
        (types::ATTACK_TARGET.id(), MemoryStatus::ValueAbsent),
        (types::WALK_TARGET.id(), MemoryStatus::ValueAbsent),
        (types::LOOK_TARGET.id(), MemoryStatus::Registered),
    ]
}

/// Positions around `center` in Manhattan order, skipping its own column.
fn candidates(center: BlockPos, range: i32) -> impl Iterator<Item = BlockPos> {
    OutwardIterator::new(center, range, range, range)
        .filter(move |pos| pos.0.x != center.0.x || pos.0.z != center.0.z)
}

#[inline]
fn state_has_no_collision(state_id: BlockStateId) -> bool {
    state_id == BlockStateId::AIR
        || state_id
            .to_state()
            .get_block_collision_shapes()
            .next()
            .is_none()
}

#[inline]
fn section_state_id(sections: &[BlockPalette], min_y: i32, pos: &BlockPos) -> BlockStateId {
    if pos.0.y < min_y {
        return BlockStateId::AIR;
    }
    let rel_y = (pos.0.y - min_y) as usize;
    let Some(palette) = sections.get(rel_y >> 4) else {
        return BlockStateId::AIR;
    };
    palette.get((pos.0.x & 15) as usize, rel_y & 15, (pos.0.z & 15) as usize)
}

fn find_candidate_with_block_reader(
    world: &crate::world::World,
    body_pos: BlockPos,
    range: i32,
    extra_horizontal_margin: i32,
    mut predicate: impl FnMut(&BlockPos, &mut dyn FnMut(&BlockPos) -> BlockStateId) -> bool,
) -> Option<BlockPos> {
    let span = range + extra_horizontal_margin;
    let min_cx = (body_pos.0.x - span) >> 4;
    let max_cx = (body_pos.0.x + span) >> 4;
    let min_cz = (body_pos.0.z - span) >> 4;
    let max_cz = (body_pos.0.z + span) >> 4;

    if max_cx - min_cx <= 1 && max_cz - min_cz <= 1 {
        let coords = [
            Some((min_cx, min_cz)),
            (max_cz > min_cz).then_some((min_cx, max_cz)),
            (max_cx > min_cx).then_some((max_cx, min_cz)),
            (max_cx > min_cx && max_cz > min_cz).then_some((max_cx, max_cz)),
        ];
        let chunks = coords.map(|coord| {
            coord.and_then(|(cx, cz)| {
                world
                    .level
                    .loaded_chunks
                    .get(&Vector2::new(cx, cz))
                    .map(|c| c.value().clone())
            })
        });
        let guards = chunks.each_ref().map(|chunk| {
            chunk.as_ref().map(|c| {
                (
                    c.section
                        .block_sections
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                    c.section.min_y,
                )
            })
        });
        let mut reader = |pos: &BlockPos| -> BlockStateId {
            let slot = (((pos.0.x >> 4) - min_cx) * 2 + ((pos.0.z >> 4) - min_cz)) as usize;
            if let Some((sections, min_y)) = guards[slot].as_ref() {
                section_state_id(sections, *min_y, pos)
            } else {
                BlockStateId::AIR
            }
        };
        return candidates(body_pos, range).find(|pos| predicate(pos, &mut reader));
    }

    let mut reader = |pos: &BlockPos| world.get_block_state_id(pos);
    candidates(body_pos, range).find(|pos| predicate(pos, &mut reader))
}

fn set_targets(tick: &mut BrainTick<'_>, pos: BlockPos, speed_modifier: f32, close_enough: i32) {
    let tracker: Arc<dyn PositionTracker> = Arc::new(BlockPosTracker::new(pos));
    tick.state.set(types::LOOK_TARGET, tracker.clone());
    tick.state.set(
        types::WALK_TARGET,
        WalkTarget::new(tracker, speed_modifier, close_enough),
    );
}

/// Walks a mob standing in water to a dry spot it can stand on.
#[must_use]
pub fn create(range: i32, speed_modifier: f32) -> OneShot {
    let mut next_ok_start_time = 0;
    OneShot::new("TryFindLand", conditions(), move |tick| {
        let body_pos = tick.mob.get_entity().block_pos.load();
        if !tick
            .world
            .fluid_state_has_tag(&body_pos, &tag::Fluid::MINECRAFT_WATER)
        {
            return false;
        }
        if tick.time < next_ok_start_time {
            next_ok_start_time = tick.time + COOLDOWN_TICKS;
            return true;
        }
        let found =
            find_candidate_with_block_reader(tick.world, body_pos, range, 0, |pos, read| {
                let state_id = read(pos);
                if state_id != BlockStateId::AIR
                    && (Fluid::of_block_state(state_id).id != Fluid::EMPTY.id
                        || !state_has_no_collision(state_id))
                {
                    return false;
                }
                let below_id = read(&pos.down());
                below_id != BlockStateId::AIR
                    && below_id.to_state().is_side_solid(BlockDirection::Up)
            });
        if let Some(pos) = found {
            set_targets(tick, pos, speed_modifier, 1);
        }
        next_ok_start_time = tick.time + COOLDOWN_TICKS;
        true
    })
}

/// Walks a mob on land to a spot next to an open `fluid_tag` surface.
#[must_use]
pub fn create_near_liquid(
    range: i32,
    speed_modifier: f32,
    fluid_tag: &'static tag::Tag,
) -> OneShot {
    let mut next_ok_start_time = 0;
    OneShot::new("TryFindLandNearLiquid", conditions(), move |tick| {
        let body_pos = tick.mob.get_entity().block_pos.load();
        if tick.world.fluid_state_has_tag(&body_pos, fluid_tag) {
            return false;
        }
        if tick.time < next_ok_start_time {
            next_ok_start_time = tick.time + NEAR_LIQUID_COOLDOWN_TICKS;
            return true;
        }
        let found =
            find_candidate_with_block_reader(tick.world, body_pos, range, 1, |pos, read| {
                if !state_has_no_collision(read(pos)) || state_has_no_collision(read(&pos.down())) {
                    return false;
                }
                BlockDirection::horizontal_worldgen().iter().any(|facing| {
                    let side = pos.offset(facing.to_block_direction().to_offset());
                    let side_id = read(&side);
                    if side_id != BlockStateId::AIR && !side_id.to_state().is_air() {
                        return false;
                    }
                    let side_below_id = read(&side.down());
                    side_below_id != BlockStateId::AIR && {
                        let (fluid, state) = Fluid::fluid_state_of(side_below_id);
                        let fluid = if !state.is_source {
                            fluid
                        } else if fluid.matches_type(&Fluid::WATER) {
                            &Fluid::WATER
                        } else if fluid.matches_type(&Fluid::LAVA) {
                            &Fluid::LAVA
                        } else {
                            fluid
                        };
                        fluid.has_tag(fluid_tag)
                    }
                })
            });
        if let Some(pos) = found {
            set_targets(tick, pos, speed_modifier, 0);
        }
        next_ok_start_time = tick.time + NEAR_LIQUID_COOLDOWN_TICKS;
        true
    })
}
