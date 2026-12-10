use crate::block::registry::BlockActionResult;
use crate::entity::EntityBase;
use crate::entity::mob::equipment::equip_on_target;
use crate::entity::player::Player;
use crate::server::Server;
use pumpkin_data::Block;
use pumpkin_data::BlockDirection;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::player::player_inventory::PlayerInventory;
use pumpkin_util::Hand;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use rustc_hash::FxHashMap;
use std::sync::Arc;

use super::{ContentItemUse, ItemBehaviour, ItemMetadata};

pub(crate) const fn should_try_block_placement(result: &BlockActionResult) -> bool {
    matches!(result, BlockActionResult::Pass)
}

static CONTENT_BEHAVIOUR: std::sync::OnceLock<Arc<dyn ItemBehaviour>> = std::sync::OnceLock::new();

/// Native inventory observers receive the item ID, vanilla player inventory index and count.
pub type InventoryTickHook = fn(&Player, u16, u8, u8);
type InventoryTickFilter = fn(u16) -> bool;
static INVENTORY_TICK: std::sync::OnceLock<(InventoryTickFilter, InventoryTickHook)> =
    std::sync::OnceLock::new();

/// Install the registered-item filter and observer. The filter must be read-only.
pub fn install_inventory_tick_hook(filter: fn(u16) -> bool, observe: InventoryTickHook) -> bool {
    INVENTORY_TICK.set((filter, observe)).is_ok()
}

pub(crate) fn tick_player_inventory(player: &Player) {
    let Some(&(registered, observe)) = INVENTORY_TICK.get() else {
        return;
    };
    let inventory = player.inventory();
    let mut candidates = Vec::new();
    let mut visit = |slot: usize, stack: &ItemStack| {
        if !stack.is_empty()
            && registered(stack.item.id)
            && let Ok(slot) = u8::try_from(slot)
        {
            candidates.push((stack.item.id, slot, stack.item_count));
        }
    };
    {
        let main = inventory
            .main_inventory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (slot, stack) in main.iter().enumerate() {
            visit(slot, stack);
        }
    }
    {
        let equipment = inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in PlayerInventory::MAIN_SIZE..=PlayerInventory::OFF_HAND_SLOT {
            if let Some(kind) = inventory.equipment_slots.get(&slot) {
                visit(slot, &equipment.get(kind));
            }
        }
    }
    for (item, slot, count) in candidates {
        observe(player, item, slot, count);
    }
}

