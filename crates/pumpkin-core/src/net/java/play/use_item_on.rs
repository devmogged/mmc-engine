#[allow(clippy::wildcard_imports)]
use super::*;
use crate::item::registry::credit_ordinary_use;
use crate::item::registry::{self, ItemRegistry, PreUseRayResult, should_try_block_placement};
use pumpkin_data::{
    block_properties::BlockProperties, data_component_impl::EquippableImpl, tag::Taggable,
};
use pumpkin_inventory::Inventory;

impl JavaClient {
    pub fn handle_use_item_on(
        &self,
        player: &Arc<Player>,
        use_item_on: &SUseItemOn,
        server: &Arc<Server>,
    ) -> Result<(), BlockPlacingError> {
        if !player.has_client_loaded() {
            return Ok(());
        }
        player.update_last_action_time();
        self.update_sequence(use_item_on.sequence.0);
        Self::use_item_on(player, use_item_on, server, Some(self)).map(|_| ())
    }

    /// Native interaction dispatch. Automation has no packet sequence or client
    /// gesture to reconcile, but shares the same events and block/item callbacks.
    pub(crate) fn use_item_on(
        player: &Arc<Player>,
        use_item_on: &SUseItemOn,
        server: &Arc<Server>,
        client: Option<&Self>,
    ) -> Result<BlockActionResult, BlockPlacingError> {
        Self::dispatch_use_item_on(player, use_item_on, server, client, None)
    }

    /// Apply a secondary use from an admitted block interaction. The caller
    /// validates the area and permissions. Do not start another use ray.
    #[must_use]
    pub fn use_secondary_block(
        player: &Arc<Player>,
        hand: Hand,
        position: BlockPos,
        expected: pumpkin_data::BlockStateId,
    ) -> bool {
        let world = player.world();
        let Some(server) = world.server.upgrade() else {
            return false;
        };
        if player.is_spectator() || world.get_block_state_id_if_loaded(&position) != Some(expected)
        {
            return false;
        }
        let hit = SUseItemOn {
            hand: VarInt(i32::from(hand.packet_id())),
            position,
            face: VarInt(i32::from(BlockDirection::Up.to_index())),
            cursor_pos: Vector3::new(0.5, 0.5, 0.5),
            inside_block: true,
            is_against_world_border: false,
            sequence: VarInt(0),
        };
        Self::dispatch_use_item_on(player, &hit, &server, None, Some(expected))
            .is_ok_and(|result| result.consumes_action())
    }

    #[allow(clippy::too_many_lines)]
    fn dispatch_use_item_on(
        player: &Arc<Player>,
        use_item_on: &SUseItemOn,
        server: &Arc<Server>,
        client: Option<&Self>,
        secondary: Option<pumpkin_data::BlockStateId>,
    ) -> Result<BlockActionResult, BlockPlacingError> {
        let local_gesture = crate::net::java::PreUseGesture::default();
        let gesture = client.map_or(&local_gesture, |client| &client.pre_use_gesture);
        let position = use_item_on.position;
        let cursor_pos = use_item_on.cursor_pos;

        let mut placed_position = None;
        let mut pair_hand_after = None;

        if secondary.is_none() && !player.can_interact_with_block_at(&position, 1.0) {
            // TODO: maybe log?
            return Err(BlockPlacingError::BlockOutOfReach);
        }

        let Ok(face) = BlockDirection::try_from(use_item_on.face.0) else {
            return Err(BlockPlacingError::InvalidBlockFace);
        };

        let Ok(hand) = Hand::from_packet_id(use_item_on.hand.0) else {
            return Err(BlockPlacingError::InvalidHand);
        };

        if let Some(client) = client.filter(|_| gesture.handled()) {
            let world = player.world();
            client.sync_block_state_to_client(&world, position);
            client.sync_block_state_to_client(&world, position.offset(face.to_offset()));
            player.resync_predicted_hand(hand);
            return Ok(BlockActionResult::Consume);
        }

        let world = player.world();
        if world.is_in_spawn_protection(player, &position) {
            player.send_system_message(&TextComponent::translate_cross(
                pumpkin_data::translation::java::BUILD_SPAWN_PROTECTION,
                pumpkin_data::translation::java::BUILD_SPAWN_PROTECTION,
                [TextComponent::text(player.gameprofile.name.clone())],
            ));
            player.sync_block_state(&world, position);
            return Ok(BlockActionResult::Consume);
        }

        if player.gamemode.load() == GameMode::Spectator {
            let entity = &player.get_entity();
            let world = entity.world.load_full();
            let block = world.get_block(&position);

            let event = PlayerInteractEvent::new(
                player,
                InteractAction::RightClickBlock,
                block,
                Some(position),
                Some(face),
                hand,
            );

            send_cancellable_blocking! {{
                server;
                event;
                'cancelled: {
                    let state_id = world.get_block_state_id(&position);
                    player.try_send_client_packet(&CBlockUpdate::new(
                        position,
                        VarInt(state_id.as_u32() as i32),
                    ));
                    return Ok(BlockActionResult::Fail);
                }
            }}

            // event may move the player or change it
            if !Arc::ptr_eq(&player.world(), &world) {
                return Ok(BlockActionResult::Fail);
            }
            let block = world.get_block(&position);
            if let Some(factory) = server
                .block_registry
                .get_screen_handler_factory(block, player, &position, server, &world)
            {
                player.open_handled_screen(factory.as_ref(), Some(position));
            }
            return Ok(BlockActionResult::Consume);
        }

