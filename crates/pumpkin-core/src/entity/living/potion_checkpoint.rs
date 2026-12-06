//! Projection of a detached vanilla potion before a cross-file commit.
use super::LivingEntity;
use crate::{
    entity::{
        Entity, EntityBase,
        attributes::AttributeInstance,
        player::{Player, statistics::StatisticCategory},
    },
    item::potion::PotionContents,
    plugin::api::events::entity::{
        entity_potion_effect::EntityPotionEffectEvent,
        entity_regain_health::EntityRegainHealthEvent,
    },
};
use pumpkin_data::{
    attributes::Attributes,
    data_component_impl::{
        FoodImpl, OminousBottleAmplifierImpl,
        food::{ConsumableImpl, ConsumeEffect},
    },
    effect::StatusEffect,
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
    potion::Effect,
    tracked_data,
};
use pumpkin_nbt::compound::NbtCompound;
use std::sync::{Arc, PoisonError};

pub struct PotionCheckpoint {
    before: NbtCompound,
    after: NbtCompound,
    shadow: LivingEntity,
    updates: Vec<(Effect, bool)>,
    removed: Vec<&'static StatusEffect>,
    creative: bool,
}

impl LivingEntity {
    /// Describe use time and the exact noncreative remainder for a supported detached drink.
    pub fn checkpointed_consumable_info(item: &ItemStack) -> Option<(u32, ItemStack)> {
        let use_data = item.get_data_component::<ConsumableImpl>()?;
        if item.item_count != 1
            || item.get_data_component::<FoodImpl>().is_some()
            || use_data
                .effects
                .iter()
                .any(|effect| !matches!(effect, ConsumeEffect::ClearAllEffects))
        {
            return None;
        }
        let ticks = u32::try_from(use_data.consume_ticks()).ok()?.max(1);
        let remainder = Self::apply_use_remainder(item, item.clone(), false, |_| {});
        Some((ticks, remainder))
    }

    /// Run native effect vetoes before taking the journal's save and mutation locks.
    pub fn prepare_potion_checkpoint(
        &self,
        caller: &dyn EntityBase,
        item: &ItemStack,
        potion_only: bool,
    ) -> Option<PotionCheckpoint> {
        let fence = self.entity.try_checkpoint_mutation()?;
        let player = caller.get_player();
        let creative = player.is_some_and(Player::is_creative);
        let (_, remainder) = Self::checkpointed_consumable_info(item)?;
        let use_data = item.get_data_component::<ConsumableImpl>()?;
        if !self.is_alive()
            || player.is_some_and(Player::is_spectator)
            || (potion_only
                && (item.item != &Item::POTION
                    || !use_data.effects.is_empty()
                    || !remainder.are_equal(&ItemStack::new(1, &Item::GLASS_BOTTLE))))
        {
            return None;
        }
        let world = self.entity.world.load_full();
        let server = world.server.upgrade()?;
        let plugins = &server.plugin_manager;
        let shadow = self.potion_shadow(world);
        let before = self.potion_image();
        drop(fence);
        let mut updates = Vec::new();
        let removed = if use_data
            .effects
            .iter()
            .any(|e| matches!(e, ConsumeEffect::ClearAllEffects))
        {
            shadow.clear_projected_effects()
        } else {
            Vec::new()
        };
        let effects = PotionContents::read_potion_effects(item);
        let ominous = item
            .get_data_component::<OminousBottleAmplifierImpl>()
            .map(|omen| {
                (
                    &StatusEffect::BAD_OMEN,
                    120_000,
                    omen.amplifier.clamp(0, 4) as u8,
                    false,
                    false,
                    true,
                )
            });
        for (kind, duration, amplifier, ambient, show_particles, show_icon) in
            effects.into_iter().chain(ominous)
        {
            if kind == &StatusEffect::INSTANT_DAMAGE || kind == &StatusEffect::INSTANT_HEALTH {
                let harms =
                    (kind == &StatusEffect::INSTANT_DAMAGE) != self.is_inverted_heal_and_harm();
                let gain = (f64::from(4_i32.wrapping_shl(u32::from(amplifier))) + 0.5) as i32;
                if harms || gain < 0 {
                    return None;
                }
                if gain != 0 {
                    let event = EntityRegainHealthEvent::new(self.entity.entity_id, gain as f32);
                    if !plugins.fire_blocking(&server, event).cancelled {
                        shadow.health.store(
                            (shadow.health.load() + gain as f32).min(shadow.get_max_health()),
                        );
                    }
                }
                continue;
            }
            let effect = Effect {
                effect_type: kind,
                duration: if duration == -1 { -1 } else { duration.max(1) },
                amplifier,
                ambient,
                show_particles,
                show_icon,
                blend: false,
            };
            if !self.can_be_affected(&effect) {
                continue;
            }
            if plugins.has_handlers::<EntityPotionEffectEvent>() {
                let event = EntityPotionEffectEvent::new(
                    self.entity.entity_id,
                    kind.translation_key.to_string(),
                    effect.duration,
                    amplifier,
                );
                if plugins.fire_blocking(&server, event).cancelled {
                    continue;
                }
            }
            let merged = shadow.merge_effect(effect);
            if merged.changed {
                shadow.apply_effect_modifiers(&merged.active);
                shadow
                    .health
                    .store(shadow.health.load().min(shadow.get_max_health()));
                shadow
                    .absorption
                    .store(shadow.get_absorption().min(shadow.get_max_absorption()));
                updates.push((merged.active, merged.added));
            }
            if kind == &StatusEffect::ABSORPTION {
                let granted = 4.0 * (f32::from(amplifier) + 1.0);
                shadow.absorption.store(
                    shadow
                        .get_absorption()
                        .max(granted)
                        .min(shadow.get_max_absorption()),
                );
            }
        }
        Some(PotionCheckpoint {
            before,
            after: shadow.potion_image(),
            shadow,
            updates,
            removed,
            creative,
        })
    }

