pub mod items;
pub mod potion;
pub mod registry;

use std::any::Any;
use std::sync::Arc;

use crate::block::registry::BlockActionResult;
use crate::entity::EntityBase;
use crate::entity::player::Player;
use crate::server::Server;
use pumpkin_data::Block;
use pumpkin_data::BlockDirection;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::{DamageResult, ItemStack};
use pumpkin_util::Hand;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector3::Vector3;

pub trait ItemMetadata {
    fn ids() -> Box<[u16]>;
}

/// A dispenser action returns the number of items consumed from its selected stack.
/// It runs under that inventory's write lock; it must not access the same inventory.
pub type DispenserBehaviour = fn(
    &Arc<crate::world::World>,
    &BlockPos,
    pumpkin_data::block_properties::Facing,
    &ItemStack,
) -> u8;

/// The stages of a content item's hand-use action.
#[derive(Clone, Copy)]
pub enum ContentItemUse {
    Start { yaw: f32, pitch: f32 },
    Finish,
    Release,
    Tick,
}

/// Journal-aware custom dispense receives the exact selected slot and stack.
pub type DispenserTransaction = fn(
    &Arc<crate::world::World>,
    &BlockPos,
    pumpkin_data::block_properties::Facing,
    usize,
    &ItemStack,
) -> bool;

/// Native observation of one accepted living melee hit.
pub enum MeleeWearOutcome {
    /// The exact original physical stack survived, including native untouched wear.
    Surviving(ItemStack),
    /// The committed native wear emptied the original stack.
    Broken,
    /// The original accepted weapon could no longer be verified.
    Unavailable,
    /// An accepted multipart region uses the original pre-wear phase.
    /// No post-wear stack is available on this compatibility route.
    LegacyRegion,
}

impl MeleeWearOutcome {
    pub(crate) fn untouched(attempted: bool, verify: impl FnOnce() -> Option<ItemStack>) -> Self {
        if attempted {
            Self::Unavailable
        } else {
            verify().map_or(Self::Unavailable, Self::Surviving)
        }
    }

    pub(crate) fn committed(
        original: &ItemStack,
        replacement: &ItemStack,
        result: DamageResult,
    ) -> Self {
        if result == DamageResult::Untouched {
            return Self::Unavailable;
        }
        if result == DamageResult::Broken && replacement.is_empty() {
            Self::Broken
        } else if !replacement.is_empty()
            && replacement.uid == original.uid
            && replacement.item.id == original.item.id
        {
            Self::Surviving(replacement.clone())
        } else {
            Self::Unavailable
        }
    }
}

pub trait ItemBehaviour: Send + Sync {
    /// A target block may intercept the selected dispenser stack before item dispatch.
    fn dispenser_target(&self, _state: pumpkin_data::BlockStateId) -> Option<DispenserTransaction> {
        None
    }

    fn dispenser_transaction(&self, _item: u16) -> Option<DispenserTransaction> {
        None
    }

    fn dispenser_behaviour(&self, _item: u16) -> Option<DispenserBehaviour> {
        None
    }

    /// Handle the accepted placement of a registered filled bucket without placing its fluid.
    fn vaporize_bucket(
        &self,
        _item: &Item,
        _world: &crate::world::World,
        _position: BlockPos,
    ) -> bool {
        false
    }

    /// Whether an explicitly registered item's completed in-hand drinking uses its template's
    /// potion effects rather than stack-supplied potion contents. Its use statistic is credited on that same finish, not at right-click.
    fn fixed_potion_at_hand_finish(&self, _item: u16) -> bool {
        false
    }

    /// Registered food policy: reset the actual player's insomnia only on native completed hand use.
    /// No manual statistic edits or pre-finish effects are exposed here.
    fn reset_rest_at_hand_finish(&self, _item: u16) -> bool {
        false
    }

    /// Handles a content item use and replaces the default completion when it returns true.
    fn content_use(
        &self,
        _stack: &ItemStack,
        _player: &Player,
        _hand: Hand,
        _event: ContentItemUse,
    ) -> bool {
        false
    }

