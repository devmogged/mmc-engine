//! Projection of a detached vanilla potion before a cross-file commit.
use super::{LivingEntity, consume_effect_probability_applies};
use crate::{
    entity::{
        Entity, EntityBase,
        attributes::AttributeInstance,
        hunger::HungerManager,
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
        FoodImpl, IDSet, OminousBottleAmplifierImpl, SuspiciousStewEffectsImpl,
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
    changes: Vec<EffectChange>,
    food: Option<(u8, f32)>,
    creative: bool,
}

enum EffectChange {
    Applied(Effect, bool),
    Removed(&'static StatusEffect),
}

impl EffectChange {
    fn kind(&self) -> &'static StatusEffect {
        match self {
            Self::Applied(effect, _) => effect.effect_type,
            Self::Removed(kind) => kind,
        }
    }
}

impl LivingEntity {
    /// Describe use time and the exact noncreative remainder for a supported detached drink.
    pub fn checkpointed_consumable_info(item: &ItemStack) -> Option<(u32, ItemStack)> {
        let use_data = item.get_data_component::<ConsumableImpl>()?;
        if item.item_count != 1
            || item.get_data_component::<FoodImpl>().is_some_and(|food| {
                u8::try_from(food.nutrition).is_err() || !food.saturation.is_finite()
            })
            || use_data.effects.iter().any(|effect| {
                matches!(effect, ConsumeEffect::TeleportRandomly(diameter) if !diameter.is_finite() || *diameter < 0.0)
            })
        {
            return None;
        }
        let ticks = u32::try_from(use_data.consume_ticks()).ok()?.max(1);
        let remainder = Self::apply_use_remainder(item, item.clone(), false, |_| {});
        Some((ticks, remainder))
    }

    pub fn consumable_uses_world(item: &ItemStack) -> bool {
        item.get_data_component::<ConsumableImpl>()
            .is_some_and(|use_data| {
                use_data
                    .effects
                    .iter()
                    .any(|effect| matches!(effect, ConsumeEffect::TeleportRandomly(_)))
            })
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
        let nutrition = item.get_data_component::<FoodImpl>();
        if !self.is_alive()
            || Self::consumable_uses_world(item)
            || player.is_some_and(Player::is_spectator)
            || (potion_only
                && (item.item != &Item::POTION
                    || nutrition.is_some()
                    || !use_data.effects.is_empty()
                    || !remainder.are_equal(&ItemStack::new(1, &Item::GLASS_BOTTLE))))
        {
            return None;
        }
        let world = self.entity.world.load_full();
        let server = world.server.upgrade()?;
        let plugins = &server.plugin_manager;
        let shadow = self.potion_shadow(world);
        let food = if let (Some(player), Some(nutrition)) = (player, nutrition) {
            if !player.can_eat(nutrition.can_always_eat) {
                return None;
            }
            Some(HungerManager::after_eating(
                player.get_food_level(),
                player.get_saturation(),
                u8::try_from(nutrition.nutrition).ok()?,
                nutrition.saturation,
            ))
        } else {
            None
        };
        let before = self.potion_image(player.filter(|_| food.is_some()));
        drop(fence);
        let mut changes = Vec::new();
        for effect in use_data.effects.iter() {
            match effect {
                ConsumeEffect::ApplyEffects((effects, probability))
                    if consume_effect_probability_applies(*probability, rand::random()) =>
                {
                    for entry in effects.iter() {
                        let Some(effect_type) =
                            crate::entity::effect::resolve_status_effect(&entry.effect_id)
                        else {
                            continue;
                        };
                        let Ok(amplifier) = u8::try_from(entry.amplifier) else {
                            continue;
                        };
                        self.project_effect(
                            &server,
                            &shadow,
                            Effect {
                                effect_type,
                                duration: entry.duration,
                                amplifier,
                                ambient: entry.ambient,
                                show_particles: entry.show_particles,
                                show_icon: entry.show_icon,
                                blend: false,
                            },
                            &mut changes,
                        );
                    }
                }
                ConsumeEffect::ClearAllEffects => {
                    let kinds: Vec<_> = shadow
                        .active_effects
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .keys()
                        .copied()
                        .collect();
                    shadow.remove_projected_effects(kinds, &mut changes);
                }
                ConsumeEffect::RemoveEffects(IDSet::IDs(kinds)) => {
                    shadow.remove_projected_effects(kinds.iter().copied(), &mut changes);
                }
                ConsumeEffect::RemoveEffects(IDSet::Tag(tag)) => {
                    let kinds = shadow.active_effects_in_tag(&server, tag);
                    shadow.remove_projected_effects(kinds, &mut changes);
                }
                _ => {}
            }
        }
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
            self.project_effect(
                &server,
                &shadow,
                Effect {
                    effect_type: kind,
                    duration: if duration == -1 { -1 } else { duration.max(1) },
                    amplifier,
                    ambient,
                    show_particles,
                    show_icon,
                    blend: false,
                },
                &mut changes,
            );
        }
        if let Some(stew) = item.get_data_component::<SuspiciousStewEffectsImpl>() {
            for entry in stew.effects.iter() {
                if let Some(effect_type) = StatusEffect::from_minecraft_name(&entry.effect) {
                    self.project_effect(
                        &server,
                        &shadow,
                        Effect {
                            effect_type,
                            duration: entry.duration,
                            amplifier: 0,
                            ambient: false,
                            show_particles: true,
                            show_icon: true,
                            blend: false,
                        },
                        &mut changes,
                    );
                }
            }
        }
        let mut after = shadow.potion_image(None);
        if let Some((level, saturation)) = food {
            after.put_int("foodLevel", i32::from(level));
            after.put_float("foodSaturationLevel", saturation);
        }
        Some(PotionCheckpoint {
            before,
            after,
            shadow,
            changes,
            food,
            creative,
        })
    }

    fn project_effect(
        &self,
        server: &Arc<crate::server::Server>,
        shadow: &Self,
        effect: Effect,
        changes: &mut Vec<EffectChange>,
    ) {
        if !self.can_be_affected(&effect) {
            return;
        }
        let kind = effect.effect_type;
        let amplifier = effect.amplifier;
        let plugins = &server.plugin_manager;
        if plugins.has_handlers::<EntityPotionEffectEvent>() {
            let event = EntityPotionEffectEvent::new(
                self.entity.entity_id,
                kind.translation_key.to_string(),
                effect.duration,
                amplifier,
            );
            if plugins.fire_blocking(server, event).cancelled {
                return;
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
            changes.push(EffectChange::Applied(merged.active, merged.added));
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
            || self.potion_image(caller.get_player().filter(|_| plan.food.is_some())) != plan.before
            || !commit(&plan.before, &plan.after, plan.creative)
        {
            return false;
        }
        self.publish_potion(plan.shadow, &plan.changes);
        if let (Some(player), Some((level, saturation))) = (caller.get_player(), plan.food) {
            player.hunger_manager.level.store(level);
            player.hunger_manager.saturation.store(saturation);
        }
        true
    }

    /// Publish the native one-use notifications after the caller releases its checkpoint locks.
    pub fn notify_checkpointed_potion(&self, caller: &dyn EntityBase, item: &ItemStack) {
        if let Some(player) = caller.get_player() {
            player.send_health();
            player.increment_stat(StatisticCategory::Used, i32::from(item.item.id), 1);
        }
        self.play_consume_sound(caller, item);
        if let Some(use_data) = item.get_data_component::<ConsumableImpl>() {
            for effect in use_data.effects.iter() {
                if let ConsumeEffect::PlaySound(pumpkin_data::data_component_impl::IdOr::Id(
                    sound,
                )) = effect
                {
                    self.entity.world.load().play_sound(
                        *sound,
                        pumpkin_data::sound::SoundCategory::Neutral,
                        &self.entity.pos.load(),
                    );
                }
            }
        }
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

    fn potion_image(&self, player_hunger: Option<&Player>) -> NbtCompound {
        let mut image = NbtCompound::new();
        self.write_living_nbt(&mut image);
        if let Some(player) = player_hunger {
            image.put_int("foodLevel", i32::from(player.get_food_level()));
            image.put_float("foodSaturationLevel", player.get_saturation());
        }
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

    fn remove_projected_effects(
        &self,
        kinds: impl IntoIterator<Item = &'static StatusEffect>,
        changes: &mut Vec<EffectChange>,
    ) {
        let active = &mut *self
            .active_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let hidden = &mut *self
            .hidden_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for kind in kinds {
            hidden.remove(kind);
            if active.remove(kind).is_none() {
                continue;
            }
            {
                let mut attrs = self
                    .attributes
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                for modifier in kind.attribute_modifiers {
                    if let Some(attribute) = attrs.get_mut(&modifier.attribute.id) {
                        attribute.remove_modifier(modifier.id);
                    }
                }
            }
            if kind == &StatusEffect::ABSORPTION {
                self.absorption.store(0.0);
            }
            if kind == &StatusEffect::HEALTH_BOOST {
                self.health
                    .store(self.health.load().min(self.get_max_health()));
            }
            changes.push(EffectChange::Removed(kind));
        }
    }

    fn publish_potion(&self, shadow: Self, changes: &[EffectChange]) {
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
        for kind in changes.iter().map(EffectChange::kind) {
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
        for change in changes {
            let adding = match change {
                EffectChange::Removed(kind) => {
                    self.entity
                        .world
                        .load()
                        .send_remove_mob_effect(&self.entity, kind);
                    false
                }
                EffectChange::Applied(effect, added) => {
                    self.send_effect_update(effect, *added);
                    if *added && let Some(sound) = effect.effect_type.apply_sound {
                        self.entity.world.load().play_sound_fine(
                            sound,
                            self.entity.entity_type.sound_source,
                            &self.entity.pos.load(),
                            1.0,
                            1.0,
                        );
                    }
                    true
                }
            };
            if change.kind() == &StatusEffect::INVISIBILITY {
                self.entity.set_invisible(adding);
            }
            if change.kind() == &StatusEffect::GLOWING {
                self.entity.set_glowing_from_effect(adding);
            }
        }
        if !changes.is_empty() {
            self.sync_effect_particles();
        }
    }
}
