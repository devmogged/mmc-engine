use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pumpkin_data::attributes::Attributes;
use pumpkin_data::entity::EntityType;
use pumpkin_data::{damage::DamageType, sound::Sound};
use pumpkin_util::math::vector3::Vector3;

use crate::entity::ai::behavior::hunting::{self, Hunt};
use crate::entity::ai::control::move_control::{MoveControl, Operation};
use crate::entity::ai::control::{Control, MoveControlTrait};
use crate::entity::ai::goal::{Controls, Goal, wander_around::WanderAroundGoal};
use crate::entity::ai::pathfinder::{Navigator, node::PathType};
use crate::entity::ai::target_match::TargetMatch;
use crate::entity::custom_sound::CustomSound;
use crate::entity::living::LivingEntity;
use crate::entity::{
    Entity, EntityBase,
    ai::goal::{look_around::RandomLookAroundGoal, look_at_entity::LookAtEntityGoal},
    mob::{Mob, MobEntity},
};
use crate::world::World;

const GUARDIAN_PREY: TargetMatch = TargetMatch::AnyOf(&[
    &EntityType::PLAYER,
    &EntityType::SQUID,
    &EntityType::GLOW_SQUID,
    &EntityType::AXOLOTL,
]);

/// Vanilla `GuardianAttackSelector`: nothing within 3 blocks.
fn outside_melee_range(hunter: &dyn Mob, target: &LivingEntity, _world: &World) -> bool {
    let hunter_pos = hunter.get_mob_entity().living_entity.entity.pos.load();
    target
        .entity
        .pos
        .load()
        .squared_distance_to_vec(&hunter_pos)
        > 9.0
}

const GUARDIAN_HUNTS: &[Hunt] = &[Hunt::new(1, GUARDIAN_PREY, true).matching(outside_melee_range)];

pub(super) fn register_guardian_goals<T: Mob + 'static>(guardian: &Arc<T>) {
    let mob = guardian.get_mob_entity();
    let mob_weak: std::sync::Weak<dyn Mob> = Arc::<T>::downgrade(guardian);
    let goal_selector = &mob.goals_selector;

    goal_selector.add_goal(
        8,
        LookAtEntityGoal::with_default(mob_weak.clone(), &EntityType::PLAYER, 8.0),
    );
    goal_selector.add_goal(
        8,
        Box::new(LookAtEntityGoal::matching(
            mob_weak,
            TargetMatch::AnyOf(&[&EntityType::GUARDIAN, &EntityType::ELDER_GUARDIAN]),
            12.0,
            0.01,
            false,
        )),
    );
    goal_selector.add_goal(9, Box::new(RandomLookAroundGoal::default()));

    hunting::apply(&mob.target_selector, mob, GUARDIAN_HUNTS);
}

pub struct GuardianEntity {
    pub mob_entity: MobEntity,
    movement: Arc<GuardianMovement>,
}

impl GuardianEntity {
    pub fn new(entity: Entity) -> Arc<Self> {
        let mut mob_entity = MobEntity::new(entity);
        let movement = GuardianMovement::install(&mut mob_entity, 80);
        let guardian = Self {
            mob_entity,
            movement,
        };
        let mob_arc = Arc::new(guardian);
        register_guardian_goals(&mob_arc);
        mob_arc
    }
}

impl CustomSound for GuardianEntity {
    fn hurt_sound(&self) -> Option<Sound> {
        let entity = self.get_entity();
        let is_water = entity.touching_water.load(Ordering::Relaxed);
        Some(if is_water {
            Sound::EntityGuardianHurt
        } else {
            Sound::EntityGuardianHurtLand
        })
    }

    fn death_sound(&self) -> Option<Sound> {
        let entity = self.get_entity();
        let is_water = entity.touching_water.load(Ordering::Relaxed);
        Some(if is_water {
            Sound::EntityGuardianDeath
        } else {
            Sound::EntityGuardianDeathLand
        })
    }
}

impl Mob for GuardianEntity {
    fn conservative_writes_blocks(&self) -> bool {
        false
    }

    fn conservative_body_margin(&self) -> Option<f64> {
        Some(2.5)
    }

    fn get_mob_entity(&self) -> &MobEntity {
        &self.mob_entity
    }

    fn check_spawn_obstruction(&self, world: &World) -> bool {
        world.is_unobstructed(self.get_entity())
    }

    fn travel_in_water(&self, caller: &dyn EntityBase, _gravity: f64, _falling: bool) {
        self.movement.travel_in_water(&self.mob_entity, caller);
    }

    fn on_damage(&self, _damage_type: DamageType, source: Option<&dyn EntityBase>) {
        self.movement.hurt(source);
    }
}

#[derive(Default)]
pub(super) struct GuardianMovement {
    moving: AtomicBool,
    trigger_stroll: AtomicBool,
}

impl GuardianMovement {
    pub(super) fn install(mob: &mut MobEntity, interval: i32) -> Arc<Self> {
        let movement = Arc::new(Self::default());
        let navigator = mob
            .navigator
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *navigator = Navigator::water_bound(false);
        navigator.set_pathfinding_malus(PathType::Water, 0.0);
        *mob.move_control
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Box::new(GuardianMoveControl {
            inner: MoveControl::default(),
            movement: movement.clone(),
        });
        mob.goals_selector.add_goal(
            7,
            Box::new(GuardianStroll {
                inner: WanderAroundGoal::with_interval(1.0, interval),
                movement: movement.clone(),
            }),
        );
        movement
    }

