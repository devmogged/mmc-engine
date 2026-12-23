use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicI32, Ordering},
};

use pumpkin_data::{
    game_event::{GameEvent, PositionSourceType},
    particle::Particle,
    tag::{self, Taggable},
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::{codec::var_int::VarInt, java::client::play::CParticle, ser::WritingError};
use pumpkin_util::math::{position::BlockPos, vector2::Vector2, vector3::Vector3};
use pumpkin_world::chunk::io::Dirtiable;

use super::BlockEntity;
use crate::{
    block::blocks::redstone::sculk_sensor::SculkSensorBlock,
    world::{
        World,
        game_event::{
            GameEventContext, GameEventListener,
            vibration::{VibrationData, VibrationInfo},
            vibration_occluded, vibration_source_allows,
        },
    },
};

pub type SculkSensorBlockEntity = SensorBlockEntity<false>;
pub type CalibratedSculkSensorBlockEntity = SensorBlockEntity<true>;

struct VibrationTick {
    particle: Option<(Vector3<f64>, i32)>,
    arrival: Option<VibrationInfo>,
    changed: bool,
}

/// Both vanilla sensors use the same stored pulse, but a distinct range and calibration.
pub struct SensorBlockEntity<const CALIBRATED: bool> {
    position: BlockPos,
    pub last_vibration_frequency: AtomicI32,
    vibration: Mutex<VibrationData>,
    pending: AtomicBool,
}

impl<const CALIBRATED: bool> SensorBlockEntity<CALIBRATED> {
    pub const ID: &'static str = if CALIBRATED {
        "minecraft:calibrated_sculk_sensor"
    } else {
        "minecraft:sculk_sensor"
    };
    const RANGE: i32 = if CALIBRATED { 16 } else { 8 };

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self::with_vibration(position, 0, VibrationData::default())
    }

    const fn with_vibration(position: BlockPos, frequency: i32, vibration: VibrationData) -> Self {
        let pending = vibration.current.is_some() || vibration.candidate.is_some();
        Self {
            position,
            last_vibration_frequency: AtomicI32::new(frequency),
            vibration: Mutex::new(vibration),
            pending: AtomicBool::new(pending),
        }
    }

    fn vibration(&self) -> MutexGuard<'_, VibrationData> {
        self.vibration
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn mark_chunk_dirty(&self, world: &World) {
        world
            .level
            .read_chunk_sync(&self.position.chunk_position(), |chunk| {
                chunk.mark_dirty(true);
            });
    }

    fn advance(&self, world: &World) -> VibrationTick {
        let mut data = self.vibration();
        let mut particle = None;
        let mut changed = false;
        if data.current.is_none()
            && data
                .candidate
                .as_ref()
                .is_some_and(|(_, tick)| *tick < world.get_world_age())
            && let Some((event, _)) = data.candidate.take()
        {
            changed = true;
            data.delay = event.distance.floor() as i32;
            particle = Some((event.pos, data.delay));
            data.current = Some(event);
        }
        if data.reload_particle {
            if let Some(event) = &data.current {
                let total = (event.distance.floor() as i32).max(1);
                let travelled = 1.0 - f64::from(data.delay) / f64::from(total);
                particle = Some((
                    event.pos.lerp(&self.listener_position(), travelled),
                    data.delay,
                ));
            }
            data.reload_particle = false;
        }
        let pulse = if data.current.is_some() {
            if data.delay > 0 {
                changed = true;
                data.delay -= 1;
            }
            if data.delay == 0 && self.neighborhood_ticking(world) {
                changed = true;
                data.current.take()
            } else {
                None
            }
        } else {
            None
        };
        self.pending.store(
            data.current.is_some() || data.candidate.is_some(),
            Ordering::Release,
        );
        VibrationTick {
            particle,
            arrival: pulse,
            changed,
        }
    }

    fn neighborhood_ticking(&self, world: &World) -> bool {
        let chunk = self.position.chunk_position();
        let active = Arc::clone(
            &world
                .active_chunks
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        (chunk.x - 1..=chunk.x + 1).all(|x| {
            (chunk.y - 1..=chunk.y + 1).all(|z| {
                let nearby = Vector2::new(x, z);
                active.contains(&nearby) && world.level.is_chunk_loaded(&nearby)
            })
        })
    }
}

