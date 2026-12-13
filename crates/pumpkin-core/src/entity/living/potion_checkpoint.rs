//! Projection of detached consumption before a cross-file commit.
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
        EntityDamageAcceptedEvent, EntityDamageEvent, EntityDamageFinalEvent,
        EntityDamageObservedEvent,
    },
};
use pumpkin_data::{
    attributes::Attributes,
    damage::DamageType,
    data_component_impl::{
        FoodImpl, IDSet, IdOr, OminousBottleAmplifierImpl, SuspiciousStewEffectsImpl,
        food::{ConsumableImpl, ConsumeEffect},
    },
    effect::StatusEffect,
    entity::EntityType,
    item::Item,
    item_stack::ItemStack,
    potion::Effect,
    sound::{Sound, SoundCategory},
    tag::{self, Taggable},
    tracked_data,
};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_util::math::vector3::Vector3;
use std::sync::{Arc, PoisonError, atomic::Ordering::Relaxed};

pub struct PreparedConsumption {
    before: NbtCompound,
    shadow: LivingEntity,
    food: Option<(u8, f32)>,
    updates: Vec<EffectUpdate>,
    movement: Option<Movement>,
    sounds: Vec<(Sound, Vector3<f64>)>,
    damage_preimage: (i32, f32),
    hit: Option<MagicHit>,
}

pub struct ConsumptionFeedback {
    movement: Option<Movement>,
    detached: Option<(Arc<dyn EntityBase>, Vec<VarInt>)>,
    sounds: Vec<(Sound, Vector3<f64>)>,
    hit: Option<MagicHit>,
    effects_changed: bool,
}

struct MagicHit {
    event: EntityDamageEvent,
    health_damage: f32,
    absorbed: f32,
    full: bool,
}

enum EffectUpdate {
    Add(Effect, bool),
    Remove(&'static StatusEffect),
}

struct Movement {
    from: Vector3<f64>,
    to: Vector3<f64>,
    vehicle: Option<Arc<dyn EntityBase>>,
}

impl LivingEntity {
    /// Describe use time and the exact noncreative remainder for a detached consumable.
    #[must_use]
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

    #[must_use]
    pub fn consumable_uses_world(item: &ItemStack) -> bool {
        item.get_data_component::<ConsumableImpl>()
            .is_some_and(|use_data| {
                use_data
                    .effects
                    .iter()
                    .any(|effect| matches!(effect, ConsumeEffect::TeleportRandomly(_)))
            })
    }

    /// Invoke native admission on the real entity before taking save or exclusive mutation locks.
    pub fn prepare_potion_checkpoint(
        &self,
        caller: &dyn EntityBase,
        item: &ItemStack,
    ) -> Option<PreparedConsumption> {
        let player = caller.get_player();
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
            return None;
        }
        self.prepare_consumption(caller, item)
    }

    /// Prepare a detached consumable whose hunger change belongs to this checkpoint.
    pub fn prepare_checkpointed_consumable(
        &self,
        caller: &dyn EntityBase,
        item: &ItemStack,
    ) -> Option<PreparedConsumption> {
        Self::checkpointed_consumable_info(item)?;
        self.prepare_consumption_projected(caller, item, true)
    }

