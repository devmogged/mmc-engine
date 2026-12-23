use std::sync::{
    Arc,
    atomic::{AtomicI32, Ordering},
};

use crate::block::entities::calibrated_sculk_sensor::CalibratedSculkSensorBlockEntity;
use crate::block::entities::sculk_sensor::SculkSensorBlockEntity;
use crate::block::{
    BlockBehaviour, BlockMetadata, EmitsRedstonePowerArgs, GetComparatorOutputArgs,
    GetRedstonePowerArgs, GetStateForNeighborUpdateArgs, OnPlaceArgs, OnScheduledTickArgs,
    OnStateReplacedArgs, PathComputationType, PlacedArgs,
};
use crate::world::{
    World,
    game_event::{GameEventContext, vibration::VibrationInfo},
};
use pumpkin_data::block_properties::{
    CalibratedSculkSensorLikeProperties, HorizontalFacing, SculkSensorLikeProperties,
    SculkSensorPhase,
};
use pumpkin_data::fluid::Fluid;
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tag::{self, Taggable};
use pumpkin_data::{Block, BlockDirection, BlockId, BlockState, BlockStateId};
use pumpkin_util::math::position::BlockPos;
use pumpkin_world::tick::TickPriority;
use pumpkin_world::world::BlockFlags;

pub struct SculkSensorBlock;

impl BlockMetadata for SculkSensorBlock {
    fn ids() -> Box<[BlockId]> {
        [BlockId::SCULK_SENSOR, BlockId::CALIBRATED_SCULK_SENSOR].into()
    }
}

const fn horizontal_facing_to_dir(facing: HorizontalFacing) -> BlockDirection {
    match facing {
        HorizontalFacing::North => BlockDirection::North,
        HorizontalFacing::South => BlockDirection::South,
        HorizontalFacing::West => BlockDirection::West,
        HorizontalFacing::East => BlockDirection::East,
    }
}

/// Vanilla `SculkSensorBlock.updateNeighbours`: notifies both the sensor's own cell
/// and the cell below it, which receives strong direct power downwards.
fn update_neighbors(world: &Arc<World>, pos: &BlockPos) {
    world.update_neighbors(pos, None);
    world.update_neighbors(&pos.down(), None);
}

/// Both sensor variants carry the same phase property under different types.
fn sculk_sensor_phase(block: &Block, state_id: BlockStateId) -> SculkSensorPhase {
    if block.id == BlockId::CALIBRATED_SCULK_SENSOR {
        CalibratedSculkSensorLikeProperties::from_state_id(state_id).sculk_sensor_phase
    } else {
        SculkSensorLikeProperties::from_state_id(state_id).sculk_sensor_phase
    }
}

fn get_calibrated_sculk_sensor_input_strength(
    world: &World,
    pos: &BlockPos,
    facing: HorizontalFacing,
) -> u8 {
    let input_dir = horizontal_facing_to_dir(facing).opposite();
    let neighbor_pos = pos.offset(input_dir.to_offset());
    let (neighbor_block, neighbor_state) = world.get_block_and_state(&neighbor_pos);
    super::get_redstone_power(
        neighbor_block,
        neighbor_state,
        world,
        &neighbor_pos,
        input_dir,
    )
}

impl SculkSensorBlock {
    pub(crate) fn can_schedule_vibration(world: &World, pos: &BlockPos, frequency: u8) -> bool {
        let (block, state) = world.get_block_and_state(pos);
        match block.id {
            BlockId::SCULK_SENSOR => {
                sculk_sensor_phase(block, state.id) == SculkSensorPhase::Inactive
            }
            BlockId::CALIBRATED_SCULK_SENSOR => {
                let props = CalibratedSculkSensorLikeProperties::from_state_id(state.id);
                if props.sculk_sensor_phase != SculkSensorPhase::Inactive {
                    return false;
                }
                let input = get_calibrated_sculk_sensor_input_strength(world, pos, props.facing);
                input == 0 || input == frequency
            }
            _ => false,
        }
    }

