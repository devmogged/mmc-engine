use std::sync::atomic::Ordering::Relaxed;

use pumpkin_data::item_stack::DamageResult;
use pumpkin_protocol::bedrock::server::ActorEventID;

use crate::entity::mob::Mob;
use crate::entity::{Entity, EntityBase, equipment_break_status};
use crate::world::brightness::DAYLIGHT_BRIGHTNESS;

/// Fire an unprotected mob is set alight for.
const BURN_SECONDS: f32 = 8.0;

/// Vanilla `isSunBurnTick` dice: rarer the dimmer the sun. `roll` is 0..1.
#[must_use]
pub fn passes_burn_roll(sunlight: f32, roll: f32) -> bool {
    sunlight > DAYLIGHT_BRIGHTNESS && roll * 30.0 < (sunlight - 0.4) * 2.0
}

/// Sun reaches the mob this tick and the dice agree.
fn is_sun_burn_tick(entity: &Entity) -> bool {
    if entity.touching_water.load(Relaxed)
        || entity.is_in_powder_snow()
        || entity.was_in_powder_snow.load(Relaxed)
    {
        return false;
    }
    let world = entity.world.load();
    let eye = entity.get_eye_pos().to_block_pos();

    if !world.monsters_burn(&eye) {
        return false;
    }
    // Single cached chunk + light lock serves brightness and open-sky checks.
    let (sky_light, block_light) = world.get_sky_and_block_light_level(&eye);
    let darkened_sky = sky_light.saturating_sub(world.get_sky_darken() as u8);
    let brightness = crate::world::brightness::light_level_curve(
        darkened_sky.max(block_light.unwrap_or(0)),
        world.dimension.ambient_light,
    );
    // Nearly every tick ends at the roll: sky and rain checks stay behind it.
    if !passes_burn_roll(brightness, rand::random()) {
        return false;
    }
    if !world.can_see_sky_with_light(&eye, sky_light) {
        return false;
    }

    !world.is_raining_at(&eye)
}

/// Wears the protection item down, or sets an unprotected mob on fire.
fn burn(mob: &dyn Mob) {
    let mob_entity = mob.get_mob_entity();
    let entity = &mob_entity.living_entity.entity;
    let slot = mob.sun_protection_slot();

    let mut stack = mob_entity
        .living_entity
        .entity_equipment
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&slot);

    if stack.is_empty() {
        entity.set_on_fire_for(BURN_SECONDS);
        return;
    }
    if !stack.is_damageable() {
        return;
    }

    // 0 or 1 wear, thinned out by Unbreaking.
    match stack.damage_item(rand::random_range(0..2)) {
        DamageResult::Untouched => {}
        DamageResult::Damaged => {
            mob_entity.set_item_slot(&slot, stack);
        }
        DamageResult::Broken => {
            mob_entity.set_item_slot(&slot, stack);
            entity.world.load().send_entity_status(
                entity,
                equipment_break_status(&slot),
                ActorEventID::None,
            );
        }
    }
}

/// Daylight burning, once per tick for every mob.
pub fn tick(mob: &dyn Mob) {
    let entity = &mob.get_mob_entity().living_entity.entity;
    if !entity.is_alive() || !mob.burns_in_daylight() {
        return;
    }
    if is_sun_burn_tick(entity) {
        burn(mob);
    }
}
