use std::sync::OnceLock;

use crate::entity::projectile::owner::ProjectileOwner;

use crate::entity::projectile::ProjectileHit;
use crate::{
    entity::{Entity, EntityBase, projectile::ThrownItemEntity},
    server::Server,
};
use pumpkin_data::damage::DamageType;
use pumpkin_data::entity::{EntityStatus, EntityType};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::bedrock::server::actor_event::ActorEventID;
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;

const GRAVITY: f64 = 0.03;

pub struct SnowballEntity {
    pub thrown: ThrownItemEntity,
    flight_item: OnceLock<ItemStack>,
}

impl SnowballEntity {
    pub const fn new(entity: Entity) -> Self {
        let thrown = ThrownItemEntity {
            entity,
            owner: ProjectileOwner::none(),
            gravity: GRAVITY,
        };

        Self {
            thrown,
            flight_item: OnceLock::new(),
        }
    }

    pub fn new_shot(entity: Entity, shooter: &Entity) -> Self {
        let thrown = ThrownItemEntity::new(entity, shooter, GRAVITY);
        Self {
            thrown,
            flight_item: OnceLock::new(),
        }
    }

    #[must_use]
    pub fn item(&self) -> ItemStack {
        self.flight_item
            .get()
            .cloned()
            .unwrap_or_else(|| ItemStack::new(1, &Item::SNOWBALL))
    }

    /// Set the single carried item before the projectile enters the world.
    pub fn set_flight_item(&self, mut item: ItemStack) -> bool {
        if item.is_empty() {
            return false;
        }
        item.item_count = 1;
        self.flight_item.set(item).is_ok()
    }
}

impl EntityBase for SnowballEntity {
    fn write_custom_nbt(&self, data: &mut NbtCompound) {
        if let Some(item) = self.flight_item.get().and_then(ItemStack::to_nbt) {
            data.put_compound("Item", item);
        }
    }

    fn read_custom_nbt(&self, data: &NbtCompound) {
        if let Some(item) = data
            .get_compound("Item")
            .and_then(ItemStack::read_item_stack)
        {
            self.set_flight_item(item);
        }
    }

    fn get_projectile_owner(&self) -> Option<&ProjectileOwner> {
        Some(&self.thrown.owner)
    }

    fn init_data_tracker(&self) {
        self.get_entity().set_synced_data(
            pumpkin_data::tracked_data::snowball::ITEM_STACK,
            ItemStackSerializer::from(self.item()),
        );
    }

    fn tick(&self, caller: &dyn EntityBase, server: &Server) {
        self.thrown.process_tick(caller, server);
    }

    fn get_entity(&self) -> &Entity {
        self.thrown.get_entity()
    }

    fn get_living_entity(&self) -> Option<&crate::entity::living::LivingEntity> {
        None
    }
    fn cast_any(&self) -> &dyn std::any::Any {
        self
    }

    fn on_hit(&self, hit: crate::entity::projectile::ProjectileHit) {
        let world = self.get_entity().world.load();

        if let ProjectileHit::Entity {
            ref entity,
            hit_pos,
            multiplier,
            region,
            ..
        } = hit
        {
            let is_blaze = entity.get_entity().entity_type.id == EntityType::BLAZE.id;
            let damage = if is_blaze { 3.0 } else { 0.0 };
            let owner = self.thrown.owner.get(&world);
            let was_hurt = entity.damage_with_region(
                entity.as_ref(),
                damage * multiplier,
                DamageType::THROWN,
                Some(hit_pos),
                Some(self),
                owner.as_deref(),
                region,
            );
            if was_hurt && damage > 0.0 && entity.get_living_entity().is_some() {
                crate::enchantment::EnchantmentHelper::on_post_attack_with_item_source(
                    entity.as_ref(),
                    Some(&self.item()),
                    owner.as_deref(),
                    Some(self),
                    DamageType::THROWN,
                );
            }
        }
        world.send_entity_status(self.get_entity(), EntityStatus::Death, ActorEventID::Death);
    }
}
