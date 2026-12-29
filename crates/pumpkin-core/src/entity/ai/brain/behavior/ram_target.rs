use std::sync::Arc;

use pumpkin_data::attributes::Attributes;
use pumpkin_data::damage::DamageType;
use pumpkin_data::effect::StatusEffect;
use pumpkin_data::entity::EntityStatus;
use pumpkin_data::sound::{Sound, SoundCategory};
use pumpkin_data::tag::{self, Taggable};
use pumpkin_protocol::bedrock::server::actor_event::ActorEventID;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use rand::RngExt;

use super::super::BrainTick;
use super::super::memory::walk_target::WalkTarget;
use super::super::memory::{MemoryModuleId, MemoryStatus, types};
use super::Behavior;
use crate::enchantment::helper::EnchantmentHelper;
use crate::entity::EntityBase;
use crate::entity::ai::target_predicate::TargetPredicate;
use crate::entity::mob::Mob;
use crate::world::World;

/// Vanilla `RamTarget.TIME_OUT_DURATION`.
pub const TIME_OUT_DURATION: i32 = 200;
/// Vanilla `RamTarget.RAM_SPEED_FORCE_FACTOR`.
pub const RAM_SPEED_FORCE_FACTOR: f32 = 1.65;

const ENTRY_CONDITIONS: [(MemoryModuleId, MemoryStatus); 2] = [
    (types::RAM_COOLDOWN_TICKS.id(), MemoryStatus::ValueAbsent),
    (types::RAM_TARGET.id(), MemoryStatus::ValuePresent),
];

/// Charges toward `RAM_TARGET`, dealing knockback/damage on contact or snapping horns on solid blocks.
pub struct RamTarget {
    get_time_between_rams: fn(&dyn Mob) -> (i32, i32),
    ram_targeting: TargetPredicate,
    speed: f32,
    get_knockback_force: fn(&dyn Mob) -> f64,
    get_impact_sound: fn(&dyn Mob) -> Sound,
    get_horn_break_sound: fn(&dyn Mob) -> Sound,
    try_drop_horn: fn(&dyn Mob) -> bool,
    ram_direction: Vector3<f64>,
}

impl RamTarget {
    #[must_use]
    pub const fn new(
        get_time_between_rams: fn(&dyn Mob) -> (i32, i32),
        ram_targeting: TargetPredicate,
        speed: f32,
        get_knockback_force: fn(&dyn Mob) -> f64,
        get_impact_sound: fn(&dyn Mob) -> Sound,
        get_horn_break_sound: fn(&dyn Mob) -> Sound,
        try_drop_horn: fn(&dyn Mob) -> bool,
    ) -> Self {
        Self {
            get_time_between_rams,
            ram_targeting,
            speed,
            get_knockback_force,
            get_impact_sound,
            get_horn_break_sound,
            try_drop_horn,
            ram_direction: Vector3::new(0.0, 0.0, 0.0),
        }
    }

    fn defer_impact_target(&self, tick: &mut BrainTick<'_>, target: Arc<dyn EntityBase>) {
        let world = tick.world.clone();
        let ram_direction = self.ram_direction;
        let get_knockback_force = self.get_knockback_force;
        let get_impact_sound = self.get_impact_sound;
        let get_time_between_rams = self.get_time_between_rams;
        tick.defer_with_update(
            move |mob| {
                perform_ram_impact(
                    &world,
                    mob,
                    target.as_ref(),
                    ram_direction,
                    get_knockback_force,
                    get_impact_sound,
                );
            },
            move |tick, ()| finish_ram_memories(tick, get_time_between_rams),
        );
    }

    fn defer_horn_break(&self, tick: &mut BrainTick<'_>) {
        let world = tick.world.clone();
        let get_impact_sound = self.get_impact_sound;
        let get_horn_break_sound = self.get_horn_break_sound;
        let try_drop_horn = self.try_drop_horn;
        let get_time_between_rams = self.get_time_between_rams;
        tick.defer_with_update(
            move |mob| {
                perform_horn_break(
                    &world,
                    mob,
                    get_impact_sound,
                    get_horn_break_sound,
                    try_drop_horn,
                );
            },
            move |tick, ()| finish_ram_memories(tick, get_time_between_rams),
        );
    }