    pub(super) fn hurt(&self, source: Option<&dyn EntityBase>) {
        self.trigger_stroll.store(true, Ordering::Relaxed);
        if !self.moving.load(Ordering::Relaxed)
            && let Some(src) = source
            && let Some(living) = src.get_living_entity()
        {
            let _ = living.damage(src, 2.0, DamageType::THORNS);
        }
    }

    pub(super) fn travel_in_water(&self, mob: &MobEntity, caller: &dyn EntityBase) {
        let living = &mob.living_entity;
        let entity = &living.entity;
        entity.update_velocity_from_input(living.movement_input.load(), 0.1);
        living.make_move(caller);
        let mut velocity = entity.velocity.load() * 0.9;
        if !self.moving.load(Ordering::Relaxed) && mob.get_target().is_none() {
            velocity.y -= 0.005;
        }
        entity.velocity.store(velocity);
    }
}

struct GuardianStroll {
    inner: WanderAroundGoal,
    movement: Arc<GuardianMovement>,
}

impl Goal for GuardianStroll {
    fn can_start(&mut self, mob: &dyn Mob) -> bool {
        if self.movement.trigger_stroll.swap(false, Ordering::Relaxed) {
            self.inner.trigger();
        }
        self.inner.can_start(mob)
    }

    fn should_continue(&mut self, mob: &dyn Mob) -> bool {
        self.inner.should_continue(mob)
    }

    fn start(&mut self, mob: &dyn Mob) {
        self.inner.start(mob);
    }

    fn stop(&mut self, mob: &dyn Mob) {
        self.inner.stop(mob);
    }

    fn controls(&self) -> Controls {
        Controls::MOVE | Controls::LOOK
    }
}

struct GuardianMoveControl {
    inner: MoveControl,
    movement: Arc<GuardianMovement>,
}

impl Control for GuardianMoveControl {}

impl GuardianMoveControl {
    fn set_moving(&self, entity: &Entity, moving: bool) {
        if self.movement.moving.swap(moving, Ordering::Relaxed) != moving {
            entity.set_synced_data(pumpkin_data::tracked_data::guardian::ID_MOVING, moving);
        }
    }
}

impl MoveControlTrait for GuardianMoveControl {
    fn tick(&mut self, mob: &dyn Mob) {
        let mob_entity = mob.get_mob_entity();
        let living = &mob_entity.living_entity;
        let entity = &living.entity;
        let pos = entity.pos.load();
        let delta = self.inner.get_wanted_position() - pos;
        let distance = delta.length();
        if self.inner.operation != Operation::MoveTo || mob.is_navigator_idle() || distance < 1.0e-7
        {
            mob_entity.set_speed(0.0);
            self.set_moving(entity, false);
            return;
        }
        let direction = delta / distance;
        let wanted_yaw = delta.z.atan2(delta.x).to_degrees() as f32 - 90.0;
        let yaw = MoveControl::rotlerp(entity.yaw.load(), wanted_yaw, MoveControl::MAX_TURN);
        entity.yaw.store(yaw);
        entity.body_yaw.store(yaw);
        let target = (self.inner.speed_modifier
            * living.get_attribute_value(&Attributes::MOVEMENT_SPEED)) as f32;
        let speed = (target - living.get_speed()).mul_add(0.125, living.get_speed());
        mob_entity.set_speed(speed);

        let phase = f64::from(
            entity
                .tick_count
                .load(Ordering::Relaxed)
                .wrapping_add(entity.entity_id),
        );
        let sway = (phase * 0.5).sin() * 0.05;
        let bob = (phase * 0.75).sin() * 0.05;
        let (sin, cos) = f64::from(yaw.to_radians()).sin_cos();
        entity.velocity.store(entity.velocity.load().add_raw(
            sway * cos,
            bob * (sin + cos) * 0.25 + f64::from(speed) * direction.y * 0.1,
            sway * sin,
        ));

        let mut look = mob_entity
            .look_control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // GuardianMoveControl divides the normalized vertical component by distance again.
        let ahead = Vector3::new(
            pos.x + direction.x * 2.0,
            entity.get_eye_y() + direction.y / distance,
            pos.z + direction.z * 2.0,
        );
        let previous = look.active_target().unwrap_or(ahead);
        let target = previous + (ahead - previous) * 0.125;
        look.look_at_with_range(target.x, target.y, target.z, 10.0, 40.0);
        self.set_moving(entity, true);
    }

    fn set_wanted_position(&mut self, x: f64, y: f64, z: f64, speed_modifier: f64) {
        self.inner.set_wanted_position(x, y, z, speed_modifier);
    }

    fn strafe(&mut self, forwards: f32, right: f32) {
        self.inner.strafe(forwards, right);
    }

    fn has_wanted(&self) -> bool {
        self.inner.has_wanted()
    }

    fn get_speed_modifier(&self) -> f64 {
        self.inner.get_speed_modifier()
    }

    fn get_wanted_position(&self) -> Vector3<f64> {
        self.inner.get_wanted_position()
    }
}
