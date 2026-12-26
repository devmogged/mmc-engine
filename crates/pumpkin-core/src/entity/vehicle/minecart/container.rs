use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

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

#[derive(Default)]
struct MinecartInventoryMetadata {
    loot_table: Option<(String, i64)>,
    private_owner: Option<String>,
}

pub struct MinecartInventory {
    items: RwLock<Vec<ItemStack>>,
    size: usize,
    metadata: OnceLock<Box<Mutex<MinecartInventoryMetadata>>>,
    access: AtomicU8,
    drops_claimed: AtomicBool,
}

const PRIVATE_OWNER: &str = "PumpkinPrivateContainerOwner";

impl MinecartInventory {
    pub fn new(size: usize) -> Self {
        Self {
            items: RwLock::new(vec![ItemStack::EMPTY.clone(); size]),
            size,
            metadata: OnceLock::new(),
            access: AtomicU8::new(0),
            drops_claimed: AtomicBool::new(false),
        }
    }

    fn lock_metadata(&self) -> MutexGuard<'_, MinecartInventoryMetadata> {
        self.metadata
            .get_or_init(|| Box::new(Mutex::new(MinecartInventoryMetadata::default())))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_metadata_if_initialized(&self) -> Option<MutexGuard<'_, MinecartInventoryMetadata>> {
        self.metadata.get().map(|meta| {
            meta.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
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
        let meta = self.lock_metadata_if_initialized()?;
        if self.access.load(Ordering::Acquire) == 0 {
            meta.loot_table
                .clone()
                .filter(|(table, _)| !table.is_empty())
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
        let Some(mut meta) = self.lock_metadata_if_initialized() else {
            return false;
        };
        let items = self.write_items();
        if meta.loot_table.as_ref() != Some(expected)
            || !items.iter().all(ItemStack::is_empty)
            || self.drops_claimed.load(Ordering::Acquire)
            || self
                .access
                .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return false;
        }
        meta.private_owner = Some(owner.to_owned());
        true
    }

    pub(super) fn private_source(&self) -> Option<(String, String, i64)> {
        let meta = self.lock_metadata_if_initialized()?;
        let (table, seed) = meta.loot_table.as_ref()?;
        Some((meta.private_owner.as_ref()?.clone(), table.clone(), *seed))
    }

    pub(super) fn clear_private(&self) {
        if let Some(mut meta) = self.lock_metadata_if_initialized() {
            meta.loot_table = None;
            meta.private_owner = None;
        }
        self.access.store(0, Ordering::Release);
    }

    pub fn drop_on_removal(
        self: &Arc<Self>,
        entity: &crate::entity::Entity,
        reason: crate::entity::RemovalReason,
    ) {
        let world = entity.world.load();
        if !reason.should_destroy()
            || !world.level_info.load().game_rules.entity_drops
            || !self.claim_drops()
        {
            return;
        }
        self.unpack_loot(&crate::world::loot::LootContextParameters {
            world: Some(&world),
            position: Some(entity.pos.load()),
            ..Default::default()
        });
        let inventory: Arc<dyn pumpkin_inventory::Inventory> = self.clone();
        world.scatter_inventory(&entity.block_pos.load(), &inventory);
    }

    pub fn read_nbt(&self, nbt: &NbtCompound) {
        let loot_table = nbt.get_string("LootTable").map(|loot_table| {
            (
                loot_table.to_owned(),
                nbt.get_long("LootTableSeed").unwrap_or(0),
            )
        });
        let private_owner = (self.size == 27)
            .then(|| nbt.get_string(PRIVATE_OWNER))
            .flatten();
        let has_loot_table = loot_table.is_some();
        if has_loot_table || private_owner.is_some() || self.metadata.get().is_some() {
            let mut meta = self.lock_metadata();
            // Do not let a live NBT edit reopen a reserved source.
            if self.is_private() {
                return;
            }
            let mut items = self.write_items();
            meta.loot_table = loot_table;
            if let Some(value) = private_owner
                && self
                    .access
                    .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                meta.private_owner = Some(value.to_owned());
            }

            // Vanilla `readChestVehicleSaveData` clears the items even when a loot table replaces them.
            items.fill_with(|| ItemStack::EMPTY.clone());
            if !has_loot_table && !self.is_private() {
                self.read_data(nbt, &mut items);
            }
            return;
        }

        if self.is_private() {
            return;
        }
        let mut items = self.write_items();
        items.fill_with(|| ItemStack::EMPTY.clone());
        self.read_data(nbt, &mut items);
    }

    pub fn write_nbt(&self, nbt: &mut NbtCompound) {
        let meta = self.lock_metadata_if_initialized();
        let mut wrote_loot_table = false;
        if let Some(meta) = meta.as_ref() {
            if let Some(owner) = meta.private_owner.as_ref() {
                nbt.put_string(PRIVATE_OWNER, owner.clone());
            }
            if let Some((loot_table, seed)) = meta.loot_table.as_ref() {
                nbt.put_string("LootTable", loot_table.clone());
                if *seed != 0 {
                    nbt.put_long("LootTableSeed", *seed);
                }
                wrote_loot_table = true;
            }
        }
        if !wrote_loot_table && !self.is_private() {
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
        self.lock_metadata_if_initialized()
            .is_some_and(|meta| meta.loot_table.is_some())
    }

    pub fn unpack_loot(self: &Arc<Self>, params: &crate::world::loot::LootContextParameters<'_>) {
        if !self.claim_vanilla() {
            return;
        }
        let loot_table = self
            .lock_metadata_if_initialized()
            .and_then(|mut meta| meta.loot_table.take());
        let Some((loot_table, seed)) = loot_table else {
            return;
        };
        let Some(table) = crate::world::loot::get_loot_table(&loot_table) else {
            self.lock_metadata().loot_table = Some((loot_table, seed));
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
