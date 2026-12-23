use crate::block::registry::BlockActionResult;
use std::sync::{Arc, OnceLock};

use crate::block::entities::mob_spawner::MobSpawnerBlockEntity;
use crate::entity::EntityBase;
use crate::entity::mob::spawn::{EntitySpawnReason, finalize_spawn, mark_spawn};
use crate::entity::player::Player;
use crate::entity::r#type::from_type;
use crate::item::{ItemBehaviour, ItemMetadata};
use crate::plugin::api::events::entity::{
    creature_spawn::{CreatureSpawnEvent, CreatureSpawnReason},
    entity_spawn::EntitySpawnEvent,
};
use crate::server::Server;
use crate::world::World;
use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::{
    AxolotlVariantImpl, CatCollarImpl, CatSoundVariantImpl, CatVariantImpl,
    ChickenSoundVariantImpl, ChickenVariantImpl, CowSoundVariantImpl, CowVariantImpl,
    CustomNameImpl, EntityDataImpl, FoxVariantImpl, FrogVariantImpl, HorseVariantImpl,
    LlamaVariantImpl, MooshroomVariantImpl, ParrotVariantImpl, PigSoundVariantImpl, PigVariantImpl,
    RabbitVariantImpl, SalmonSizeImpl, SheepColorImpl, ShulkerColorImpl, TropicalFishBaseColorImpl,
    TropicalFishPatternColorImpl, TropicalFishPatternImpl, VillagerVariantImpl, WolfCollarImpl,
    WolfSoundVariantImpl, WolfVariantImpl, ZombieNautilusVariantImpl,
};
use pumpkin_data::dye_color::DyeColor;
use pumpkin_data::entity::entity_from_egg;
use pumpkin_data::entity::{EntityType, MobCategory};
use pumpkin_data::game_event::GameEvent;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::statistic::StatisticCategory;
use pumpkin_data::{Block, BlockDirection};
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::math::boundingbox::BoundingBox;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::{Axis, Vector3};
use pumpkin_util::math::wrap_degrees;
use pumpkin_util::permission::PermissionLvl;
use pumpkin_util::{Difficulty, Hand};
use uuid::Uuid;

pub struct SpawnEggItem;

/// An embedder's registered mob identity and its vanilla protocol carrier.
#[derive(Clone, Copy)]
pub struct CustomEggTarget {
    pub kind: &'static str,
    pub carrier: &'static EntityType,
}

pub trait CustomSpawnEggs: Send + Sync {
    fn target(&self, item: &Item) -> Option<CustomEggTarget>;
    fn kind(&self, entity: &dyn EntityBase) -> Option<&'static str>;
    fn create(
        &self,
        kind: &str,
        world: &Arc<World>,
        position: Vector3<f64>,
    ) -> Option<Arc<dyn EntityBase>>;
}

static CUSTOM_EGGS: OnceLock<Box<dyn CustomSpawnEggs>> = OnceLock::new();

pub fn install_custom_spawn_eggs(eggs: Box<dyn CustomSpawnEggs>) -> bool {
    CUSTOM_EGGS.set(eggs).is_ok()
}

pub(crate) fn custom_egg_target(item: &Item) -> Option<CustomEggTarget> {
    if item.id < Item::VANILLA_COUNT {
        return None;
    }
    CUSTOM_EGGS.get()?.target(item)
}

pub(crate) const CUSTOM_SPAWN_KIND: &str = "pumpkin:custom_spawn_kind";

/// Never substitute a carrier when the saved custom type is unavailable.
pub(crate) fn create_spawn_target(
    carrier: &'static EntityType,
    kind: Option<&str>,
    world: &Arc<World>,
    position: Vector3<f64>,
) -> Option<Arc<dyn EntityBase>> {
    match kind {
        Some(kind) => CUSTOM_EGGS
            .get()?
            .create(kind, world, position)
            .filter(|entity| matches_spawn_target(carrier, Some(kind), entity.as_ref())),
        None => Some(from_type(carrier, position, world, Uuid::new_v4())),
    }
}

