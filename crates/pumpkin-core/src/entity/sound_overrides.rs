//! Optional native mob voice and footstep replacements for embedded content.
use pumpkin_data::sound::{Sound, SoundCategory};

use super::Entity;

#[derive(Debug, PartialEq, Eq)]
pub enum SoundOverride {
    Silent,
    Vanilla(Sound),
    Custom(String),
}

impl SoundOverride {
    #[must_use]
    pub fn from_key(key: &str) -> Self {
        if key.is_empty() {
            return Self::Silent;
        }
        key.strip_prefix("minecraft:")
            .and_then(Sound::from_name)
            .map_or_else(|| Self::Custom(key.to_owned()), Self::Vanilla)
    }

    pub fn play(&self, entity: &Entity, category: SoundCategory, volume: f32, pitch: f32) {
        if entity.is_silent() {
            return;
        }
        let world = entity.world.load();
        let pos = entity.pos.load();
        match self {
            Self::Silent => {}
            Self::Vanilla(sound) => world.play_sound_fine(*sound, category, &pos, volume, pitch),
            Self::Custom(key) => world.play_custom_sound(key, category, &pos, volume, pitch),
        }
    }
}

pub struct MobSoundOverrides {
    pub ambient: SoundOverride,
    pub hurt: SoundOverride,
    pub death: SoundOverride,
    pub step: SoundOverride,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_native_custom_and_silent_sounds() {
        assert_eq!(SoundOverride::from_key(""), SoundOverride::Silent);
        assert_eq!(
            SoundOverride::from_key("minecraft:entity.generic.hurt"),
            SoundOverride::Vanilla(Sound::EntityGenericHurt)
        );
        assert_eq!(
            SoundOverride::from_key("example:mob.hurt"),
            SoundOverride::Custom("example:mob.hurt".to_owned())
        );
    }
}
