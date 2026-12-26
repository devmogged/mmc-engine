//! Narrow living travel adjustments for wearable equipment.
use std::sync::{OnceLock, atomic::Ordering::Relaxed};

use pumpkin_data::{data_component_impl::EquipmentSlot, entity::EntityPose, fluid::Fluid};
use pumpkin_util::math::vector3::Vector3;

use super::{EntityBase, living::LivingEntity};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FluidTravelPhase {
    WaterBeforeTravel,
    LavaAfterMove,
}

/// Instantaneous native movement. A rule may change velocity and `on_ground` only.
pub struct WornFluidMotion {
    pub phase: FluidTravelPhase,
    pub velocity: Vector3<f64>,
    pub strafe: f64,
    pub forward: f64,
    pub on_ground: bool,
    pub vertical_collision: bool,
    pub jumping: bool,
    pub crouching: bool,
    pub sprinting: bool,
    pub swimming: bool,
    pub flying: bool,
    pub eyes_in_lava: bool,
    pub previous_lava_floor: bool,
}

type WornFluidMotionHook = fn(&str, &mut WornFluidMotion) -> bool;
static HOOK: OnceLock<WornFluidMotionHook> = OnceLock::new();

/// Install the host's dispatcher. The callback holds no entity or equipment locks.
pub fn install_worn_fluid_motion_hook(hook: WornFluidMotionHook) -> bool {
    HOOK.set(hook).is_ok()
}

type WornFluidSwimStartHook = fn(&str) -> bool;
static SWIM_START_HOOK: OnceLock<WornFluidSwimStartHook> = OnceLock::new();

/// Install an independent, read-only predicate for an otherwise admitted new water swim.
/// The original motion dispatcher never receives this event.
pub fn install_worn_fluid_swim_start_hook(hook: WornFluidSwimStartHook) -> bool {
    SWIM_START_HOOK.set(hook).is_ok()
}

pub(super) fn blocks_swim_start(living: &LivingEntity) -> bool {
    let Some(hook) = SWIM_START_HOOK.get() else { return false };
    let boots = {
        let equipment = living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(stack) = equipment.equipment.get(&EquipmentSlot::FEET) else {
            return false;
        };
        if stack.is_empty() {
            return false;
        }
        stack.item.registry_key
    };
    hook(boots)
}

pub(super) fn adjust(living: &LivingEntity, caller: &dyn EntityBase, phase: FluidTravelPhase) {
    let Some(hook) = HOOK.get() else { return };
    let entity = &living.entity;
    let in_fluid = match phase {
        FluidTravelPhase::WaterBeforeTravel => entity.is_in_water(),
        FluidTravelPhase::LavaAfterMove => entity.touching_lava.load(Relaxed),
    };
    if !in_fluid {
        return;
    }
    let boots = {
        let equipment = living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(stack) = equipment.equipment.get(&EquipmentSlot::FEET) else {
            return;
        };
        stack.item.registry_key
    };
    let input = living.movement_input.load();
    let on_ground = entity.on_ground.load(Relaxed);
    let mut frame = WornFluidMotion {
        phase,
        velocity: entity.velocity.load(),
        strafe: input.x,
        forward: input.z,
        on_ground,
        vertical_collision: entity.vertical_collision.load(Relaxed),
        jumping: living.jumping.load(Relaxed),
        crouching: entity.is_sneaking(),
        sprinting: entity.is_sprinting(),
        swimming: entity.pose.load() == EntityPose::Swimming,
        flying: caller
            .get_player()
            .is_some_and(super::player::Player::is_flying),
        eyes_in_lava: phase == FluidTravelPhase::LavaAfterMove
            && entity.is_submerged_in(&Fluid::LAVA),
        previous_lava_floor: living.worn_lava_floor.load(Relaxed),
    };
    if !hook(boots, &mut frame)
        || ![frame.velocity.x, frame.velocity.y, frame.velocity.z]
            .iter()
            .all(|component| component.is_finite())
    {
        return;
    }
    entity.velocity.store(frame.velocity);
    match phase {
        FluidTravelPhase::WaterBeforeTravel => entity.on_ground.store(frame.on_ground, Relaxed),
        FluidTravelPhase::LavaAfterMove => living.worn_lava_floor.store(on_ground, Relaxed),
    }
}