pub(crate) fn matches_spawn_target(
    carrier: &EntityType,
    kind: Option<&str>,
    entity: &dyn EntityBase,
) -> bool {
    if entity.get_entity().entity_type.id != carrier.id {
        return false;
    }
    CUSTOM_EGGS.get().and_then(|eggs| eggs.kind(entity)) == kind
}

pub(crate) fn egg_kind(stack: &ItemStack) -> Option<&'static str> {
    custom_egg_target(stack.item).map(|target| target.kind)
}

/// Finish a target created by an egg or a spawner configured with one.
pub(crate) fn finalize_spawn_target(
    entity: &Arc<dyn EntityBase>,
    kind: Option<&str>,
    world: &Arc<World>,
    reason: EntitySpawnReason,
) {
    if kind.is_none() {
        finalize_spawn(entity, world, reason, None);
    } else if let Some(mob) = entity.get_mob() {
        // The registered kind owns its attributes. A carrier such as Horse would
        // otherwise roll new health and speed after the embedder set them.
        mob.get_mob_entity().finalize_spawn_base();
        mark_spawn(entity.as_ref(), reason);
    }
}

impl ItemMetadata for SpawnEggItem {
    fn ids() -> Box<[u16]> {
        pumpkin_data::entity::spawn_egg_ids()
    }
}

fn is_disallowed_in_peaceful(entity_type: &EntityType, world: &World) -> bool {
    entity_type.category == &MobCategory::MONSTER
        && entity_type != &EntityType::PIGLIN
        && entity_type != &EntityType::SHULKER
        && world.level_info.load().difficulty == Difficulty::Peaceful
}

/// Vanilla's `EntityTypes.OP_ONLY_CUSTOM_DATA`: types whose `entity_data` only a server
/// operator may set. None of them has a spawn egg today, but a datapack-authored loot table
/// can still hand out an item with this component, so the gate is checked here too.
const fn only_op_can_set_nbt(entity_type: &EntityType) -> bool {
    entity_type.id == EntityType::FALLING_BLOCK.id
        || entity_type.id == EntityType::COMMAND_BLOCK_MINECART.id
        || entity_type.id == EntityType::SPAWNER_MINECART.id
}

/// Permission node for op-only `entity_data`, so permission plugins can grant or deny it.
pub const NBT_PLACE_PERMISSION: &str = "minecraft:nbt.place";

/// Vanilla `PlayerList.isOp`: any ops list entry, whatever its level, passes the node's
/// `Op(One)` default, so without plugins or attachments the result matches vanilla.
fn can_place_op_nbt(player: &Player) -> bool {
    let world = player.world();
    let Some(server) = world.server.upgrade() else {
        return false;
    };
    let Some(player) = world.get_player_by_uuid(player.gameprofile.id) else {
        return false;
    };
    let is_op = server
        .data
        .operator_config
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_entry(&player.gameprofile.id)
        .is_some();
    let level = if is_op {
        PermissionLvl::Four
    } else {
        PermissionLvl::Zero
    };
    player.has_permission_at_level(&server, NBT_PLACE_PERMISSION, level)
}

/// Resolves the `EntityType` of a spawn egg stack from its `minecraft:entity_data` component
/// (`SpawnEggItem.getType(ItemStack)` in `26.3`), falling back to the base egg mapping if stripped.
#[must_use]
pub(crate) fn entity_type_from_spawn_egg_stack(stack: &ItemStack) -> Option<&'static EntityType> {
    if let Some(target) = custom_egg_target(stack.item) {
        return Some(target.carrier);
    }
    stack
        .get_data_component::<EntityDataImpl>()
        .and_then(EntityDataImpl::get_entity_type)
        .or_else(|| entity_from_egg(stack.item.id))
}

