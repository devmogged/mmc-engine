use crate::entity::projectile::owner::ProjectileOwner;
use crate::{
    entity::{Entity, EntityBase, projectile::ThrownItemEntity},
    server::Server,
    world::World,
};
use pumpkin_data::damage::DamageType;
use pumpkin_data::data_component_impl::FireworksImpl;
use pumpkin_data::entity::EntityStatus;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_protocol::bedrock::server::actor_event::ActorEventID;
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_protocol::codec::optional_int::OptionalInt;
use pumpkin_util::{
    math::vector3::Vector3,
    random::{RandomGenerator, RandomImpl, get_seed, xoroshiro128::Xoroshiro},
};
use std::sync::{
    RwLock,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

const GRAVITY: f64 = 0.0;
/// A host-staged ownerless rocket, never a generic ownerless projectile.
pub const DURABLE_MACHINE_FIREWORK_MARKER: &str = "PumpkinMachineFirework";

pub struct FireworkRocketEntity {
    pub entity: ThrownItemEntity,
    life: AtomicU32,
    life_time: AtomicU32,
    item_stack: RwLock<ItemStack>,
    attached_to_entity: Option<i32>,
    shot_at_angle: AtomicBool,
}

impl FireworkRocketEntity {
    fn minimum_lifetime(stack: &ItemStack) -> u32 {
        10 * (1 + stack
            .get_data_component::<FireworksImpl>()
            .map_or(0, |fw| fw.flight_duration.max(0) as u32))
    }

    fn compute_lifetime(stack: &ItemStack, random: &mut RandomGenerator) -> u32 {
        Self::minimum_lifetime(stack)
            + random.next_bounded_i32(6) as u32
            + random.next_bounded_i32(7) as u32
    }

    /// A fully saved vanilla rocket already has native motion and lifetime.
    #[must_use]
    pub fn has_native_rocket_record(record: &NbtCompound) -> bool {
        record.get_string("id") == Some("minecraft:firework_rocket")
            && record.get_int("Life").is_some_and(|life| life >= 0)
            && record
                .get_int("LifeTime")
                .is_some_and(|lifetime| lifetime >= 0)
            && record.get_bool("ShotAtAngle").is_some()
            && record.get_compound("FireworksItem").is_some()
    }

    /// Validate only an exact fresh ownerless machine rocket before publication.
    #[must_use]
    pub fn is_durable_machine_record(record: &NbtCompound) -> bool {
        if !Self::has_native_rocket_record(record)
            || record.get_bool(DURABLE_MACHINE_FIREWORK_MARKER) != Some(true)
            || record.get_bool(crate::world::DURABLE_ENTITY_MARKER) != Some(true)
            || record.get_int("Life") != Some(0)
            || [
                "Owner",
                "Passengers",
                "PumpkinControlledProjectile",
                "PumpkinControlledLaunchBatch",
                "PumpkinControlledLaunchOrder",
            ]
            .iter()
            .any(|key| record.get(key).is_some())
        {
            return false;
        }
        let Some(rocket) = record
            .get_compound("FireworksItem")
            .and_then(ItemStack::read_item_stack)
            .filter(|stack| stack.item == &Item::FIREWORK_ROCKET && stack.item_count == 1)
        else {
            return false;
        };
        let base = Self::minimum_lifetime(&rocket);
        record
            .get_int("LifeTime")
            .and_then(|life| u32::try_from(life).ok())
            .is_some_and(|life| (base..=base + 11).contains(&life))
            && record.get_list("Motion").is_some_and(|motion| {
                motion.len() == 3 && motion.iter().all(|value| {
                    matches!(value, NbtTag::Double(speed) if speed.abs() <= crate::entity::MAX_LOADED_MOTION)
                })
            })
    }

    pub fn new(entity: Entity) -> Self {
        Self::new_with_stack(entity, ItemStack::new(1, &Item::FIREWORK_ROCKET))
    }

    pub fn new_with_stack(entity: Entity, stack: ItemStack) -> Self {
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));
        let life_time = Self::compute_lifetime(&stack, &mut random);

        entity.set_velocity(Vector3::new(
            random.next_triangular(0.0, 0.002_297),
            0.05,
            random.next_triangular(0.0, 0.002_297),
        ));
        Self {
            entity: ThrownItemEntity {
                entity,
                owner: ProjectileOwner::none(),
                gravity: GRAVITY,
            },
            life: 0.into(),
            life_time: life_time.into(),
            item_stack: RwLock::new(stack),
            attached_to_entity: None,
            shot_at_angle: AtomicBool::new(false),
        }
    }

    pub fn new_with_owner(entity: Entity, owner: &Entity, stack: ItemStack) -> Self {
        let mut rocket = Self::new_with_stack(entity, stack);
        rocket.entity.owner = ProjectileOwner::new(Some(owner));
        rocket
    }

    pub fn new_shot(entity: Entity, shooter: &Entity) -> Self {
        Self::new_shot_with_stack(entity, shooter, ItemStack::new(1, &Item::FIREWORK_ROCKET))
    }

    pub fn new_shot_with_stack(entity: Entity, shooter: &Entity, stack: ItemStack) -> Self {
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));
        let life_time = Self::compute_lifetime(&stack, &mut random);

        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        thrown.entity.set_velocity(Vector3::new(
            random.next_triangular(0.0, 0.002_297),
            0.05,
            random.next_triangular(0.0, 0.002_297),
        ));

        Self {
            entity: thrown,
            life: 0.into(),
            life_time: life_time.into(),
            item_stack: RwLock::new(stack),
            attached_to_entity: Some(shooter.entity_id),
            shot_at_angle: AtomicBool::new(false),
        }
    }

    pub fn new_shot_at_angle(entity: Entity, shooter: &Entity, stack: ItemStack) -> Self {
        let mut random = RandomGenerator::Xoroshiro(Xoroshiro::from_seed(get_seed()));
        let life_time = Self::compute_lifetime(&stack, &mut random);

        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        Self {
            entity: thrown,
            life: 0.into(),
            life_time: life_time.into(),
            item_stack: RwLock::new(stack),
            attached_to_entity: None,
            shot_at_angle: AtomicBool::new(true),
        }
    }

    pub fn set_shot_at_angle(&self, shot_at_angle: bool) {
        self.shot_at_angle.store(shot_at_angle, Ordering::Relaxed);
    }

    pub fn explode_and_remove(&self, world: &World) {
        let entity = self.get_entity();
        if let Some(server) = world.server.upgrade() {
            let mut event =
                crate::plugin::api::events::entity::firework_explode::FireworkExplodeEvent {
                    entity_id: entity.entity_id,
                    cancelled: false,
                };
            event = server.plugin_manager.fire_blocking(&server, event);
            if event.cancelled {
                return;
            }
        }
        world.send_entity_status(
            entity,
            EntityStatus::FireworksExplode,
            ActorEventID::FireworksExplode,
        );
        self.deal_explosion_damage(world);

        entity.remove();
    }

    fn deal_explosion_damage(&self, world: &World) {
        let explosion_count = {
            let stack = self
                .item_stack
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stack
                .get_data_component::<FireworksImpl>()
                .map_or(0, |fw| fw.explosions.len())
        };
        let owner = self.entity.owner.get(world);
        deal_firework_damage(
            world,
            self,
            owner.as_deref(),
            self.attached_to_entity,
            explosion_count,
        );
    }
}

