use pumpkin_data::{
    game_event::{GameEvent, PositionSourceType},
    particle::Particle,
    tag,
};
use pumpkin_protocol::{codec::var_int::VarInt, java::client::play::CParticle, ser::WritingError};
use pumpkin_util::math::{position::BlockPos, vector3::Vector3};

use super::{AllayEntity, ai};
use crate::entity::EntityBase;
use crate::world::{
    World,
    game_event::{
        GameEventContext, GameEventListener, vibration::VibrationInfo, vibration_occluded,
        vibration_source_allows,
    },
};

const VIBRATION_EVENT_LISTENER_RANGE: i32 = 16;
const PARTICLE_SEND_DISTANCE: f64 = 32.0;

pub(super) struct JukeboxListener<'a>(pub(super) &'a AllayEntity);

impl GameEventListener for JukeboxListener<'_> {
    fn listener_position(&self) -> Vector3<f64> {
        self.0.get_eye_pos()
    }

    fn listener_radius(&self) -> i32 {
        GameEvent::JukeboxPlay.notification_radius()
    }

    fn handle_game_event(
        &self,
        _world: &World,
        event: GameEvent,
        _context: &GameEventContext<'_>,
        source_position: Vector3<f64>,
    ) -> bool {
        let playing = match event {
            GameEvent::JukeboxPlay => true,
            GameEvent::JukeboxStopPlay => false,
            _ => return false,
        };
        self.0
            .set_jukebox_playing(BlockPos::floored_v(source_position), playing);
        true
    }
}

pub(super) struct VibrationListener<'a>(pub(super) &'a AllayEntity);

impl GameEventListener for VibrationListener<'_> {
    fn listener_position(&self) -> Vector3<f64> {
        self.0.get_eye_pos()
    }

    fn listener_radius(&self) -> i32 {
        VIBRATION_EVENT_LISTENER_RANGE
    }

    fn handle_game_event(
        &self,
        world: &World,
        event: GameEvent,
        context: &GameEventContext<'_>,
        source_position: Vector3<f64>,
    ) -> bool {
        let allay = self.0;
        if allay
            .lock_vibration_if_initialized()
            .is_some_and(|data| data.current.is_some())
            || !is_valid_vibration(event, context)
        {
            return false;
        }
        let destination = allay.get_eye_pos();
        if !allay.can_receive_vibration(world, BlockPos::floored_v(source_position))
            || vibration_occluded(world, source_position, destination)
        {
            return false;
        }
        let time = world.get_world_age();
        let distance = (source_position - destination).length() as f32;
        let mut data = allay.lock_vibration();
        if data
            .candidate
            .as_ref()
            .is_none_or(|(previous, tick)| *tick == time && distance < previous.distance)
        {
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
        }
        true
    }
}

fn is_valid_vibration(event: GameEvent, context: &GameEventContext<'_>) -> bool {
    if !tag::GameEvent::MINECRAFT_ALLAY_CAN_LISTEN
        .0
        .contains(event.name())
    {
        return false;
    }
    vibration_source_allows(event, context)
}

impl AllayEntity {
    fn can_receive_vibration(&self, world: &World, pos: BlockPos) -> bool {
        if self.mob_entity.is_no_ai() {
            return false;
        }
        let entity = self.get_entity();
        self.mob_entity.with_brain(self, |brain| {
            brain
                .get(crate::entity::ai::brain::memory::types::LIKED_NOTEBLOCK_POSITION)
                .is_none_or(|liked| {
                    liked.is_close_enough(
                        &world.dimension,
                        entity.block_pos.load(),
                        ai::MAX_NOTEBLOCK_DISTANCE,
                    ) && liked.pos == pos
                })
        })
    }

    pub(super) fn tick_vibration(&self) {
        let Some(mut data) = self.lock_vibration_if_initialized() else {
            return;
        };
        let world = self.get_entity().world.load();
        if data.current.is_none()
            && data
                .candidate
                .as_ref()
                .is_some_and(|(_, time)| *time < world.get_world_age())
            && let Some((event, _)) = data.candidate.take()
        {
            data.delay = event.distance.floor() as i32;
            self.send_vibration_particle(event.pos, data.delay);
            data.current = Some(event);
        }
        if data.reload_particle {
            if let Some(event) = &data.current {
                let initial = event.distance.floor() as i32;
                let alpha = 1.0 - f64::from(data.delay) / f64::from(initial);
                let pos = event.pos.lerp(&self.get_eye_pos(), alpha);
                if self.send_vibration_particle(pos, data.delay) {
                    data.reload_particle = false;
                }
            } else {
                data.reload_particle = false;
            }
        }
        if data.current.is_none() {
            return;
        }
        data.delay = (data.delay - 1).max(0);
        if data.delay == 0 {
            let event = data.current.take();
            drop(data);
            if let Some(event) = event.filter(|event| event.event == GameEvent::NoteBlockPlay) {
                ai::hear_noteblock(self, BlockPos::floored_v(event.pos));
            }
        }
    }

    fn send_vibration_particle(&self, pos: Vector3<f64>, delay: i32) -> bool {
        let Ok(payload) = vibration_payload(
            self.get_entity().entity_id,
            self.get_entity().get_eye_height() as f32,
            delay,
        ) else {
            return false;
        };
        let packet = CParticle::new(
            false,
            false,
            pos,
            Vector3::new(0.0, 0.0, 0.0),
            0.0,
            1,
            VarInt(i32::from(Particle::Vibration.to_id())),
            &payload,
        );
        let world = self.get_entity().world.load();
        let mut sent = false;
        for player in world.players.load().iter() {
            if player.position().squared_distance_to_vec(&pos)
                <= PARTICLE_SEND_DISTANCE * PARTICLE_SEND_DISTANCE
            {
                player.try_send_client_packet(&packet);
                sent = true;
            }
        }
        sent
    }
}

fn vibration_payload(entity_id: i32, eye_offset: f32, delay: i32) -> Result<Vec<u8>, WritingError> {
    let mut payload = Vec::new();
    VarInt(PositionSourceType::Entity.to_id()).encode(&mut payload)?;
    VarInt(entity_id).encode(&mut payload)?;
    payload.extend_from_slice(&eye_offset.to_be_bytes());
    VarInt(delay).encode(&mut payload)?;
    Ok(payload)
}