/// Loads the stack's `entity_data` NBT into the mob. Identity and placement stay as spawned.
///
/// `user` is the player who caused the spawn, matching vanilla's `updateCustomEntityTag` user
/// argument; it is `None` for non-player sources such as a dispenser.
fn apply_entity_data(item: &ItemStack, mob: &dyn EntityBase, user: Option<&Player>) {
    let Some(comp) = item.get_data_component::<EntityDataImpl>() else {
        return;
    };
    let Some(nbt) = comp.nbt.as_ref() else {
        return;
    };
    let entity_type = mob.get_entity().entity_type;
    // Vanilla EntityType.updateCustomEntityTag loads the data only into the type it names.
    if comp
        .get_entity_type()
        .is_some_and(|expected| expected.id != entity_type.id)
    {
        return;
    }
    if only_op_can_set_nbt(entity_type) && !user.is_some_and(can_place_op_nbt) {
        return;
    }
    let mut nbt = nbt.clone();
    for key in ["id", "UUID", "Pos"] {
        nbt.child_tags.remove(key);
    }
    // An egg's carrier data must not replace the registered mob's identity or state.
    if egg_kind(item).is_some() {
        nbt.child_tags.remove("data");
    }
    if !nbt.is_empty() {
        // Vanilla TypedEntityData.loadInto merges into the mob's own save so unset keys keep their state.
        let mut merged = NbtCompound::new();
        mob.write_nbt(&mut merged);
        merged.merge(&nbt);
        mob.read_nbt_non_mut(&merged);
    }
}

/// Vanilla `EntityType.appendDefaultStackConfig`: item components first, `entity_data` last.
pub(crate) fn apply_entity_variant(item: &ItemStack, mob: &dyn EntityBase, user: Option<&Player>) {
    apply_variant(item, mob);
    apply_entity_data(item, mob, user);
}

fn apply_variant(item: &ItemStack, mob: &dyn EntityBase) {
    if let Some(custom_name) = item.get_data_component::<CustomNameImpl>() {
        mob.get_entity().set_custom_name(custom_name.name.clone());
    }
    macro_rules! apply_variant {
        ($($ty:ty),+ $(,)?) => {
            $(
                if let Some(comp) = item.get_data_component::<$ty>() {
                    mob.set_variant_name(&comp.value);
                }
            )+
        };
    }
    apply_variant!(
        ChickenVariantImpl,
        FrogVariantImpl,
        WolfVariantImpl,
        CatVariantImpl,
        VillagerVariantImpl,
        FoxVariantImpl,
        MooshroomVariantImpl,
        RabbitVariantImpl,
        PigVariantImpl,
        CowVariantImpl,
        HorseVariantImpl,
        LlamaVariantImpl,
        AxolotlVariantImpl,
        SheepColorImpl,
        ShulkerColorImpl,
        ZombieNautilusVariantImpl,
        SalmonSizeImpl,
        ParrotVariantImpl,
    );

    macro_rules! apply_component {
        ($($ty:ty => $component:ident),+ $(,)?) => {
            $(
                if let Some(comp) = item.get_data_component::<$ty>() {
                    mob.apply_implicit_component(DataComponent::$component, &comp.value);
                }
            )+
        };
    }
    apply_component!(
        TropicalFishPatternImpl => TropicalFishPattern,
        TropicalFishBaseColorImpl => TropicalFishBaseColor,
        TropicalFishPatternColorImpl => TropicalFishPatternColor,
    );

    macro_rules! apply_sound_variant {
        ($($ty:ty),+ $(,)?) => {
            $(
                if let Some(comp) = item.get_data_component::<$ty>() {
                    mob.set_sound_variant_name(&comp.value);
                }
            )+
        };
    }
    apply_sound_variant!(
        WolfSoundVariantImpl,
        CatSoundVariantImpl,
        PigSoundVariantImpl,
        CowSoundVariantImpl,
        ChickenSoundVariantImpl,
    );

    if let Some(comp) = item.get_data_component::<WolfCollarImpl>()
        && let Some(color) =
            DyeColor::by_name(comp.value.strip_prefix("minecraft:").unwrap_or(&comp.value))
        && let Some(wolf) = mob
            .cast_any()
            .downcast_ref::<crate::entity::passive::wolf::WolfEntity>()
    {
        wolf.set_collar_color(color.id());
    }
    if let Some(comp) = item.get_data_component::<CatCollarImpl>()
        && let Some(color) =
            DyeColor::by_name(comp.value.strip_prefix("minecraft:").unwrap_or(&comp.value))
        && let Some(cat) = mob
            .cast_any()
            .downcast_ref::<crate::entity::passive::cat::CatEntity>()
    {
        cat.set_collar_color(color.id());
    }
}