    pub(crate) fn receive_vibration(
        world: &Arc<World>,
        pos: &BlockPos,
        last_frequency: &AtomicI32,
        power: u8,
        pulse: &VibrationInfo,
    ) {
        // A live pulse does not recheck the calibration side: the original filter
        // takes effect at selection, not after the wave has reached this block.
        let (block, state) = world.get_block_and_state(pos);
        let (next, waterlogged, active_ticks) = match block.id {
            BlockId::SCULK_SENSOR => {
                let mut props = SculkSensorLikeProperties::from_state_id(state.id);
                if props.sculk_sensor_phase != SculkSensorPhase::Inactive {
                    return;
                }
                props.sculk_sensor_phase = SculkSensorPhase::Active;
                props.power = power;
                (props.to_state_id(block), props.waterlogged, 30)
            }
            BlockId::CALIBRATED_SCULK_SENSOR => {
                let mut props = CalibratedSculkSensorLikeProperties::from_state_id(state.id);
                if props.sculk_sensor_phase != SculkSensorPhase::Inactive {
                    return;
                }
                props.sculk_sensor_phase = SculkSensorPhase::Active;
                props.power = power;
                (props.to_state_id(block), props.waterlogged, 10)
            }
            _ => return,
        };
        let frequency = pulse.event.vibration_frequency();
        last_frequency.store(i32::from(frequency), Ordering::Relaxed);
        world.set_block_state(pos, next, BlockFlags::NOTIFY_ALL);
        world.schedule_block_tick(block, *pos, active_ticks, TickPriority::Normal);
        update_neighbors(world, pos);
        let source = pulse.source.and_then(|uuid| world.get_entity_by_uuid(uuid));
        let context = GameEventContext {
            source_entity: source.as_deref(),
        };
        resonate(world, *pos, frequency, &context);
        world.emit_game_event_with_context(
            GameEvent::SculkSensorTendrilsClicking.name(),
            pos.to_centered_f64(),
            &context,
        );
        if !waterlogged {
            let pitch = rand::random::<f32>().mul_add(0.2, 0.8);
            world.play_sound_raw(
                Sound::BlockSculkSensorClicking as u16,
                SoundCategory::Blocks,
                &pos.to_centered_f64(),
                1.0,
                pitch,
            );
        }
    }
}

fn resonate(world: &World, pos: BlockPos, frequency: u8, context: &GameEventContext<'_>) {
    const NOTES: [i8; 16] = [0, 0, 2, 4, 6, 7, 9, 10, 12, 14, 15, 18, 19, 21, 22, 24];
    let pitch = 2.0f32.powf(f32::from(NOTES[usize::from(frequency)] - 12) / 12.0);
    for direction in BlockDirection::all() {
        let adjacent = pos.offset(direction.to_offset());
        if world
            .get_block(&adjacent)
            .has_tag(&tag::Block::MINECRAFT_VIBRATION_RESONATORS)
        {
            let position = adjacent.to_centered_f64();
            world.emit_game_event_with_context(format!("resonate_{frequency}"), position, context);
            world.play_sound_raw(
                Sound::BlockAmethystBlockResonate as u16,
                SoundCategory::Blocks,
                &position,
                1.0,
                pitch,
            );
        }
    }
}

impl BlockBehaviour for SculkSensorBlock {
    fn on_place(&self, args: OnPlaceArgs<'_>) -> BlockStateId {
        if args.block.id == BlockId::CALIBRATED_SCULK_SENSOR {
            let mut props = CalibratedSculkSensorLikeProperties::default(args.block);
            props.facing = args.player.living_entity.entity.get_horizontal_facing();
            props.waterlogged = args.replacing.water_source();
            props.to_state_id(args.block)
        } else {
            let mut props = SculkSensorLikeProperties::default(args.block);
            props.waterlogged = args.replacing.water_source();
            props.to_state_id(args.block)
        }
    }