impl<const CALIBRATED: bool> BlockEntity for SensorBlockEntity<CALIBRATED> {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn tick(&self, world: &Arc<World>) {
        let VibrationTick {
            particle,
            arrival,
            changed,
        } = self.advance(world);
        if let Some((position, delay)) = particle {
            send_particle(world, self.position, position, delay);
        }
        // The selected pulse and its countdown survive saves while travelling.
        if changed {
            self.mark_chunk_dirty(world);
        }
        if let Some(pulse) = arrival.filter(|pulse| pulse.event.vibration_frequency() > 0)
            && world.get_block_entity(&self.position).is_some_and(|live| {
                live.as_any()
                    .downcast_ref::<Self>()
                    .is_some_and(|live| std::ptr::eq(live, self))
            })
        {
            let block_distance = f64::from(
                self.position
                    .squared_distance(&BlockPos::floored_v(pulse.pos)),
            )
            .sqrt() as f32;
            let distance_loss = (15.0 / f64::from(Self::RANGE) * f64::from(block_distance)).floor();
            let power = 15u8.saturating_sub(distance_loss as u8).max(1);
            SculkSensorBlock::receive_vibration(
                world,
                &self.position,
                &self.last_vibration_frequency,
                power,
                &pulse,
            );
        }
    }

    fn needs_tick(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }

    fn may_tick(&self) -> bool {
        true
    }

    fn game_event_listener(&self) -> Option<&dyn GameEventListener> {
        Some(self)
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self {
        Self::with_vibration(
            position,
            nbt.get_int("last_vibration_frequency").unwrap_or(0),
            nbt.get_compound("listener")
                .map_or_else(VibrationData::default, VibrationData::read_nbt),
        )
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put_int(
            "last_vibration_frequency",
            self.last_vibration_frequency.load(Ordering::Relaxed),
        );
        nbt.put_compound("listener", self.vibration().write_nbt());
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        self.write_nbt(&mut nbt);
        Some(nbt)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl<const CALIBRATED: bool> GameEventListener for SensorBlockEntity<CALIBRATED> {
    fn listener_position(&self) -> Vector3<f64> {
        self.position.to_centered_f64()
    }

    fn listener_radius(&self) -> i32 {
        Self::RANGE
    }

    fn handle_game_event(
        &self,
        world: &World,
        event: GameEvent,
        context: &GameEventContext<'_>,
        source_position: Vector3<f64>,
    ) -> bool {
        let frequency = event.vibration_frequency();
        let event_block = BlockPos::floored_v(source_position);
        if frequency == 0
            || !tag::GameEvent::MINECRAFT_VIBRATIONS
                .0
                .contains(event.name())
            || (self.position == event_block
                && matches!(event, GameEvent::BlockPlace | GameEvent::BlockDestroy))
            || (event == GameEvent::BlockPlace
                && world
                    .get_block(&event_block)
                    .has_tag(&tag::Block::MINECRAFT_DAMPENS_VIBRATIONS))
            || !vibration_source_allows(event, context)
            || !SculkSensorBlock::can_schedule_vibration(world, &self.position, frequency)
            || vibration_occluded(world, source_position, self.listener_position())
        {
            return false;
        }
        let distance = (source_position - self.listener_position()).length() as f32;
        let time = world.get_world_age();
        let mut data = self.vibration();
        if data.current.is_some() {
            return false;
        }
        if data.candidate.as_ref().is_none_or(|(previous, tick)| {
            *tick == time
                && match distance.total_cmp(&previous.distance) {
                    std::cmp::Ordering::Less => true,
                    std::cmp::Ordering::Equal => frequency > previous.event.vibration_frequency(),
                    std::cmp::Ordering::Greater => false,
                }
        }) {
            data.candidate = Some((
                VibrationInfo {
                    event,
                    distance,
                    pos: source_position,
                    source: context
                        .source_entity
                        .map(|source| source.get_entity().entity_uuid),
                    projectile_owner: None,
                },
                time,
            ));
            self.pending.store(true, Ordering::Release);
            drop(data);
            self.mark_chunk_dirty(world);
        }
        true
    }
}

fn send_particle(world: &World, destination: BlockPos, origin: Vector3<f64>, delay: i32) {
    let Ok(payload) = block_vibration_payload(destination, delay) else {
        return;
    };
    let packet = CParticle::new(
        false,
        false,
        origin,
        Vector3::new(0.0, 0.0, 0.0),
        0.0,
        1,
        VarInt(i32::from(Particle::Vibration.to_id())),
        &payload,
    );
    for player in world.players.load().iter() {
        if player.position().squared_distance_to_vec(&origin) <= 32.0 * 32.0 {
            player.try_send_client_packet(&packet);
        }
    }
}

fn block_vibration_payload(destination: BlockPos, delay: i32) -> Result<Vec<u8>, WritingError> {
    let mut payload = Vec::new();
    VarInt(PositionSourceType::Block.to_id()).encode(&mut payload)?;
    payload.extend_from_slice(&destination.as_long().to_be_bytes());
    VarInt(delay).encode(&mut payload)?;
    Ok(payload)
}
