use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use crate::{
    entity::{EntityBase, player::Player, r#type::from_type},
    item::{ItemBehaviour, ItemMetadata},
};
use pumpkin_data::{
    Block, BlockDirection, BlockState, BlockStateId, Property,
    block_properties::SlabType,
    content::{fluid_at_state, fluid_family, fluid_in_bucket, retained_fill, retained_source},
    data_component_impl::{
        BucketEntityDataImpl, CustomNameImpl, EquipmentSlot, SulfurCubeContentImpl,
    },
    entity::EntityType,
    fluid::Fluid,
    game_event::GameEvent,
    item::Item,
    item_stack::ItemStack,
    sound::{Sound, SoundCategory},
    statistic::StatisticCategory,
    tag::{self, Taggable},
};
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_inventory::screen_handler::ScreenHandler;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::{
    GameMode, Hand,
    math::{position::BlockPos, vector3::Vector3},
};
use pumpkin_world::{tick::TickPriority, world::BlockFlags};
use uuid::Uuid;

use crate::world::World;

pub struct EmptyBucketItem;
pub struct FilledBucketItem;
pub struct MilkBucketItem;

/// Registered mob buckets for custom fish that use a vanilla bucketable carrier.
pub trait CustomFishBuckets: Send + Sync {
    fn bucket_for(&self, mob: &dyn EntityBase) -> Option<&'static Item>;
    fn contains(&self, item: &Item) -> bool;
    fn is_lava(&self, _item: &Item) -> bool {
        false
    }
    /// The filled bucket used to catch this fish and supply its release fluid.
    fn fluid_bucket(&self, item: &Item) -> Option<&'static Item> {
        self.contains(item).then(|| {
            if self.is_lava(item) {
                &Item::LAVA_BUCKET
            } else {
                &Item::WATER_BUCKET
            }
        })
    }
    fn save_state(&self, _mob: &dyn EntityBase, _item: &Item) -> Option<NbtCompound> {
        None
    }
    fn restore_state(&self, _mob: &dyn EntityBase, _item: &Item, _state: &NbtCompound) {}
    fn create(
        &self,
        item: &Item,
        world: &Arc<World>,
        position: Vector3<f64>,
    ) -> Option<Arc<dyn EntityBase>>;
}

