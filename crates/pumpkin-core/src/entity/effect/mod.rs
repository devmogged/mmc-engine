pub mod absorption;
pub mod heal_or_harm;
pub mod hunger;
pub mod infested;
pub mod oozing;
pub mod poison;
pub mod raid_omen;
pub mod regeneration;
pub mod saturation;
pub mod weaving;
pub mod wind_charged;
pub mod wither;

use pumpkin_data::damage::DamageType;
use pumpkin_data::effect::StatusEffect;
use pumpkin_data::potion::Effect;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_protocol::bedrock::client::CMobEffect;
use pumpkin_protocol::codec::{var_int::VarInt, var_ulong::VarULong};
use pumpkin_protocol::java::client::play::CUpdateMobEffect;
use pumpkin_util::GameMode;
use pumpkin_util::math::vector3::Vector3;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::{OnceLock, RwLock};
use tracing::warn;

use crate::command::argument_types::resource::install_custom_mob_effects;
use crate::entity::EntityBase;
use crate::entity::living::LivingEntity;
use crate::entity::player::Player;
use crate::entity::{NBTStorage, NBTStorageInit};
use crate::world::World;

// Native custom effects share the normal living-effect state machine, but
// their internal identifiers are never part of a stock client's registry.
const CUSTOM_EFFECT_START: u8 = 128;
static CUSTOM_EFFECTS: OnceLock<RwLock<BTreeMap<&'static str, &'static StatusEffect>>> =
    OnceLock::new();
type CustomEffectTick = fn(&dyn EntityBase, &Effect) -> bool;
static CUSTOM_EFFECT_TICK: OnceLock<CustomEffectTick> = OnceLock::new();
static ALWAYS_EAT_EFFECTS: OnceLock<RwLock<Vec<&'static StatusEffect>>> = OnceLock::new();
static CURE_IMMUNE_EFFECTS: OnceLock<RwLock<Vec<&'static StatusEffect>>> = OnceLock::new();

/// Exclude a custom effect from ordinary consumable clear-all cures, such as milk.
/// Explicit removal, expiration and death protection remain unaffected.
pub fn enable_consumable_cure_immunity(effect: &'static StatusEffect) {
    if is_custom_effect(effect) {
        CURE_IMMUNE_EFFECTS
            .get_or_init(RwLock::default)
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(effect);
    }
}

#[must_use]
pub(crate) fn is_consumable_curable(effect: &StatusEffect) -> bool {
    !CURE_IMMUNE_EFFECTS.get().is_some_and(|effects| {
        effects
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&effect)
    })
}

/// Let active instances of a registered custom effect satisfy the food-use check.
pub fn enable_full_hunger_food_use(effect: &'static StatusEffect) {
    if is_custom_effect(effect) {
        ALWAYS_EAT_EFFECTS
            .get_or_init(RwLock::default)
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(effect);
    }
}

/// Whether the effect permits food use at full hunger for client projection.
#[must_use]
pub fn allows_full_hunger_food_use(effect: &StatusEffect) -> bool {
    ALWAYS_EAT_EFFECTS.get().is_some_and(|effects| {
        effects
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&effect)
    })
}

pub(crate) fn permits_full_hunger_food_use(entity: &LivingEntity) -> bool {
    let Some(effects) = ALWAYS_EAT_EFFECTS.get() else {
        return false;
    };
    let active = entity
        .active_effects
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    effects
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|effect| active.contains_key(effect))
}

pub fn install_custom_effect_tick(hook: CustomEffectTick) -> bool {
    CUSTOM_EFFECT_TICK.set(hook).is_ok()
}

#[must_use]
pub const fn is_custom_effect(effect: &StatusEffect) -> bool {
    effect.id >= CUSTOM_EFFECT_START
}

pub fn custom_effect_capacity() -> usize {
    128 - CUSTOM_EFFECTS.get().map_or(0, |effects| {
        effects
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    })
}