/// Finalizes a mob spawned by a spawn egg, then applies the egg's components (vanilla order).
pub(crate) fn prepare_egg_mob(
    item: &ItemStack,
    mob: &Arc<dyn EntityBase>,
    world: &Arc<World>,
    reason: EntitySpawnReason,
    user: Option<&Player>,
) {
    finalize_spawn_target(mob, egg_kind(item), world, reason);
    apply_entity_variant(item, mob.as_ref(), user);
}

/// Classify an item by the runtime's egg registration, not its name or data.
#[must_use]
pub fn is_registered_spawn_egg(item: &Item) -> bool {
    custom_egg_target(item).is_some() || entity_from_egg(item.id).is_some()
}

/// Resolve an actual egg, without treating arbitrary items carrying `entity_data` as eggs.
fn runtime_egg_type(stack: &ItemStack) -> Option<&'static EntityType> {
    if stack.is_empty()
        || stack.item_count > stack.get_max_stack_size()
        || !is_registered_spawn_egg(stack.item)
    {
        return None;
    }
    let ty = entity_type_from_spawn_egg_stack(stack)?;
    if !ty.summonable
        || (only_op_can_set_nbt(ty)
            && stack
                .get_data_component::<EntityDataImpl>()
                .is_some_and(|data| data.nbt.is_some()))
    {
        return None;
    }
    Some(ty)
}

/// Construct one real, ownerless egg spawn before the paid outlet publishes it.
/// The caller must atomically pay and publish this native entity; this never
/// adds the creature to the world. Refuse external spawn hooks rather than
/// announcing an entity before its corresponding archive debit is final.
pub fn stage_mounted_spawn_egg(
    stack: &ItemStack,
    world: &Arc<World>,
    block: BlockPos,
    align: bool,
    velocity: Vector3<f64>,
) -> Option<Arc<dyn EntityBase>> {
    let ty = runtime_egg_type(stack)?;
    let server = world.server.upgrade()?;
    if stack.item_count != 1
        || !ty.saveable
        || !world.is_in_build_limit(block)
        || !world.is_loaded(&block)
        || is_disallowed_in_peaceful(ty, world)
        || server.plugin_manager.has_handlers::<CreatureSpawnEvent>()
        || server.plugin_manager.has_handlers::<EntitySpawnEvent>()
    {
        return None;
    }
    let mut pos = block.to_f64() + Vector3::new(0.5, f64::from(u8::from(align)), 0.5);
    let mob = create_spawn_target(ty, egg_kind(stack), world, pos)?;
    let entity = mob.get_entity();
    if align {
        // DISPENSER asks for one downward collision offset, never the extended
        // downward scan used by an egg clicked on the underside of a block.
        let shapes =
            world.loaded_block_collisions(BoundingBox::from_block(&block), mob.as_ref(), |_| {
                false
            })?;
        let (fall, _) = entity
            .bounding_box
            .load()
            .collide_along(Axis::Y, &shapes, -1.0);
        pos.y += fall;
        if !world.is_in_build_limit(BlockPos::floored_v(pos)) {
            return None;
        }
        entity.set_pos(pos);
    }
    entity.set_rotation(wrap_degrees(world.next_gameplay_float() * 360.0), 0.0);
    prepare_egg_mob(stack, &mob, world, EntitySpawnReason::Dispenser, None);
    // Create puts the carrier's movement on the creature after applying egg data.
    entity.set_velocity(velocity);
    mob.get_living_entity()?;
    (entity.is_alive()).then_some(mob)
}

