use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::enchantment::EnchantmentHelper;
use crate::entity::projectile::arrow::{ArrowEntity, ArrowPickup, custom_arrow_ammo};
use crate::entity::{Entity, EntityBase};
use crate::world::World;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_util::Hand;

/// Abstraction for projectile-firing weapons (Bow, Crossbow), matching vanilla `ProjectileWeaponItem`.
pub struct ProjectileWeaponItem;

impl ProjectileWeaponItem {
    pub const ARROW_SPEED_MULTIPLIER: f32 = 3.0;

    #[must_use]
    pub fn is_arrow(item: &Item) -> bool {
        item.id == Item::ARROW.id
            || item.id == Item::TIPPED_ARROW.id
            || item.id == Item::SPECTRAL_ARROW.id
            || custom_arrow_ammo(item).is_some()
    }

    #[must_use]
    pub fn is_arrow_or_firework(item: &Item) -> bool {
        Self::is_arrow(item) || item.id == Item::FIREWORK_ROCKET.id
    }

    /// Creates a projectile matching vanilla `ProjectileWeaponItem::createProjectile`.
    pub fn create_projectile(
        world: Arc<World>,
        shooter: &Entity,
        weapon: &ItemStack,
        projectile: &ItemStack,
        is_crit: bool,
        is_creative: bool,
    ) -> ArrowEntity {
        let arrow_entity = Entity::new(
            world,
            shooter.pos.load(),
            ArrowEntity::entity_type_for_item(projectile.item),
        );
        let is_intangible = projectile
            .get_data_component::<pumpkin_data::data_component_impl::IntangibleProjectileImpl>()
            .is_some();
        let pickup = if is_creative || is_intangible {
            ArrowPickup::CreativeOnly
        } else {
            ArrowPickup::Allowed
        };
        let arrow =
            ArrowEntity::new_shot_with_weapon(arrow_entity, shooter, projectile, weapon, pickup);

        // Apply data-driven weapon enchantment modifications
        arrow.set_base_damage(EnchantmentHelper::modify_damage(
            weapon,
            arrow.get_base_damage(),
        ));
        arrow.punch_level.store(
            EnchantmentHelper::modify_knockback(weapon, 0.0) as u8,
            Ordering::Relaxed,
        );
        arrow.set_pierce_level(EnchantmentHelper::process_projectile_piercing(weapon, 0));

        // Data-driven PROJECTILE_SPAWNED effects (e.g. Flame enchantment -> Ignite effect)
        arrow.apply_on_projectile_spawned(projectile);

        if is_crit {
            arrow.set_critical(true);
        }

        arrow
    }

    /// Draws ammo for projectile weapon matching vanilla `ProjectileWeaponItem::draw`.
    #[must_use]
    pub fn draw(weapon: &ItemStack, projectile: &ItemStack, is_creative: bool) -> Vec<ItemStack> {
        Self::draw_with_cost(weapon, projectile, is_creative).0
    }

    /// Calculate the ammunition cost once, alongside the projectile copies.
    #[must_use]
    pub fn draw_with_cost(
        weapon: &ItemStack,
        projectile: &ItemStack,
        is_creative: bool,
    ) -> (Vec<ItemStack>, u8) {
        if projectile.is_empty() {
            return (Vec::new(), 0);
        }
        let cost = if is_creative {
            0
        } else {
            EnchantmentHelper::process_ammo_use(weapon, projectile, 1).max(0)
        };
        let Ok(cost) = u8::try_from(cost) else {
            return (Vec::new(), 0);
        };
        if cost > projectile.item_count {
            return (Vec::new(), 0);
        }

        let num_projectiles = EnchantmentHelper::process_projectile_count(weapon, 1);
        let mut drawn = Vec::with_capacity(num_projectiles);
        for i in 0..num_projectiles {
            let mut copy = projectile.copy_with_count(1);
            if i > 0 || cost == 0 {
                copy.set_data_component(
                    pumpkin_data::data_component_impl::IntangibleProjectileImpl,
                );
            }
            drawn.push(copy);
        }

        let cost = if drawn.is_empty() { 0 } else { cost };
        (drawn, cost)
    }