pub(crate) fn vaporize_bucket(
    item: &Item,
    world: &crate::world::World,
    position: BlockPos,
) -> bool {
    CONTENT_BEHAVIOUR
        .get()
        .is_some_and(|handler| handler.vaporize_bucket(item, world, position))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreUseRayResult {
    Pass,
    SkipFenceLeash,
    Handled,
}

/// Server-validated ray and physical hand, before native use.
pub type PreUseRayHook =
    fn(&Player, Hand, Vector3<f64>, f64, &pumpkin_world::clip::BlockHitResult) -> PreUseRayResult;
static PRE_USE_RAY: std::sync::OnceLock<PreUseRayHook> = std::sync::OnceLock::new();

pub fn install_pre_use_ray_hook(hook: PreUseRayHook) -> bool {
    PRE_USE_RAY.set(hook).is_ok()
}

/// Opt-in interception of a vanilla item's ordinary use, after block interaction
/// and before its native item behaviour or component preparation.
pub type VanillaItemUseHook = fn(&Player, Hand, &ItemStack, f32, f32) -> bool;
static VANILLA_ITEM_USE: std::sync::OnceLock<VanillaItemUseHook> = std::sync::OnceLock::new();

pub fn install_vanilla_item_use_hook(hook: VanillaItemUseHook) -> bool {
    VANILLA_ITEM_USE.set(hook).is_ok()
}

pub(crate) fn pre_use_ray(
    player: &Player,
    hand: Hand,
    yaw: f32,
    pitch: f32,
    target: Option<(BlockPos, BlockDirection, Vector3<f32>)>,
) -> Option<PreUseRayResult> {
    PRE_USE_RAY.get()?;
    let ray = validate_use_ray(player, yaw, pitch, target)?;
    dispatch_pre_use_ray(player, hand, &ray)
}

pub(crate) struct ValidatedUseRay {
    eye: Vector3<f64>,
    reach: f64,
    hit: pumpkin_world::clip::BlockHitResult,
}

pub(crate) fn validate_use_ray(
    player: &Player,
    yaw: f32,
    pitch: f32,
    target: Option<(BlockPos, BlockDirection, Vector3<f32>)>,
) -> Option<ValidatedUseRay> {
    if player.is_spectator() || !player.living_entity.is_alive() {
        return None;
    }
    let reach = player.block_interaction_range();
    if !reach.is_finite() || reach <= 0.0 {
        return None;
    }
    let eye = player.eye_position();
    let direction = if let Some((pos, _, cursor)) = target {
        let point = Vector3::new(
            f64::from(pos.0.x) + f64::from(cursor.x),
            f64::from(pos.0.y) + f64::from(cursor.y),
            f64::from(pos.0.z) + f64::from(cursor.z),
        );
        let delta = point - eye;
        let distance = delta.length();
        if !distance.is_finite() || distance <= 0.0 || distance > reach {
            return None;
        }
        delta.normalize()
    } else {
        if !yaw.is_finite() || !pitch.is_finite() {
            return None;
        }
        Vector3::rotation_vector(f64::from(pitch), f64::from(yaw))
    };
    let end = eye.add(&(direction * reach));
    let world = player.world();
    let (hit, border) = world.clip_including_border(&pumpkin_world::clip::ClipContext::new(
        eye,
        end,
        pumpkin_world::clip::ClipBlock::Outline,
        pumpkin_world::clip::ClipFluid::None,
    ));
    let protected = !hit.is_miss && world.is_in_spawn_protection(player, &hit.block_pos);
    admits_use_hit(
        &hit,
        target.map(|(pos, face, _)| (pos, face)),
        border,
        protected,
    )
    .then_some(ValidatedUseRay { eye, reach, hit })
}

fn admits_use_hit(
    hit: &pumpkin_world::clip::BlockHitResult,
    target: Option<(BlockPos, BlockDirection)>,
    border: bool,
    protected: bool,
) -> bool {
    !border
        && !protected
        && target
            .is_none_or(|(pos, face)| !hit.is_miss && hit.block_pos == pos && hit.direction == face)
}

pub(crate) fn dispatch_pre_use_ray(
    player: &Player,
    hand: Hand,
    ray: &ValidatedUseRay,
) -> Option<PreUseRayResult> {
    PRE_USE_RAY
        .get()
        .map(|hook| hook(player, hand, ray.eye, ray.reach, &ray.hit))
}

/// Install the dispatcher for custom item uses and opt-in vanilla item uses on blocks.
pub fn install_content_behaviour(behaviour: Arc<dyn ItemBehaviour>) -> bool {
    CONTENT_BEHAVIOUR.set(behaviour).is_ok()
}

#[derive(Default)]
pub struct ItemRegistry {
    items: FxHashMap<u16, Arc<dyn ItemBehaviour>>,
}

impl ItemRegistry {
    pub(crate) fn dispenser_target(
        state: pumpkin_data::BlockStateId,
    ) -> Option<super::DispenserTransaction> {
        CONTENT_BEHAVIOUR.get()?.dispenser_target(state)
    }

    pub(crate) fn dispenser_transaction(item: u16) -> Option<super::DispenserTransaction> {
        CONTENT_BEHAVIOUR.get()?.dispenser_transaction(item)
    }

    pub(crate) fn dispenser_behaviour(item: u16) -> Option<super::DispenserBehaviour> {
        CONTENT_BEHAVIOUR.get()?.dispenser_behaviour(item)
    }

    pub fn register<T: ItemBehaviour + ItemMetadata + 'static>(&mut self, item: T) {
        let val = Arc::new(item);
        self.items.reserve(T::ids().len());
        for i in T::ids() {
            self.items.insert(i, val.clone());
        }
    }

    pub fn on_use(&self, stack: &ItemStack, player: &Player, hand: Hand) {
        let (yaw, pitch) = player.rotation();
        self.on_use_with_rotation(stack, player, yaw, pitch, hand);
    }

    pub fn on_use_with_rotation(
        &self,
        stack: &ItemStack,
        player: &Player,
        yaw: f32,
        pitch: f32,
        hand: Hand,
    ) {
        self.on_use_with_rotation_and_prepare(stack, player, yaw, pitch, hand, || {});
    }

    /// Give custom item use first refusal before default hand preparation can move
    /// the stack or start a component's timed use.
    pub(crate) fn on_use_with_rotation_and_prepare(
        &self,
        stack: &ItemStack,
        player: &Player,
        yaw: f32,
        pitch: f32,
        hand: Hand,
        prepare_default: impl FnOnce(),
    ) {
        let item = stack.item;
        let cooldown = stack.get_use_cooldown();
        let cooldown_group = cooldown
            .and_then(|c| c.cooldown_group.clone())
            .unwrap_or_else(|| item.registry_key.to_string());

        if player.is_on_cooldown(&cooldown_group) {
            return;
        }

        if item.id < Item::VANILLA_COUNT
            && !stack.is_empty()
            && VANILLA_ITEM_USE.get().is_some_and(|hook| {
                !player.is_spectator()
                    && player.living_entity.is_alive()
                    && hook(player, hand, stack, yaw, pitch)
            })
        {
            player.resync_predicted_hand(hand);
            return;
        }

        if let Some(pumpkin_item) = self.get_pumpkin_item(item.id) {
            prepare_default();
            pumpkin_item.normal_use_with_hand(item, player, yaw, pitch, hand);
        } else if crate::item::items::spawn_egg::custom_egg_target(item).is_some() {
            prepare_default();
            crate::item::items::spawn_egg::SpawnEggItem
                .normal_use_with_hand(item, player, yaw, pitch, hand);
        } else if crate::item::items::bucket::is_custom_fish_bucket(item)
            || pumpkin_data::content::fluid_in_bucket(item).is_some()
        {
            prepare_default();
            crate::item::items::bucket::FilledBucketItem
                .normal_use_with_hand(item, player, yaw, pitch, hand);
        } else if !(item.id >= Item::VANILLA_COUNT
            && CONTENT_BEHAVIOUR
                .get()
                .is_some_and(|handler| handler.use_content_item(item, player, yaw, pitch, hand)))
        {
            prepare_default();
            Self::use_item_component(stack, player, yaw, pitch, hand);
        }

        if let Some(cooldown) = cooldown
            && self.get_use_duration(item.id).is_none()
            && stack.get_max_use_time() == 0
        {
            player.start_cooldown(cooldown_group, (cooldown.seconds * 20.0) as i32);
        }
    }

    fn use_item_component(stack: &ItemStack, player: &Player, yaw: f32, pitch: f32, hand: Hand) {
        let item = stack.item;
        if let Some(profile) = crate::item::items::ranged_profile::get(item.id) {
            if profile.crossbow {
                crate::item::items::crossbow::CrossbowItem
                    .normal_use_with_hand(item, player, yaw, pitch, hand);
            } else {
                crate::item::items::bow::BowItem
                    .normal_use_with_hand(item, player, yaw, pitch, hand);
            }
        } else if stack
            .get_data_component::<pumpkin_data::data_component_impl::KineticWeaponImpl>()
            .is_some()
        {
            crate::item::items::spear::SpearItem
                .normal_use_with_hand(item, player, yaw, pitch, hand);
        } else if stack
            .get_data_component::<pumpkin_data::data_component_impl::InstrumentImpl>()
            .is_some()
        {
            crate::item::items::goat_horn::GoatHornItem
                .normal_use_with_hand(item, player, yaw, pitch, hand);
        } else if stack
            .get_data_component::<pumpkin_data::data_component_impl::RecipesImpl>()
            .is_some()
        {
            crate::item::items::knowledge_book::KnowledgeBookItem
                .normal_use_with_hand(item, player, yaw, pitch, hand);
        }
    }

    pub(crate) fn modify_content_melee_damage(
        item: &Item,
        attacker: &Player,
        target: &dyn EntityBase,
        damage: f32,
    ) -> f32 {
        CONTENT_BEHAVIOUR.get().map_or(damage, |handler| {
            handler.modify_melee_damage(item, attacker, target, damage)
        })
    }

    pub(crate) fn successful_content_melee_hit(
        item: &Item,
        attacker: &Player,
        target: &dyn EntityBase,
        damage: f32,
    ) {
        if let Some(handler) = CONTENT_BEHAVIOUR.get() {
            handler.on_successful_melee_hit(item, attacker, target, damage);
        }
    }

    pub(crate) fn content_use(
        stack: &ItemStack,
        player: &Player,
        hand: Hand,
        event: ContentItemUse,
    ) -> bool {
        CONTENT_BEHAVIOUR
            .get()
            .is_some_and(|handler| handler.content_use(stack, player, hand, event))
    }

    pub fn on_stopped_using(&self, stack: &ItemStack, player: &Player) {
        let hand = *player
            .living_entity
            .active_hand
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hand) = hand
            && Self::content_use(stack, player, hand, ContentItemUse::Release)
        {
            return;
        }
        if let Some(behaviour) = self.get_pumpkin_item(stack.item.id) {
            behaviour.on_stopped_using(stack, player);
        } else if let Some(profile) = crate::item::items::ranged_profile::get(stack.item.id) {
            if profile.crossbow {
                crate::item::items::crossbow::CrossbowItem.on_stopped_using(stack, player);
            } else {
                crate::item::items::bow::BowItem.on_stopped_using(stack, player);
            }
        }
    }

    pub fn on_spear_jab(&self, stack: &ItemStack, player: &Player) {
        if let Some(behaviour) = self.get_pumpkin_item(stack.item.id) {
            behaviour.on_spear_jab(stack, player);
        } else if stack
            .get_data_component::<pumpkin_data::data_component_impl::PiercingWeaponImpl>()
            .is_some()
        {
            crate::item::items::spear::SpearItem.on_spear_jab(stack, player);
        }
    }

    pub fn on_use_tick(
        &self,
        stack: &ItemStack,
        user: &dyn crate::entity::EntityBase,
        remaining_use_ticks: i32,
    ) {
        if let Some(player) = user.get_player() {
            let hand = *player
                .living_entity
                .active_hand
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(hand) = hand
                && Self::content_use(stack, player, hand, ContentItemUse::Tick)
            {
                return;
            }
        }
        if let Some(behaviour) = self.get_pumpkin_item(stack.item.id) {
            behaviour.on_use_tick(stack, user, remaining_use_ticks);
        } else if let Some(profile) = crate::item::items::ranged_profile::get(stack.item.id) {
            if profile.crossbow {
                crate::item::items::crossbow::CrossbowItem.on_use_tick(
                    stack,
                    user,
                    remaining_use_ticks,
                );
            }
        } else if stack
            .get_data_component::<pumpkin_data::data_component_impl::KineticWeaponImpl>()
            .is_some()
        {
            crate::item::items::spear::SpearItem.on_use_tick(stack, user, remaining_use_ticks);
        }
    }

    /// Returns the item's use duration in ticks, as defined by its registered behaviour.
    /// Returns `None` if the item has no registered behaviour or its duration is 0.
    #[must_use]
    pub fn get_use_duration(&self, item_id: u16) -> Option<i32> {
        self.get_pumpkin_item(item_id)
            .map(|b| b.get_use_duration())
            .or_else(|| {
                crate::item::items::ranged_profile::get(item_id).map(|profile| {
                    if profile.crossbow {
                        profile.pull_ticks + 3
                    } else {
                        crate::item::items::bow::BowItem::USE_DURATION
                    }
                })
            })
            .filter(|&d| d > 0)
    }

    pub(crate) fn pre_use_on_block(
        stack: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        cursor_pos: Vector3<f32>,
    ) -> BlockActionResult {
        if stack.is_empty() || stack.item.id < Item::VANILLA_COUNT {
            return BlockActionResult::Pass;
        }
        let Some(behaviour) = CONTENT_BEHAVIOUR.get() else {
            return BlockActionResult::Pass;
        };
        let cooldown = stack.get_use_cooldown().cloned();
        let cooldown_group = cooldown
            .as_ref()
            .and_then(|c| c.cooldown_group.clone())
            .unwrap_or_else(|| stack.item.registry_key.to_string());
        if player.is_on_cooldown(&cooldown_group) {
            return BlockActionResult::Pass;
        }
        let result = behaviour.pre_use_on_block(stack, player, location, face, cursor_pos);
        if matches!(
            result,
            BlockActionResult::Success | BlockActionResult::SuccessServer
        ) && let Some(cooldown) = cooldown
        {
            player.start_cooldown(cooldown_group, (cooldown.seconds * 20.0) as i32);
        }
        result
    }

    #[expect(clippy::too_many_arguments)]
    pub fn use_on_block(
        &self,
        stack: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        cursor_pos: Vector3<f32>,
        block: &Block,
        server: &Server,
    ) -> BlockActionResult {
        self.use_on_block_with_hand(
            stack, player, location, face, cursor_pos, block, server, None,
        )
    }

    #[expect(clippy::too_many_arguments)]
    pub fn use_on_block_with_hand(
        &self,
        stack: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        cursor_pos: Vector3<f32>,
        block: &Block,
        server: &Server,
        hand_slot: Option<(Hand, usize)>,
    ) -> BlockActionResult {
        let cooldown = stack.get_use_cooldown().cloned();
        let cooldown_group = cooldown
            .as_ref()
            .and_then(|c| c.cooldown_group.clone())
            .unwrap_or_else(|| stack.item.registry_key.to_string());

        if player.is_on_cooldown(&cooldown_group) {
            return BlockActionResult::Pass;
        }

        let content_behaviour = CONTENT_BEHAVIOUR.get();
        let use_content = |behaviour: &dyn ItemBehaviour, stack: &mut ItemStack| {
            if let Some(hand_slot) = hand_slot {
                behaviour.use_on_block_in_hand(
                    stack, player, location, face, cursor_pos, block, server, hand_slot,
                )
            } else {
                behaviour.use_on_block(stack, player, location, face, cursor_pos, block, server)
            }
        };
        let intercepted = if stack.item.id < Item::VANILLA_COUNT {
            content_behaviour.map_or(BlockActionResult::Pass, |behaviour| {
                use_content(behaviour.as_ref(), stack)
            })
        } else {
            BlockActionResult::Pass
        };

        // Custom content items only take over block use; their copied components keep the
        // fallbacks below and in the other dispatchers.
        let pumpkin_item = self.get_pumpkin_item(stack.item.id);
        let result = if !should_try_block_placement(&intercepted) {
            intercepted
        } else if let Some(pumpkin_item) = pumpkin_item {
            pumpkin_item.use_on_block(stack, player, location, face, cursor_pos, block, server)
        } else if crate::item::items::spawn_egg::custom_egg_target(stack.item).is_some() {
            crate::item::items::spawn_egg::SpawnEggItem
                .use_on_block(stack, player, location, face, cursor_pos, block, server)
        } else if let Some(behaviour) =
            content_behaviour.filter(|_| stack.item.id >= Item::VANILLA_COUNT)
        {
            use_content(behaviour.as_ref(), stack)
        } else {
            BlockActionResult::Pass
        };
        // Unhandled content items still inherit their component-based vanilla behavior.
        // Explicit registered handlers and intercepted actions must not execute twice.
        let result = if pumpkin_item.is_none()
            && should_try_block_placement(&result)
            && let Some(bt) = stack
                .get_data_component::<pumpkin_data::data_component_impl::BlockTransformerImpl>()
                .map(|b| b.transformer.clone())
        {
            match bt.strip_prefix("minecraft:").unwrap_or(&bt) {
                "axe" => crate::item::items::axe::AxeItem
                    .use_on_block(stack, player, location, face, cursor_pos, block, server),
                "hoe" => crate::item::items::hoe::HoeItem
                    .use_on_block(stack, player, location, face, cursor_pos, block, server),
                "shovel" => crate::item::items::shovel::ShovelItem
                    .use_on_block(stack, player, location, face, cursor_pos, block, server),
                _ => result,
            }
        } else {
            result
        };

        if matches!(
            result,
            BlockActionResult::Success | BlockActionResult::SuccessServer
        ) && let Some(cooldown) = cooldown
        {
            player.start_cooldown(cooldown_group, (cooldown.seconds * 20.0) as i32);
        }

        result
    }

    pub fn use_on_entity(
        &self,
        stack: &mut ItemStack,
        player: &Player,
        entity: Arc<dyn EntityBase>,
    ) -> bool {
        if let Some(mob) = entity.get_mob()
            && equip_on_target(mob, player, stack)
        {
            return true;
        }

        let pumpkin_item = self.get_pumpkin_item(stack.item.id);
        if let Some(pumpkin_item) = pumpkin_item {
            return pumpkin_item.use_on_entity(stack, player, entity);
        }
        if crate::item::items::spawn_egg::custom_egg_target(stack.item).is_some() {
            return crate::item::items::spawn_egg::SpawnEggItem
                .use_on_entity(stack, player, entity);
        }
        false
    }

    pub fn can_mine(&self, item: &Item, player: &Player) -> bool {
        let pumpkin_block = self.get_pumpkin_item(item.id);
        if let Some(pumpkin_block) = pumpkin_block {
            return pumpkin_block.can_mine(player);
        }
        true
    }

    #[must_use]
    pub fn get_pumpkin_item(&self, item: u16) -> Option<&Arc<dyn ItemBehaviour>> {
        self.items.get(&item)
    }
}