    /// Compare the prepared state under the mutation fence and publish after the durable decision.
    pub fn with_potion_checkpoint(
        &self,
        caller: &dyn EntityBase,
        plan: PotionCheckpoint,
        commit: impl FnOnce(&NbtCompound, &NbtCompound, bool) -> bool,
    ) -> bool {
        let Some(_fence) = self.entity.try_checkpoint_mutation() else {
            return false;
        };
        if !self.is_alive()
            || caller.get_player().is_some_and(Player::is_spectator)
            || caller.get_player().is_some_and(Player::is_creative) != plan.creative
            || !Arc::ptr_eq(
                &self.entity.world.load_full(),
                &plan.shadow.entity.world.load_full(),
            )
            || self.entity.entity_uuid != plan.shadow.entity.entity_uuid
            || self.potion_image() != plan.before
            || !commit(&plan.before, &plan.after, plan.creative)
        {
            return false;
        }
        self.publish_potion(plan.shadow, &plan.updates, &plan.removed);
        true
    }

    /// Publish the native one-use notifications after the caller releases its checkpoint locks.
    pub fn notify_checkpointed_potion(&self, caller: &dyn EntityBase, item: &ItemStack) {
        if let Some(player) = caller.get_player() {
            player.send_health();
            player.increment_stat(StatisticCategory::Used, i32::from(item.item.id), 1);
        }
        self.play_consume_sound(caller, item);
        self.notify_consumption(caller, item);
    }