#[must_use]
pub fn resolve_status_effect(name: &str) -> Option<&'static StatusEffect> {
    StatusEffect::from_name(name.strip_prefix("minecraft:").unwrap_or(name)).or_else(|| {
        CUSTOM_EFFECTS
            .get()?
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .copied()
    })
}

/// Install a server-only definition before entities are loaded. The registry
/// allocates an internal ID; persistent identity is the namespaced string.
pub fn register_custom_effect(mut definition: StatusEffect) -> Option<&'static StatusEffect> {
    let mut effects = CUSTOM_EFFECTS
        .get_or_init(|| {
            install_custom_mob_effects(resolve_status_effect, custom_effect_names);
            RwLock::default()
        })
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !definition.minecraft_name.contains(':')
        || definition.minecraft_name.starts_with("minecraft:")
        || effects.contains_key(definition.minecraft_name)
        || definition.instantaneous
    {
        return None;
    }
    definition.id = CUSTOM_EFFECT_START.checked_add(u8::try_from(effects.len()).ok()?)?;
    let definition: &'static StatusEffect = Box::leak(Box::new(definition));
    effects.insert(definition.minecraft_name, definition);
    Some(definition)
}

fn custom_effect_names() -> Vec<String> {
    CUSTOM_EFFECTS.get().map_or_else(Vec::new, |effects| {
        effects
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .map(|name| (*name).to_owned())
            .collect()
    })
}

pub(crate) fn tick_custom_effect(caller: &dyn EntityBase, effect: &Effect) -> bool {
    CUSTOM_EFFECT_TICK
        .get()
        .is_none_or(|hook| hook(caller, effect))
}

pub trait MobEffect: Send + Sync {
    /// Returns true if `apply_effect_tick` should be called for the current tick and duration.
    fn should_apply_effect_tick(&self, _duration: i32, _amplifier: u8) -> bool {
        false
    }

    /// Applies periodic/tick-based effect logic on a living entity. Returning false ends the effect.
    fn apply_effect_tick(&self, _living: &LivingEntity, _amplifier: u8) -> bool {
        true
    }

    /// Called when an entity carrying this effect is hurt.
    fn on_mob_hurt(
        &self,
        _living: &LivingEntity,
        _amplifier: u8,
        _damage_type: &DamageType,
        _damage_amount: f32,
    ) {
    }

    /// Called when an entity carrying this effect dies.
    fn on_mob_death(&self, _living: &LivingEntity, _amplifier: u8, _damage_type: &DamageType) {}
}

pub static ABSORPTION: absorption::AbsorptionMobEffect = absorption::AbsorptionMobEffect;
pub static INSTANT_HEALTH: heal_or_harm::HealOrHarmMobEffect = heal_or_harm::HealOrHarmMobEffect {
    effect_type: &StatusEffect::INSTANT_HEALTH,
};
pub static INSTANT_DAMAGE: heal_or_harm::HealOrHarmMobEffect = heal_or_harm::HealOrHarmMobEffect {
    effect_type: &StatusEffect::INSTANT_DAMAGE,
};
pub static REGENERATION: regeneration::RegenerationMobEffect = regeneration::RegenerationMobEffect;
pub static POISON: poison::PoisonMobEffect = poison::PoisonMobEffect;
pub static WITHER: wither::WitherMobEffect = wither::WitherMobEffect;
pub static HUNGER: hunger::HungerMobEffect = hunger::HungerMobEffect;
pub static SATURATION: saturation::SaturationMobEffect = saturation::SaturationMobEffect;
pub static RAID_OMEN: raid_omen::RaidOmenMobEffect = raid_omen::RaidOmenMobEffect;
pub static INFESTED: infested::InfestedMobEffect = infested::InfestedMobEffect;
pub static OOZING: oozing::OozingMobEffect = oozing::OozingMobEffect;
pub static WEAVING: weaving::WeavingMobEffect = weaving::WeavingMobEffect;
pub static WIND_CHARGED: wind_charged::WindChargedMobEffect = wind_charged::WindChargedMobEffect;

