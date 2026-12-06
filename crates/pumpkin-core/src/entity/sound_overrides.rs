//! Optional native mob voice and footstep replacements for embedded content.
use pumpkin_data::sound::{Sound, SoundCategory};

use super::Entity;

#[derive(Debug, PartialEq, Eq)]
pub enum SoundOverride {
    Silent,
    BlockStep,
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
            Self::Silent | Self::BlockStep => {}
            Self::Vanilla(sound) => world.play_sound_fine(*sound, category, &pos, volume, pitch),
            Self::Custom(key) => world.play_custom_sound(key, category, &pos, volume, pitch),
        }
    }
}

pub struct MobSoundOverrides {
    pub ambient: Option<SoundOverride>,
    pub hurt: Option<SoundOverride>,
    pub death: Option<SoundOverride>,
    pub step: Option<SoundOverride>,
    pub blocking_hurt: Option<SoundOverride>,
    pub voice_volume: f32,
    pub alternate: Option<AlternateMobSounds>,
}

pub struct AlternateMobSounds {
    pub name_contains: String,
    pub always: bool,
    pub ambient_frequency: u32,
    pub ambient: SoundOverride,
    pub step: SoundOverride,
}

impl AlternateMobSounds {
    pub fn name_matches(&self, entity: &Entity) -> bool {
        if self.always {
            return true;
        }
        !self.name_contains.is_empty()
            && entity
                .custom_name
                .load()
                .as_ref()
                .as_ref()
                .is_some_and(|name| {
                    let name = name.clone().get_text();
                    let mut chars = name.chars();
                    let mut plain = String::with_capacity(name.len());
                    while let Some(c) = chars.next() {
                        if c == '\u{a7}' {
                            chars.next();
                        } else {
                            plain.extend(c.to_lowercase());
                        }
                    }
                    plain.contains(&self.name_contains)
                })
    }
}

impl MobSoundOverrides {
    #[must_use]
    pub fn select_step(&self, entity: &Entity) -> Option<&SoundOverride> {
        if let Some(alternate) = &self.alternate
            && alternate.name_matches(entity)
        {
            return Some(&alternate.step);
        }
        self.step.as_ref()
    }

    #[must_use]
    pub fn hurt_sound(&self, blocking: impl FnOnce() -> bool) -> Option<&SoundOverride> {
        if let Some(hurt) = &self.blocking_hurt
            && blocking()
        {
            return Some(hurt);
        }
        self.hurt.as_ref()
    }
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

    #[test]
    fn blocking_hurt_can_override_or_inherit_the_normal_cue() {
        let mut sounds = MobSoundOverrides {
            ambient: None,
            hurt: Some(SoundOverride::Vanilla(Sound::EntityGenericHurt)),
            death: None,
            step: None,
            blocking_hurt: Some(SoundOverride::Silent),
            voice_volume: 0.4,
            alternate: None,
        };
        assert_eq!(sounds.hurt_sound(|| true), Some(&SoundOverride::Silent));
        assert_eq!(sounds.hurt_sound(|| false), sounds.hurt.as_ref());
        sounds.blocking_hurt = None;
        assert_eq!(
            sounds.hurt_sound(|| panic!("native blocking state is unnecessary")),
            sounds.hurt.as_ref()
        );
    }
}