/// Apply the native firework payload damage from a loaded projectile or content actor.
pub fn deal_firework_damage(
    world: &World,
    source: &dyn EntityBase,
    owner: Option<&dyn EntityBase>,
    attached_id: Option<i32>,
    explosion_count: usize,
) {
    if explosion_count == 0 {
        return;
    }

    let damage_amount = 5.0 + (explosion_count as f32) * 2.0;
    let entity = source.get_entity();

    if let Some(attached_id) = attached_id
        && let Some(attached) = world.get_entity_by_id(attached_id)
    {
        let _ = attached.damage_with_context(
            attached.as_ref(),
            damage_amount,
            DamageType::FIREWORKS,
            Some(entity.pos.load()),
            Some(source),
            owner,
        );
    }

    let rocket_pos = entity.pos.load();
    let search_box = entity.bounding_box.load().expand(5.0, 5.0, 5.0);
    let mut targets = Vec::new();
    world.visit_entities_of_type_at_box(
        &search_box,
        |ty| ty.mob || ty == &pumpkin_data::entity::EntityType::ARMOR_STAND,
        |entity| {
            targets.push(entity);
            std::ops::ControlFlow::Continue(())
        },
    );
    for player in world.get_players_at_box(&search_box) {
        targets.push(player as std::sync::Arc<dyn EntityBase>);
    }

    for target in targets {
        let target_entity = target.get_entity();
        if target_entity.entity_id == entity.entity_id
            || Some(target_entity.entity_id) == attached_id
            || target.get_living_entity().is_none()
        {
            continue;
        }
        let target_pos = target_entity.pos.load();
        let dist_sq = rocket_pos.squared_distance_to_vec(&target_pos);
        if dist_sq > 25.0 {
            continue;
        }
        let half_height = (target_entity.bounding_box.load().max.y - target_pos.y) * 0.5;
        let visible = [0., half_height].into_iter().any(|dy| {
            let aim = target_pos + Vector3::new(0., dy, 0.);
            world
                .clip(&pumpkin_world::clip::ClipContext::new(
                    rocket_pos,
                    aim,
                    pumpkin_world::clip::ClipBlock::Collider,
                    pumpkin_world::clip::ClipFluid::None,
                ))
                .is_miss
        });
        if !visible {
            continue;
        }
        let dist = dist_sq.sqrt();
        let damage = damage_amount * ((5.0 - dist) / 5.0).max(0.0).sqrt() as f32;
        if damage > 0.0 {
            let _ = target.damage_with_context(
                target.as_ref(),
                damage,
                DamageType::FIREWORKS,
                Some(rocket_pos),
                Some(source),
                owner,
            );
        }
    }
}

