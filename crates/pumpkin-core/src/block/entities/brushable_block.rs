use super::BlockEntity;
use crate::world::{
    World,
    container_conversion::{self, Outcome},
};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use std::sync::{Arc, Mutex, atomic::AtomicU8};

pub struct BrushableBlockBlockEntity {
    pub position: BlockPos,
    pub item: Mutex<Option<ItemStack>>,
    pub hits: Mutex<i32>,
    pub hit_direction: Mutex<Option<u8>>,
    pub loot_table: super::loot_table::LootTableSlot,
    pub(crate) inventory_access: AtomicU8,
}

impl BlockEntity for BrushableBlockBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &pumpkin_nbt::compound::NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let item = nbt
            .get_compound("item")
            .and_then(ItemStack::read_item_stack);
        let hits = nbt.get_int("hits").unwrap_or(0);
        let hit_direction = nbt
            .get_byte("hit_direction")
            .or_else(|| nbt.get_byte("direction"))
            .map(|b| b as u8);
        Self {
            position,
            item: Mutex::new(item),
            hits: Mutex::new(hits),
            hit_direction: Mutex::new(hit_direction),
            loot_table: super::loot_table::LootTableSlot::from_nbt(nbt),
            inventory_access: AtomicU8::new(0),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        if !self.loot_table.write_nbt(nbt)
            && let Ok(item) = self.item.lock()
            && let Some(it) = item.as_ref()
            && let Some(it_nbt) = it.to_nbt()
        {
            nbt.put_compound("item", it_nbt);
        }
        if let Ok(hits) = self.hits.lock()
            && *hits != 0
        {
            nbt.put_int("hits", *hits);
        }
        if let Ok(direction) = self.hit_direction.lock()
            && let Some(dir) = *direction
        {
            nbt.put_byte("hit_direction", dir as i8);
        }
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        if let Ok(item) = self.item.try_lock()
            && let Some(ref it) = *item
            && let Some(it_nbt) = it.to_nbt()
        {
            nbt.put_compound("item", it_nbt);
        }
        if let Ok(direction) = self.hit_direction.try_lock()
            && let Some(dir) = *direction
        {
            nbt.put_byte("hit_direction", dir as i8);
        }
        Some(nbt)
    }

    fn has_loot_table(&self) -> bool {
        self.loot_table.has_loot_table()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl BrushableBlockBlockEntity {
    pub const ID: &'static str = "minecraft:brushable_block";
    #[must_use]
    pub const fn new(position: BlockPos) -> Self {
        Self {
            position,
            item: Mutex::new(None),
            hits: Mutex::new(0),
            hit_direction: Mutex::new(None),
            loot_table: super::loot_table::LootTableSlot::new(),
            inventory_access: AtomicU8::new(0),
        }
    }

    pub(crate) fn begin_vanilla_use(world: &World, entity: &Arc<dyn BlockEntity>) -> bool {
        let Some(brushable) = entity.as_any().downcast_ref::<Self>() else {
            return false;
        };
        container_conversion::live(world, entity, false) == Outcome::Pass
            && container_conversion::claim_vanilla_inventory(&brushable.inventory_access)
    }
}
