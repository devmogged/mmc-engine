use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::generic_container_screen_handler::{create_generic_9x3, create_hopper};
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_inventory::screen_handler::{
    InventoryPlayer, ScreenHandlerFactory, SharedScreenHandler,
};
use pumpkin_inventory::{Clearable, Inventory};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::text::TextComponent;

use crate::entity::{Entity, player::Player};

pub struct MinecartInventory {
    items: RwLock<Vec<ItemStack>>,
    size: usize,
    loot_table: Mutex<Option<(String, i64)>>,
    private_owner: Mutex<Option<String>>,
    access: AtomicU8,
    drops_claimed: AtomicBool,
}

const PRIVATE_OWNER: &str = "PumpkinPrivateContainerOwner";

impl MinecartInventory {
    pub fn new(size: usize) -> Self {
        Self {
            items: RwLock::new(vec![ItemStack::EMPTY.clone(); size]),
            size,
            loot_table: Mutex::new(None),
            private_owner: Mutex::new(None),
            access: AtomicU8::new(0),
            drops_claimed: AtomicBool::new(false),
        }
    }

    fn read_items(&self) -> RwLockReadGuard<'_, Vec<ItemStack>> {
        self.items
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_items(&self) -> RwLockWriteGuard<'_, Vec<ItemStack>> {
        self.items
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn claim_drops(&self) -> bool {
        self.claim_vanilla() && !self.drops_claimed.swap(true, Ordering::AcqRel)
    }

    pub(super) fn claim_vanilla(&self) -> bool {
        crate::world::container_conversion::claim_vanilla_inventory(&self.access)
    }

    pub(super) fn is_private(&self) -> bool {
        self.access.load(Ordering::Acquire) == 2
    }

    pub(super) fn deferred_source(&self) -> Option<(String, i64)> {
        let loot = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.access.load(Ordering::Acquire) == 0 {
            loot.clone().filter(|(table, _)| !table.is_empty())
        } else {
            None
        }
    }

    /// Keep the native entity, but reserve its untouched loot table for a
    /// private inventory provider. All vanilla access claims share this fence.
    pub(super) fn reserve_private(&self, expected: &(String, i64), owner: &str) -> bool {
        if owner.is_empty() || expected.0.is_empty() || self.size != 27 {
            return false;
        }
        let loot = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut private = self
            .private_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let items = self.write_items();
        if loot.as_ref() != Some(expected)
            || !items.iter().all(ItemStack::is_empty)
            || self.drops_claimed.load(Ordering::Acquire)
            || self
                .access
                .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return false;
        }
        *private = Some(owner.to_owned());
        true
    }

    pub(super) fn private_source(&self) -> Option<(String, String, i64)> {
        let loot = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let owner = self
            .private_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (table, seed) = loot.as_ref()?;
        Some((owner.as_ref()?.clone(), table.clone(), *seed))
    }

    pub(super) fn clear_private(&self) {
        let mut loot = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut owner = self
            .private_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *loot = None;
        *owner = None;
        self.access.store(0, Ordering::Release);
    }

    pub fn read_nbt(&self, nbt: &NbtCompound) {
        let loot_table = nbt.get_string("LootTable").map(|loot_table| {
            (
                loot_table.to_owned(),
                nbt.get_long("LootTableSeed").unwrap_or(0),
            )
        });
        let mut guard = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut owner = self
            .private_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Do not let a live NBT edit reopen a reserved source.
        if self.is_private() {
            return;
        }
        let mut items = self.write_items();
        let has_loot_table = loot_table.is_some();
        *guard = loot_table;
        if self.size == 27
            && let Some(value) = nbt.get_string(PRIVATE_OWNER)
            && self
                .access
                .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            *owner = Some(value.to_owned());
        }

        // Vanilla `readChestVehicleSaveData` clears the items even when a loot table replaces them.
        items.fill_with(|| ItemStack::EMPTY.clone());
        if !has_loot_table && !self.is_private() {
            self.read_data(nbt, &mut items);
        }
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound) {
        let loot_table = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let owner = self
            .private_owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(owner) = owner.as_ref() {
            nbt.put_string(PRIVATE_OWNER, owner.clone());
        }
        if let Some((loot_table, seed)) = loot_table.as_ref() {
            nbt.put_string("LootTable", loot_table.clone());
            if *seed != 0 {
                nbt.put_long("LootTableSeed", *seed);
            }
        } else if !self.is_private() {
            let items = self.read_items();
            let mut list: Vec<pumpkin_nbt::tag::NbtTag> = Vec::new();
            for (slot, stack) in items.iter().enumerate() {
                if let Some(mut compound) = stack.to_nbt() {
                    compound.put_byte("Slot", slot as i8);
                    list.push(pumpkin_nbt::tag::NbtTag::Compound(compound));
                }
            }
            nbt.put("Items", pumpkin_nbt::tag::NbtTag::List(list));
        }
    }

    /// Vanilla `AbstractContainerMenu.getRedstoneSignalFromContainer`.
    /// Over-stacked slots can push it past 15, as in vanilla.
    pub fn redstone_signal(&self) -> i32 {
        let items = self.read_items();
        let fill: f32 = items
            .iter()
            .filter(|stack| !stack.is_empty())
            .map(|stack| f32::from(stack.item_count) / f32::from(stack.get_max_stack_size()))
            .sum();
        if fill <= 0.0 {
            return 0;
        }
        (fill / self.size as f32 * 14.0).floor() as i32 + 1
    }

    pub fn has_loot_table(&self) -> bool {
        self.loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    pub fn unpack_loot(self: &Arc<Self>, params: &crate::world::loot::LootContextParameters<'_>) {
        if !self.claim_vanilla() {
            return;
        }
        let loot_table = self
            .loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some((loot_table, seed)) = loot_table else {
            return;
        };
        let Some(table) = crate::world::loot::get_loot_table(&loot_table) else {
            *self
                .loot_table
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((loot_table, seed));
            return;
        };

        let inventory: Arc<dyn Inventory> = self.clone();
        crate::world::loot::fill_chest_inventory_handle(&inventory, &table, seed, params);
    }
}