    pub fn prepare_consumption(
        &self,
        caller: &dyn EntityBase,
        item: &ItemStack,
    ) -> Option<PreparedConsumption> {
        self.prepare_consumption_projected(caller, item, false)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "project effects in native component order"
    )]
    fn prepare_consumption_projected(
        &self,
        caller: &dyn EntityBase,
        item: &ItemStack,
        journal_hunger: bool,
    ) -> Option<PreparedConsumption> {
        let world = self.entity.world.load_full();
        let server = world.server.upgrade()?;
        let player = caller.get_player();
        if !self.is_alive() || player.is_some_and(Player::is_spectator) {
            return None;
        }
        let mut plan = {
            let _fence = self.entity.try_checkpoint_mutation()?;
            let food = if journal_hunger
                && let (Some(player), Some(nutrition)) =
                    (player, item.get_data_component::<FoodImpl>())
            {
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
            PreparedConsumption {
                before: self.potion_image(player.filter(|_| food.is_some())),
                shadow: self.potion_shadow(world),
                food,
                updates: Vec::new(),
                movement: None,
                sounds: Vec::new(),
                damage_preimage: (
                    self.hurt_cooldown.load(Relaxed),
                    self.last_damage_taken.load(),
                ),
                hit: None,
            }
        };
        let origin = plan.shadow.entity.pos.load();
        let mut position = origin;
        let consumable = item.get_data_component::<ConsumableImpl>()?;
        for effect in consumable.effects.as_ref() {
            match effect {
                ConsumeEffect::ApplyEffects((effects, chance)) => {
                    if !consume_effect_probability_applies(*chance, rand::random()) {
                        continue;
                    }
                    for effect in effects.iter() {
                        let Some(effect_type) =
                            crate::entity::effect::resolve_status_effect(&effect.effect_id)
                        else {
                            continue;
                        };
                        let Ok(amplifier) = u8::try_from(effect.amplifier) else {
                            continue;
                        };
                        plan.add(
                            self,
                            Effect {
                                effect_type,
                                duration: effect.duration,
                                amplifier,
                                ambient: effect.ambient,
                                show_particles: effect.show_particles,
                                show_icon: effect.show_icon,
                                blend: false,
                            },
                        );
                    }
                }
                ConsumeEffect::ClearAllEffects => {
                    let effects: Vec<_> = plan
                        .shadow
                        .active_effects
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .keys()
                        .copied()
                        .filter(|effect| crate::entity::effect::is_consumable_curable(effect))
                        .collect();
                    for effect in effects {
                        plan.remove(effect);
                    }
                }
                ConsumeEffect::RemoveEffects(IDSet::IDs(ids)) => {
                    for effect in ids.iter() {
                        plan.remove(effect);
                    }
                }
                ConsumeEffect::RemoveEffects(IDSet::Tag(tag)) => {
                    for effect in plan.shadow.active_effects_in_tag(&server, tag) {
                        plan.remove(effect);
                    }
                }
                ConsumeEffect::TeleportRandomly(diameter) => {
                    if !diameter.is_finite() || *diameter < 0.0 {
                        return None;
                    }
                    let player = caller.get_player()?;
                    let movement = plan.movement.get_or_insert_with(|| Movement {
                        from: origin,
                        to: origin,
                        vehicle: self.entity.get_vehicle(),
                    });
                    if let Some(target) = self.find_random_teleport_target(position, *diameter)
                        && player.allow_local_teleport_from(position, target)
                    {
                        position = target;
                        movement.to = target;
                    }
                }
                ConsumeEffect::PlaySound(IdOr::Id(sound)) => plan.sounds.push((*sound, position)),
                _ => {}
            }
        }
        for (kind, duration, amplifier, ambient, show_particles, show_icon) in
            PotionContents::read_potion_effects(item)
        {
            if kind == &StatusEffect::INSTANT_DAMAGE || kind == &StatusEffect::INSTANT_HEALTH {
                let harms =
                    (kind == &StatusEffect::INSTANT_DAMAGE) != self.is_inverted_heal_and_harm();
                let base = if harms { 6i32 } else { 4i32 };
                let amount = (f64::from(base.wrapping_shl(u32::from(amplifier))) + 0.5) as i32;
                if harms {
                    plan.harm(self, caller.get_player()?, amount as f32)?;
                } else if amount < 0 {
                    return None;
                } else if amount != 0 && self.allows_heal(amount as f32) {
                    let shadow = &plan.shadow;
                    shadow
                        .health
                        .store((shadow.health.load() + amount as f32).min(shadow.get_max_health()));
                }
                continue;
            }
            plan.add(
                self,
                Effect {
                    effect_type: kind,
                    duration: if duration == -1 { -1 } else { duration.max(1) },
                    amplifier,
                    ambient,
                    show_particles,
                    show_icon,
                    blend: false,
                },
            );
        }
        if let Some(ominous) = item.get_data_component::<OminousBottleAmplifierImpl>() {
            plan.add(
                self,
                Effect {
                    effect_type: &StatusEffect::BAD_OMEN,
                    duration: 120_000,
                    amplifier: ominous.amplifier.clamp(0, 4) as u8,
                    ambient: false,
                    show_particles: false,
                    show_icon: true,
                    blend: false,
                },
            );
        }
        if let Some(stew) = item.get_data_component::<SuspiciousStewEffectsImpl>() {
            for entry in stew.effects.as_ref() {
                if let Some(effect_type) = StatusEffect::from_minecraft_name(&entry.effect) {
                    plan.add(
                        self,
                        Effect {
                            effect_type,
                            duration: entry.duration,
                            amplifier: 0,
                            ambient: false,
                            show_particles: true,
                            show_icon: true,
                            blend: false,
                        },
                    );
                }
            }
        }
        Some(plan)
    }

    /// Revalidate the projected preimage before settling the archive and publishing.
    pub fn with_consumption_checkpoint(
        &self,
        caller: &dyn EntityBase,
        prepared: PreparedConsumption,
        commit: impl FnOnce(&NbtCompound, &NbtCompound, bool) -> bool,
    ) -> Option<ConsumptionFeedback> {
        let _fence = self.entity.try_checkpoint_mutation()?;
        let player = caller.get_player();
        if !self.is_alive()
            || self.entity.is_removed()
            || player.is_some_and(Player::is_spectator)
            || !Arc::ptr_eq(
                &self.entity.world.load(),
                &prepared.shadow.entity.world.load(),
            )
            || self.entity.entity_uuid != prepared.shadow.entity.entity_uuid
            || self.potion_image(player.filter(|_| prepared.food.is_some())) != prepared.before
            || (prepared.hit.is_some()
                && (self.hurt_cooldown.load(Relaxed) != prepared.damage_preimage.0
                    || self.last_damage_taken.load().to_bits()
                        != prepared.damage_preimage.1.to_bits()
                    || self.entity.is_invulnerable_to(&DamageType::MAGIC, None)
                    || !self.equipment_matches(&prepared.shadow)))
        {
            return None;
        }
        let creative = player.is_some_and(Player::is_creative);
        let mut after = prepared.shadow.potion_image(None);
        if let Some((level, saturation)) = prepared.food {
            after.put_int("foodLevel", i32::from(level));
            after.put_float("foodSaturationLevel", saturation);
        }
        let vehicle_fence = if let Some(movement) = &prepared.movement {
            movement.write(&mut after);
            match &movement.vehicle {
                Some(vehicle) => Some(vehicle.get_entity().try_checkpoint_mutation()?),
                None => None,
            }
        } else {
            None
        };
        if prepared
            .movement
            .as_ref()
            .is_some_and(|movement| !movement.matches(&self.entity))
        {
            return None;
        }
        let mut before = prepared.before;
        if let Some(movement) = &prepared.movement {
            before.put_list("Pos", position_tag(movement.from));
        }
        if !commit(&before, &after, creative) {
            return None;
        }
        if let (Some(player), Some((level, saturation))) = (player, prepared.food) {
            player.hunger_manager.set_level(level);
            player.hunger_manager.set_saturation(saturation);
        }
        if let Some(hit) = &prepared.hit {
            self.last_damage_taken.store(hit.event.damage);
            self.hurt_cooldown
                .store(prepared.shadow.hurt_cooldown.load(Relaxed), Relaxed);
            self.cold
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(Box::default)
                .last_damage_type = Some(DamageType::MAGIC);
            self.last_damage_attacker.store(0, Relaxed);
            self.last_damage_stamp
                .store(self.entity.world.load().get_world_age(), Relaxed);
        }
        let mut detached = None;
        if let (Some(movement), Some(player)) = (&prepared.movement, caller.get_player()) {
            detached = movement.vehicle.as_ref().and_then(|vehicle| {
                vehicle
                    .get_entity()
                    .detach_passenger_fenced(self.entity.entity_id)
            });
            if detached.is_some() {
                player.clear_saved_vehicle();
            }
            if movement.from != movement.to {
                self.entity.set_pos_fenced(movement.to);
                self.entity.fall_distance.store(0.0);
                self.reset_current_impulse_context();
            }
        }
        self.publish_potion(prepared.shadow, &prepared.updates);
        drop(vehicle_fence);
        Some(ConsumptionFeedback {
            movement: prepared.movement,
            detached,
            sounds: prepared.sounds,
            hit: prepared.hit,
            effects_changed: !prepared.updates.is_empty(),
        })
    }

    pub fn publish_consumption_feedback(
        &self,
        caller: &dyn EntityBase,
        feedback: ConsumptionFeedback,
    ) {
        if let (Some(movement), Some(player)) = (feedback.movement, caller.get_player()) {
            if let (Some(vehicle), Some(detached)) = (movement.vehicle, feedback.detached) {
                vehicle
                    .get_entity()
                    .notify_detached_passenger(self.entity.entity_id, detached);
            }
            if movement.from != movement.to {
                let yaw = self.entity.yaw.load();
                let pitch = self.entity.pitch.load();
                let world = self.entity.world.load_full();
                player.send_teleport_correction(movement.to, yaw, pitch);
                player.broadcast_local_teleport(&world, movement.to, yaw, pitch);
                self.publish_consume_teleport(caller, &world, movement.from, movement.to);
            }
        }
        for (sound, position) in feedback.sounds {
            self.entity
                .world
                .load()
                .play_sound(sound, SoundCategory::Neutral, &position);
        }
        if let (Some(hit), Some(player)) = (feedback.hit, caller.get_player()) {
            self.notify_magic_hit(player, hit);
        }
        if feedback.effects_changed {
            self.trigger_effects_changed(None);
        }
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
        shadow
            .hurt_cooldown
            .store(self.hurt_cooldown.load(Relaxed), Relaxed);
        shadow
            .last_damage_taken
            .store(self.last_damage_taken.load());
        *shadow
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = self
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let active_effects = self
            .active_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        *shadow
            .active_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = active_effects;
        let hidden_effects = self
            .cold
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_deref()
            .map(|cold| cold.hidden_effects.clone());
        if let Some(hidden_effects) = hidden_effects
            && !hidden_effects.is_empty()
        {
            shadow
                .cold
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_with(Box::default)
                .hidden_effects = hidden_effects;
        }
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

    fn equipment_matches(&self, shadow: &Self) -> bool {
        let live = self
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let projected = shadow
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        live.equipment.len() == projected.equipment.len()
            && live.equipment.iter().all(|(slot, item)| {
                projected
                    .equipment
                    .get(slot)
                    .is_some_and(|other| item.are_equal(other))
            })
    }

    fn notify_magic_hit(&self, player: &Player, hit: MagicHit) {
        use crate::entity::player::statistics::CustomStatistic;
        let world = self.entity.world.load_full();
        if hit.full {
            world.broadcast_damage_event(
                &self.entity,
                i32::from(DamageType::MAGIC.id),
                None,
                None,
                None,
            );
            self.make_voice_sound(player, self.hurt_sound(player));
            if !DamageType::MAGIC.has_tag(&tag::DamageType::MINECRAFT_NO_IMPACT) {
                self.entity.mark_hurt();
            }
            if !DamageType::MAGIC.has_tag(&tag::DamageType::MINECRAFT_NO_KNOCKBACK) {
                self.deal_default_knockback(player, None, None, None, hit.event.damage);
            }
        }
        for (amount, statistic) in [
            (hit.health_damage, CustomStatistic::DamageTaken),
            (hit.absorbed, CustomStatistic::DamageAbsorbed),
        ] {
            if amount > 0.0 {
                player.increment_stat(
                    StatisticCategory::Custom,
                    statistic as i32,
                    (amount * 10.0).round() as i32,
                );
            }
        }
        if let Some(server) = world.server.upgrade() {
            server.plugin_manager.fire_blocking(
                &server,
                EntityDamageAcceptedEvent {
                    hit: hit.event,
                    health_damage: hit.health_damage,
                    absorbed_damage: hit.absorbed,
                },
            );
        }
    }

    fn publish_potion(&self, shadow: Self, updates: &[EffectUpdate]) {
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
        let shadow_hidden = shadow
            .cold
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .map(|cold| cold.hidden_effects)
            .unwrap_or_default();
        let mut self_cold = self.cold.lock().unwrap_or_else(PoisonError::into_inner);
        if shadow_hidden.is_empty() {
            if let Some(cold) = self_cold.as_deref_mut() {
                cold.hidden_effects.clear();
            }
        } else {
            self_cold.get_or_insert_with(Box::default).hidden_effects = shadow_hidden;
        }
        drop(self_cold);
        let mut attributes = vec![Attributes::MAX_ABSORPTION];
        for update in updates {
            let kind = match update {
                EffectUpdate::Add(effect, _) => effect.effect_type,
                EffectUpdate::Remove(kind) => kind,
            };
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
        for update in updates {
            match update {
                EffectUpdate::Add(effect, added) => {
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
                EffectUpdate::Remove(effect) => {
                    if *effect == &StatusEffect::INVISIBILITY {
                        self.entity.set_invisible(false);
                    }
                    if *effect == &StatusEffect::GLOWING {
                        self.entity.set_glowing_from_effect(false);
                    }
                    self.entity
                        .world
                        .load()
                        .send_remove_mob_effect(&self.entity, effect);
                }
            }
        }
        if !updates.is_empty() {
            self.sync_effect_particles();
        }
    }
}

impl Movement {
    fn matches(&self, entity: &Entity) -> bool {
        entity.pos.load() == self.from
            && self
                .vehicle
                .as_ref()
                .is_none_or(|v| v.get_entity().has_passenger(entity.entity_id))
            && entity
                .get_vehicle()
                .as_ref()
                .map(|v| v.get_entity().entity_uuid)
                == self.vehicle.as_ref().map(|v| v.get_entity().entity_uuid)
    }

    fn write(&self, nbt: &mut NbtCompound) {
        if self.from != self.to {
            nbt.put_list("Pos", position_tag(self.to));
            nbt.put_double("fall_distance", 0.0);
        }
        if self.vehicle.is_some() {
            nbt.put_bool("moddedmc:dismount", true);
        }
    }
}

fn position_tag(position: Vector3<f64>) -> Vec<NbtTag> {
    [position.x, position.y, position.z]
        .into_iter()
        .map(NbtTag::Double)
        .collect()
}

impl PreparedConsumption {
    fn harm(&mut self, live: &LivingEntity, player: &Player, amount: f32) -> Option<()> {
        let kind = DamageType::MAGIC;
        if super::super::player::player_damage_vetoed(player, &kind, amount, None, None)
            || !player.has_client_loaded()
            || live.entity.is_invulnerable_to(&kind, None)
            || amount == 0.0
        {
            return Some(());
        }
        if self.hit.is_some()
            || !kind.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_ARMOR)
            || !kind.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_SHIELD)
            || kind.exhaustion != 0.0
        {
            return None;
        }
        let shadow = &self.shadow;
        let server = live.entity.world.load().server.upgrade()?;
        let plugins = &server.plugin_manager;
        let event = EntityDamageEvent::new(live.entity_id(), kind, amount.max(0.0));
        plugins.fire_blocking(&server, EntityDamageObservedEvent { hit: event.clone() });
        let event = plugins.fire_blocking(&server, event);
        if event.cancelled {
            return Some(());
        }
        if !event.damage.is_finite() {
            return None;
        }
        let full = self.damage_preimage.0 <= 10
            || kind.has_tag(&tag::DamageType::MINECRAFT_BYPASSES_COOLDOWN);
        let incoming = if full {
            event.damage
        } else {
            event.damage - self.damage_preimage.1
        };
        if !full && incoming <= 0.0 {
            return Some(());
        }
        let reduced = shadow.get_damage_after_magic_absorb(incoming, &kind, shadow, None);
        let absorption = shadow.get_absorption();
        let health = shadow.health.load();
        let checked = plugins.fire_blocking(
            &server,
            EntityDamageFinalEvent {
                hit: EntityDamageEvent::new(live.entity_id(), kind, reduced),
                lethal: reduced >= health + absorption,
                absorption,
            },
        );
        let damage = if checked.hit.damage.is_finite() {
            checked.hit.damage.max(0.0)
        } else {
            reduced
        };
        let health_damage = (damage - absorption).max(0.0);
        if health_damage >= health {
            // Death, including totem and inventory drops, requires its own participant.
            return None;
        }
        let absorbed = damage - health_damage;
        shadow.health.store(health - health_damage);
        shadow.absorption.store((absorption - absorbed).max(0.0));
        if full {
            shadow.hurt_cooldown.store(20, Relaxed);
        }
        self.hit = Some(MagicHit {
            event,
            health_damage,
            absorbed,
            full,
        });
        Some(())
    }

    fn add(&mut self, live: &LivingEntity, effect: Effect) {
        if !live.allows_effect(&effect) {
            return;
        }
        let kind = effect.effect_type;
        let amplifier = effect.amplifier;
        let shadow = &self.shadow;
        let merged = shadow.merge_effect(effect);
        if merged.changed {
            shadow.apply_effect_modifiers(&merged.active);
            shadow
                .health
                .store(shadow.health.load().min(shadow.get_max_health()));
            shadow
                .absorption
                .store(shadow.get_absorption().min(shadow.get_max_absorption()));
            self.updates
                .push(EffectUpdate::Add(merged.active, merged.added));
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

    fn remove(&mut self, effect: &'static StatusEffect) {
        let shadow = &self.shadow;
        if let Some(cold) = shadow
            .cold
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_deref_mut()
        {
            cold.hidden_effects.remove(effect);
        }
        if shadow
            .active_effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(effect)
            .is_none()
        {
            return;
        }
        for modifier in effect.attribute_modifiers {
            shadow.update_attribute(modifier.attribute, |attr| {
                attr.remove_modifier(modifier.id);
            });
        }
        if effect == &StatusEffect::ABSORPTION {
            shadow.absorption.store(0.0);
        }
        if effect == &StatusEffect::HEALTH_BOOST {
            shadow
                .health
                .store(shadow.health.load().min(shadow.get_max_health()));
        }
        self.updates.push(EffectUpdate::Remove(effect));
    }
}