    fn get_state_for_neighbor_update(
        &self,
        args: GetStateForNeighborUpdateArgs<'_>,
    ) -> BlockStateId {
        let waterlogged = if args.block.id == BlockId::CALIBRATED_SCULK_SENSOR {
            CalibratedSculkSensorLikeProperties::from_state_id(args.state_id).waterlogged
        } else {
            SculkSensorLikeProperties::from_state_id(args.state_id).waterlogged
        };
        if waterlogged {
            args.world.schedule_fluid_tick(
                &Fluid::WATER,
                *args.position,
                pumpkin_data::fluid::Fluid::WATER.flow.tick_delay,
                TickPriority::Normal,
            );
        }
        args.state_id
    }

    fn placed(&self, args: PlacedArgs<'_>) {
        if args.block.id == BlockId::CALIBRATED_SCULK_SENSOR {
            if args.world.get_block_entity(args.position).is_none() {
                let entity = CalibratedSculkSensorBlockEntity::new(*args.position);
                args.world.add_block_entity(Arc::new(entity));
            }
            if Block::from_state_id(args.old_state_id) != args.block {
                let mut props = CalibratedSculkSensorLikeProperties::from_state_id(args.state_id);
                if (props.power > 0 || props.sculk_sensor_phase != SculkSensorPhase::Inactive)
                    && !args
                        .world
                        .is_block_tick_scheduled(args.position, args.block)
                {
                    props.power = 0;
                    props.sculk_sensor_phase = SculkSensorPhase::Inactive;
                    args.world.set_block_state(
                        args.position,
                        props.to_state_id(args.block),
                        BlockFlags::NOTIFY_LISTENERS | BlockFlags::FORCE_STATE,
                    );
                }
            }
        } else if args.block.id == BlockId::SCULK_SENSOR {
            if args.world.get_block_entity(args.position).is_none() {
                let entity = SculkSensorBlockEntity::new(*args.position);
                args.world.add_block_entity(Arc::new(entity));
            }
            if Block::from_state_id(args.old_state_id) != args.block {
                let mut props = SculkSensorLikeProperties::from_state_id(args.state_id);
                if (props.power > 0 || props.sculk_sensor_phase != SculkSensorPhase::Inactive)
                    && !args
                        .world
                        .is_block_tick_scheduled(args.position, args.block)
                {
                    props.power = 0;
                    props.sculk_sensor_phase = SculkSensorPhase::Inactive;
                    args.world.set_block_state(
                        args.position,
                        props.to_state_id(args.block),
                        BlockFlags::NOTIFY_LISTENERS | BlockFlags::FORCE_STATE,
                    );
                }
            }
        }
    }

    fn emits_redstone_power(&self, _args: EmitsRedstonePowerArgs<'_>) -> bool {
        true
    }