    fn potion_shadow(&self, world: Arc<crate::world::World>) -> Self {
        let shadow = Self::new(Entity::from_uuid_with_id(
            -1,
            self.entity.entity_uuid,
            world,
            self.entity.pos.load(),
            self.entity.entity_type,
        ));
        shadow.health.store(self.health.load());
        shadow.absorption.store(self.get_absorption());
        *shadow
            .active_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = self
            .active_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        *shadow
            .hidden_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = self
            .hidden_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        *shadow
            .attributes
            .write()
            .unwrap_or_else(PoisonError::into_inner) = self
            .attributes
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(&key, attribute)| {
                let mut copy = AttributeInstance::new(attribute.base_value);
                copy.modifiers.clone_from(&attribute.modifiers);
                copy.permanent_modifiers
                    .clone_from(&attribute.permanent_modifiers);
                (key, copy)
            })
            .collect();
        shadow
    }

    fn potion_image(&self) -> NbtCompound {
        let mut image = NbtCompound::new();
        self.write_living_nbt(&mut image);
        if let Some(effects) = image.get_list("active_effects") {
            let mut effects = effects.to_vec();
            effects.sort_by_cached_key(|tag| {
                tag.extract_compound()
                    .and_then(|effect| effect.get_string("id"))
                    .map(str::to_owned)
            });
            image.put_list("active_effects", effects);
        }
        image
    }

    fn clear_projected_effects(&self) -> Vec<&'static StatusEffect> {
        let kinds: Vec<_> = self
            .active_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(kind, _)| kind)
            .collect();
        self.hidden_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        let mut attrs = self
            .attributes
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        for kind in &kinds {
            for modifier in kind.attribute_modifiers {
                if let Some(attribute) = attrs.get_mut(&modifier.attribute.id) {
                    attribute.remove_modifier(modifier.id);
                }
            }
        }
        drop(attrs);
        if kinds.contains(&&StatusEffect::ABSORPTION) {
            self.absorption.store(0.0);
        }
        if kinds.contains(&&StatusEffect::HEALTH_BOOST) {
            self.health
                .store(self.health.load().min(self.get_max_health()));
        }
        kinds
    }

    fn publish_potion(
        &self,
        shadow: Self,
        updates: &[(Effect, bool)],
        removed: &[&'static StatusEffect],
    ) {
        let health = shadow.health.load();
        let absorption = shadow.get_absorption();
        self.health.store(health);
        self.absorption.store(absorption);
        self.entity
            .set_synced_data(tracked_data::living_entity::DATA_HEALTH_ID, health);
        if self.entity.entity_type == &EntityType::PLAYER {
            self.entity
                .set_synced_data(tracked_data::player::DATA_PLAYER_ABSORPTION_ID, absorption);
        }
        *self
            .active_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = shadow
            .active_effects
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        *self
            .hidden_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = shadow
            .hidden_effects
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let mut attributes = vec![Attributes::MAX_ABSORPTION];
        for kind in removed
            .iter()
            .copied()
            .chain(updates.iter().map(|(effect, _)| effect.effect_type))
        {
            for modifier in kind.attribute_modifiers {
                if !attributes.iter().any(|a| a.id == modifier.attribute.id) {
                    attributes.push(modifier.attribute.clone());
                }
            }
        }
        let mut current = self
            .attributes
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut projected = shadow
            .attributes
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        for attribute in &attributes {
            if let Some(after) = projected.remove(&attribute.id) {
                current.insert(attribute.id, after);
            }
        }
        drop(current);
        crate::entity::attributes::send_attribute_updates_for_living(self, attributes);
        for kind in removed {
            self.entity
                .world
                .load()
                .send_remove_mob_effect(&self.entity, kind);
            if *kind == &StatusEffect::INVISIBILITY {
                self.entity.set_invisible(false);
            }
            if *kind == &StatusEffect::GLOWING {
                self.entity.set_glowing_from_effect(false);
            }
        }
        for (effect, added) in updates {
            self.send_effect_update(effect, *added);
            if effect.effect_type == &StatusEffect::INVISIBILITY {
                self.entity.set_invisible(true);
            }
            if effect.effect_type == &StatusEffect::GLOWING {
                self.entity.set_glowing_from_effect(true);
            }
            if *added && let Some(sound) = effect.effect_type.apply_sound {
                self.entity.world.load().play_sound_fine(
                    sound,
                    self.entity.entity_type.sound_source,
                    &self.entity.pos.load(),
                    1.0,
                    1.0,
                );
            }
        }
        if !updates.is_empty() || !removed.is_empty() {
            self.sync_effect_particles();
        }
    }
}