        let inventory = player.inventory();
        let held_item = inventory.held_item();
        let off_hand_item = inventory.off_hand_item();
        let held_item_empty = held_item.is_empty();
        let off_hand_item_empty = off_hand_item.is_empty();

        let mut item = inventory.get_stack_in_hand(hand);
        let before = item.clone();
        if secondary.is_none() {
            credit_ordinary_use(player, item.item.id);
        }

        let entity = &player.get_entity();
        let world = entity.world.load_full();
        let block = world.get_block(&position);

        let event = PlayerInteractEvent::new(
            player,
            InteractAction::RightClickBlock,
            block,
            Some(position),
            Some(face),
            hand,
        );

        send_cancellable_blocking! {{
            server;
            event;
            'cancelled: {
                let state_id = world.get_block_state_id(&position);
                player.try_send_client_packet(&CBlockUpdate::new(
                    position,
                    VarInt(state_id.as_u32() as i32),
                ));
                return Ok(BlockActionResult::Fail);
            }
        }}

        if let Some(expected) = secondary
            && (world.get_block_state_id_if_loaded(&position) != Some(expected)
                || player.is_spectator()
                || !Arc::ptr_eq(&world, &player.world())
                || !inventory.get_stack_in_hand(hand).are_equal(&before))
        {
            return Ok(BlockActionResult::Fail);
        }
        // event may move the player
        if !Arc::ptr_eq(&player.world(), &world) {
            return Ok(BlockActionResult::Fail);
        }

        let equipment_slot = if matches!(hand, Hand::Right) {
            EquipmentSlot::MAIN_HAND
        } else {
            EquipmentSlot::OFF_HAND
        };

        let slot_index = if matches!(hand, Hand::Right) {
            inventory.get_selected_slot() as usize
        } else {
            PlayerInventory::OFF_HAND_SLOT
        };

        let sneaking = player.get_entity().is_sneaking();

        let fence = block.has_tag(&pumpkin_data::tag::Block::MINECRAFT_FENCES);
        let target = Some((position, face, cursor_pos));
        let fence_ray = if fence && !use_item_on.is_against_world_border {
            registry::validate_use_ray(player, 0.0, 0.0, target)
        } else {
            None
        };
        let pre_ray = gesture.offer(hand, || {
            if secondary.is_some() || use_item_on.is_against_world_border {
                return None;
            }
            if fence {
                fence_ray
                    .as_ref()
                    .and_then(|ray| registry::dispatch_pre_use_ray(player, hand, ray))
            } else {
                registry::pre_use_ray(player, hand, 0.0, 0.0, target)
            }
        });
        if pre_ray == PreUseRayResult::Handled {
            if let Some(client) = client {
                client.sync_block_state_to_client(&world, position);
                client.sync_block_state_to_client(&world, position.offset(face.to_offset()));
                player.resync_predicted_hand(hand);
            }
            return Ok(BlockActionResult::Consume);
        }

        // Content items may intercept before either block interaction or sneak-use.
        let pre_result =
            ItemRegistry::pre_use_on_block(&mut item, player, position, face, cursor_pos);
        let Some(use_clicked_block) = pre_use_block_interaction(
            &pre_result,
            sneaking && (!held_item_empty || !off_hand_item_empty),
            || {
                server
                    .block_registry
                    .get_pumpkin_block(block.id)
                    .is_some_and(|behaviour| behaviour.allows_sneak_use(block))
            },
        ) else {
            if pre_result.consumes_action() {
                gesture.finish_action();
            }
            if pre_result.consumes_action() || !item.are_equal(&before) {
                trigger_item_used_on_block_advancement(player, &world, &position, block, &before);
            }
            if matches!(pre_result, BlockActionResult::SuccessServer) {
                player.swing_hand(hand, true);
            }
            sync_used_hand_item(player, hand, slot_index, &before, &item);
            return Ok(pre_result);
        };

        // Native fence block and lead hooks must use the same admission as pre-use.
        let native_block_use =
            !fence || (fence_ray.is_some() && pre_ray != PreUseRayResult::SkipFenceLeash);
        // Code based on the java class ServerPlayerInteractionManager
        if use_clicked_block && native_block_use {
            let result = Self::call_use_item_on(
                player,
                &position,
                &cursor_pos,
                face,
                &mut item,
                &equipment_slot,
                &world,
                block,
                server,
            );
            if result.consumes_action() {
                gesture.finish_action();
                // a block event may have moved the player; advancement reads the result
                if Arc::ptr_eq(&player.world(), &world) {
                    let block = world.get_block(&position);
                    trigger_item_used_on_block_advancement(
                        player, &world, &position, block, &before,
                    );
                }
                if !matches!(result, BlockActionResult::ConsumeWithHandCommit) {
                    if block.id.as_u16() >= pumpkin_data::BlockId::COUNT
                        && !before.is_empty()
                        && item.are_equal(&before)
                    {
                        // The native block's carrier may predict item use (for example,
                        // placing a block) even though the native callback kept the stack.
                        player.resync_predicted_hand(hand);
                    } else {
                        sync_used_hand_item(player, hand, slot_index, &before, &item);
                    }
                }

                if matches!(result, BlockActionResult::SuccessServer) {
                    player.swing_hand(hand, true);
                }
                return Ok(result);
            }
            // a block event may have moved the player
            if !Arc::ptr_eq(&player.world(), &world) {
                return Ok(BlockActionResult::Fail);
            }
        }

        if item.is_empty() {
            // TODO item cool down
            // If the hand is empty we stop here
            return Ok(BlockActionResult::Pass);
        }

        // fresh block: event and block handlers may change it
        let block = world.get_block(&position);
        let item_result = if native_block_use || item.item != &Item::LEAD {
            server.item_registry.use_on_block_with_hand(
                &mut item,
                player,
                position,
                face,
                cursor_pos,
                block,
                server,
                Some((hand, slot_index)),
            )
        } else {
            BlockActionResult::Pass
        };

        // use_on_block may have moved the player, skip placement and old-world reads
        let still_in_world = Arc::ptr_eq(&player.world(), &world);

        if still_in_world && should_try_block_placement(&item_result) {
            // Check if the item is a block, because not every item can be placed :D
            let item_id = item.item.id;
            if let Some(block) = Block::from_item_id(item_id) {
                let live_hand = crate::block::registry::NativePlacementHand {
                    slot: slot_index,
                    expected: &before,
                    committed: &mut pair_hand_after,
                };
                placed_position = Self::run_is_block_place(
                    player,
                    block,
                    server,
                    use_item_on,
                    position,
                    face,
                    live_hand,
                )?;
            }
        }

        if let Some(placed_position) = placed_position {
            let creative = player.gamemode.load() == GameMode::Creative;
            let hook = crate::block::registry::block_item_placed_hook();
            if let Some(remaining) = &pair_hand_after {
                item = remaining.clone();
                if let Some(hook) = hook {
                    hook(
                        &world,
                        player,
                        &before,
                        &mut item,
                        hand,
                        placed_position,
                        world.get_block_state_id(&placed_position),
                    );
                }
            } else if let Some(hook) = hook {
                finish_placed_stack(&mut item, creative, |original, live| {
                    hook(
                        &world,
                        player,
                        original,
                        live,
                        hand,
                        placed_position,
                        world.get_block_state_id(&placed_position),
                    );
                });
            } else if !creative {
                item.decrement(1);
            }
            // A carrier item can predict an equip after its block was placed by the server.
            if pumpkin_data::content::item(before.item.id)
                .is_some_and(|entry| entry.block.is_some())
                && let Some(equippable) = before.get_data_component::<EquippableImpl>()
                && gesture.finish_action()
                && let Some(slot) = inventory.equipment_slot_index(equippable.slot)
            {
                player.sync_hand_slot(slot, inventory.get_stack(slot));
            }
        }

        if item_result.consumes_action() {
            gesture.finish_action();
        }
        // placement events may also have moved the player
        if Arc::ptr_eq(&player.world(), &world)
            && (item_result.consumes_action() || !item.are_equal(&before))
        {
            // fresh block: advancement reads the result
            let block = world.get_block(&position);
            trigger_item_used_on_block_advancement(player, &world, &position, block, &before);
        }

        if matches!(item_result, BlockActionResult::SuccessServer) {
            player.swing_hand(hand, true);
        }

        if !matches!(item_result, BlockActionResult::ConsumeWithHandCommit) {
            sync_used_hand_item(
                player,
                hand,
                slot_index,
                pair_hand_after.as_ref().unwrap_or(&before),
                &item,
            );
        }
        if let Some(placed_position) = placed_position
            && let Some(hook) = crate::block::registry::player_block_placement_committed_hook()
        {
            hook(
                &world,
                player,
                hand,
                placed_position,
                world.get_block_state_id(&placed_position),
            );
        }

        Ok(if placed_position.is_some() {
            BlockActionResult::Success
        } else {
            item_result
        })
    }

    #[expect(clippy::too_many_arguments)]
    fn call_use_item_on(
        player: &Arc<Player>,
        position: &BlockPos,
        cursor_pos: &Vector3<f32>,
        face: BlockDirection,
        held_item: &mut ItemStack,
        equipment_slot: &EquipmentSlot,
        world: &Arc<World>,
        block: &Block,
        server: &Arc<Server>,
    ) -> BlockActionResult {
        let result = server.block_registry.use_with_item(
            block,
            player,
            position,
            &BlockHitResult {
                face: &face,
                cursor_pos,
            },
            held_item,
            equipment_slot,
            server,
            world,
        );

        if result.consumes_action() {
            return result;
        }

        if matches!(result, BlockActionResult::PassToDefaultBlockAction)
            && equipment_slot == &EquipmentSlot::MAIN_HAND
        {
            // use_with_item may have moved the player; skip default action in the old world
            if !Arc::ptr_eq(&player.world(), world) {
                return BlockActionResult::Pass;
            }
            let result = server.block_registry.on_use(
                block,
                player,
                position,
                &BlockHitResult {
                    face: &face,
                    cursor_pos,
                },
                server,
                world,
            );

            if result.consumes_action() {
                return result;
            }
        }

        BlockActionResult::Pass
    }

    fn run_is_block_place(
        player: &Arc<Player>,
        block: &'static Block,
        server: &Arc<Server>,
        use_item_on: &SUseItemOn,
        location: BlockPos,
        face: BlockDirection,
        hand: crate::block::registry::NativePlacementHand<'_>,
    ) -> Result<Option<BlockPos>, BlockPlacingError> {
        match server.block_registry.place_block_with_hand(
            player,
            block,
            server,
            use_item_on,
            location,
            face,
            hand,
        ) {
            Ok(Some((final_block_pos, new_state))) => {
                player.try_send_client_packet(&CBlockUpdate::new(
                    final_block_pos,
                    VarInt(new_state.as_u32() as i32),
                ));
                Ok(Some(final_block_pos))
            }
            Ok(None) => Ok(None),
            Err(crate::block::registry::BlockPlacingError::InvalidGamemode) => {
                Err(BlockPlacingError::InvalidGamemode)
            }
            Err(crate::block::registry::BlockPlacingError::BlockOutOfWorld) => {
                Err(BlockPlacingError::BlockOutOfWorld)
            }
        }
    }
}