    fn defer_finish_ram(&self, tick: &mut BrainTick<'_>) {
        let world = tick.world.clone();
        let get_time_between_rams = self.get_time_between_rams;
        tick.defer_with_update(
            move |mob| {
                world.send_entity_status(
                    mob.get_entity(),
                    EntityStatus::EndRam,
                    ActorEventID::None,
                );
            },
            move |tick, ()| finish_ram_memories(tick, get_time_between_rams),
        );
    }
}

fn perform_ram_impact(
    world: &Arc<World>,
    mob: &dyn Mob,
    target: &dyn EntityBase,
    ram_direction: Vector3<f64>,
    get_knockback_force: fn(&dyn Mob) -> f64,
    get_impact_sound: fn(&dyn Mob) -> Sound,
) {
    let attacker = mob.get_entity();
    let victim = target.get_entity();
    let attacker_present = || !attacker.is_removed() && Arc::ptr_eq(&attacker.world.load(), world);
    let both_present =
        || attacker_present() && !victim.is_removed() && Arc::ptr_eq(&victim.world.load(), world);
    let Some(target_living) = target.get_living_entity() else {
        return;
    };

    let mob_pos = attacker.pos.load();
    let mob_living = &mob.get_mob_entity().living_entity;
    let damage = mob_living.get_attribute_value(&Attributes::ATTACK_DAMAGE) as f32;
    if target.damage_with_context(
        target,
        damage,
        DamageType::MOB_ATTACK_NO_AGGRO,
        Some(mob_pos),
        Some(mob),
        Some(mob),
    ) && both_present()
    {
        let weapon = mob_living.held_item(mob);
        EnchantmentHelper::on_post_attack(mob, target, &weapon, DamageType::MOB_ATTACK_NO_AGGRO);
    }

    if both_present() {
        let speed_level = mob_living
            .get_effect(&StatusEffect::SPEED)
            .map_or(0, |effect| i32::from(effect.amplifier) + 1);
        let slowness_level = mob_living
            .get_effect(&StatusEffect::SLOWNESS)
            .map_or(0, |effect| i32::from(effect.amplifier) + 1);
        let speed_boost_power = 0.25 * (speed_level - slowness_level) as f32;
        let speed_factor =
            (mob_living.get_speed() * RAM_SPEED_FORCE_FACTOR).clamp(0.2, 3.0) + speed_boost_power;

        let blocked_damage = target_living.apply_item_blocking(
            target,
            world,
            &DamageType::MOB_ATTACK,
            damage,
            Some(mob_pos),
            (Some(mob), Some(mob)),
        );
        if both_present() {
            let blocking_factor = if blocked_damage.is_some() { 0.5 } else { 1.0 };
            let knockback_force =
                f64::from(blocking_factor * speed_factor) * get_knockback_force(mob);
            target_living.knockback(
                target,
                knockback_force,
                ram_direction.x,
                ram_direction.z,
                Some(mob),
                Some(mob),
                damage,
            );
        }
    }

    if attacker_present() {
        let sound_pos = attacker.pos.load();
        world.send_entity_status(attacker, EntityStatus::EndRam, ActorEventID::None);
        world.play_sound_fine(
            get_impact_sound(mob),
            SoundCategory::Neutral,
            &sound_pos,
            1.0,
            1.0,
        );
    }
}

fn perform_horn_break(
    world: &Arc<World>,
    mob: &dyn Mob,
    get_impact_sound: fn(&dyn Mob) -> Sound,
    get_horn_break_sound: fn(&dyn Mob) -> Sound,
    try_drop_horn: fn(&dyn Mob) -> bool,
) {
    let entity = mob.get_entity();
    let present = || !entity.is_removed() && Arc::ptr_eq(&entity.world.load(), world);
    world.play_sound_fine(
        get_impact_sound(mob),
        SoundCategory::Neutral,
        &entity.pos.load(),
        1.0,
        1.0,
    );
    if present() && try_drop_horn(mob) && present() {
        world.play_sound_fine(
            get_horn_break_sound(mob),
            SoundCategory::Neutral,
            &entity.pos.load(),
            1.0,
            1.0,
        );
    }
    if present() {
        world.send_entity_status(entity, EntityStatus::EndRam, ActorEventID::None);
    }
}

