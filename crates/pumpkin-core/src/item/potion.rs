use crate::entity::living::{EffectSource, LivingEntity};
use pumpkin_data::{effect::StatusEffect, potion::Effect};
use std::{collections::HashMap, sync::OnceLock};

static NAMED_EFFECTS: OnceLock<HashMap<String, Effect>> = OnceLock::new();

/// Install the effects carried by namespaced `PotionContents` custom names.
pub fn install_named_effects(effects: impl IntoIterator<Item = (String, Effect)>) -> bool {
    NAMED_EFFECTS.set(effects.into_iter().collect()).is_ok()
}
use pumpkin_data::item_stack::ItemStack;

/// Utilities for reading potion contents from an `ItemStack` and applying effects.
pub struct PotionContents;

/// Source context for applying potion effects (affects scaling rules).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PotionApplicationSource {
    /// Normal application (drinking / splash)
    Normal,
    /// `AreaEffectCloud` application (shorter durations and weaker instant potency)
    AreaEffectCloud,
    Arrow,
}

impl PotionApplicationSource {
    const fn instant_scale(self, scale: f32) -> Option<f32> {
        match self {
            Self::AreaEffectCloud => Some(0.5),
            Self::Arrow => None,
            Self::Normal => Some(scale),
        }
    }
}

fn scaled_duration(duration: i32, scale: f32) -> i32 {
    if duration == -1 {
        -1
    } else {
        ((duration as f32) * scale).max(1.0) as i32
    }
}

impl PotionContents {
    /// Read effects from an `ItemStack`'s `PotionContents` data component.
    #[must_use]
    pub fn read_potion_effects(
        stack: &ItemStack,
    ) -> Vec<(&'static StatusEffect, i32, u8, bool, bool, bool)> {
        // Prefer generated potion id if present, otherwise use custom_effects
        if let Some(pc) =
            stack.get_data_component::<pumpkin_data::data_component_impl::PotionContentsImpl>()
        {
            // Custom effects present
            let mut out = Vec::new();
            if let Some(potion) = pc
                .potion_id
                .and_then(|id| u8::try_from(id).ok())
                .and_then(pumpkin_data::potion::Potion::from_id)
            {
                for e in potion.effects {
                    out.push((
                        e.effect_type,
                        e.duration,
                        e.amplifier,
                        e.ambient,
                        e.show_particles,
                        e.show_icon,
                    ));
                }
            }

            if let Some(effect) = pc
                .custom_name
                .as_ref()
                .and_then(|name| NAMED_EFFECTS.get()?.get(name))
            {
                out.push((
                    effect.effect_type,
                    effect.duration,
                    effect.amplifier,
                    effect.ambient,
                    effect.show_particles,
                    effect.show_icon,
                ));
            }

            // Custom effects appended
            for ce in &pc.custom_effects {
                if let Some(se) = StatusEffect::from_minecraft_name(&ce.effect_id) {
                    out.push((
                        se,
                        ce.duration,
                        ce.amplifier as u8,
                        ce.ambient,
                        ce.show_particles,
                        ce.show_icon,
                    ));
                }
            }

            return out;
        }

        Vec::new()
    }

    /// Apply instant or duration effects to a target living entity.
    pub fn apply_effects_to(
        target: &LivingEntity,
        effects: Vec<(&'static StatusEffect, i32, u8, bool, bool, bool)>,
        scale: f32,
        source: PotionApplicationSource,
        effect_source: Option<EffectSource<'_>>,
        entity_source: Option<&dyn crate::entity::EntityBase>,
    ) {
        for (effect_type, duration, amplifier, ambient, show_particles, show_icon) in effects {
            // Like vanilla, instant effects are applied once and never added to the active
            // effects, where they would linger.
            if !target.apply_instant_effect(
                effect_type,
                amplifier,
                source.instant_scale(scale).map(f64::from),
                effect_source,
            ) {
                let dur = scaled_duration(duration, scale);
                let eff = pumpkin_data::potion::Effect {
                    effect_type,
                    duration: dur,
                    amplifier,
                    ambient,
                    show_particles,
                    show_icon,
                    blend: false,
                };
                target.add_effect_with_source(eff, entity_source);
            }
        }
    }
}