    /// Compare the held weapon and ammunition before publishing a draw.
    /// Crossbow loading and ammo debit are one in-memory inventory operation.
    pub(super) fn commit_draw(
        inventory: &PlayerInventory,
        hand: Hand,
        expected_slot: usize,
        weapon: &ItemStack,
        ammo: Option<(usize, &ItemStack, u8)>,
        replacement: Option<ItemStack>,
    ) -> bool {
        let Some(_selection) = inventory.try_selection_gate() else {
            return false;
        };
        let slot = if hand == Hand::Left {
            PlayerInventory::OFF_HAND_SLOT
        } else {
            usize::from(inventory.get_selected_slot())
        };
        if slot != expected_slot {
            return false;
        }
        let Some(offhand) = inventory
            .equipment_slots
            .get(&PlayerInventory::OFF_HAND_SLOT)
        else {
            return false;
        };
        let mut equipment = inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut main = inventory
            .main_inventory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let read = |index: usize| {
            if index == PlayerInventory::OFF_HAND_SLOT {
                Some(equipment.get(offhand))
            } else {
                main.get(index).cloned()
            }
        };
        let same = |a: &ItemStack, b: &ItemStack| {
            a.item_count == b.item_count && a.are_items_and_components_equal(b)
        };
        if !read(slot).is_some_and(|held| same(&held, weapon)) {
            return false;
        }
        let debit = if let Some((index, expected, cost)) = ammo {
            if index == slot {
                return false;
            }
            let Some(current) = read(index) else {
                return false;
            };
            if !same(&current, expected) || current.item_count < cost {
                return false;
            }
            (cost > 0).then(|| {
                (
                    index,
                    if current.item_count == cost {
                        ItemStack::EMPTY.clone()
                    } else {
                        current.copy_with_count(current.item_count - cost)
                    },
                )
            })
        } else {
            None
        };
        for (index, stack) in debit
            .into_iter()
            .chain(replacement.map(|stack| (slot, stack)))
        {
            if index == PlayerInventory::OFF_HAND_SLOT {
                equipment.put(offhand, stack);
            } else {
                main[index] = stack;
            }
        }
        true
    }

    /// Handles ammo usage logic matching vanilla `ProjectileWeaponItem::useAmmo`.
    #[must_use]
    pub fn use_ammo(
        weapon: &ItemStack,
        projectile: &ItemStack,
        is_creative: bool,
        force_infinite: bool,
    ) -> ItemStack {
        let ammo_to_use = if force_infinite || is_creative {
            0
        } else {
            EnchantmentHelper::process_ammo_use(weapon, projectile, 1)
        };

        if ammo_to_use > projectile.item_count as i32 {
            return ItemStack::EMPTY.clone();
        }

        let mut copy = projectile.copy_with_count(1);
        if ammo_to_use == 0 {
            copy.set_data_component(pumpkin_data::data_component_impl::IntangibleProjectileImpl);
        }

        copy
    }

    /// Shoots projectiles matching vanilla `ProjectileWeaponItem::shoot`.
    #[allow(clippy::too_many_arguments)]
    pub fn shoot_projectiles(
        world: &Arc<World>,
        shooter: &Entity,
        weapon: &ItemStack,
        projectiles: &[ItemStack],
        power: f32,
        uncertainty: f32,
        is_crit: bool,
        is_creative: bool,
    ) {
        if projectiles.is_empty() {
            return;
        }

        let max_angle = EnchantmentHelper::process_projectile_spread(weapon, 0.0);
        let angle_step = if projectiles.len() == 1 {
            0.0
        } else {
            2.0 * max_angle / (projectiles.len() as f32 - 1.0)
        };
        let angle_offset = ((projectiles.len() - 1) % 2) as f32 * angle_step / 2.0;
        let mut direction = 1.0f32;

        let (yaw, pitch) = (shooter.yaw.load(), shooter.pitch.load());

        for (i, projectile) in projectiles.iter().enumerate() {
            if projectile.item_count == 0 {
                continue;
            }

            let angle = angle_offset + direction * (i.div_ceil(2) as f32) * angle_step;
            direction = -direction;

            if projectile.item.id == Item::FIREWORK_ROCKET.id {
                let shooter_pos = shooter.pos.load();
                let eye_y = shooter.get_eye_y();
                let entity = Entity::new(
                    world.clone(),
                    pumpkin_util::math::vector3::Vector3::new(
                        shooter_pos.x,
                        eye_y - 0.15,
                        shooter_pos.z,
                    ),
                    &pumpkin_data::entity::EntityType::FIREWORK_ROCKET,
                );
                let rocket =
                    crate::entity::projectile::firework_rocket::FireworkRocketEntity::new_shot_at_angle(
                        entity,
                        shooter,
                        projectile.copy_with_count(1),
                    );
                rocket
                    .entity
                    .set_velocity_from(pitch, yaw + angle, 0.0, power, uncertainty);
                let rocket_arc: Arc<dyn EntityBase> = Arc::new(rocket);
                world.spawn_entity(rocket_arc);
            } else {
                let arrow = Self::create_projectile(
                    world.clone(),
                    shooter,
                    weapon,
                    projectile,
                    is_crit,
                    is_creative,
                );
                arrow.set_velocity_from_rotation(pitch, yaw + angle, 0.0, power, uncertainty);
                let arrow_arc: Arc<dyn EntityBase> = Arc::new(arrow);
                world.spawn_entity(arrow_arc);
            }
        }
    }
}

