use super::BlockEntity;
use crate::entity::Entity;
use crate::entity::item::ItemEntity;
use crate::server::recipe::cooking_recipe;
use crate::world::World;
use pumpkin_data::block_properties::CampfireLikeProperties;
use pumpkin_data::entity::EntityType;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::recipes::CookingRecipeKind;
use pumpkin_data::{Block, BlockStateId};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::chunk::io::Dirtiable;
use rand::{RngExt, rng};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI32, Ordering},
};

pub struct CampfireBlockEntity {
    pub position: BlockPos,
    pub items: [Arc<Mutex<ItemStack>>; Self::SLOT_COUNT],
    pub cooking_times: [AtomicI32; Self::SLOT_COUNT],
    pub cooking_total_times: [AtomicI32; Self::SLOT_COUNT],
}

/// A native one-item cooking offer; only the pinned Campfire may apply it.
#[derive(Clone, Copy)]
pub(crate) struct CookingOffer {
    slot: usize,
    ticks: i32,
}

impl BlockEntity for CampfireBlockEntity {
    fn resource_location(&self) -> &'static str {
        Self::ID
    }

    fn get_position(&self) -> BlockPos {
        self.position
    }

    fn from_nbt(nbt: &NbtCompound, position: BlockPos) -> Self
    where
        Self: Sized,
    {
        let mut entity = Self::new(position);

        if let Some(list) = nbt.get_list("Items") {
            for tag in list {
                if let Some(compound) = tag.extract_compound() {
                    let slot = compound.get_byte("Slot").unwrap_or(0) as usize;
                    if slot < Self::SLOT_COUNT
                        && let Some(stack) = ItemStack::read_item_stack(compound)
                    {
                        entity.items[slot] = Arc::new(Mutex::new(stack));
                    }
                }
            }
        }

        if let Some(arr) = nbt.get_int_array("CookingTimes") {
            for (slot, &value) in arr.iter().enumerate().take(Self::SLOT_COUNT) {
                entity.cooking_times[slot] = AtomicI32::new(value);
            }
        }
        if let Some(arr) = nbt.get_int_array("CookingTotalTimes") {
            for (slot, &value) in arr.iter().enumerate().take(Self::SLOT_COUNT) {
                entity.cooking_total_times[slot] = AtomicI32::new(value);
            }
        }

        entity
    }

    fn write_nbt(&self, nbt: &mut NbtCompound) {
        self.write_cooking_nbt(nbt);
    }

    fn bedrock_block_actor_data(
        &self,
        _state_id: pumpkin_data::BlockStateId,
    ) -> Option<NbtCompound> {
        let items: [ItemStack; Self::SLOT_COUNT] = std::array::from_fn(|i| {
            self.items[i]
                .lock()
                .map_or_else(|_| ItemStack::EMPTY.clone(), |g| g.clone())
        });
        Some(build_campfire_actor(self.position, &items))
    }

    fn needs_tick(&self) -> bool {
        true
    }

    fn tick(&self, world: &Arc<World>) {
        let block = world.get_block(&self.position);
        if block != &Block::CAMPFIRE && block != &Block::SOUL_CAMPFIRE {
            return;
        }

        let state_id = world.get_block_state(&self.position).id;
        let properties = CampfireLikeProperties::from_state_id(state_id);

        if !properties.lit {
            if self.cool_down() {
                self.mark_chunk_dirty(world);
            }
            return;
        }

        let mut changed = false;
        let mut completed = false;

        for slot in 0..Self::SLOT_COUNT {
            let stack = self.items[slot]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if stack.is_empty() {
                continue;
            }

            let Some(recipe) =
                cooking_recipe(world, stack.item, CookingRecipeKind::CampfireCooking)
            else {
                continue;
            };

            let mut total = self.cooking_total_times[slot].load(Ordering::Relaxed);
            if total <= 0 {
                let mut cooking_time = recipe.ticks;
                if let Some(server) = world.server.upgrade() {
                    let mut event =
                        crate::plugin::api::events::block::campfire_start::CampfireStartEvent::new(
                            self.position,
                            world.clone(),
                            stack.clone(),
                            slot as u8,
                            cooking_time,
                        );
                    event = server.plugin_manager.fire_blocking(&server, event);
                    if event.cancelled {
                        continue;
                    }
                    cooking_time = event.cooking_time;
                }
                self.cooking_total_times[slot].store(cooking_time, Ordering::Relaxed);
                total = cooking_time;
            }

            let progress = self.cooking_times[slot].fetch_add(1, Ordering::Relaxed) + 1;
            changed = true;
            let finished = progress >= total;

            if !finished {
                continue;
            }

            let mut result = ItemStack::new(recipe.count, recipe.result);
            if let Some(server) = world.server.upgrade() {
                let mut event = crate::plugin::api::events::block::block_cook::BlockCookEvent::new(
                    self.position,
                    world.clone(),
                    stack,
                    result.clone(),
                );
                event = server.plugin_manager.fire_blocking(&server, event);
                if event.cancelled {
                    continue;
                }
                result = event.result;
            }
            Self::spawn_cooked_item(world, self.position, result);

            *self.items[slot]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = ItemStack::EMPTY.clone();
            self.cooking_times[slot].store(0, Ordering::Relaxed);
            self.cooking_total_times[slot].store(0, Ordering::Relaxed);
            completed = true;
        }

        if completed {
            if let Some(block_entity) = world.get_block_entity(&self.position) {
                world.update_block_entity(&block_entity);
            }
        } else if changed {
            self.mark_chunk_dirty(world);
        }
    }

    fn chunk_data_nbt(&self) -> Option<NbtCompound> {
        let mut nbt = NbtCompound::new();
        self.write_cooking_nbt(&mut nbt);
        Some(nbt)
    }

    fn apply_item_components(&self, stack: &ItemStack) {
        if let Some(container) =
            stack.get_data_component::<pumpkin_data::data_component_impl::ContainerImpl>()
        {
            for (slot, item) in &container.items {
                if let Some(cell) = self.items.get(*slot as usize) {
                    *cell
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = item.clone();
                }
            }
        }
    }

    fn collect_pick_item_components(&self, stack: &mut ItemStack) {
        let items: [ItemStack; Self::SLOT_COUNT] = std::array::from_fn(|i| {
            self.items[i]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        super::collect_container_items_from_slice(&items, stack);
    }

    fn on_block_replaced(self: Arc<Self>, world: &Arc<World>, _position: &BlockPos) {
        for item in &self.items {
            let stack = std::mem::replace(
                &mut *item
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                ItemStack::EMPTY.clone(),
            );
            if !stack.is_empty() {
                world.scatter_stack(
                    f64::from(self.position.0.x),
                    f64::from(self.position.0.y),
                    f64::from(self.position.0.z),
                    stack,
                );
            }
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl CampfireBlockEntity {
    pub const ID: &'static str = "minecraft:campfire";
    pub const SLOT_COUNT: usize = 4;

    #[must_use]
    pub fn new(position: BlockPos) -> Self {
        Self {
            position,
            items: std::array::from_fn(|_| Arc::new(Mutex::new(ItemStack::EMPTY.clone()))),
            cooking_times: std::array::from_fn(|_| AtomicI32::new(0)),
            cooking_total_times: std::array::from_fn(|_| AtomicI32::new(0)),
        }
    }

    /// Admission for one automation-paid stack, using the live cooking recipe.
    #[must_use]
    pub fn accepts_cooking_input(&self, world: &World, stack: &ItemStack) -> bool {
        self.cooking_offer(world, stack).is_some()
    }

    pub(crate) fn cooking_offer(&self, world: &World, stack: &ItemStack) -> Option<CookingOffer> {
        if stack.is_empty() || stack.item_count != 1 {
            return None;
        }
        let recipe = cooking_recipe(world, stack.item, CookingRecipeKind::CampfireCooking)?;
        let slot = self.items.iter().position(|cell| {
            cell.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        })?;
        Some(CookingOffer {
            slot,
            ticks: recipe.ticks,
        })
    }

    /// Set exactly the reserved free native slot and its first-tick timer.
    pub(crate) fn apply_cooking_offer(&self, offer: CookingOffer, stack: &ItemStack) -> bool {
        let mut slot = self.items[offer.slot]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !slot.is_empty() {
            return false;
        }
        *slot = stack.clone();
        self.cooking_times[offer.slot].store(0, Ordering::Relaxed);
        self.cooking_total_times[offer.slot].store(offer.ticks, Ordering::Relaxed);
        true
    }

    /// Vanilla waterlogging only changes this exact native block's state.
    #[must_use]
    pub fn waterlogged_state(state: BlockStateId) -> Option<BlockStateId> {
        if !Self::is_campfire(state) || state.is_waterlogged() {
            return None;
        }
        crate::item::items::bucket::bucket_waterlogging(state).map(|fill| fill.state)
    }

    #[must_use]
    pub fn is_campfire(state: BlockStateId) -> bool {
        state.is_vanilla()
            && (state.to_block() == &Block::CAMPFIRE || state.to_block() == &Block::SOUL_CAMPFIRE)
    }

    /// Round-trip the complete cooking state, rejecting opaque or lossy NBT.
    #[must_use]
    pub fn valid_waterlogging_image(state: BlockStateId, pos: BlockPos, tag: &NbtCompound) -> bool {
        if !Self::is_campfire(state) {
            return false;
        }
        let mut exact = NbtCompound::new();
        Self::from_nbt(tag, pos).write_internal(&mut exact);
        &exact == tag
    }

    fn write_cooking_nbt(&self, nbt: &mut NbtCompound) {
        let mut items = Vec::new();
        for (slot, item) in self.items.iter().enumerate() {
            let stack = item
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(mut item_nbt) = stack.to_nbt() {
                item_nbt.put_byte("Slot", slot as i8);
                items.push(NbtTag::Compound(item_nbt));
            }
        }
        nbt.put_list("Items", items);

        let cooking_times = self
            .cooking_times
            .iter()
            .map(|time| time.load(Ordering::Relaxed))
            .collect();
        nbt.put("CookingTimes", NbtTag::IntArray(cooking_times));

        let cooking_total_times = self
            .cooking_total_times
            .iter()
            .map(|time| time.load(Ordering::Relaxed))
            .collect();
        nbt.put("CookingTotalTimes", NbtTag::IntArray(cooking_total_times));
    }

    fn cool_down(&self) -> bool {
        let mut changed = false;
        for progress in &self.cooking_times {
            let current = progress.load(Ordering::Relaxed);
            let cooled = (current - 2).max(0);
            if cooled != current {
                progress.store(cooled, Ordering::Relaxed);
                changed = true;
            }
        }
        changed
    }

    fn mark_chunk_dirty(&self, world: &Arc<World>) {
        let chunk_position = self.position.chunk_position();
        let _ = world.level.read_chunk_sync(&chunk_position, |chunk| {
            chunk.mark_dirty(true);
        });
    }

    fn spawn_cooked_item(world: &Arc<World>, position: BlockPos, stack: ItemStack) {
        let spawn_position = Vector3::new(
            f64::from(position.0.x) + 0.5 + rng().random_range(-0.35..0.35),
            f64::from(position.0.y) + 1.01,
            f64::from(position.0.z) + 0.5 + rng().random_range(-0.35..0.35),
        );
        let entity = Entity::new(world.clone(), spawn_position, &EntityType::ITEM);
        world.spawn_entity(Arc::new(ItemEntity::new(entity, stack)));
    }
}

/// Builds the Bedrock block-actor NBT for campfires.
#[must_use]
pub fn build_campfire_actor(position: BlockPos, items: &[ItemStack; 4]) -> NbtCompound {
    let mut builder = super::bedrock::BedrockBlockActorBuilder::new("Campfire", position);
    for (i, item) in items.iter().enumerate() {
        if !item.is_empty() {
            let mut item_comp = NbtCompound::new();
            item_comp.put_string(
                "Name",
                super::bedrock::bedrock_item_name(item.item.registry_key),
            );
            item_comp.put_byte("Count", item.item_count as i8);
            item_comp.put_short("Damage", 0);
            item_comp.put_byte("Slot", i as i8);
            let key = match i {
                0 => "Item1",
                1 => "Item2",
                2 => "Item3",
                _ => "Item4",
            };
            builder = builder.put_compound(key, item_comp);
        }
    }
    builder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::item::Item;

    #[test]
    fn waterlogging_replays_either_campfire_without_reinterpreting_its_cooking_image() {
        let pos = BlockPos::new(24, 66, 42);
        let campfire = CampfireBlockEntity::new(pos);
        *campfire.items[2].lock().unwrap() = ItemStack::new(1, &Item::BEEF);
        campfire.cooking_times[2].store(35, Ordering::Relaxed);
        campfire.cooking_total_times[2].store(600, Ordering::Relaxed);
        let mut image = NbtCompound::new();
        campfire.write_internal(&mut image);
        for block in [&Block::CAMPFIRE, &Block::SOUL_CAMPFIRE] {
            let mut properties = CampfireLikeProperties::from_state_id(block.default_state.id);
            properties.signal_fire = true;
            properties.lit = true;
            let before = properties.to_state_id(block);
            let after = CampfireBlockEntity::waterlogged_state(before).unwrap();
            properties.waterlogged = true;
            properties.lit = false;
            assert_eq!(after, properties.to_state_id(block));
            assert_eq!(CampfireBlockEntity::waterlogged_state(after), None);
            assert!(CampfireBlockEntity::valid_waterlogging_image(
                before, pos, &image
            ));
            assert!(CampfireBlockEntity::valid_waterlogging_image(
                after, pos, &image
            ));
        }
        assert!(!CampfireBlockEntity::valid_waterlogging_image(
            Block::CHEST.default_state.id,
            pos,
            &image
        ));
        image.put_int("private", 1);
        assert!(!CampfireBlockEntity::valid_waterlogging_image(
            Block::CAMPFIRE.default_state.id,
            pos,
            &image
        ));
    }
}