    fn normal_use(&self, _item: &Item, _player: &Player) {}

    /// Handles an item use with the rotation reported for that action.
    ///
    /// Java clients include this rotation in the use-item packet. Item behaviours
    /// that perform a raycast should override this method instead of relying on
    /// the player's potentially stale entity rotation.
    fn normal_use_with_rotation(&self, item: &Item, player: &Player, _yaw: f32, _pitch: f32) {
        self.normal_use(item, player);
    }

    /// Handles an item use with the rotation and the hand reported for that
    /// action, where [`Hand::Right`] is the main hand.
    ///
    /// Defaults to [`Self::normal_use_with_rotation`] so item behaviours that do
    /// not care about the hand keep working unchanged.
    fn normal_use_with_hand(
        &self,
        item: &Item,
        player: &Player,
        yaw: f32,
        pitch: f32,
        _hand: Hand,
    ) {
        self.normal_use_with_rotation(item, player, yaw, pitch);
    }

    /// Offer Item.use for a registered custom item to the content dispatcher.
    /// True when the dispatcher handled the action, including a failed use.
    fn use_content_item(
        &self,
        _item: &Item,
        _player: &Player,
        _yaw: f32,
        _pitch: f32,
        _hand: Hand,
    ) -> bool {
        false
    }

    /// Offer a content item's click before the block's interaction. Pass continues normal dispatch.
    fn pre_use_on_block(
        &self,
        _item: &mut ItemStack,
        _player: &Player,
        _location: BlockPos,
        _face: BlockDirection,
        _cursor_pos: Vector3<f32>,
    ) -> BlockActionResult {
        BlockActionResult::Pass
    }

    #[expect(clippy::too_many_arguments)]
    fn use_on_block(
        &self,
        _item: &mut ItemStack,
        _player: &Player,
        _location: BlockPos,
        _face: BlockDirection,
        _cursor_pos: Vector3<f32>,
        _block: &Block,
        _server: &Server,
    ) -> BlockActionResult {
        BlockActionResult::Pass
    }

    fn use_on_entity(
        &self,
        _item: &mut ItemStack,
        _player: &Player,
        _entity: Arc<dyn EntityBase>,
    ) -> bool {
        false
    }

    /// Content item-on-block callback with the physical hand and its original slot.
    #[allow(clippy::too_many_arguments)]
    fn use_on_block_in_hand(
        &self,
        item: &mut ItemStack,
        player: &Player,
        location: BlockPos,
        face: BlockDirection,
        cursor_pos: Vector3<f32>,
        block: &Block,
        server: &Server,
        _hand_slot: (Hand, usize),
    ) -> BlockActionResult {
        self.use_on_block(item, player, location, face, cursor_pos, block, server)
    }

    /// Adjust the damage of a direct player melee hit before the target applies its defenses.
    fn modify_melee_damage(
        &self,
        _item: &Item,
        _attacker: &Player,
        _target: &dyn EntityBase,
        damage: f32,
    ) -> f32 {
        damage
    }

    fn on_stopped_using(&self, _stack: &ItemStack, _player: &Player) {}

    /// Observe a successful direct player melee hit after damage has been applied.
    fn on_successful_melee_hit(
        &self,
        _item: &Item,
        _attacker: &Player,
        _target: &dyn EntityBase,
        _damage: f32,
    ) {
    }

    /// Opt an owned content item into native direct post-wear observation.
    fn observes_successful_melee_wear(&self, _item: &Item) -> bool {
        false
    }

    /// Observe direct post-wear, or the original pre-wear multipart region phase.
    fn on_successful_melee_wear(
        &self,
        _item: &Item,
        _attacker: &Player,
        _target: &dyn EntityBase,
        _damage: f32,
        _outcome: &MeleeWearOutcome,
        _accepted_world: &Arc<crate::world::World>,
    ) {
    }

    fn on_spear_jab(&self, _stack: &ItemStack, _player: &Player) {}

    fn on_use_tick(
        &self,
        _stack: &ItemStack,
        _user: &dyn crate::entity::EntityBase,
        _remaining_use_ticks: i32,
    ) {
    }