fn finish_ram_memories(
    tick: &mut BrainTick<'_>,
    get_time_between_rams: fn(&dyn Mob) -> (i32, i32),
) {
    let (min, max) = get_time_between_rams(tick.mob);
    let cooldown = tick.mob.get_random().random_range(min..=max);
    tick.state.set(types::RAM_COOLDOWN_TICKS, cooldown);
    tick.state.erase(types::RAM_TARGET.id());
}

fn has_rammed_horn_breaking_block(world: &World, mob: &dyn Mob) -> bool {
    let entity = mob.get_entity();
    let velocity = entity.velocity.load();
    let horizontal_dir = Vector3::new(velocity.x, 0.0, velocity.z).normalize();
    let facing_pos = BlockPos::floored_v(entity.pos.load() + horizontal_dir);
    world
        .get_block(&facing_pos)
        .has_tag(&tag::Block::MINECRAFT_SNAPS_GOAT_HORN)
        || world
            .get_block(&facing_pos.up())
            .has_tag(&tag::Block::MINECRAFT_SNAPS_GOAT_HORN)
}

impl Behavior for RamTarget {
    fn entry_conditions(&self) -> &[(MemoryModuleId, MemoryStatus)] {
        &ENTRY_CONDITIONS
    }

    fn min_duration(&self) -> i32 {
        TIME_OUT_DURATION
    }

    fn max_duration(&self) -> i32 {
        TIME_OUT_DURATION
    }

    fn check_extra_start_conditions(&mut self, tick: &mut BrainTick<'_>) -> bool {
        tick.state.has_memory_value(types::RAM_TARGET.id())
    }

    fn can_still_use(&mut self, tick: &mut BrainTick<'_>) -> bool {
        tick.state.has_memory_value(types::RAM_TARGET.id())
    }

    fn start(&mut self, tick: &mut BrainTick<'_>) {
        let Some(&ram_target_pos) = tick.state.get(types::RAM_TARGET) else {
            return;
        };
        let cur_pos = tick.mob.get_entity().block_pos.load();
        self.ram_direction = Vector3::new(
            f64::from(cur_pos.0.x) - ram_target_pos.x,
            0.0,
            f64::from(cur_pos.0.z) - ram_target_pos.z,
        )
        .normalize();
        tick.state.set(
            types::WALK_TARGET,
            WalkTarget::from_vec(ram_target_pos, self.speed, 0),
        );
    }

    fn tick(&mut self, tick: &mut BrainTick<'_>) {
        let entity = tick.mob.get_entity();
        let bbox = entity.bounding_box.load();
        let ram_target = tick
            .world
            .get_all_at_box(&bbox)
            .into_iter()
            .find(|candidate| {
                self.ram_targeting
                    .test(tick.world, Some(tick.mob), candidate.as_ref())
            });

        if let Some(target) = ram_target {
            self.defer_impact_target(tick, target);
        } else if has_rammed_horn_breaking_block(tick.world, tick.mob) {
            self.defer_horn_break(tick);
        } else {
            let lost_or_reached_target = match (
                tick.state.get(types::WALK_TARGET),
                tick.state.get(types::RAM_TARGET),
            ) {
                (Some(walk), Some(ram_pos)) => {
                    walk.target()
                        .current_position()
                        .squared_distance_to_vec(ram_pos)
                        < 0.25 * 0.25
                }
                _ => true,
            };
            if lost_or_reached_target {
                self.defer_finish_ram(tick);
            }
        }
    }

    fn debug_name(&self) -> &'static str {
        "RamTarget"
    }
}