#[cfg(test)]
mod tests {
    use super::should_try_block_placement;
    use crate::block::registry::BlockActionResult;

    #[test]
    fn block_placement_only_follows_pass() {
        assert!(should_try_block_placement(&BlockActionResult::Pass));

        for result in [
            BlockActionResult::Success,
            BlockActionResult::SuccessServer,
            BlockActionResult::Consume,
            BlockActionResult::ConsumeWithHandCommit,
            BlockActionResult::Fail,
            BlockActionResult::PassToDefaultBlockAction,
        ] {
            assert!(!should_try_block_placement(&result));
        }
    }
}

#[cfg(test)]
mod use_ray_tests {
    use super::*;
    use crate::entity::ai::test_support;
    use crate::net::{ClientPlatform, GameProfile, PlayerConfig, SimulatedPlayerClient};
    use pumpkin_data::dimension::Dimension;
    use pumpkin_util::{GameMode, math::vector2::Vector2};
    use pumpkin_world::{chunk::ChunkData, world::BlockFlags};
    use uuid::Uuid;

    #[tokio::test]
    async fn fence_block_packet_requires_an_unobstructed_hit_within_reach()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = test_support::server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        world
            .level
            .loaded_chunks
            .insert(Vector2::new(0, 0), ChunkData::empty_sync(0, 0));
        let post = BlockPos::new(7, 64, 6);
        let occluder = BlockPos::new(6, 64, 6);
        world.set_block_state(
            &post,
            Block::OAK_FENCE.default_state.id,
            BlockFlags::empty(),
        );
        let player = Player::new(
            Arc::new(ClientPlatform::SimulatedPlayer(
                SimulatedPlayerClient::default(),
            )),
            GameProfile {
                id: Uuid::new_v4(),
                name: "FenceRay".into(),
                properties: Arc::new(Vec::new()).into(),
                profile_actions: None,
            },
            PlayerConfig::default(),
            &world,
            GameMode::Survival,
        );
        player.get_entity().set_pos(Vector3::new(4.5, 63., 6.5));
        let cursor = Vector3::new(0.5, 0.5, 0.5);
        let target = Some((post, BlockDirection::West, cursor));
        let admitted =
            validate_use_ray(&player, 0., 0., target).ok_or("clear fence click rejected")?;
        assert!(admits_use_hit(
            &admitted.hit,
            Some((post, BlockDirection::West)),
            false,
            false
        ));
        assert!(!admits_use_hit(
            &admitted.hit,
            Some((post, BlockDirection::West)),
            false,
            true
        ));
        assert!(!admits_use_hit(
            &admitted.hit,
            Some((post, BlockDirection::West)),
            true,
            false
        ));

        assert!(
            validate_use_ray(&player, 0., 0., Some((post, BlockDirection::East, cursor))).is_none()
        );
        world.set_block_state(
            &occluder,
            Block::STONE.default_state.id,
            BlockFlags::empty(),
        );
        assert!(validate_use_ray(&player, 0., 0., target).is_none());
        world.set_block_state(&occluder, Block::AIR.default_state.id, BlockFlags::empty());
        player.get_entity().set_pos(Vector3::new(1.5, 63., 6.5));
        assert!(validate_use_ray(&player, 0., 0., target).is_none());

        server.shutdown().await;
        Ok(())
    }
}