/// Spawn one creature from a borrowed egg at the given block, without an actor or item debit.
pub fn spawn_egg_at(stack: &ItemStack, world: &Arc<World>, block: BlockPos) -> bool {
    let Some(ty) = runtime_egg_type(stack) else {
        return false;
    };
    if !world.is_in_build_limit(block)
        || !world.is_loaded(&block)
        || is_disallowed_in_peaceful(ty, world)
    {
        return false;
    }
    let pos = Vector3::new(
        f64::from(block.0.x) + 0.5,
        f64::from(block.0.y),
        f64::from(block.0.z) + 0.5,
    );
    let Some(mob) = create_spawn_target(ty, egg_kind(stack), world, pos) else {
        return false;
    };
    mob.get_entity()
        .set_rotation(wrap_degrees(rand::random::<f32>() * 360.0) % 360.0, 0.0);
    prepare_egg_mob(
        stack,
        &mob,
        world,
        crate::entity::mob::spawn::EntitySpawnReason::SpawnItemUse,
        None,
    );
    if !world.spawn_creature(mob, CreatureSpawnReason::SpawnerEgg, None) {
        return false;
    }
    world.emit_game_event(GameEvent::EntityPlace.name(), block.to_f64());
    true
}

impl ItemBehaviour for SpawnEggItem {
    fn normal_use(&self, item: &Item, player: &Player) {
        let (yaw, pitch) = player.rotation();
        self.normal_use_with_hand(item, player, yaw, pitch, Hand::Right);
    }

    fn normal_use_with_hand(&self, item: &Item, player: &Player, yaw: f32, pitch: f32, hand: Hand) {
        let mut stack = player.inventory.get_stack_in_hand(hand);
        if stack.is_empty() || stack.item.id != item.id {
            return;
        }
        if let Some(entity_type) = entity_type_from_spawn_egg_stack(&stack) {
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

            let hit_pos = hit.block_pos;
            let hit_block = world.get_block(&hit_pos);
            if hit_block != &Block::WATER && hit_block != &Block::LAVA {
                return;
            }
            if is_disallowed_in_peaceful(entity_type, &world) {
                return;
            }

            let pos = Vector3::new(
                f64::from(hit_pos.0.x) + 0.5,
                f64::from(hit_pos.0.y),
                f64::from(hit_pos.0.z) + 0.5,
            );
            let spawn_yaw = wrap_degrees(rand::random::<f32>() * 360.0) % 360.0;
            let Some(mob) = create_spawn_target(entity_type, egg_kind(&stack), &world, pos) else {
                return;
            };
            mob.get_entity().set_rotation(spawn_yaw, 0.0);

            prepare_egg_mob(
                &stack,
                &mob,
                &world,
                crate::entity::mob::spawn::EntitySpawnReason::SpawnItemUse,
                Some(player),
            );
            if !world.spawn_creature(
                mob,
                CreatureSpawnReason::SpawnerEgg,
                world.get_player_by_uuid(player.gameprofile.id),
            ) {
                return;
            }

            stack.decrement_unless_creative(player.gamemode.load(), 1);
            player.inventory.set_stack_in_hand(hand, stack.clone());
            let slot_index = match hand {
                Hand::Right => player.inventory.get_selected_slot() as usize,
                Hand::Left => PlayerInventory::OFF_HAND_SLOT,
            };
            player.sync_hand_slot(slot_index, stack);
            world.emit_game_event(GameEvent::EntityPlace.name(), pos);
            player.increment_stat(StatisticCategory::Used, i32::from(item.id), 1);
        }
    }

