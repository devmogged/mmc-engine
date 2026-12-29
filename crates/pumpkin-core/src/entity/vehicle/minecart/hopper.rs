use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::block::entities::hopper::{
    ActorTransferSource, HopperBlockEntity, transfer_actor_inventory,
};
use crate::entity::{EntityBase, player::Player};
use pumpkin_data::translation;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;

use super::container::{self, MinecartInventory};

#[derive(Clone)]
pub(super) struct HopperMinecart {
    enabled: Arc<AtomicBool>,
    inventory: Arc<MinecartInventory>,
}

impl HopperMinecart {
    pub(super) fn new() -> Self {
        Self {
            enabled: Arc::new(AtomicBool::new(true)),
            inventory: Arc::new(MinecartInventory::new(5)),
        }
    }

    pub(super) const fn inventory(&self) -> &Arc<MinecartInventory> {
        &self.inventory
    }

    pub(super) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub(super) fn tick(&self, actor: &dyn EntityBase) {
        let entity = actor.get_entity();
        if !self.enabled.load(Ordering::Relaxed) || !entity.is_alive() {
            return;
        }

        let world = entity.world.load();
        let pos = entity.pos.load();
        let source_pos = BlockPos::floored(pos.x, pos.y + 1.5, pos.z);
        let inventory = &self.inventory;
        let cart_box = entity.bounding_box.load().expand(0.25, 0.0, 0.25);

        let (block, state) = world.get_block_and_state(&source_pos);
        if let Some(pulled) = HopperBlockEntity::pull_content(
            inventory.as_ref(),
            &world,
            source_pos,
            BlockPos::floored(pos.x, pos.y, pos.z),
            block,
            state.id,
            Some(actor),
        ) {
            if pulled {
                return;
            }
        } else if let Some(source) = HopperBlockEntity::get_container_at_coords(
            &world,
            &source_pos,
            pos.x,
            pos.y + 1.5,
            pos.z,
        ) {
            match HopperBlockEntity::try_take_from_source(inventory.as_ref(), source.as_ref()) {
                Ok(true) => return,
                Ok(false) => {}
                Err(leftover) => {
                    // A concurrent insert filled the slot, drop the item, never void it.
                    let drop_pos = source_pos.to_centered_f64();
                    world.scatter_stack(drop_pos.x, drop_pos.y, drop_pos.z, leftover);
                }
            }
        } else if let Some(pulled) = transfer_actor_inventory(
            &world,
            ActorTransferSource::Minecart(actor),
            source_pos,
            Vector3::new(pos.x, pos.y + 1.5, pos.z),
        ) {
            if pulled {
                return;
            }
        } else {
            // `Hopper.SUCK_AABB` around the cart; never blocked, the cart isn't grid aligned.
            let suction_box = BoundingBox::new(
                Vector3::new(pos.x - 0.5, pos.y + 0.6875, pos.z - 0.5),
                Vector3::new(pos.x + 0.5, pos.y + 2.0, pos.z + 0.5),
            );
            if Self::pick_up_item_internal(&world, inventory, &suction_box) {
                return;
            }
        }
        // Vanilla `MinecartHopper.suckInItems` falls back to its own box either way.
        Self::pick_up_item_internal(&world, inventory, &cart_box);
    }

    fn pick_up_item_internal(
        world: &Arc<crate::world::World>,
        inventory: &Arc<MinecartInventory>,
        search_box: &BoundingBox,
    ) -> bool {
        let mut picked_up = false;
        world.visit_entities_of_type_at_box(
            search_box,
            |ty| ty == &pumpkin_data::entity::EntityType::ITEM,
            |entity| {
                if !entity.get_entity().is_alive() {
                    return std::ops::ControlFlow::Continue(());
                }
                let Some(item) = entity.get_item_entity() else {
                    return std::ops::ControlFlow::Continue(());
                };
                if HopperBlockEntity::pickup_item_entity(inventory.as_ref(), item) {
                    picked_up = true;
                    return std::ops::ControlFlow::Break(());
                }
                std::ops::ControlFlow::Continue(())
            },
        );
        picked_up
    }

    pub(super) fn interact(&self, entity: &crate::entity::Entity, player: &Arc<Player>) -> bool {
        container::open(
            entity,
            player,
            &self.inventory,
            TextComponent::translate_cross(
                translation::java::ENTITY_MINECRAFT_HOPPER_MINECART,
                translation::bedrock::ENTITY_HOPPER_MINECART_NAME,
                [],
            ),
            true,
        )
    }

    pub(super) fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.inventory.write_nbt(nbt);
        nbt.put_bool("Enabled", self.enabled.load(Ordering::Relaxed));
    }

    pub(super) fn read_nbt(&self, nbt: &NbtCompound) {
        self.inventory.read_nbt(nbt);
        self.enabled
            .store(nbt.get_bool("Enabled").unwrap_or(true), Ordering::Relaxed);
    }
}
