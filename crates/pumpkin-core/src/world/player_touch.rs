use std::sync::Arc;

use pumpkin_data::entity::EntityType;
use pumpkin_util::math::boundingbox::BoundingBox;
use rand::RngExt;

use crate::entity::{EntityBase, player::Player};

use super::World;

/// Player box, joined with a live vehicle's box; `true` when mounted.
pub(super) fn pickup_body(player: &Player) -> (BoundingBox, bool) {
    let entity = player.get_entity();
    let hitbox = entity.bounding_box.load();
    match entity.get_vehicle() {
        Some(vehicle) if !vehicle.get_entity().is_removed() => (
            hitbox.minmax(&vehicle.get_entity().bounding_box.load()),
            true,
        ),
        _ => (hitbox, false),
    }
}

pub fn pickup_area(player: &Player) -> BoundingBox {
    let (body, mounted) = pickup_body(player);
    if mounted {
        body.expand(1.0, 0.0, 1.0)
    } else {
        body.expand(1.0, 0.5, 1.0)
    }
}

const fn may_receive_player_touch(entity_type: &EntityType) -> bool {
    const TOUCHABLE_IDS: [u16; 9] = [
        EntityType::ITEM.id,
        EntityType::EXPERIENCE_ORB.id,
        EntityType::ARROW.id,
        EntityType::SPECTRAL_ARROW.id,
        EntityType::TRIDENT.id,
        EntityType::SLIME.id,
        EntityType::MAGMA_CUBE.id,
        EntityType::SULFUR_CUBE.id,
        EntityType::PUFFERFISH.id,
    ];
    let mut i = 0;
    while i < TOUCHABLE_IDS.len() {
        if entity_type.id == TOUCHABLE_IDS[i] {
            return true;
        }
        i += 1;
    }
    false
}

/// Vanilla `Player.aiStep` pickup: touches every entity in the area, then one random orb.
/// Runs after the player moved and before entities tick, like `doTick` after the level tick.
pub(super) fn touch_entities(world: &World, player: &Arc<Player>) {
    if player.living_entity.health.load() <= 0.0
        || player.is_spectator()
        || player.world().uuid != world.uuid
    {
        return;
    }
    let area = pickup_area(player);
    if !world.has_entities_in_box(&area) {
        return;
    }
    let mut chosen_orb: Option<Arc<dyn EntityBase>> = None;
    let mut orb_count = 0usize;
    let mut left_world = false;
    // Removed entities may still be indexed; vanilla's section lookup no longer has them
    world.visit_entities_of_type_at_box(&area, may_receive_player_touch, |entity| {
        if !entity.receives_player_touch() || entity.get_entity().is_removed() {
            return std::ops::ControlFlow::Continue(());
        }
        if entity.get_entity().entity_type == &EntityType::EXPERIENCE_ORB {
            orb_count += 1;
            if orb_count == 1 || rand::rng().random_range(0..orb_count) == 0 {
                chosen_orb = Some(entity);
            }
        } else {
            if !pickup_area(player).intersects(&entity.get_entity().bounding_box.load()) {
                return std::ops::ControlFlow::Continue(());
            }
            entity.on_player_collision(player);
            if player.world().uuid != world.uuid {
                left_world = true;
                return std::ops::ControlFlow::Break(());
            }
        }
        std::ops::ControlFlow::Continue(())
    });
    if left_world {
        return;
    }
    if let Some(orb) = chosen_orb
        && pickup_area(player).intersects(&orb.get_entity().bounding_box.load())
    {
        orb.on_player_collision(player);
    }
}
