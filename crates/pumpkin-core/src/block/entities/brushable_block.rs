use super::BlockEntity;
use crate::world::{
    World,
    container_conversion::{self, Outcome},
};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::position::BlockPos;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI32, AtomicI64, AtomicU8, Ordering},
};

const NO_HIT_DIRECTION: u8 = u8::MAX;

pub struct BrushableBlockBlockEntity {
    pub position: BlockPos,
    pub item: Mutex<Option<ItemStack>>,
    pub hits: AtomicI32,
    pub hit_direction: AtomicU8,
    pub loot_table: Mutex<Option<String>>,
    pub loot_table_seed: AtomicI64,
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
            .map_or(NO_HIT_DIRECTION, |b| b as u8);
        let loot_table = nbt.get_string("LootTable").map(ToString::to_string);
        let loot_table_seed = nbt.get_long("LootTableSeed").unwrap_or(0);
        Self {
            position,
            item: Mutex::new(item),
            hits: AtomicI32::new(hits),
            hit_direction: AtomicU8::new(hit_direction),
            loot_table: Mutex::new(loot_table),
            loot_table_seed: AtomicI64::new(loot_table_seed),
            inventory_access: AtomicU8::new(0),
        }
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        if let Ok(loot_table) = self.loot_table.lock()
            && let Some(table) = loot_table.as_ref()
        {
            nbt.put_string("LootTable", table.clone());
            let seed = self.loot_table_seed.load(Ordering::Relaxed);
            if seed != 0 {
                nbt.put_long("LootTableSeed", seed);
            }
        } else if let Ok(item) = self.item.lock()
            && let Some(it) = item.as_ref()
            && let Some(it_nbt) = it.to_nbt()
        {
            nbt.put_compound("item", it_nbt);
        }
        let hits = self.hits.load(Ordering::Relaxed);
        if hits != 0 {
            nbt.put_int("hits", hits);
        }
        let dir = self.hit_direction.load(Ordering::Relaxed);
        if dir != NO_HIT_DIRECTION {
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
        let dir = self.hit_direction.load(Ordering::Relaxed);
        if dir != NO_HIT_DIRECTION {
            nbt.put_byte("hit_direction", dir as i8);
        }
        Some(nbt)
    }

    fn has_loot_table(&self) -> bool {
        self.loot_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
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
            hits: AtomicI32::new(0),
            hit_direction: AtomicU8::new(NO_HIT_DIRECTION),
            loot_table: Mutex::new(None),
            loot_table_seed: AtomicI64::new(0),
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