static CUSTOM_FISH_BUCKETS: OnceLock<Box<dyn CustomFishBuckets>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeFluidPlacementSource {
    PlayerBucket,
    Dispenser,
    Api,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeFluidPlacementAction {
    Place,
    Handled,
    Refuse,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NativeFluidPlacementPlan {
    pub action: NativeFluidPlacementAction,
    pub accepted: u32,
    pub experience: u32,
    pub sound: Option<String>,
    pub volume: f32,
    pub pitch: f32,
}

impl NativeFluidPlacementPlan {
    const fn place() -> Self {
        Self {
            action: NativeFluidPlacementAction::Place,
            accepted: 0,
            experience: 0,
            sound: None,
            volume: 0.0,
            pitch: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeFluidPlacementStatus {
    Placed,
    Handled,
    Refused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeFluidPlacementOutcome {
    pub status: NativeFluidPlacementStatus,
    pub amount: u32,
}

pub type NativeFluidPlacementHook = fn(
    &'static Fluid,
    BlockPos,
    u32,
    NativeFluidPlacementSource,
    Option<&Player>,
) -> NativeFluidPlacementPlan;

static NATIVE_FLUID_PLACEMENT_HOOK: OnceLock<NativeFluidPlacementHook> = OnceLock::new();

pub fn install_native_fluid_placement_hook(hook: NativeFluidPlacementHook) -> bool {
    NATIVE_FLUID_PLACEMENT_HOOK.set(hook).is_ok()
}

pub fn install_custom_fish_buckets(buckets: Box<dyn CustomFishBuckets>) -> bool {
    CUSTOM_FISH_BUCKETS.set(buckets).is_ok()
}

pub(crate) fn custom_fish_bucket_for(mob: &dyn EntityBase) -> Option<&'static Item> {
    CUSTOM_FISH_BUCKETS.get()?.bucket_for(mob)
}

pub(crate) fn save_custom_fish_bucket_state(mob: &dyn EntityBase, stack: &mut ItemStack) {
    let Some(state) = CUSTOM_FISH_BUCKETS
        .get()
        .and_then(|registry| registry.save_state(mob, stack.item))
    else {
        return;
    };
    let mut nbt = stack
        .get_data_component::<BucketEntityDataImpl>()
        .and_then(|data| data.nbt.clone())
        .unwrap_or_default();
    nbt.put_compound("moddedmc:fish_state", state);
    stack.set_data_component(BucketEntityDataImpl { nbt: Some(nbt) });
}

pub(crate) fn is_custom_fish_bucket(item: &Item) -> bool {
    item.id >= Item::VANILLA_COUNT
        && CUSTOM_FISH_BUCKETS
            .get()
            .is_some_and(|buckets| buckets.contains(item))
}

pub(crate) fn fish_fluid_bucket(item: &Item) -> Option<&'static Item> {
    if item.id < Item::VANILLA_COUNT {
        return None;
    }
    CUSTOM_FISH_BUCKETS.get()?.fluid_bucket(item)
}

impl ItemMetadata for EmptyBucketItem {
    fn ids() -> Box<[u16]> {
        [Item::BUCKET.id].into()
    }
}

impl ItemMetadata for FilledBucketItem {
    fn ids() -> Box<[u16]> {
        [
            Item::WATER_BUCKET.id,
            Item::LAVA_BUCKET.id,
            Item::POWDER_SNOW_BUCKET.id,
            Item::AXOLOTL_BUCKET.id,
            Item::COD_BUCKET.id,
            Item::SALMON_BUCKET.id,
            Item::TROPICAL_FISH_BUCKET.id,
            Item::PUFFERFISH_BUCKET.id,
            Item::TADPOLE_BUCKET.id,
            Item::SULFUR_CUBE_BUCKET.id,
        ]
        .into()
    }
}

impl ItemMetadata for MilkBucketItem {
    fn ids() -> Box<[u16]> {
        [Item::MILK_BUCKET.id].into()
    }
}

const fn get_mob_for_bucket(item: &Item) -> Option<(&'static EntityType, Sound)> {
    if item.id == Item::AXOLOTL_BUCKET.id {
        Some((&EntityType::AXOLOTL, Sound::ItemBucketEmptyAxolotl))
    } else if item.id == Item::COD_BUCKET.id {
        Some((&EntityType::COD, Sound::ItemBucketEmptyFish))
    } else if item.id == Item::SALMON_BUCKET.id {
        Some((&EntityType::SALMON, Sound::ItemBucketEmptyFish))
    } else if item.id == Item::TROPICAL_FISH_BUCKET.id {
        Some((&EntityType::TROPICAL_FISH, Sound::ItemBucketEmptyFish))
    } else if item.id == Item::PUFFERFISH_BUCKET.id {
        Some((&EntityType::PUFFERFISH, Sound::ItemBucketEmptyFish))
    } else if item.id == Item::TADPOLE_BUCKET.id {
        Some((&EntityType::TADPOLE, Sound::ItemBucketEmptyTadpole))
    } else if item.id == Item::SULFUR_CUBE_BUCKET.id {
        Some((&EntityType::SULFUR_CUBE, Sound::ItemBucketEmptySulfurCube))
    } else {
        None
    }
}

fn get_empty_sound(item: &Item) -> Sound {
    if is_custom_fish_bucket(item) {
        Sound::ItemBucketEmptyFish
    } else if let Some((_, sound)) = get_mob_for_bucket(item) {
        sound
    } else if item.id == Item::LAVA_BUCKET.id {
        Sound::ItemBucketEmptyLava
    } else if item.id == Item::POWDER_SNOW_BUCKET.id {
        Sound::ItemBucketEmptyPowderSnow
    } else {
        Sound::ItemBucketEmpty
    }
}

const fn get_fill_sound(item: &Item) -> Sound {
    if item.id == Item::LAVA_BUCKET.id {
        Sound::ItemBucketFillLava
    } else if item.id == Item::POWDER_SNOW_BUCKET.id {
        Sound::ItemBucketFillPowderSnow
    } else {
        Sound::ItemBucketFill
    }
}

fn give_filled_bucket_stack(
    stack: &mut ItemStack,
    player: &Player,
    filled: ItemStack,
    limit_creative_stack_size: bool,
) {
    player.trigger_advancement(
        crate::entity::player::advancement::trigger::AdvancementTrigger::FilledBucket {
            item_id: filled.item.registry_key.to_string(),
        },
    );
    create_filled_result(stack, player, filled, limit_creative_stack_size);
}

pub(crate) fn create_filled_result(
    stack: &mut ItemStack,
    player: &Player,
    mut filled: ItemStack,
    limit_creative_stack_size: bool,
) {
    if limit_creative_stack_size && player.gamemode.load() == GameMode::Creative {
        let has_item = {
            let inv = player
                .inventory
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inv.iter().any(|s| s.are_equal(&filled))
        };
        if has_item {
            return;
        }
        if player.inventory.insert_stack_anywhere(&mut filled) {
            player.sync_inventory_to_client();
        }
    } else if stack.item_count == 1 && player.gamemode.load() != GameMode::Creative {
        *stack = filled;
    } else {
        stack.decrement_unless_creative(player.gamemode.load(), 1);
        let was_added = player.inventory.insert_stack_anywhere(&mut filled);
        if was_added {
            player.sync_inventory_to_client();
        }
        if !was_added && !filled.is_empty() {
            player
                .world()
                .drop_stack(&player.position().to_block_pos(), filled);
        }
    }
}

pub(crate) fn give_filled_mob_bucket(stack: &mut ItemStack, player: &Player, bucket: ItemStack) {
    give_filled_bucket_stack(stack, player, bucket, false);
}

pub(crate) fn fill_bucket_stack(stack: &mut ItemStack, player: &Player, item: &'static Item) {
    give_filled_bucket_stack(stack, player, ItemStack::new(1, item), true);
}

fn fill_mob_bucket_stack(
    stack: &mut ItemStack,
    player: &Player,
    item: &'static Item,
    entity: &dyn EntityBase,
) {
    let mut bucket_stack = ItemStack::new(1, item);
    if let Some(custom_name) = entity.get_entity().custom_name.load().as_ref() {
        bucket_stack.set_data_component(CustomNameImpl {
            name: custom_name.clone(),
        });
    }
    if entity.get_entity().entity_type == &EntityType::SULFUR_CUBE
        && let Some(living) = entity.get_living_entity()
    {
        let body_stack = living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&EquipmentSlot::BODY);
        if !body_stack.is_empty() {
            bucket_stack.set_data_component(SulfurCubeContentImpl { item: body_stack });
        }
    }
    let mut nbt = NbtCompound::new();
    entity.write_nbt(&mut nbt);
    for key in [
        "id",
        "UUID",
        "Pos",
        "Motion",
        "Rotation",
        "FallDistance",
        "Dimension",
        "PortalCooldown",
    ] {
        nbt.child_tags.remove(key);
    }
    bucket_stack.set_data_component(BucketEntityDataImpl { nbt: Some(nbt) });
    give_filled_bucket_stack(stack, player, bucket_stack, true);
}

fn apply_mob_bucket_components(
    bucket_stack: &ItemStack,
    mob: &dyn EntityBase,
    player: Option<&Player>,
) {
    crate::item::items::spawn_egg::apply_entity_variant(bucket_stack, mob, player);
    if let Some(custom_name) = bucket_stack.get_data_component::<CustomNameImpl>() {
        mob.get_entity().set_custom_name(custom_name.name.clone());
    }
    if let Some(bucketable) = mob.get_mob().and_then(|mob| mob.as_bucketable()) {
        if let Some(data) = bucket_stack.get_data_component::<BucketEntityDataImpl>()
            && let Some(nbt) = &data.nbt
        {
            bucketable.load_from_bucket_tag(nbt);
            if let Some(registry) = CUSTOM_FISH_BUCKETS.get()
                && let Some(state) = nbt.get_compound("moddedmc:fish_state")
            {
                registry.restore_state(mob, bucket_stack.item, state);
            }
        }
        bucketable.set_from_bucket(true);
        apply_sulfur_cube_content(bucket_stack, mob);
        return;
    }
    if let Some(bucket_data) = bucket_stack.get_data_component::<BucketEntityDataImpl>()
        && let Some(ref raw_nbt) = bucket_data.nbt
        && !raw_nbt.is_empty()
    {
        let mut nbt = raw_nbt.clone();
        for key in ["id", "UUID", "Pos"] {
            nbt.child_tags.remove(key);
        }
        if !nbt.is_empty() {
            let mut merged = NbtCompound::new();
            mob.write_nbt(&mut merged);
            merged.merge(&nbt);
            mob.read_nbt_non_mut(&merged);
        }
    }
    apply_sulfur_cube_content(bucket_stack, mob);
    if let Some(mob_trait) = mob.get_mob() {
        mob_trait
            .get_mob_entity()
            .persistence_required
            .store(true, Ordering::Relaxed);
    }
}

fn apply_sulfur_cube_content(bucket_stack: &ItemStack, mob: &dyn EntityBase) {
    if let Some(sulfur_content) = bucket_stack.get_data_component::<SulfurCubeContentImpl>()
        && !sulfur_content.item.is_empty()
        && let Some(living) = mob.get_living_entity()
    {
        living
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(&EquipmentSlot::BODY, sulfur_content.item.clone());
        if let Some(sulfur_cube) = mob
            .cast_any()
            .downcast_ref::<crate::entity::mob::sulfur_cube::SulfurCubeEntity>()
        {
            sulfur_cube.detect_body_item_change();
        }
    }
}

fn give_player_bucket_item(player: &Player, hand: Hand, item: &'static Item) {
    let mut held_stack = player.inventory.get_stack_in_hand(hand);
    fill_bucket_stack(&mut held_stack, player, item);
    player.inventory.set_stack_in_hand(hand, held_stack);
}

fn registered_source(state: BlockStateId) -> Option<&'static Item> {
    if let Some(retained) = retained_source(state) {
        return Some(retained.bucket);
    }
    let fluid = Fluid::from_state_id(state)?;
    let family = fluid_family(fluid.id)?;
    (family.source.default_state().block_state_id == state).then_some(family.bucket)
}

fn resync_bucket_hand(player: &Player, hand: Hand) {
    let slot_index = match hand {
        Hand::Right => player.inventory.get_selected_slot() as usize,
        Hand::Left => PlayerInventory::OFF_HAND_SLOT,
    };
    let stack = player.inventory.get_stack_in_hand(hand);
    player.sync_hand_slot(slot_index, stack);
    // The client may have predicted a filled bucket in another slot; overwrite predictions.
    if let Ok(mut handler) = player.player_screen_handler.lock() {
        handler.sync_state();
    }
}

#[derive(Clone, Copy)]
enum FluidPickup {
    Registered(&'static Item),
    PowderSnow,
    BubbleColumn,
    Waterlogged,
    WaterSource,
    LavaSource,
}

impl FluidPickup {
    const fn item(self) -> &'static Item {
        match self {
            Self::Registered(bucket) => bucket,
            Self::PowderSnow => &Item::POWDER_SNOW_BUCKET,
            Self::BubbleColumn | Self::Waterlogged | Self::WaterSource => &Item::WATER_BUCKET,
            Self::LavaSource => &Item::LAVA_BUCKET,
        }
    }
}

/// Identifies a pickup target without changing the world.
fn identify_fluid_pickup(
    world: &Arc<World>,
    block_pos: BlockPos,
) -> Option<(FluidPickup, BlockStateId)> {
    let (block, state) = world.get_block_and_state_id(&block_pos);

    if let Some(bucket) = registered_source(state) {
        return Some((FluidPickup::Registered(bucket), state));
    }
    if block == &Block::POWDER_SNOW {
        return Some((FluidPickup::PowderSnow, state));
    }
    // Vanilla `BubbleColumnBlock.pickupBlock`.
    if block == &Block::BUBBLE_COLUMN {
        return Some((FluidPickup::BubbleColumn, state));
    }
    if block.is_waterlogged(state) {
        return Some((FluidPickup::Waterlogged, state));
    }
    if state == Block::LAVA.default_state.id {
        return Some((FluidPickup::LavaSource, state));
    }
    if state == Block::WATER.default_state.id {
        return Some((FluidPickup::WaterSource, state));
    }
    None
}

/// Removes `pickup` only if the target still has `target_state_id`; returns the bucket item.
/// The state check and the write are one conditional write, so a parallel pickup or a block
/// placed meanwhile is not overwritten.
fn remove_fluid_pickup(
    world: &Arc<World>,
    block_pos: BlockPos,
    pickup: FluidPickup,
    target_state_id: BlockStateId,
) -> Option<&'static Item> {
    let removed = match pickup {
        FluidPickup::PowderSnow => world
            .break_block_if_state(
                &block_pos,
                target_state_id,
                BlockFlags::NOTIFY_ALL | BlockFlags::SKIP_DROPS,
                None,
            )
            .is_some(),
        FluidPickup::Registered(_)
        | FluidPickup::BubbleColumn
        | FluidPickup::WaterSource
        | FluidPickup::LavaSource => world
            .set_block_state_if(
                &block_pos,
                retained_source(target_state_id).map_or(BlockStateId::AIR, |source| source.dry),
                BlockFlags::NOTIFY_ALL,
                |state_id| state_id == target_state_id,
            )
            .is_some(),
        FluidPickup::Waterlogged => {
            let block = Block::from_state_id(target_state_id);
            let drained_state_id = block.set_waterlogged(target_state_id, false)?;
            let removed = world
                .set_block_state_if(
                    &block_pos,
                    drained_state_id,
                    BlockFlags::NOTIFY_ALL,
                    |state_id| state_id == target_state_id,
                )
                .is_some();
            if removed {
                world.schedule_fluid_tick(&Fluid::WATER, block_pos, 5, TickPriority::Normal);
            }
            removed
        }
    };
    removed.then_some(pickup.item())
}

pub(crate) fn try_pickup_fluid_at(
    world: &Arc<World>,
    block_pos: BlockPos,
) -> Option<&'static Item> {
    let (pickup, target_state_id) = identify_fluid_pickup(world, block_pos)?;
    let filled = remove_fluid_pickup(world, block_pos, pickup, target_state_id)?;
    world.play_block_sound(get_fill_sound(filled), SoundCategory::Blocks, block_pos);
    world.emit_game_event(GameEvent::FluidPickup.name(), block_pos.to_centered_f64());
    Some(filled)
}