impl EntityBase for FireworkRocketEntity {
    fn hurt_knockback_direction(&self, hurt: &Entity) -> Option<(f64, f64)> {
        super::knockback_away_from(self.get_entity(), hurt)
    }

    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        Some(&self.entity.owner)
    }

    fn init_data_tracker(&self) {
        let entity = self.get_entity();
        let stack = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        entity.set_synced_data(
            pumpkin_data::tracked_data::firework_rocket::ID_FIREWORKS_ITEM,
            ItemStackSerializer::from(stack),
        );
        if let Some(attached_id) = self.attached_to_entity {
            entity.set_synced_data(
                pumpkin_data::tracked_data::firework_rocket::ATTACHED_TO_TARGET,
                OptionalInt(Some(attached_id)),
            );
        }
        if self.shot_at_angle.load(Ordering::Relaxed) {
            entity.set_synced_data(
                pumpkin_data::tracked_data::firework_rocket::SHOT_AT_ANGLE,
                true,
            );
        }
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        self.entity.process_tick(caller, server);

        let entity = self.get_entity();
        let world = entity.world.load();
        let mut velocity = entity.velocity.load();

        if let Some(shooter_id) = self.attached_to_entity {
            if let Some(shooter) = world.get_entity_by_id(shooter_id) {
                let shooter = shooter.get_entity();

                if shooter.is_fall_flying() {
                    let mut boost_cancelled = false;
                    if let Some(player) = self.entity.owner.get_player(&world)
                        && let Some(server) = world.server.upgrade()
                    {
                        let mut event = crate::plugin::api::events::player::player_elytra_boost::PlayerElytraBoostEvent {
                            player,
                            firework_id: entity.entity_id,
                            cancelled: false,
                        };
                        event = server.plugin_manager.fire_blocking(&server, event);
                        if event.cancelled {
                            boost_cancelled = true;
                        }
                    }
                    if !boost_cancelled {
                        let rotation = shooter.rotation().to_f64();
                        // Boost from the client motion, the server doesn't simulate player flight
                        let shooter_vel = shooter.known_movement();

                        let new_shooter_vel =
                            shooter_vel + (rotation * 0.1 + (rotation * 1.5 - shooter_vel) * 0.5);

                        shooter.set_velocity(new_shooter_vel);

                        entity.set_pos(shooter.pos.load());
                        entity.set_velocity(new_shooter_vel);
                    }
                }
            }
        } else if !self.shot_at_angle.load(Ordering::Relaxed) {
            velocity.x *= 1.15;
            velocity.z *= 1.15;
            velocity.y += 0.04;
            entity.set_velocity(velocity);
        }

        let current_life = self.life.fetch_add(1, Ordering::Relaxed);
        if current_life == 0 && !entity.silent.load(Ordering::Relaxed) {
            world.play_sound_fine(
                Sound::EntityFireworkRocketLaunch,
                SoundCategory::Ambient,
                &entity.pos.load(),
                3.0,
                1.0,
            );
        }
        if current_life > self.life_time.load(Ordering::Relaxed) {
            self.explode_and_remove(&world);
        }
    }

    fn get_entity(&self) -> &crate::entity::Entity {
        &self.entity.entity
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }

    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn on_hit(&self, _hit: crate::entity::projectile::ProjectileHit) {
        let world = self.get_entity().world.load();
        self.explode_and_remove(&world);
    }

    fn write_custom_nbt(&self, nbt: &mut NbtCompound) {
        let life = i32::try_from(self.life.load(Ordering::Relaxed)).unwrap_or(i32::MAX);
        let lifetime = i32::try_from(self.life_time.load(Ordering::Relaxed)).unwrap_or(i32::MAX);
        nbt.put_int("Life", life);
        nbt.put_int("LifeTime", lifetime);
        if let Some(stack) = self
            .item_stack
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .to_nbt()
        {
            nbt.put_compound("FireworksItem", stack);
        }
        nbt.put_bool("ShotAtAngle", self.shot_at_angle.load(Ordering::Relaxed));
    }

    fn read_custom_nbt(&self, nbt: &NbtCompound) {
        if let Some(life) = nbt
            .get_int("Life")
            .and_then(|value| u32::try_from(value).ok())
        {
            self.life.store(life, Ordering::Relaxed);
        }
        // Old Pumpkin records have no lifetime and keep the existing native default.
        if let Some(lifetime) = nbt
            .get_int("LifeTime")
            .and_then(|value| u32::try_from(value).ok())
        {
            self.life_time.store(lifetime, Ordering::Relaxed);
        }
        if let Some(stack) = nbt
            .get_compound("FireworksItem")
            .and_then(ItemStack::read_item_stack)
        {
            *self
                .item_stack
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = stack;
        }
        self.set_shot_at_angle(nbt.get_bool("ShotAtAngle").unwrap_or(false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staged_rocket() -> NbtCompound {
        let mut record = NbtCompound::new();
        let rocket = ItemStack::new(1, &Item::FIREWORK_ROCKET);
        record.put_string("id", "minecraft:firework_rocket".to_owned());
        record.put_bool(crate::world::DURABLE_ENTITY_MARKER, true);
        record.put_bool(DURABLE_MACHINE_FIREWORK_MARKER, true);
        record.put_int("Life", 0);
        record.put_int(
            "LifeTime",
            i32::try_from(FireworkRocketEntity::minimum_lifetime(&rocket)).unwrap(),
        );
        record.put_bool("ShotAtAngle", true);
        record.put_compound("FireworksItem", rocket.to_nbt().unwrap());
        record.put_list("Motion", vec![NbtTag::Double(0.0); 3]);
        record
    }

    #[test]
    fn ownerless_rocket_publication_requires_the_real_paid_item_and_fresh_life() {
        let record = staged_rocket();
        assert!(FireworkRocketEntity::is_durable_machine_record(&record));
        let mut after = record.clone();
        after.put_int("Life", 1);
        assert!(!FireworkRocketEntity::is_durable_machine_record(&after));
        after = record;
        after.put_compound(
            "FireworksItem",
            ItemStack::new(1, &Item::FIREWORK_STAR).to_nbt().unwrap(),
        );
        assert!(!FireworkRocketEntity::is_durable_machine_record(&after));
    }

    #[test]
    fn saved_rocket_is_distinct_from_a_machine_publication() {
        let mut record = staged_rocket();
        record.put_bool(DURABLE_MACHINE_FIREWORK_MARKER, false);
        record.put_bool("ShotAtAngle", false);
        assert!(FireworkRocketEntity::has_native_rocket_record(&record));
        assert!(!FireworkRocketEntity::is_durable_machine_record(&record));
    }
}