// None ends dispatch; Some continues item use and selects whether block use runs first.
fn pre_use_block_interaction(
    result: &BlockActionResult,
    sneaking_with_item: bool,
    allows_sneak_use: impl FnOnce() -> bool,
) -> Option<bool> {
    match result {
        BlockActionResult::Pass => Some(!sneaking_with_item || allows_sneak_use()),
        BlockActionResult::SkipBlockUse => Some(false),
        _ => None,
    }
}

fn finish_placed_stack(
    item: &mut ItemStack,
    creative: bool,
    after: impl FnOnce(&ItemStack, &mut ItemStack),
) {
    let original = item.clone();
    if !creative {
        item.decrement(1);
    }
    after(&original, item);
}

#[cfg(test)]
#[test]
fn placement_callback_edits_the_remaining_stack_after_consumption() {
    use pumpkin_nbt::tag::NbtTag;

    for (count, creative, remaining) in [(2, false, 1), (1, false, 0), (2, true, 2)] {
        let mut item = ItemStack::new(count, &Item::STONE);
        item.set_custom_data("test", "target", NbtTag::Byte(1));
        item.set_custom_data("test", "unrelated", NbtTag::Byte(7));
        finish_placed_stack(&mut item, creative, |original, live| {
            assert_eq!(original.item_count, count);
            assert_eq!(live.item_count, remaining);
            assert_eq!(
                original.get_custom_data("test", "target"),
                Some(NbtTag::Byte(1))
            );
            live.set_custom_data("test", "target", NbtTag::Byte(0));
        });
        assert_eq!(item.item_count, remaining);
        assert_eq!(
            item.get_custom_data("test", "target"),
            Some(NbtTag::Byte(0))
        );
        assert_eq!(
            item.get_custom_data("test", "unrelated"),
            Some(NbtTag::Byte(7))
        );
    }
}