/// The fluid and the held mob item have distinct registry entries.
fn bucket_content(item: &Item) -> &'static Fluid {
    let item = fish_fluid_bucket(item).unwrap_or(item);
    match item.id {
        id if id == Item::LAVA_BUCKET.id => &Fluid::LAVA,
        id if id == Item::SULFUR_CUBE_BUCKET.id => &Fluid::EMPTY,
        id if id == Item::WATER_BUCKET.id => &Fluid::WATER,
        _ if get_mob_for_bucket(item).is_some() => &Fluid::WATER,
        _ => fluid_in_bucket(item).unwrap_or(&Fluid::EMPTY),
    }
}

/// `BucketItem.emptyContents`: water evaporates at `pos`.
fn bucket_evaporates(item: &Item, world: &World, pos: &BlockPos) -> bool {
    bucket_content(item).has_tag(&tag::Fluid::MINECRAFT_WATER) && world.water_evaporates(pos)
}

fn play_bucket_evaporation(world: &Arc<World>, position: &Vector3<f64>) {
    world.play_sound_raw(
        Sound::BlockFireExtinguish as u16,
        SoundCategory::Blocks,
        position,
        0.5,
        (rand::random::<f32>() - rand::random::<f32>()).mul_add(0.8, 2.6),
    );
}

