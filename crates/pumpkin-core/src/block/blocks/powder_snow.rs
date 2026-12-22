use pumpkin_data::BlockState;
use pumpkin_data::data_component_impl::{CustomDataImpl, EquipmentSlot};
use pumpkin_data::entity::EntityType;
use pumpkin_data::item::Item;
use pumpkin_data::tag;
use pumpkin_macros::pumpkin_block;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::world::BlockFlags;
use std::sync::{OnceLock, PoisonError, RwLock};

use crate::block::{BlockBehaviour, OnEntityCollisionArgs, OnLandedUponArgs, PathComputationType};
use crate::entity::EntityBase;

#[pumpkin_block("minecraft:powder_snow")]
pub struct PowderSnowBlock;

const FALLING_COLLISION_SHAPE: BoundingBox =
    BoundingBox::new_array([0.0, 0.0, 0.0], [1.0, 0.9, 1.0]);
const WALK_ON_EPSILON: f64 = 1.0e-7;
static BOOT_MARKERS: OnceLock<RwLock<Vec<String>>> = OnceLock::new();

/// A true byte in the feet stack's custom data enables powder-snow footing.
pub fn register_boot_marker(marker: String) {
    let mut markers = BOOT_MARKERS
        .get_or_init(RwLock::default)
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if !markers.contains(&marker) {
        markers.push(marker);
    }
}

pub(crate) fn has_marked_boots(entity: &dyn EntityBase) -> bool {
    let Some(markers) = BOOT_MARKERS.get() else {
        return false;
    };
    let markers = markers.read().unwrap_or_else(PoisonError::into_inner);
    let Some(living) = entity.get_living_entity() else {
        return false;
    };
    living.entity_equipment.try_lock().is_ok_and(|equipment| {
        equipment
            .equipment
            .get(&EquipmentSlot::FEET)
            .and_then(|boots| boots.get_data_component::<CustomDataImpl>())
            .is_some_and(|data| {
                markers
                    .iter()
                    .any(|marker| data.data.get_bool(marker) == Some(true))
            })
    })
}

pub(crate) fn lift_marked_boots(wearer: &dyn EntityBase) {
    let entity = wearer.get_entity();
    let position = entity.pos.load();
    let below = BlockPos::new(
        position.x as i32,
        (entity.bounding_box.load().min.y - f64::from(0.1f32)) as i32,
        position.z as i32,
    );
    if entity
        .world
        .load()
        .get_block_state_if_loaded(&below)
        .is_some_and(|state| state.id.to_block() == &pumpkin_data::Block::POWDER_SNOW)
    {
        let surface = f64::from(below.0.y) + 1.0;
        if position.y < surface {
            let at = Vector3::new(position.x, surface, position.z);
            // The vanilla client does not predict collision from custom boot data.
            if let Some(player) = wearer.get_player() {
                player.teleport_internal(at, entity.yaw.load(), entity.pitch.load());
            } else {
                entity.set_pos(at);
            }
        }
    }
    entity
        .on_ground
        .store(true, std::sync::atomic::Ordering::Relaxed);
    entity.add_velocity(Vector3::new(0.0, f64::from(0.1f32), 0.0));
}

pub(crate) fn can_entity_walk_on_powder_snow(entity: &dyn EntityBase) -> bool {
    let base = entity.get_entity();
    if crate::entity::named_entity::environmental_tag(
        base,
        &tag::EntityType::MINECRAFT_POWDER_SNOW_WALKABLE_MOBS,
    ) {
        return true;
    }

    let Some(living) = entity.get_living_entity() else {
        return false;
    };

    living.entity_equipment.try_lock().is_ok_and(|equipment| {
        equipment
            .equipment
            .get(&EquipmentSlot::FEET)
            .is_some_and(|boots| boots.item == &Item::LEATHER_BOOTS)
    })
}

fn is_entity_above_block(entity: &crate::entity::Entity, position: &BlockPos) -> bool {
    let bb = entity.bounding_box.load();
    let block_top = f64::from(position.0.y) + 1.0;
    bb.min.y >= block_top - WALK_ON_EPSILON
}

pub(crate) fn collision_shape_for_entity(
    entity: &dyn EntityBase,
    position: &BlockPos,
) -> Option<BoundingBox> {
    let base = entity.get_entity();
    let above = is_entity_above_block(base, position);
    if above && has_marked_boots(entity) {
        return Some(BoundingBox::full_block());
    }
    let fall_distance = entity.get_entity().fall_distance.load();

    if fall_distance > 2.5 {
        return Some(FALLING_COLLISION_SHAPE);
    }

    if base.entity_type == &EntityType::FALLING_BLOCK {
        return Some(BoundingBox::full_block());
    }

    if above && !base.is_sneaking() && can_entity_walk_on_powder_snow(entity) {
        return Some(BoundingBox::full_block());
    }

    None
}

pub(crate) fn inside_collision_shape_for_entity(
    entity: &dyn EntityBase,
    position: &BlockPos,
) -> BoundingBox {
    collision_shape_for_entity(entity, position).unwrap_or_else(BoundingBox::full_block)
}

impl BlockBehaviour for PowderSnowBlock {
    fn on_landed_upon(&self, args: OnLandedUponArgs<'_>) {
        if args.entity.get_living_entity().is_some() && args.fall_distance >= 4.0 {
            let (small, big) = args.entity.get_fall_sounds();
            let sound = if args.fall_distance < 7.0 { small } else { big };
            args.entity.play_entity_sound(sound, 1.0, 1.0);
        }
    }

    fn on_entity_collision(&self, args: OnEntityCollisionArgs<'_>) {
        let entity = args.entity.get_entity();
        entity.slow_movement(args.state, Vector3::new(0.9, 1.5, 0.9));

        if entity.fire_ticks.load(std::sync::atomic::Ordering::Relaxed) > 0 {
            let can_destroy = args.entity.get_player().is_some()
                || args.world.level_info.load().game_rules.mob_griefing;
            if can_destroy {
                let _ = args.world.break_block(
                    args.position,
                    None,
                    BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_DROPS,
                );
            }
        }

        entity.extinguish();
    }

    fn is_pathfindable(&self, _state: &BlockState, _computation_type: PathComputationType) -> bool {
        true
    }
}