#[cfg(test)]
mod ranged_ammo_tests {
    use super::*;
    use pumpkin_data::Enchantment;
    use pumpkin_data::data_component_impl::IntangibleProjectileImpl;
    use pumpkin_inventory::entity_equipment::EntityEquipment;
    use std::sync::Mutex;

    #[test]
    fn ranged_ammo_infinity_creative_and_multishot_costs() {
        let mut bow = ItemStack::new(1, &Item::BOW);
        bow.add_enchantment(&Enchantment::INFINITY, 1);
        let arrows = ItemStack::new(8, &Item::ARROW);
        let (shot, cost) = ProjectileWeaponItem::draw_with_cost(&bow, &arrows, false);
        assert_eq!(cost, 0);
        assert_eq!(shot.len(), 1);
        assert!(
            shot[0]
                .get_data_component::<IntangibleProjectileImpl>()
                .is_some()
        );
        let spectral = ItemStack::new(8, &Item::SPECTRAL_ARROW);
        let (shot, cost) = ProjectileWeaponItem::draw_with_cost(&bow, &spectral, false);
        assert_eq!(cost, 1);
        assert!(
            shot[0]
                .get_data_component::<IntangibleProjectileImpl>()
                .is_none()
        );
        let (_, cost) = ProjectileWeaponItem::draw_with_cost(&bow, &spectral, true);
        assert_eq!(cost, 0);

        let mut crossbow = ItemStack::new(1, &Item::CROSSBOW);
        crossbow.add_enchantment(&Enchantment::MULTISHOT, 1);
        let (shot, cost) = ProjectileWeaponItem::draw_with_cost(&crossbow, &arrows, false);
        assert_eq!(cost, 1);
        assert_eq!(shot.len(), 3);
        assert!(
            shot[0]
                .get_data_component::<IntangibleProjectileImpl>()
                .is_none()
        );
        assert!(
            shot[1..]
                .iter()
                .all(|s| s.get_data_component::<IntangibleProjectileImpl>().is_some())
        );
    }

    #[test]
    fn ranged_ammo_commit_rejects_stale_slot_and_publishes_both_edits() {
        let inventory = PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(pumpkin_inventory::build_equipment_slots()),
        );
        let weapon = ItemStack::new(1, &Item::CROSSBOW);
        let ammo = ItemStack::new(4, &Item::ARROW);
        inventory.set_slot(0, weapon.clone());
        inventory.set_slot(PlayerInventory::OFF_HAND_SLOT, ammo.clone());
        let mut replacement = weapon.clone();
        replacement.set_data_component(pumpkin_data::data_component_impl::ChargedProjectilesImpl {
            projectiles: vec![ItemStack::new(1, &Item::ARROW).to_nbt().unwrap()],
        });
        let debit = Some((PlayerInventory::OFF_HAND_SLOT, &ammo, 1));
        inventory.set_selected_slot(1);
        assert!(!ProjectileWeaponItem::commit_draw(
            &inventory,
            Hand::Right,
            0,
            &weapon,
            debit,
            Some(replacement.clone())
        ));
        inventory.set_selected_slot(0);
        inventory.set_slot(PlayerInventory::OFF_HAND_SLOT, ammo.copy_with_count(3));
        assert!(!ProjectileWeaponItem::commit_draw(
            &inventory,
            Hand::Right,
            0,
            &weapon,
            debit,
            Some(replacement.clone())
        ));
        assert!(
            inventory
                .get_slot(0)
                .are_items_and_components_equal(&weapon)
        );
        inventory.set_slot(PlayerInventory::OFF_HAND_SLOT, ammo.clone());
        assert!(ProjectileWeaponItem::commit_draw(
            &inventory,
            Hand::Right,
            0,
            &weapon,
            debit,
            Some(replacement.clone())
        ));
        assert!(
            inventory
                .get_slot(0)
                .are_items_and_components_equal(&replacement)
        );
        assert_eq!(inventory.off_hand_item().item_count, 3);
    }
}