/// Native bucket's solid/replaceable admission, including the portal exceptions.
/// Eligibility alone does not authorize breaking a block or bypassing its events.
#[must_use]
pub fn bucket_can_replace(state: BlockStateId) -> bool {
    can_be_replaced_by_fluid(state.to_block(), state.to_state())
}

fn can_be_replaced_by_fluid(block: &Block, state: &BlockState) -> bool {
    block.id != Block::END_PORTAL.id
        && block.id != Block::END_GATEWAY.id
        && (state.replaceable() || !state.is_solid())
}

#[derive(Clone, Copy)]
struct PlacedLiquid {
    pos: BlockPos,
    handled: bool,
    fluid_event_emitted: bool,
}

/// Simulate or commit one exact native-fluid placement. A handled placement consumes
/// the offered amount and applies its effects without creating a source block.
pub fn place_native_fluid(
    world: &Arc<World>,
    fluid: &'static Fluid,
    pos: BlockPos,
    amount: u32,
    source: NativeFluidPlacementSource,
    player: Option<&Player>,
    simulate: bool,
) -> NativeFluidPlacementOutcome {
    let refused = NativeFluidPlacementOutcome {
        status: NativeFluidPlacementStatus::Refused,
        amount: 0,
    };
    if fluid.id < Fluid::VANILLA_COUNT || amount == 0 {
        return refused;
    }

    let Some(target_state_id) = world.get_block_state_id_if_loaded(&pos) else {
        return refused;
    };
    let (target_block, target_state) = world.get_block_and_state(&pos);
    if target_state.id != target_state_id || retained_source(target_state_id).is_some() {
        return refused;
    }
    if (!target_state.is_air()
        && !target_state.is_liquid()
        && !can_be_replaced_by_fluid(target_block, target_state))
        || (target_state.is_liquid() && !fluid.matches_type(Fluid::of_block_state(target_state.id)))
    {
        return refused;
    }

    let plan = NATIVE_FLUID_PLACEMENT_HOOK
        .get()
        .map_or_else(NativeFluidPlacementPlan::place, |hook| {
            hook(fluid, pos, amount, source, player)
        });
    if !plan.volume.is_finite()
        || !plan.pitch.is_finite()
        || (plan.sound.is_some() && (plan.volume < 0.0 || plan.pitch <= 0.0))
    {
        return refused;
    }
    if world.get_block_state_id_if_loaded(&pos) != Some(target_state.id) {
        return refused;
    }

    match plan.action {
        NativeFluidPlacementAction::Handled
            if plan.accepted == amount && !target_state.is_liquid() =>
        {
            if !simulate {
                if world.get_block_state_id_if_loaded(&pos) != Some(target_state.id) {
                    return refused;
                }
                let position = pos.to_centered_f64();
                if plan.experience > 0 {
                    crate::entity::experience_orb::ExperienceOrbEntity::spawn(
                        world,
                        position,
                        plan.experience,
                    );
                }
                if let Some(sound) = &plan.sound {
                    world.play_custom_sound(
                        sound,
                        SoundCategory::Blocks,
                        &position,
                        plan.volume,
                        plan.pitch,
                    );
                }
            }
            NativeFluidPlacementOutcome {
                status: NativeFluidPlacementStatus::Handled,
                amount,
            }
        }
        NativeFluidPlacementAction::Place
            if amount == 1000
                && plan.accepted == 0
                && plan.experience == 0
                && plan.sound.is_none() =>
        {
            if !simulate {
                if replace_bucket_target(
                    world,
                    pos,
                    target_state,
                    fluid.default_state().block_state_id,
                )
                .is_none()
                {
                    return refused;
                }
                world.emit_game_event(GameEvent::FluidPlace.name(), pos.to_f64());
            }
            NativeFluidPlacementOutcome {
                status: NativeFluidPlacementStatus::Placed,
                amount,
            }
        }
        _ => refused,
    }
}

fn allow_player_bucket_empty(
    world: &Arc<World>,
    player: Option<&Player>,
    pos: BlockPos,
    item: &Item,
) -> bool {
    let Some(player) = player else {
        return true;
    };
    let Some(server) = world.server.upgrade() else {
        return true;
    };
    let Some(player_arc) = player.event_player(world) else {
        return true;
    };
    let mut event = crate::plugin::api::events::player::player_bucket::PlayerBucketEmptyEvent::new(
        world.clone(),
        player_arc,
        pos,
        item.registry_key.to_string(),
    );
    event = server.plugin_manager.fire_blocking(&server, event);
    !event.cancelled && Arc::ptr_eq(&player.world(), world)
}

/// Recheck the selected cell after plugin callbacks, including callbacks made by breaking plants.
fn replace_bucket_target(
    world: &Arc<World>,
    pos: BlockPos,
    target: &BlockState,
    replacement: BlockStateId,
) -> Option<()> {
    let expected = if target.is_air() || target.is_liquid() {
        target.id
    } else {
        world.break_block_if_state(&pos, target.id, BlockFlags::NOTIFY_ALL, None)?;
        Fluid::fluid_state_of(target.id).1.block_state_id
    };
    world.set_block_state_if(&pos, replacement, BlockFlags::NOTIFY_ALL, |current| {
        current == expected
    })?;
    Some(())
}

fn try_place_powder_snow(
    world: &Arc<World>,
    item: &Item,
    pos: BlockPos,
    direction: BlockDirection,
    player: Option<&Player>,
) -> Option<PlacedLiquid> {
    let state = world.get_block_state(&pos);
    let target_pos = if state.replaceable() {
        pos
    } else {
        pos.offset(direction.to_offset())
    };
    let target_state = world.get_block_state(&target_pos);
    if !target_state.is_air() && !target_state.is_liquid() && !target_state.replaceable() {
        return None;
    }
    if !allow_player_bucket_empty(world, player, pos, item) {
        return None;
    }
    replace_bucket_target(
        world,
        target_pos,
        target_state,
        Block::POWDER_SNOW.default_state.id,
    )?;
    world.play_sound(
        Sound::ItemBucketEmptyPowderSnow,
        SoundCategory::Blocks,
        &target_pos.to_f64(),
    );
    world.emit_game_event(GameEvent::FluidPlace.name(), target_pos.to_f64());
    Some(PlacedLiquid {
        pos: target_pos,
        handled: false,
        fluid_event_emitted: true,
    })
}