#[must_use]
pub fn get_mob_effect(effect: &'static StatusEffect) -> Option<&'static dyn MobEffect> {
    if effect == &StatusEffect::ABSORPTION {
        Some(&ABSORPTION)
    } else if effect == &StatusEffect::INSTANT_HEALTH {
        Some(&INSTANT_HEALTH)
    } else if effect == &StatusEffect::INSTANT_DAMAGE {
        Some(&INSTANT_DAMAGE)
    } else if effect == &StatusEffect::REGENERATION {
        Some(&REGENERATION)
    } else if effect == &StatusEffect::POISON {
        Some(&POISON)
    } else if effect == &StatusEffect::WITHER {
        Some(&WITHER)
    } else if effect == &StatusEffect::HUNGER {
        Some(&HUNGER)
    } else if effect == &StatusEffect::SATURATION {
        Some(&SATURATION)
    } else if effect == &StatusEffect::RAID_OMEN {
        Some(&RAID_OMEN)
    } else if effect == &StatusEffect::INFESTED {
        Some(&INFESTED)
    } else if effect == &StatusEffect::OOZING {
        Some(&OOZING)
    } else if effect == &StatusEffect::WEAVING {
        Some(&WEAVING)
    } else if effect == &StatusEffect::WIND_CHARGED {
        Some(&WIND_CHARGED)
    } else {
        None
    }
}

/// Gives `effect` to survival and adventure players within `radius` that are not allied to
/// `source` and either lack it, have a weaker one, or have one ending within `display_limit`.
pub fn add_effect_to_players_around(
    world: &World,
    source: Option<&dyn EntityBase>,
    position: Vector3<f64>,
    radius: f64,
    effect: &Effect,
    display_limit: i32,
) -> Vec<Arc<Player>> {
    let players: Vec<_> = world
        .get_nearby_players(position, radius)
        .into_iter()
        .filter(|player| {
            matches!(
                player.gamemode.load(),
                GameMode::Survival | GameMode::Adventure
            ) && source.is_none_or(|source| !source.is_allied_to(player.as_ref()))
                && player
                    .get_entity()
                    .pos
                    .load()
                    .squared_distance_to_vec(&position)
                    < radius * radius
                && player.get_effect(effect.effect_type).is_none_or(|current| {
                    current.amplifier < effect.amplifier
                        || crate::entity::living::ends_within(current.duration, display_limit - 1)
                })
        })
        .collect();
    for player in &players {
        player
            .living_entity
            .add_effect_with_source(effect.clone(), source);
    }
    players
}

#[must_use]
const fn update_packet_flags(effect: &Effect, blend: bool) -> i8 {
    let mut flags = 0;
    if effect.ambient {
        flags |= 1;
    }
    if effect.show_particles {
        flags |= 2;
    }
    if effect.show_icon {
        flags |= 4;
    }
    if blend {
        flags |= 8;
    }
    flags
}

/// The Java and Bedrock packets that add or update `effect` on `entity_id`. `blend` sets the
/// Java blend flag, `bedrock_event` is `CMobEffect::EVENT_ADD` or `CMobEffect::EVENT_MODIFY`.
#[must_use]
pub fn effect_update_packets(
    entity_id: i32,
    effect: &Effect,
    blend: bool,
    bedrock_event: u8,
) -> (CUpdateMobEffect, CMobEffect) {
    let je_packet = CUpdateMobEffect::new(
        VarInt(entity_id),
        VarInt(i32::from(effect.effect_type.id)),
        VarInt(i32::from(effect.amplifier)),
        VarInt(effect.duration),
        update_packet_flags(effect, blend),
    );
    let be_packet = CMobEffect {
        target_runtime_id: VarULong(entity_id as u64),
        event_id: bedrock_event,
        effect_id: VarInt(effect.effect_type.to_bedrock_id()),
        effect_amplifier: VarInt(i32::from(effect.amplifier)),
        show_particles: effect.show_particles,
        effect_duration_ticks: VarInt(effect.duration),
        tick: VarULong(0),
        ambient: effect.ambient,
    };
    (je_packet, be_packet)
}

const MAX_HIDDEN_EFFECTS: usize = 255;

fn write_effect_details(effect: &Effect, nbt: &mut NbtCompound) {
    if effect.amplifier > 0 {
        nbt.put("amplifier", NbtTag::Byte(effect.amplifier as i8));
    }
    nbt.put("duration", NbtTag::Int(effect.duration));
    if effect.ambient {
        nbt.put("ambient", NbtTag::Byte(1));
    }
    if !effect.show_particles {
        nbt.put("show_particles", NbtTag::Byte(0));
    }
    nbt.put("show_icon", NbtTag::Byte(i8::from(effect.show_icon)));
}

fn read_effect_details(effect_type: &'static StatusEffect, nbt: &NbtCompound) -> Effect {
    let show_particles = nbt.get_byte("show_particles").unwrap_or(1) == 1;
    let amplifier = nbt
        .get_byte("amplifier")
        .map(|b| b as u8)
        .or_else(|| nbt.get_int("amplifier").map(|i| i.clamp(0, 255) as u8))
        .unwrap_or(0);
    Effect {
        effect_type,
        duration: nbt.get_int("duration").unwrap_or(0),
        amplifier,
        ambient: nbt.get_byte("ambient").unwrap_or(0) == 1,
        show_particles,
        show_icon: nbt
            .get_byte("show_icon")
            .map_or(show_particles, |show_icon| show_icon == 1),
        blend: false,
    }
}

pub(crate) fn write_hidden_effects(nbt: &mut NbtCompound, hidden: &[Effect]) {
    let mut nested: Option<NbtCompound> = None;
    for effect in hidden.iter().rev() {
        let mut current = NbtCompound::new();
        write_effect_details(effect, &mut current);
        if let Some(child) = nested {
            current.put("hidden_effect", NbtTag::Compound(child));
        }
        nested = Some(current);
    }
    if let Some(root_hidden) = nested {
        nbt.put("hidden_effect", NbtTag::Compound(root_hidden));
    }
}

#[must_use]
pub(crate) fn read_hidden_effects(
    effect_type: &'static StatusEffect,
    nbt: &NbtCompound,
) -> Vec<Effect> {
    let mut hidden = Vec::new();
    let mut current = nbt;
    while hidden.len() < MAX_HIDDEN_EFFECTS
        && let Some(hidden_nbt) = current.get_compound("hidden_effect")
    {
        hidden.push(read_effect_details(effect_type, hidden_nbt));
        current = hidden_nbt;
    }
    hidden
}

impl NBTStorage for Effect {
    fn write_nbt(&self, nbt: &mut NbtCompound) {
        nbt.put("id", self.effect_type.minecraft_name);
        write_effect_details(self, nbt);
    }
}

impl NBTStorageInit for Effect {
    fn create_from_nbt(nbt: &mut NbtCompound) -> Option<Self> {
        let Some(effect_id) = nbt.get_string("id") else {
            warn!("Unable to read effect. Effect id is not present");
            return None;
        };
        let Some(effect_type) = resolve_status_effect(effect_id) else {
            warn!("Unable to read effect. Unknown effect type: {effect_id}");
            return None;
        };
        Some(read_effect_details(effect_type, nbt))
    }
}

#[cfg(test)]
mod tests {
    use super::MobEffect;
    use super::{
        poison::PoisonMobEffect, regeneration::RegenerationMobEffect, wither::WitherMobEffect,
    };

    #[test]
    fn custom_effect_nbt_uses_name_not_internal_wire_id() {
        use super::*;
        let definition = StatusEffect {
            minecraft_name: "fixture:custom_effect_nbt",
            id: 0,
            category: pumpkin_data::effect::MobEffectCategory::Harmful,
            color: 0x48f542,
            translation_key: "effect.fixture.custom_effect_nbt",
            attribute_modifiers: &[],
            instantaneous: false,
            apply_sound: None,
            fade_in_ticks: 0,
            fade_out_ticks: 0,
            fade_out_threshold_ticks: 0,
        };
        let registered = register_custom_effect(definition.clone()).unwrap();
        assert!(is_custom_effect(registered));
        assert!(register_custom_effect(definition).is_none());
        assert_eq!(
            resolve_status_effect("minecraft:slowness"),
            Some(&StatusEffect::SLOWNESS)
        );
        let effect = Effect {
            effect_type: registered,
            duration: 400,
            amplifier: 2,
            ambient: false,
            show_particles: true,
            show_icon: true,
            blend: false,
        };
        let mut nbt = NbtCompound::new();
        effect.write_nbt(&mut nbt);
        assert_eq!(nbt.get_string("id"), Some("fixture:custom_effect_nbt"));
        let restored = Effect::create_from_nbt(&mut nbt).unwrap();
        assert_eq!(restored.effect_type, registered);
        assert_eq!(restored.duration, 400);
        assert_eq!(restored.amplifier, 2);
    }

    #[test]
    fn effect_command_resolves_custom_and_vanilla_ids_separately() {
        use crate::command::argument_types::resource::MOB_EFFECT_ARGUMENT;
        use pumpkin_util::identifier::Identifier;

        let custom = super::register_custom_effect(super::StatusEffect {
            minecraft_name: "fixture:slowness",
            ..super::StatusEffect::SLOWNESS.clone()
        })
        .unwrap();
        let resolve = |id| (MOB_EFFECT_ARGUMENT.1)(id)?.downcast_ref::<super::StatusEffect>();

        assert_eq!(
            resolve(Identifier::from_static("fixture", "slowness")),
            Some(custom)
        );
        assert_eq!(
            resolve(Identifier::vanilla_static("slowness")),
            Some(&super::StatusEffect::SLOWNESS)
        );
        assert!(resolve(Identifier::from_static("missing", "slowness")).is_none());
    }

    #[test]
    fn consumable_cure_immunity_is_opt_in_and_custom_only() {
        use super::*;
        let immune = register_custom_effect(StatusEffect {
            minecraft_name: "fixture:cure_immune",
            ..StatusEffect::SLOWNESS.clone()
        })
        .unwrap();
        let ordinary = register_custom_effect(StatusEffect {
            minecraft_name: "fixture:cure_ordinary",
            ..StatusEffect::SLOWNESS.clone()
        })
        .unwrap();
        assert!(is_consumable_curable(immune));
        enable_consumable_cure_immunity(immune);
        enable_consumable_cure_immunity(&StatusEffect::SLOWNESS);
        assert!(!is_consumable_curable(immune));
        assert!(is_consumable_curable(ordinary));
        assert!(is_consumable_curable(&StatusEffect::SLOWNESS));
    }

    #[test]
    fn periodic_effect_intervals_follow_java_int_shift() {
        // Regeneration `50 >> amp`: 3 at amp 4, 1 at amp 5, 0 (every tick) at amp 6,
        // and Java masks the shift, so amp 32 is back to 50.
        let regeneration = RegenerationMobEffect;
        assert!(regeneration.should_apply_effect_tick(50, 0));
        assert!(!regeneration.should_apply_effect_tick(49, 0));
        assert!(!regeneration.should_apply_effect_tick(4, 4));
        assert!(regeneration.should_apply_effect_tick(4, 5));
        assert!(regeneration.should_apply_effect_tick(7, 6));
        assert!(!regeneration.should_apply_effect_tick(49, 32));
        assert!(regeneration.should_apply_effect_tick(0, 0));

        // Wither `40 >> amp`: 2 at amp 4, 1 at amp 5.
        let wither = WitherMobEffect;
        assert!(!wither.should_apply_effect_tick(3, 4));
        assert!(wither.should_apply_effect_tick(3, 5));

        // Poison `25 >> amp`: 1 at amp 4, 0 at amp 5, 25 again at amp 32.
        let poison = PoisonMobEffect;
        assert!(poison.should_apply_effect_tick(3, 5));
        assert!(!poison.should_apply_effect_tick(24, 32));
    }
}