    fn get_weak_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        if args.block.id == BlockId::SCULK_SENSOR {
            let props = SculkSensorLikeProperties::from_state_id(args.state.id);
            if props.sculk_sensor_phase == SculkSensorPhase::Active {
                props.power
            } else {
                0
            }
        } else if args.block.id == BlockId::CALIBRATED_SCULK_SENSOR {
            let props = CalibratedSculkSensorLikeProperties::from_state_id(args.state.id);
            // Vanilla CalibratedSculkSensorBlock.getSignal: does not emit towards the calibration input face.
            if props.sculk_sensor_phase == SculkSensorPhase::Active
                && args.direction != horizontal_facing_to_dir(props.facing)
            {
                props.power
            } else {
                0
            }
        } else {
            0
        }
    }

    fn get_strong_redstone_power(&self, args: GetRedstonePowerArgs<'_>) -> u8 {
        // Vanilla SculkSensorBlock.getDirectSignal: Direction.UP ? getSignal(...) : 0
        if args.direction == BlockDirection::Up {
            self.get_weak_redstone_power(args)
        } else {
            0
        }
    }

    fn get_comparator_output(&self, args: GetComparatorOutputArgs<'_>) -> Option<u8> {
        // Vanilla reads the frequency only while the sensor is active.
        if sculk_sensor_phase(args.block, args.state.id) != SculkSensorPhase::Active {
            return Some(0);
        }

        let be = args.world.get_block_entity(args.position)?;
        if let Some(sensor_be) = be.as_any().downcast_ref::<SculkSensorBlockEntity>() {
            return Some(
                sensor_be
                    .last_vibration_frequency
                    .load(std::sync::atomic::Ordering::Relaxed) as u8,
            );
        }
        if let Some(cal_be) = be
            .as_any()
            .downcast_ref::<CalibratedSculkSensorBlockEntity>()
        {
            return Some(
                cal_be
                    .last_vibration_frequency
                    .load(std::sync::atomic::Ordering::Relaxed) as u8,
            );
        }
        None
    }

    fn on_scheduled_tick(&self, args: OnScheduledTickArgs<'_>) {
        let state = args.world.get_block_state(args.position);
        if args.block.id == BlockId::SCULK_SENSOR {
            let mut props = SculkSensorLikeProperties::from_state_id(state.id);
            match props.sculk_sensor_phase {
                SculkSensorPhase::Active => {
                    props.sculk_sensor_phase = SculkSensorPhase::Cooldown;
                    props.power = 0;
                    args.world.set_block_state(
                        args.position,
                        props.to_state_id(args.block),
                        BlockFlags::NOTIFY_ALL,
                    );
                    update_neighbors(args.world, args.position);
                    args.world.schedule_block_tick(
                        args.block,
                        *args.position,
                        10,
                        TickPriority::Normal,
                    );
                }
                SculkSensorPhase::Cooldown => {
                    props.sculk_sensor_phase = SculkSensorPhase::Inactive;
                    props.power = 0;
                    args.world.set_block_state(
                        args.position,
                        props.to_state_id(args.block),
                        BlockFlags::NOTIFY_ALL,
                    );
                    if !props.waterlogged {
                        args.world.play_block_sound(
                            Sound::BlockSculkSensorClickingStop,
                            SoundCategory::Blocks,
                            *args.position,
                        );
                    }
                }
                SculkSensorPhase::Inactive => {}
            }
        } else if args.block.id == BlockId::CALIBRATED_SCULK_SENSOR {
            let mut props = CalibratedSculkSensorLikeProperties::from_state_id(state.id);
            match props.sculk_sensor_phase {
                SculkSensorPhase::Active => {
                    props.sculk_sensor_phase = SculkSensorPhase::Cooldown;
                    props.power = 0;
                    args.world.set_block_state(
                        args.position,
                        props.to_state_id(args.block),
                        BlockFlags::NOTIFY_ALL,
                    );
                    update_neighbors(args.world, args.position);
                    args.world.schedule_block_tick(
                        args.block,
                        *args.position,
                        10,
                        TickPriority::Normal,
                    );
                }
                SculkSensorPhase::Cooldown => {
                    props.sculk_sensor_phase = SculkSensorPhase::Inactive;
                    props.power = 0;
                    args.world.set_block_state(
                        args.position,
                        props.to_state_id(args.block),
                        BlockFlags::NOTIFY_ALL,
                    );
                    if !props.waterlogged {
                        args.world.play_block_sound(
                            Sound::BlockSculkSensorClickingStop,
                            SoundCategory::Blocks,
                            *args.position,
                        );
                    }
                }
                SculkSensorPhase::Inactive => {}
            }
        }
    }

    fn on_state_replaced(&self, args: OnStateReplacedArgs<'_>) {
        if sculk_sensor_phase(args.block, args.old_state_id) == SculkSensorPhase::Active {
            update_neighbors(args.world, args.position);
        }
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        false
    }
}