fn can_waterlog(block: &Block, state: &BlockState) -> bool {
    if !state.id.is_vanilla()
        && let Some(allowed) =
            pumpkin_data::content::state(state.id.as_u32()).and_then(|entry| entry.water_fill)
    {
        return allowed
            && !state.is_waterlogged()
            && block
                .set_waterlogged(state.id, true)
                .is_some_and(pumpkin_data::BlockStateId::is_waterlogged);
    }
    !state.is_waterlogged()
        && block.properties(state.id).is_some_and(|properties| {
            let properties = properties.to_props();
            properties
                .iter()
                .any(|prop| matches!(prop, Property::Waterlogged(_)))
                && !properties
                    .iter()
                    .any(|prop| matches!(prop, Property::SlabType(SlabType::Double)))
        })
}

/// Pure result of offering water to this exact block state. Applying the state,
/// scheduling water and paying the source remain the caller's single operation.
#[derive(Clone, Copy)]
pub struct BucketWaterlogging {
    pub state: BlockStateId,
    before: BlockStateId,
    extinguish: Option<WaterlogExtinguish>,
}

#[derive(Clone, Copy)]
enum WaterlogExtinguish {
    Campfire,
    Candle,
}

impl BucketWaterlogging {
    /// Emit the ordinary candle/campfire cue only for a successful live fill.
    pub fn publish(self, world: &World, pos: &BlockPos) {
        match self.extinguish {
            Some(WaterlogExtinguish::Campfire) => {
                world.play_sound(
                    Sound::EntityGenericExtinguishFire,
                    SoundCategory::Blocks,
                    &pos.to_centered_f64(),
                );
                world.emit_game_event(GameEvent::BlockChange.name(), pos.to_centered_f64());
            }
            Some(WaterlogExtinguish::Candle) => {
                crate::block::blocks::candles::CandleBlock::extinguish_effects(
                    world,
                    pos,
                    self.before.to_block(),
                    self.before,
                );
            }
            None => {}
        }
    }
}

/// Use the same native water-container eligibility and state transitions as a
/// real water bucket. Does not vaporize, mutate, emit events or schedule ticks.
#[must_use]
pub fn bucket_waterlogging(before: BlockStateId) -> Option<BucketWaterlogging> {
    let block = before.to_block();
    if !can_waterlog(block, before.to_state()) {
        return None;
    }
    let (state, extinguish) = if block.has_tag(&tag::Block::MINECRAFT_CAMPFIRES) {
        let mut props =
            pumpkin_data::block_properties::CampfireLikeProperties::from_state_id(before);
        let effect = props.lit.then_some(WaterlogExtinguish::Campfire);
        props.lit = false;
        props.waterlogged = true;
        (props.to_state_id(block), effect)
    } else if block.has_tag(&tag::Block::MINECRAFT_CANDLES) {
        let unlit = block
            .with_property(before, Property::Lit(false))
            .unwrap_or(before);
        (
            block.set_waterlogged(unlit, true).unwrap_or(before),
            (unlit != before).then_some(WaterlogExtinguish::Candle),
        )
    } else {
        (block.set_waterlogged(before, true).unwrap_or(before), None)
    };
    Some(BucketWaterlogging {
        state,
        before,
        extinguish,
    })
}

enum BucketPlacement {
    Placed(PlacedLiquid),
    Vaporized,
}

fn retain_placed_source(
    world: &Arc<World>,
    fluid: &'static Fluid,
    pos: BlockPos,
    before: BlockStateId,
    wet: BlockStateId,
) -> Option<BucketPlacement> {
    world.set_block_state_if(&pos, wet, BlockFlags::NOTIFY_ALL, |id| id == before)?;
    let flowing = fluid.to_flowing();
    if !world.is_fluid_tick_scheduled(&pos, flowing) {
        world.schedule_fluid_tick(flowing, pos, flowing.flow.tick_delay, TickPriority::Normal);
    }
    Some(BucketPlacement::Placed(PlacedLiquid {
        pos,
        handled: false,
        fluid_event_emitted: false,
    }))
}

#[expect(
    clippy::too_many_lines,
    reason = "one bucket placement transaction with its native side effects"
)]
fn try_place_liquid(
    world: &Arc<World>,
    item: &Item,
    pos: BlockPos,
    direction: BlockDirection,
    is_sneaking: bool,
    player: Option<&Player>,
    source: NativeFluidPlacementSource,
) -> Option<BucketPlacement> {
    if item.id == Item::SULFUR_CUBE_BUCKET.id {
        if !allow_player_bucket_empty(world, player, pos, item) {
            return None;
        }
        return Some(BucketPlacement::Placed(PlacedLiquid {
            pos: pos.offset(direction.to_offset()),
            handled: false,
            fluid_event_emitted: false,
        }));
    }
    if item.id == Item::POWDER_SNOW_BUCKET.id {
        return try_place_powder_snow(world, item, pos, direction, player)
            .map(BucketPlacement::Placed);
    }

    let (block, state) = world.get_block_and_state(&pos);
    let fluid = bucket_content(item);
    let is_water = *fluid == Fluid::WATER;
    let can_fill_clicked = !is_sneaking
        && (retained_fill(state.id, fluid).is_some() || (is_water && can_waterlog(block, state)));

    let place_pos = if can_fill_clicked {
        pos
    } else {
        pos.offset(direction.to_offset())
    };

    let (target_block, target_state) = world.get_block_and_state(&place_pos);
    if retained_source(target_state.id).is_some() {
        return None;
    }
    let retention = retained_fill(target_state.id, fluid);
    let waterlogging = (is_water && retention.is_none())
        .then(|| bucket_waterlogging(target_state.id))
        .flatten();
    let can_replace_target = target_state.is_air()
        || target_state.is_liquid()
        || can_be_replaced_by_fluid(target_block, target_state);

    if retention.is_none() && waterlogging.is_none() && !can_replace_target {
        return None;
    }
    if (fluid.id >= Fluid::VANILLA_COUNT || fluid_at_state(target_state.id).is_some())
        && target_state.is_liquid()
        && !fluid.matches_type(Fluid::of_block_state(target_state.id))
    {
        return None;
    }
    // Native buckets expose the actual placement cell, vanilla buckets expose the clicked cell.
    let event_pos = if fluid.id >= Fluid::VANILLA_COUNT {
        place_pos
    } else {
        pos
    };
    if !allow_player_bucket_empty(world, player, event_pos, item)
        || world.get_block_state_id(&place_pos) != target_state.id
    {
        return None;
    }

    if fluid.id >= Fluid::VANILLA_COUNT
        && crate::item::registry::vaporize_bucket(
            fish_fluid_bucket(item).unwrap_or(item),
            world,
            place_pos,
        )
    {
        // A vaporized liquid still releases a mob, just like water in the Nether.
        return Some(if is_custom_fish_bucket(item) {
            BucketPlacement::Placed(PlacedLiquid {
                pos: place_pos,
                handled: true,
                fluid_event_emitted: false,
            })
        } else {
            BucketPlacement::Vaporized
        });
    }
    if bucket_evaporates(item, world, &place_pos) {
        play_bucket_evaporation(world, &place_pos.to_f64());
        return Some(BucketPlacement::Placed(PlacedLiquid {
            pos: place_pos,
            handled: true,
            fluid_event_emitted: false,
        }));
    }

    if let Some(wet) = retention {
        return retain_placed_source(world, fluid, place_pos, target_state.id, wet);
    }

    if let Some(fill) = waterlogging {
        world.set_block_state_if(&place_pos, fill.state, BlockFlags::NOTIFY_ALL, |current| {
            current == target_state.id
        })?;
        fill.publish(world, &place_pos);
        world.schedule_fluid_tick(&Fluid::WATER, place_pos, 5, TickPriority::Normal);
        return Some(BucketPlacement::Placed(PlacedLiquid {
            pos: place_pos,
            handled: false,
            fluid_event_emitted: false,
        }));
    }

    if fluid.id >= Fluid::VANILLA_COUNT {
        let outcome = place_native_fluid(world, fluid, place_pos, 1000, source, player, false);
        return match outcome.status {
            NativeFluidPlacementStatus::Placed => Some(BucketPlacement::Placed(PlacedLiquid {
                pos: place_pos,
                handled: false,
                fluid_event_emitted: true,
            })),
            NativeFluidPlacementStatus::Handled => Some(BucketPlacement::Placed(PlacedLiquid {
                pos: place_pos,
                handled: true,
                fluid_event_emitted: false,
            })),
            NativeFluidPlacementStatus::Refused => None,
        };
    }

    replace_bucket_target(
        world,
        place_pos,
        target_state,
        fluid.default_state().block_state_id,
    )?;
    Some(BucketPlacement::Placed(PlacedLiquid {
        pos: place_pos,
        handled: false,
        fluid_event_emitted: false,
    }))
}

