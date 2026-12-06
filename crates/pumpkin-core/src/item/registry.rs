use crate::block::registry::BlockActionResult;
use crate::entity::EntityBase;
use crate::entity::mob::equipment::equip_on_target;
use crate::entity::player::Player;
use crate::server::Server;
use pumpkin_data::Block;
use pumpkin_data::BlockDirection;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_util::Hand;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;
use rustc_hash::FxHashMap;
use std::{cell::Cell, ptr, sync::Arc};

use super::{ContentItemUse, ItemBehaviour, ItemMetadata};

pub(crate) const fn should_try_block_placement(result: &BlockActionResult) -> bool {
    matches!(result, BlockActionResult::Pass)
}

static CONTENT_BEHAVIOUR: std::sync::OnceLock<Arc<dyn ItemBehaviour>> = std::sync::OnceLock::new();

#[derive(Clone, Copy)]
struct BlockItemHand {
    player: *const Player,
    stack: *const ItemStack,
    hand: Hand,
}

thread_local! {
    static BLOCK_ITEM_HAND: Cell<Option<BlockItemHand>> = const { Cell::new(None) };
}

pub(crate) fn with_block_item_hand<R>(
    player: &Player,
    stack: &mut ItemStack,
    hand: Hand,
    use_item: impl FnOnce(&mut ItemStack) -> R,
) -> R {
    struct Reset(Option<BlockItemHand>);
    impl Drop for Reset {
        fn drop(&mut self) {
            BLOCK_ITEM_HAND.set(self.0);
        }
    }
    let _reset = Reset(BLOCK_ITEM_HAND.replace(Some(BlockItemHand {
        player: ptr::from_ref(player),
        stack: ptr::from_ref(stack),
        hand,
    })));
    use_item(stack)
}

/// Physical hand of the matching live item-on-block callback.
pub fn block_item_hand(player: &Player, stack: &ItemStack) -> Option<Hand> {
    let active = BLOCK_ITEM_HAND.get()?;
    (ptr::eq(active.player, player) && ptr::eq(active.stack, stack)).then_some(active.hand)
}

/// Server-validated ray and physical hand, before native use. True consumes it.
pub type PreUseRayHook =
    fn(&Player, Hand, Vector3<f64>, f64, &pumpkin_world::clip::BlockHitResult) -> bool;
static PRE_USE_RAY: std::sync::OnceLock<PreUseRayHook> = std::sync::OnceLock::new();

pub fn install_pre_use_ray_hook(hook: PreUseRayHook) -> bool {
    PRE_USE_RAY.set(hook).is_ok()
}

pub(crate) fn pre_use_ray(
    player: &Player,
    hand: Hand,
    yaw: f32,
    pitch: f32,
    target: Option<(BlockPos, BlockDirection, Vector3<f32>)>,
) -> Option<bool> {
    let hook = PRE_USE_RAY.get()?;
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
    // Never treat a forged block packet or a block behind an obstacle as a valid click.
    if border
        || target.is_some_and(|(pos, face, _)| {
            hit.is_miss || hit.block_pos != pos || hit.direction != face
        })
    {
        return None;
    }
    if !hit.is_miss && world.is_in_spawn_protection(player, &hit.block_pos) {
        return None;
    }
    Some(hook(player, hand, eye, reach, &hit))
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
        let cooldown = stack.get_use_cooldown().cloned();
        let cooldown_group = cooldown
            .as_ref()
            .and_then(|c| c.cooldown_group.clone())
            .unwrap_or_else(|| stack.item.registry_key.to_string());

        if player.is_on_cooldown(&cooldown_group) {
            return BlockActionResult::Pass;
        }

        let content_behaviour = CONTENT_BEHAVIOUR.get();
        let intercepted = if stack.item.id < Item::VANILLA_COUNT {
            content_behaviour.map_or(BlockActionResult::Pass, |behaviour| {
                behaviour.use_on_block(stack, player, location, face, cursor_pos, block, server)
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
            behaviour.use_on_block(stack, player, location, face, cursor_pos, block, server)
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
