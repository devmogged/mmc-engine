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
    data_component_impl::{FoodImpl, food::ConsumableImpl},
    effect::StatusEffect,
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
    potion::Effect,
    tracked_data,
};
use pumpkin_nbt::compound::NbtCompound;
use std::sync::{Arc, PoisonError};

impl LivingEntity {
    /// Compute then durably settle one potion under the target's mutation fence.
    /// Damage and plugin-intercepted effects need different transaction participants.
    pub fn with_potion_checkpoint(
        &self,
        caller: &dyn EntityBase,
        item: &ItemStack,
        commit: impl FnOnce(&NbtCompound, &NbtCompound, bool) -> bool,
    ) -> bool {
        let Some(_fence) = self.entity.try_checkpoint_mutation() else {
            return false;
        };
        let player = caller.get_player();
        let creative = player.is_some_and(Player::is_creative);
        if item.item != &Item::POTION
            || item.item_count != 1
            || !self.is_alive()
            || player.is_some_and(Player::is_spectator)
            || item.get_data_component::<FoodImpl>().is_some()
            || item
                .get_data_component::<ConsumableImpl>()
                .is_none_or(|item| !item.effects.is_empty())
            || !Self::apply_use_remainder(item, item.clone(), false, |_| {})
                .are_equal(&ItemStack::new(1, &Item::GLASS_BOTTLE))
        {
            return false;
        }
        let world = self.entity.world.load_full();
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        let plugins = &server.plugin_manager;
        let shadow = self.potion_shadow(world);
        let before = self.potion_image();
        let mut updates = Vec::new();
        for (kind, duration, amplifier, ambient, show_particles, show_icon) in
            PotionContents::read_potion_effects(item)
        {
            if kind == &StatusEffect::INSTANT_DAMAGE || kind == &StatusEffect::INSTANT_HEALTH {
                let harms =
                    (kind == &StatusEffect::INSTANT_DAMAGE) != self.is_inverted_heal_and_harm();
                let gain = (f64::from(4_i32.wrapping_shl(u32::from(amplifier))) + 0.5) as i32;
                if harms || gain < 0 || plugins.has_handlers::<EntityRegainHealthEvent>() {
                    return false;
                }
                shadow
                    .health
                    .store((shadow.health.load() + gain as f32).min(shadow.get_max_health()));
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
                return false;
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
        let after = shadow.potion_image();
        if !commit(&before, &after, creative) {
            return false;
        }
        self.publish_potion(shadow, &updates);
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
        image
    }

    fn publish_potion(&self, shadow: Self, updates: &[(Effect, bool)]) {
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
        for (effect, _) in updates {
            for modifier in effect.effect_type.attribute_modifiers {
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
        for (effect, added) in updates {
            self.send_effect_update(effect, *added);
            if effect.effect_type == &StatusEffect::INVISIBILITY {
                self.entity.set_invisible(true);
            }
            if effect.effect_type == &StatusEffect::GLOWING {
                self.entity.set_glowing_from_effect(true);
            }
        }
        if !updates.is_empty() {
            self.sync_effect_particles();
        }
    }
}