fn finish_empty_filled_bucket(
    world: &Arc<World>,
    bucket_stack: &ItemStack,
    placement: PlacedLiquid,
    player: Option<&Player>,
) {
    let place_pos = placement.pos;
    let item = bucket_stack.item;
    let vanilla_mob = get_mob_for_bucket(item);
    let custom_fish = is_custom_fish_bucket(item);
    let has_mob = custom_fish || vanilla_mob.is_some();
    let evaporated = placement.handled || bucket_evaporates(item, world, &place_pos);
    if item.id == Item::SULFUR_CUBE_BUCKET.id {
        world.play_sound(
            get_empty_sound(item),
            SoundCategory::Neutral,
            &place_pos.to_f64(),
        );
    } else if item.id != Item::POWDER_SNOW_BUCKET.id && !evaporated {
        let sound_category = if has_mob {
            SoundCategory::Neutral
        } else {
            SoundCategory::Blocks
        };

        world.play_sound(get_empty_sound(item), sound_category, &place_pos.to_f64());
        if !placement.fluid_event_emitted {
            world.emit_game_event(GameEvent::FluidPlace.name(), place_pos.to_f64());
        }
    } else if has_mob && evaporated {
        world.play_sound(
            get_empty_sound(item),
            SoundCategory::Neutral,
            &place_pos.to_f64(),
        );
    }

    if has_mob {
        // A native vaporization hook can leave a solid residue in the target cell.
        let floor = if custom_fish && placement.handled {
            crate::entity::dismount_helper::block_floor_height(world, &place_pos).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let spawn_coord = Vector3::new(
            f64::from(place_pos.0.x) + 0.5,
            f64::from(place_pos.0.y) + floor,
            f64::from(place_pos.0.z) + 0.5,
        );
        let mob = if let Some((entity_type, _)) = vanilla_mob {
            from_type(entity_type, spawn_coord, world, Uuid::new_v4())
        } else if let Some(mob) = CUSTOM_FISH_BUCKETS
            .get()
            .and_then(|buckets| buckets.create(item, world, spawn_coord))
        {
            mob
        } else {
            return;
        };
        if mob.get_mob().and_then(|mob| mob.as_bucketable()).is_some() {
            crate::entity::mob::spawn::finalize_spawn(
                &mob,
                world,
                crate::entity::mob::spawn::EntitySpawnReason::Bucket,
                None,
            );
            apply_mob_bucket_components(bucket_stack, mob.as_ref(), player);
            let player_arc = player.and_then(|p| world.get_player_by_uuid(p.gameprofile.id));
            if world.spawn_creature(
                mob.clone(),
                crate::plugin::api::events::entity::creature_spawn::CreatureSpawnReason::Bucket,
                player_arc,
            ) && let Some(fish) = mob.get_mob().and_then(|mob| mob.as_fish())
            {
                fish.play_ambient_sound();
            }
        } else {
            apply_mob_bucket_components(bucket_stack, mob.as_ref(), player);
            world.spawn_entity(mob);
        }
        world.emit_game_event(GameEvent::EntityPlace.name(), place_pos.to_f64());
    }
}

pub(crate) fn dispense_filled_bucket_at(
    world: &Arc<World>,
    dispenser_pos: BlockPos,
    direction: BlockDirection,
    bucket_stack: &ItemStack,
) -> bool {
    let Some(placement) = try_place_liquid(
        world,
        bucket_stack.item,
        dispenser_pos,
        direction,
        false,
        None,
        NativeFluidPlacementSource::Dispenser,
    ) else {
        return false;
    };
    if let BucketPlacement::Placed(place_pos) = placement {
        finish_empty_filled_bucket(world, bucket_stack, place_pos, None);
    }
    true
}

impl ItemBehaviour for EmptyBucketItem {
    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_rotation(&self, item: &Item, player: &Player, yaw: f32, pitch: f32) {
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(&self, item: &Item, player: &Player, yaw: f32, pitch: f32, hand: Hand) {
        let world = player.world();
        let (start_pos, end_pos) = self.get_start_and_end_pos_with_rotation(player, yaw, pitch);

        let hit = world.clip(&pumpkin_world::clip::ClipContext::new(
            start_pos,
            end_pos,
            pumpkin_world::clip::ClipBlock::Outline,
            pumpkin_world::clip::ClipFluid::SourceOnly,
        ));
        if hit.is_miss {
            return;
        }

        let block_pos = hit.block_pos;
        let Some((pickup, target_state_id)) = identify_fluid_pickup(&world, block_pos) else {
            return;
        };
        if world.is_in_spawn_protection(player, &block_pos) {
            player.sync_block_state(&world, block_pos);
            resync_bucket_hand(player, hand);
            return;
        }
        let filled_item = pickup.item();

        if let Some(server) = world.server.upgrade()
            && let Some(player_arc) = player.event_player(&world)
        {
            let mut event =
                crate::plugin::api::events::player::player_bucket::PlayerBucketFillEvent::new(
                    world.clone(),
                    player_arc,
                    block_pos,
                    filled_item.registry_key.to_string(),
                );
            event = server.plugin_manager.fire_blocking(&server, event);
            if event.cancelled || !Arc::ptr_eq(&player.world(), &world) {
                if Arc::ptr_eq(&player.world(), &world) {
                    player.sync_block_state(&world, block_pos);
                }
                resync_bucket_hand(player, hand);
                return;
            }
        }

        let Some(filled_item) = remove_fluid_pickup(&world, block_pos, pickup, target_state_id)
        else {
            resync_bucket_hand(player, hand);
            return;
        };

        world.play_sound(
            get_fill_sound(filled_item),
            SoundCategory::Blocks,
            &block_pos.to_f64(),
        );
        world.emit_game_event(GameEvent::FluidPickup.name(), block_pos.to_f64());
        player.increment_stat(StatisticCategory::Used, i32::from(item.id), 1);

        give_player_bucket_item(player, hand, filled_item);
    }

    fn use_on_entity(
        &self,
        item: &mut ItemStack,
        player: &Player,
        entity: Arc<dyn EntityBase>,
    ) -> bool {
        let ent = entity.get_entity();
        let entity_type = ent.entity_type;
        if entity_type == &EntityType::SULFUR_CUBE && ent.age.load(Ordering::Relaxed) >= 0 {
            let world = ent.world.load();
            world.play_sound(
                Sound::ItemBucketFillSulfurCube,
                SoundCategory::Neutral,
                &ent.pos.load(),
            );
            fill_mob_bucket_stack(item, player, &Item::SULFUR_CUBE_BUCKET, entity.as_ref());
            ent.remove();
            true
        } else {
            false
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ItemBehaviour for FilledBucketItem {
    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_rotation(&self, item: &Item, player: &Player, yaw: f32, pitch: f32) {
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(&self, item: &Item, player: &Player, yaw: f32, pitch: f32, hand: Hand) {
        let world = player.world();
        let (start_pos, end_pos) = self.get_start_and_end_pos_with_rotation(player, yaw, pitch);
        let hit = world.clip(&pumpkin_world::clip::ClipContext::new(
            start_pos,
            end_pos,
            pumpkin_world::clip::ClipBlock::Outline,
            pumpkin_world::clip::ClipFluid::None,
        ));
        if hit.is_miss {
            return;
        }

        let pos = hit.block_pos;
        let direction = hit.direction;
        let is_sneaking = player.get_entity().is_sneaking();

        let Some(placement) = try_place_liquid(
            &world,
            item,
            pos,
            direction,
            is_sneaking,
            Some(player),
            NativeFluidPlacementSource::PlayerBucket,
        ) else {
            resync_bucket_hand(player, hand);
            return;
        };

        let bucket_stack = player.inventory.get_stack_in_hand(hand);
        if let BucketPlacement::Placed(place_pos) = placement {
            finish_empty_filled_bucket(&world, &bucket_stack, place_pos, Some(player));
        }

        player.increment_stat(StatisticCategory::Used, i32::from(item.id), 1);

        if player.gamemode.load() != GameMode::Creative {
            let mut updated_stack = bucket_stack;
            give_filled_bucket_stack(
                &mut updated_stack,
                player,
                ItemStack::new(1, &Item::BUCKET),
                false,
            );
            player.inventory.set_stack_in_hand(hand, updated_stack);
        }
    }

    fn use_on_entity(
        &self,
        item: &mut ItemStack,
        player: &Player,
        entity: Arc<dyn EntityBase>,
    ) -> bool {
        if entity
            .get_mob()
            .and_then(|mob| mob.as_bucketable())
            .is_some()
        {
            return false;
        }
        if item.item.id == Item::WATER_BUCKET.id {
            let entity_type = entity.get_entity().entity_type;
            let result_item = (entity_type == &EntityType::AXOLOTL)
                .then_some((&Item::AXOLOTL_BUCKET, Sound::ItemBucketFillAxolotl));

            if let Some((mob_bucket, sound)) = result_item {
                let ent = entity.get_entity();
                let world = ent.world.load();
                world.play_sound(sound, SoundCategory::Neutral, &ent.pos.load());
                fill_mob_bucket_stack(item, player, mob_bucket, entity.as_ref());
                ent.remove();
                return true;
            }
        }
        false
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ItemBehaviour for MilkBucketItem {
    fn normal_use(&self, _item: &Item, _player: &Player) {
        // Drinking is handled by the consumable flow in the server (active hand + consumption tick).
    }

    fn get_use_duration(&self) -> i32 {
        32
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod waterlogging_tests {
    use super::{Block, Property, SlabType, WaterlogExtinguish, bucket_waterlogging};
    use pumpkin_data::block_properties::StairsShape;

    #[test]
    fn bucket_material_lookup_keeps_native_plant_and_portal_rules() {
        for block in [&Block::POPPY, &Block::SHORT_GRASS] {
            assert!(super::bucket_can_replace(block.default_state.id));
        }
        for block in [&Block::STONE, &Block::END_PORTAL, &Block::END_GATEWAY] {
            assert!(!super::bucket_can_replace(block.default_state.id));
        }
    }

    #[test]
    fn waterlogging_keeps_stair_shape_and_refuses_wet_or_double_cells() {
        let stairs = &Block::OAK_STAIRS;
        let dry = stairs
            .with_property(
                stairs.default_state.id,
                Property::StairsShape(StairsShape::InnerLeft),
            )
            .expect("inner stair");
        let wet = bucket_waterlogging(dry).expect("dry stair is a water container");
        assert_eq!(
            wet.state,
            stairs.set_waterlogged(dry, true).expect("wet stair")
        );
        assert!(wet.extinguish.is_none());
        assert!(bucket_waterlogging(wet.state).is_none());
        let slab = &Block::STONE_SLAB;
        let double = slab
            .with_property(slab.default_state.id, Property::SlabType(SlabType::Double))
            .expect("double slab");
        assert!(bucket_waterlogging(double).is_none());
        assert!(bucket_waterlogging(Block::STONE.default_state.id).is_none());
    }

    #[test]
    fn only_lit_vanilla_sources_plan_their_own_extinguish_cue() {
        for block in [&Block::CANDLE, &Block::CAMPFIRE] {
            let base = block.default_state.id;
            let lit = block
                .with_property(base, Property::Lit(true))
                .expect("lit state");
            let unlit = block
                .with_property(base, Property::Lit(false))
                .expect("unlit state");
            let wet = block.set_waterlogged(unlit, true).expect("wet unlit state");
            let fill = bucket_waterlogging(lit).expect("dry lit container");
            assert_eq!(fill.state, wet);
            assert!(
                matches!((block, fill.extinguish), (b, Some(WaterlogExtinguish::Campfire)) if b == &Block::CAMPFIRE)
                    || matches!((block, fill.extinguish), (b, Some(WaterlogExtinguish::Candle)) if b == &Block::CANDLE)
            );
            let quiet = bucket_waterlogging(unlit).expect("dry unlit container");
            assert_eq!(quiet.state, wet);
            assert!(quiet.extinguish.is_none());
        }
    }
}

#[cfg(test)]
mod pickup_tests {
    use super::*;
    use crate::entity::ai::test_support;
    use crate::plugin::{
        BoxFuture, EventRwHandler,
        api::events::{
            EventPriority,
            player::player_bucket::{PlayerBucketEmptyEvent, PlayerBucketFillEvent},
        },
    };
    use crate::server::Server;
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::math::vector2::Vector2;
    use pumpkin_world::chunk::ChunkData;
    use std::sync::atomic::AtomicUsize;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct CancelBucket(AtomicUsize);

    impl EventRwHandler<PlayerBucketFillEvent> for CancelBucket {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut PlayerBucketFillEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::Relaxed);
                event.cancelled = true;
            })
        }
    }

    impl EventRwHandler<PlayerBucketEmptyEvent> for CancelBucket {
        fn handle<'a>(
            &'a self,
            _server: &'a Arc<Server>,
            event: &'a mut PlayerBucketEmptyEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::Relaxed);
                event.cancelled = true;
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_fill_and_empty_preserve_the_source_and_hand() -> TestResult {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let listener = Arc::new(CancelBucket(AtomicUsize::new(0)));
        server
            .plugin_manager
            .register_blocking::<PlayerBucketFillEvent, _>(
                listener.clone(),
                EventPriority::Normal,
                None,
            );
        server
            .plugin_manager
            .register_blocking::<PlayerBucketEmptyEvent, _>(
                listener.clone(),
                EventPriority::Normal,
                None,
            );

        let pos = BlockPos::new(4, 65, 6);
        let (player, _peer) = test_support::java_sound_recipient(&server, &world, "Bucket")?;
        player.set_client_loaded(true);
        player.get_entity().set_pos(Vector3::new(4.5, 64.0, 4.5));
        world.set_block_state(
            &pos,
            Block::WATER.default_state.id,
            BlockFlags::NOTIFY_LISTENERS,
        );
        player
            .inventory
            .set_held_item(ItemStack::new(1, &Item::BUCKET));
        EmptyBucketItem.normal_use_with_hand(&Item::BUCKET, &player, 0.0, 0.0, Hand::Right);
        assert_eq!(
            world.get_block_state_id(&pos),
            Block::WATER.default_state.id
        );
        assert_eq!(player.inventory.held_item().item.id, Item::BUCKET.id);
        assert_eq!(listener.0.load(Ordering::Relaxed), 1);

        world.set_block_state(
            &pos,
            Block::STONE.default_state.id,
            BlockFlags::NOTIFY_LISTENERS,
        );
        for (i, item) in [
            &Item::WATER_BUCKET,
            &Item::POWDER_SNOW_BUCKET,
            &Item::SULFUR_CUBE_BUCKET,
        ]
        .into_iter()
        .enumerate()
        {
            player.inventory.set_held_item(ItemStack::new(1, item));
            FilledBucketItem.normal_use_with_hand(item, &player, 0.0, 0.0, Hand::Right);
            assert_eq!(listener.0.load(Ordering::Relaxed), i + 2);
            assert_eq!(player.inventory.held_item().item.id, item.id);
            assert_eq!(
                world.get_block_state_id(&BlockPos::new(4, 65, 5)),
                BlockStateId::AIR
            );
        }
        world.level.shutdown().await;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pickup_skips_replaced_targets_and_drains_the_selected_state_once() -> TestResult {
        let folder = tempfile::tempdir()?;
        let world = test_support::world(&folder);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let pos = BlockPos::new(4, 65, 6);
        let dry = Block::OAK_STAIRS.default_state.id;
        let wet = Block::OAK_STAIRS
            .set_waterlogged(dry, true)
            .ok_or("dry stair")?;
        for (state, expected, bucket) in [
            (
                Block::BUBBLE_COLUMN.default_state.id,
                BlockStateId::AIR,
                &Item::WATER_BUCKET,
            ),
            (
                Block::WATER.default_state.id,
                BlockStateId::AIR,
                &Item::WATER_BUCKET,
            ),
            (
                Block::LAVA.default_state.id,
                BlockStateId::AIR,
                &Item::LAVA_BUCKET,
            ),
            (
                Block::POWDER_SNOW.default_state.id,
                BlockStateId::AIR,
                &Item::POWDER_SNOW_BUCKET,
            ),
            (wet, dry, &Item::WATER_BUCKET),
        ] {
            world.set_block_state(&pos, state, BlockFlags::NOTIFY_LISTENERS);
            let (pickup, id) = identify_fluid_pickup(&world, pos).ok_or("no pickup")?;
            world.set_block_state(
                &pos,
                Block::STONE.default_state.id,
                BlockFlags::NOTIFY_LISTENERS,
            );
            assert!(remove_fluid_pickup(&world, pos, pickup, id).is_none());
            assert_eq!(
                world.get_block_state_id(&pos),
                Block::STONE.default_state.id
            );
            world.set_block_state(&pos, state, BlockFlags::NOTIFY_LISTENERS);
            assert_eq!(
                try_pickup_fluid_at(&world, pos).map(|item| item.id),
                Some(bucket.id)
            );
            assert_eq!(world.get_block_state_id(&pos), expected);
            assert!(remove_fluid_pickup(&world, pos, pickup, id).is_none());
        }
        world.level.shutdown().await;
        Ok(())
    }
}
