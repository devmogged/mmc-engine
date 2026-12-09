//! Transfer held equipment into one native item entity.
use std::sync::{Arc, PoisonError};

use pumpkin_data::{data_component_impl::EquipmentSlot, entity::EntityType, item_stack::ItemStack};
use pumpkin_util::{Hand, math::position::BlockPos, math::vector3::Vector3};

use crate::{
    entity::{Entity, EntityBase, item::ItemEntity, living::LivingEntity},
    plugin::api::events::{
        entity::entity_drop_item::EntityDropItemEvent,
        player::player_drop_item::PlayerDropItemEvent,
    },
    world::World,
};

pub struct HandDrop<'a> {
    pub hand: Hand,
    pub expected: &'a ItemStack,
    pub count: u8,
    pub position: Vector3<f64>,
    pub velocity: Vector3<f64>,
    pub pickup_delay: u8,
    pub extended_lifetime: bool,
}

impl World {
    /// Publish one hand debit and one item entity, or leave the source untouched.
    #[expect(clippy::too_many_lines)]
    pub fn drop_living_hand(self: &Arc<Self>, owner: &dyn EntityBase, drop: &HandDrop<'_>) -> bool {
        let entity = owner.get_entity();
        let Some(living) = owner.get_living_entity() else {
            return false;
        };
        let position = drop.position;
        if drop.count == 0
            || drop.count > drop.expected.item_count
            || drop.expected.is_empty()
            || drop.count > drop.expected.get_max_stack_size()
            || ![position.x, position.y, position.z]
                .into_iter()
                .all(f64::is_finite)
            || ![drop.velocity.x, drop.velocity.y, drop.velocity.z]
                .into_iter()
                .all(|axis| axis.is_finite() && axis.abs() <= 8.0)
        {
            return false;
        }
        let block = BlockPos::floored_v(position);
        let live = || {
            living.is_alive()
                && !entity.is_removed()
                && Arc::ptr_eq(&entity.world.load_full(), self)
        };
        if !live() || !self.is_in_build_limit(block) || !self.is_loaded(&block) {
            return false;
        }
        let player = owner.get_player();
        let equipment_slot = match drop.hand {
            Hand::Right => EquipmentSlot::MAIN_HAND,
            Hand::Left => EquipmentSlot::OFF_HAND,
        };
        let player_slot =
            player.and_then(|player| player.inventory().equipment_slot_index(&equipment_slot));
        let matches = |stack: &ItemStack| {
            stack.item_count == drop.expected.item_count
                && stack.are_items_and_components_equal(drop.expected)
        };
        if !matches(&living.get_stack_in_hand(owner, drop.hand)) {
            return false;
        }

        let dropped = drop.expected.copy_with_count(drop.count);
        if let Some(server) = self.server.upgrade() {
            let name = dropped.item.identifier().into_owned();
            let allowed = if let Some(player) = player {
                let Some(player) = self.get_player_by_uuid(player.gameprofile.id) else {
                    return false;
                };
                let event = PlayerDropItemEvent::new(player, name, drop.count);
                !server
                    .plugin_manager
                    .fire_blocking(&server, event)
                    .cancelled
            } else {
                let event = EntityDropItemEvent::new(entity.entity_id, name, drop.count);
                !server
                    .plugin_manager
                    .fire_blocking(&server, event)
                    .cancelled
            };
            if !allowed {
                return false;
            }
        }
        let item = Entity::new(self.clone(), position, &EntityType::ITEM);
        if !self.fire_item_spawn_event(&item, &dropped) {
            return false;
        }
        let item = ItemEntity::new_with_velocity(item, dropped, drop.velocity, drop.pickup_delay);
        item.set_drop_presentation(false, drop.extended_lifetime);

        let replacement = drop
            .expected
            .copy_with_count(drop.expected.item_count - drop.count);
        if !self.spawn_entity_when(Arc::new(item), || {
            if !live() {
                return false;
            }
            if let Some(player) = player {
                let inventory = player.inventory();
                let (Some(slot), Some(_selection)) = (player_slot, inventory.try_selection_gate())
                else {
                    return false;
                };
                return inventory.equipment_slot_index(&equipment_slot) == Some(slot)
                    && inventory.try_set_slot_if(slot, replacement.clone(), matches);
            }
            let Ok(mut equipment) = living.entity_equipment.try_lock() else {
                return false;
            };
            if !matches(&equipment.get(&equipment_slot)) {
                return false;
            }
            equipment.put(&equipment_slot, replacement.clone());
            true
        }) {
            return false;
        }
        sync_active_hand(living, drop.hand, &replacement);
        if let (Some(player), Some(slot)) = (player, player_slot) {
            player.sync_hand_slot(slot, replacement);
        } else {
            living.send_equipment_changes(&[(equipment_slot, replacement)]);
        }
        true
    }
}

fn sync_active_hand(living: &LivingEntity, hand: Hand, stack: &ItemStack) {
    if *living
        .active_hand
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        != Some(hand)
    {
        return;
    }
    if stack.is_empty() {
        living.clear_active_hand();
    } else {
        *living
            .item_in_use
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(stack.clone());
    }
}