    /// Returns the maximum number of ticks this item can be used for.
    /// Return 0 if the item does not have a behaviour-driven use duration.
    fn get_use_duration(&self) -> i32 {
        0
    }

    fn can_mine(&self, _player: &Player) -> bool {
        true
    }

    fn get_start_and_end_pos(&self, player: &Player) -> (Vector3<f64>, Vector3<f64>) {
        let (yaw, pitch) = player.rotation();
        self.get_start_and_end_pos_with_rotation(player, yaw, pitch)
    }

    fn get_start_and_end_pos_with_rotation(
        &self,
        player: &Player,
        yaw: f32,
        pitch: f32,
    ) -> (Vector3<f64>, Vector3<f64>) {
        let start_pos = player.eye_position();
        let (yaw_rad, pitch_rad) = (f64::from(yaw.to_radians()), f64::from(pitch.to_radians()));
        let block_interaction_range = player.block_interaction_range();
        let direction = Vector3::new(
            -yaw_rad.sin() * pitch_rad.cos() * block_interaction_range,
            -pitch_rad.sin() * block_interaction_range,
            pitch_rad.cos() * yaw_rad.cos() * block_interaction_range,
        );

        let end_pos = start_pos.add(&direction);
        (start_pos, end_pos)
    }

    fn as_any(&self) -> &dyn Any;
}

#[cfg(test)]
mod melee_wear_tests {
    use super::*;

    #[test]
    fn native_committed_wear_reports_actual_survival_or_break() {
        let mut original = ItemStack::new(1, &Item::WOODEN_SWORD);
        let maximum = original.get_max_damage().unwrap_or_default();
        assert!(maximum >= 2);
        original.set_damage(maximum - 2);
        let mut worn = original.clone();
        let result = worn.damage_item(1);
        assert!(matches!(
            MeleeWearOutcome::committed(&original, &worn, result),
            MeleeWearOutcome::Surviving(snapshot)
                if snapshot.uid == original.uid && snapshot.get_damage() == maximum - 1
        ));

        let substitute = worn.copy_with_count(1);
        assert!(matches!(
            MeleeWearOutcome::committed(&original, &substitute, result),
            MeleeWearOutcome::Unavailable
        ));
        assert!(matches!(
            MeleeWearOutcome::committed(&original, &worn, DamageResult::Untouched),
            MeleeWearOutcome::Unavailable
        ));

        let final_weapon = worn.clone();
        let result = worn.damage_item(1);
        assert_eq!(result, DamageResult::Broken);
        assert!(worn.is_empty());
        assert!(matches!(
            MeleeWearOutcome::committed(&final_weapon, &worn, result),
            MeleeWearOutcome::Broken
        ));
    }

    #[test]
    fn untouched_native_unbreakable_stack_survives_but_failed_commit_does_not() {
        let mut original = ItemStack::new(1, &Item::WOODEN_SWORD);
        let maximum = original.get_max_damage().unwrap_or_default();
        assert!(maximum >= 1);
        original.set_damage(maximum - 1);
        original.set_data_component(pumpkin_data::data_component_impl::UnbreakableImpl);
        let mut retained = original.clone();
        assert_eq!(retained.damage_item(1), DamageResult::Untouched);
        assert_eq!(retained.get_damage(), maximum - 1);
        assert_eq!(retained.uid, original.uid);

        assert!(matches!(
            MeleeWearOutcome::untouched(false, || Some(retained.clone())),
            MeleeWearOutcome::Surviving(stack) if stack.uid == original.uid
                && stack.get_damage() == maximum - 1
        ));
        let called = std::cell::Cell::new(false);
        assert!(matches!(
            MeleeWearOutcome::untouched(true, || {
                called.set(true);
                Some(retained)
            }),
            MeleeWearOutcome::Unavailable
        ));
        assert!(!called.get());
        assert!(matches!(
            MeleeWearOutcome::untouched(false, || None),
            MeleeWearOutcome::Unavailable
        ));
    }
}