impl Inventory for MinecartInventory {
    fn size(&self) -> usize {
        self.size
    }

    fn is_empty(&self) -> bool {
        self.read_items().iter().all(ItemStack::is_empty)
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        if !self.claim_vanilla() {
            return ItemStack::EMPTY.clone();
        }
        self.read_items()
            .get(slot)
            .cloned()
            .unwrap_or_else(|| ItemStack::EMPTY.clone())
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        if !self.claim_vanilla() {
            return ItemStack::EMPTY.clone();
        }
        self.write_items().get_mut(slot).map_or_else(
            || ItemStack::EMPTY.clone(),
            |stack| std::mem::replace(stack, ItemStack::EMPTY.clone()),
        )
    }

    fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
        if !self.claim_vanilla() {
            return ItemStack::EMPTY.clone();
        }
        match self.write_items().get_mut(slot) {
            Some(stack) if !stack.is_empty() && amount > 0 => stack.split(amount),
            _ => ItemStack::EMPTY.clone(),
        }
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        if !self.claim_vanilla() {
            return;
        }
        if let Some(slot_stack) = self.write_items().get_mut(slot) {
            *slot_stack = stack;
        }
    }

    fn update_stack(&self, slot: usize, update: &mut dyn FnMut(&mut ItemStack) -> bool) -> bool {
        self.claim_vanilla() && pumpkin_inventory::update_locked_stack(&self.items, slot, update)
    }

    fn try_update_inventory(
        &self,
        update: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
    ) -> bool {
        pumpkin_inventory::try_update_locked_inventory(&self.items, update)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Clearable for MinecartInventory {
    fn clear(&self) {
        if self.claim_vanilla() {
            self.write_items().fill_with(|| ItemStack::EMPTY.clone());
        }
    }
}

struct MinecartScreenFactory {
    inventory: Arc<MinecartInventory>,
    title: TextComponent,
    hopper: bool,
}

impl ScreenHandlerFactory for MinecartScreenFactory {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler> {
        if self.inventory.has_loot_table() && player.is_spectator() {
            return None;
        }
        let inventory: Arc<dyn Inventory> = self.inventory.clone();
        let handler = if self.hopper {
            create_hopper(sync_id, player_inventory, inventory, player)
        } else {
            create_generic_9x3(sync_id, player_inventory, inventory, player)
        };
        Some(Arc::new(Mutex::new(handler)) as SharedScreenHandler)
    }

    fn get_display_name(&self) -> TextComponent {
        self.title.clone()
    }
}

pub fn open(
    entity: &Entity,
    player: &Arc<Player>,
    inventory: &Arc<MinecartInventory>,
    title: TextComponent,
    hopper: bool,
) -> bool {
    if !inventory.claim_vanilla() {
        return false;
    }
    if !player.is_spectator() {
        let world = entity.world.load();
        inventory.unpack_loot(&crate::world::loot::LootContextParameters {
            world: Some(&world),
            position: Some(entity.pos.load()),
            this_entity: Some(player.as_ref()),
            luck: player
                .living_entity
                .get_attribute_value(&pumpkin_data::attributes::Attributes::LUCK)
                as f32,
            ..Default::default()
        });
    }

    player
        .open_handled_screen(
            &MinecartScreenFactory {
                inventory: inventory.clone(),
                title: entity.custom_name.load().as_ref().clone().unwrap_or(title),
                hopper,
            },
            None,
        )
        .is_some()
}

/// Vanilla `AbstractMinecartContainer.applyNaturalSlowdown`: fuller carts roll further.
pub(super) fn slowdown(
    entity: &Entity,
    inventory: &MinecartInventory,
    velocity: Vector3<f64>,
) -> Vector3<f64> {
    let mut keep = 0.98f32;
    if !inventory.is_private() && !inventory.has_loot_table() {
        keep += (15 - inventory.redstone_signal()) as f32 * 0.001;
    }
    if entity.is_in_water() {
        keep *= 0.95;
    }
    let keep = f64::from(keep);
    velocity.multiply(keep, 0.0, keep)
}

#[cfg(test)]
mod tests {
    use super::MinecartInventory;
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;
    use pumpkin_inventory::Inventory;
    use pumpkin_nbt::compound::NbtCompound;

    #[test]
    fn private_cart_source_survives_save_and_rejects_vanilla_access() {
        let inventory = std::sync::Arc::new(MinecartInventory::new(27));
        let mut nbt = NbtCompound::new();
        nbt.put_string(
            "LootTable",
            "minecraft:chests/abandoned_mineshaft".to_owned(),
        );
        nbt.put_long("LootTableSeed", 123);
        inventory.read_nbt(&nbt);
        let source = inventory.deferred_source().unwrap();
        assert!(!inventory.reserve_private(&(source.0.clone(), 124), "example"));
        assert!(inventory.reserve_private(&source, "example"));
        assert!(!inventory.claim_vanilla());
        assert!(!inventory.claim_drops());
        inventory.unpack_loot(&crate::world::loot::LootContextParameters::default());
        inventory.set_stack(0, ItemStack::new(1, &Item::STONE));
        assert!(inventory.is_empty());
        assert!(inventory.remove_stack(0).is_empty());
        assert!(!inventory.update_stack(0, &mut |_| panic!("private slot exposed")));
        let mut saved = NbtCompound::new();
        inventory.write_nbt(&mut saved);
        let restored = MinecartInventory::new(27);
        restored.read_nbt(&saved);
        assert_eq!(
            restored.private_source(),
            Some(("example".to_owned(), source.0, 123))
        );
        restored.read_nbt(&NbtCompound::new());
        assert!(restored.is_private());
        assert!(!restored.claim_vanilla());
    }

    #[test]
    fn exposed_cart_cannot_be_reserved() {
        let inventory = MinecartInventory::new(27);
        let mut nbt = NbtCompound::new();
        nbt.put_string(
            "LootTable",
            "minecraft:chests/abandoned_mineshaft".to_owned(),
        );
        inventory.read_nbt(&nbt);
        let source = inventory.deferred_source().unwrap();
        assert!(inventory.claim_vanilla());
        assert!(!inventory.reserve_private(&source, "example"));
    }

    #[test]
    fn deferred_mineshaft_loot_is_preserved_until_unpacked() {
        let inventory = std::sync::Arc::new(MinecartInventory::new(27));
        let mut source = NbtCompound::new();
        source.put_string(
            "LootTable",
            "minecraft:chests/abandoned_mineshaft".to_string(),
        );
        source.put_long("LootTableSeed", 1234);
        inventory.read_nbt(&source);

        let mut deferred = NbtCompound::new();
        inventory.write_nbt(&mut deferred);
        assert_eq!(
            deferred.get_string("LootTable"),
            Some("minecraft:chests/abandoned_mineshaft")
        );
        assert_eq!(deferred.get_long("LootTableSeed"), Some(1234));
        assert!(deferred.get_list("Items").is_none());

        inventory.unpack_loot(&crate::world::loot::LootContextParameters::default());
        assert!(!inventory.is_empty());

        let mut unpacked = NbtCompound::new();
        inventory.write_nbt(&mut unpacked);
        assert!(unpacked.get_string("LootTable").is_none());
        assert!(unpacked.get_list("Items").is_some());
    }

    #[test]
    fn slot_outside_the_inventory_is_ignored() {
        let inventory = MinecartInventory::new(5);
        inventory.set_stack(5, ItemStack::new(1, &Item::STONE));

        assert!(inventory.get_stack(5).is_empty());
        assert!(inventory.remove_stack(5).is_empty());
        assert!(inventory.remove_stack_specific(5, 1).is_empty());
        assert!(!inventory.update_stack(5, &mut |_| true));
        assert!(inventory.is_empty());
    }

    #[test]
    fn hopper_insert_tops_up_then_fills_the_next_slot() {
        let inventory = MinecartInventory::new(5);
        inventory.set_stack(0, ItemStack::new(60, &Item::STONE));

        let rest = crate::block::entities::hopper::HopperBlockEntity::add_item(
            None,
            &inventory,
            ItemStack::new(10, &Item::STONE),
            None,
        );

        assert!(rest.is_empty());
        assert_eq!(inventory.get_stack(0).item_count, 64);
        assert_eq!(inventory.get_stack(1).item_count, 6);
    }

    #[test]
    fn chest_minecart_items_round_trip_through_nbt() {
        let inventory = MinecartInventory::new(27);
        inventory.set_stack(8, ItemStack::new(3, &Item::POWERED_RAIL));

        let mut nbt = NbtCompound::new();
        inventory.write_nbt(&mut nbt);

        let restored = MinecartInventory::new(27);
        restored.read_nbt(&nbt);
        let stack = restored.get_stack(8);
        assert_eq!(stack.get_item().id, Item::POWERED_RAIL.id);
        assert_eq!(stack.item_count, 3);
    }
}