fn trigger_item_used_on_block_advancement(
    player: &Player,
    world: &World,
    position: &BlockPos,
    block: &Block,
    used_item: &ItemStack,
) {
    let state = pumpkin_data::block_properties::CopperBulbLikeProperties::handles_block_id(
        block.id,
    )
    .then(|| {
        let props = pumpkin_data::block_properties::CopperBulbLikeProperties::from_state_id(
            world.get_block_state(position).id,
        );
        ("lit".to_string(), props.r#lit.to_string())
    });
    let is_smokey = crate::block::blocks::campfire::CampfireBlock::is_smokey_pos(world, position);
    let biome = Some(world.get_biome(position).registry_id.to_string());

    player.trigger_advancement(
        crate::entity::player::advancement::trigger::AdvancementTrigger::ItemUsedOnBlock {
            block_id: format!("minecraft:{}", block.name),
            item_id: used_item.item.registry_key.to_string(),
            state,
            smokey: Some(is_smokey),
            biome,
        },
    );
}

fn sync_used_hand_item(
    player: &Player,
    hand: Hand,
    slot_index: usize,
    before: &ItemStack,
    after: &ItemStack,
) {
    let inventory = player.inventory();
    let Some(stack) = Player::used_hand_stack(&inventory.get_stack(slot_index), before, after)
    else {
        return;
    };

    // Broadcast the break entity status before the slot sync; the client
    // needs the old item texture in the slot for break particles.
    if before.is_damageable() && stack.is_empty() {
        let slot = if matches!(hand, Hand::Right) {
            &EquipmentSlot::MAIN_HAND
        } else {
            &EquipmentSlot::OFF_HAND
        };
        player.increment_stat(StatisticCategory::Broken, i32::from(before.item.id), 1);
        player.world().send_entity_status(
            player.get_entity(),
            equipment_break_status(slot),
            ActorEventID::None,
        );
    }

    // the Broken statistic event may change the slot
    let Some(stack) = Player::used_hand_stack(&inventory.get_stack(slot_index), before, after)
    else {
        return;
    };
    inventory.set_stack(slot_index, stack.clone());
    player.sync_hand_slot(slot_index, stack);
}
