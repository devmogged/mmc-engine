use std::io::Write;

use pumpkin_data::{packet::clientbound::play::SOUND, sound::SoundCategory};
use pumpkin_macros::java_packet;
use pumpkin_util::{math::vector3::Vector3, version::JavaMinecraftVersion};

use crate::{ClientPacket, IdOr, SoundEvent, VarInt, WritingError, ser::NetworkWriteExt};

#[java_packet(SOUND)]
pub struct CSoundEffect {
    pub sound_event: IdOr<SoundEvent>,
    pub sound_category: VarInt,
    pub position: Vector3<i32>,
    pub volume: f32,
    pub pitch: f32,
    pub seed: i64,
}

impl CSoundEffect {
    #[must_use]
    pub fn new(
        sound_event: IdOr<SoundEvent>,
        sound_category: SoundCategory,
        position: &Vector3<f64>,
        volume: f32,
        pitch: f32,
        seed: i64,
    ) -> Self {
        Self {
            sound_event,
            sound_category: VarInt(sound_category as i32),
            position: Vector3::new(
                (position.x * 8.0) as i32,
                (position.y * 8.0) as i32,
                (position.z * 8.0) as i32,
            ),
            volume,
            pitch,
            seed,
        }
    }
}

impl ClientPacket for CSoundEffect {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        if *version >= JavaMinecraftVersion::V_1_19_3 {
            crate::IdOr::<crate::SoundEvent>::write(&self.sound_event, &mut write, |w, e| {
                w.write_string(&e.sound_name)?;
                w.write_option(&e.range, |w2, r| w2.write_f32_be(*r))
            })?;
        } else if *version >= JavaMinecraftVersion::V_1_9 {
            let sound_id = match &self.sound_event {
                IdOr::Id(id) => *id,
                IdOr::Value(_) => 0,
            };
            write.write_var_int(&VarInt(i32::from(sound_id)))?;
        } else {
            let sound_name: &str = match &self.sound_event {
                IdOr::Id(id) => pumpkin_data::sound::Sound::NAMES
                    .get(usize::from(*id))
                    .copied()
                    .unwrap_or("ambient.cave"),
                IdOr::Value(event) => &event.sound_name,
            };
            write.write_string(sound_name)?;
        }

        if *version >= JavaMinecraftVersion::V_1_9 {
            write.write_var_int(&self.sound_category)?;
        }

        write.write_i32_be(self.position.x)?;
        write.write_i32_be(self.position.y)?;
        write.write_i32_be(self.position.z)?;
        write.write_f32_be(self.volume)?;

        if *version >= JavaMinecraftVersion::V_1_10 {
            write.write_f32_be(self.pitch)?;
        } else {
            let pitch_byte = (self.pitch * 63.0).round().clamp(0.0, 255.0) as u8;
            write.write_u8(pitch_byte)?;
        }

        if *version >= JavaMinecraftVersion::V_1_19 {
            write.write_i64_be(self.seed)?;
        }

        Ok(())
    }
}