    fn use_on_block(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        _block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        if let Some(entity_type) = entity_type_from_spawn_egg_stack(item) {
            let world = player.world();

            if let Some(block_entity) = player.world().get_block_entity(&location) {
                if let Some(spawner) = block_entity
                    .as_any()
                    .downcast_ref::<MobSpawnerBlockEntity>()
                {
                    spawner.set_spawn_target(entity_type, egg_kind(item));
                    world.update_block_entity(&block_entity);
                    world.emit_game_event(GameEvent::BlockChange.name(), location.to_f64());
                    item.decrement_unless_creative(player.gamemode.load(), 1);
                    return BlockActionResult::Success;
                }
                if let Some(trial_spawner) = block_entity
                    .as_any()
                    .downcast_ref::<crate::block::entities::trial_spawner::TrialSpawnerBlockEntity>()
                {
                    trial_spawner.set_spawn_target(entity_type, egg_kind(item), &world);
                    world.update_block_entity(&block_entity);
                    world.emit_game_event(GameEvent::BlockChange.name(), location.to_f64());
                    item.decrement_unless_creative(player.gamemode.load(), 1);
                    return BlockActionResult::Success;
                }
            }

            if is_disallowed_in_peaceful(entity_type, &world) {
                return BlockActionResult::Fail;
            }

            let target_state = world.get_block_state(&location);
            let spawn_block_pos = if target_state.collision_shapes.is_empty() {
                location
            } else {
                BlockPos(location.0 + face.to_offset())
            };
            let pos = Vector3::new(
                f64::from(spawn_block_pos.0.x) + 0.5,
                f64::from(spawn_block_pos.0.y),
                f64::from(spawn_block_pos.0.z) + 0.5,
            );
            let yaw = wrap_degrees(rand::random::<f32>() * 360.0) % 360.0;

            let Some(mob) = create_spawn_target(entity_type, egg_kind(item), &world, pos) else {
                return BlockActionResult::Fail;
            };

            mob.get_entity().set_rotation(yaw, 0.0);

            prepare_egg_mob(
                item,
                &mob,
                &world,
                crate::entity::mob::spawn::EntitySpawnReason::SpawnItemUse,
                Some(player),
            );

            if egg_kind(item).is_some()
                && !world.no_collision(mob.as_ref(), mob.get_entity().bounding_box.load())
            {
                return BlockActionResult::Fail;
            }

            if world.spawn_creature(
                mob,
                CreatureSpawnReason::SpawnerEgg,
                world.get_player_by_uuid(player.gameprofile.id),
            ) {
                item.decrement_unless_creative(player.gamemode.load(), 1);
                world.emit_game_event(GameEvent::EntityPlace.name(), spawn_block_pos.to_f64());
            }
            BlockActionResult::Success
        } else {
            BlockActionResult::Pass
        }
    }

    fn use_on_entity(
        &self,
        item: &mut ItemStack,
        player: &Player,
        entity: Arc<dyn EntityBase>,
    ) -> bool {
        if let Some(entity_type) = entity_type_from_spawn_egg_stack(item)
            && matches_spawn_target(entity_type, egg_kind(item), entity.as_ref())
        {
            let world = player.world();
            if is_disallowed_in_peaceful(entity_type, &world) {
                return false;
            }
            let pos = entity.get_entity().pos.load();
            // Vanilla `spawnOffspringFromSpawnEgg`: the clicked animal is both parents, so the
            // baby gets its variant and attributes.
            let mob = if let Some(kind) = egg_kind(item) {
                let Some(mob) = create_spawn_target(entity_type, Some(kind), &world, pos) else {
                    return false;
                };
                mob
            } else {
                entity
                    .get_mob()
                    .and_then(crate::entity::mob::Mob::as_animal)
                    .map_or_else(
                        || from_type(entity_type, pos, &world, Uuid::new_v4()),
                        |animal| animal.get_breed_offspring(entity.as_ref()),
                    )
            };
            // no baby form, no offspring.
            if !mob
                .get_mob()
                .is_some_and(crate::entity::mob::Mob::spawn_as_baby)
            {
                return false;
            }
            mob.get_entity()
                .set_rotation(rand::random::<f32>() * 360.0, 0.0);
            apply_entity_variant(item, mob.as_ref(), Some(player));
            if world.spawn_creature(
                mob.clone(),
                CreatureSpawnReason::SpawnerEgg,
                world.get_player_by_uuid(player.gameprofile.id),
            ) {
                item.decrement_unless_creative(player.gamemode.load(), 1);
                world.emit_game_event(GameEvent::EntityPlace.name(), pos);
                if let (Some(parent), Some(offspring)) = (entity.get_mob(), mob.get_mob()) {
                    parent.on_offspring_spawned_from_egg(player, offspring);
                }
                return true;
            }
        }
        false
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
