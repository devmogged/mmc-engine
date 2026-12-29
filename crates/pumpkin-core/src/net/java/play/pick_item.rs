#[allow(clippy::wildcard_imports)]
use super::*;

pub type BlockPickHook = fn(&Arc<Player>, &ItemStack) -> bool;
static BLOCK_PICK_HOOK: std::sync::OnceLock<BlockPickHook> = std::sync::OnceLock::new();

pub fn install_block_pick_hook(hook: BlockPickHook) -> bool {
    BLOCK_PICK_HOOK.set(hook).is_ok()
}

impl JavaClient {
    pub fn handle_pick_item_from_block(
        &self,
        player: &Arc<Player>,
        pick_item: &SPickItemFromBlock,
    ) {
        if !player.can_interact_with_block_at(&pick_item.pos, 1.0) {
            return;
        }

        let world = player.world();
        let block = world.get_block(&pick_item.pos);

        let custom_stack = world
            .block_registry
            .get_pumpkin_block(block.id)
            .and_then(|behavior| {
                behavior.clone_item(
                    &world,
                    pick_item.pos,
                    world.get_block_state_id(&pick_item.pos),
                    pick_item.include_data && player.gamemode.load() == GameMode::Creative,
                )
            });

        if custom_stack.is_none() && block.item_id == 0 {
            // Invalid block id (blocks such as tall seagrass)
            return;
        }

        let overridden = custom_stack.is_some();
        let mut stack = if let Some(stack) = custom_stack {
            stack
        } else if let Some(item) = Item::from_id(block.item_id) {
            ItemStack::new(1, item)
        } else {
            return;
        };
        if stack.is_empty() {
            return;
        }
        if !overridden
            && player.gamemode.load() == GameMode::Creative
            && pick_item.include_data
            && let Some(block_entity) = world.get_block_entity(&pick_item.pos)
        {
            let mut nbt = pumpkin_nbt::compound::NbtCompound::new();
            block_entity.write_nbt(&mut nbt);
            if !nbt.is_empty() {
                nbt.put_string("id", block_entity.resource_location().to_string());
                stack.set_data_component(pumpkin_data::data_component_impl::BlockEntityDataImpl {
                    nbt,
                });
            }
            block_entity.collect_pick_item_components(&mut stack);
        }

        let slot_with_stack = player.inventory().get_slot_with_stack(&stack);

        if slot_with_stack != -1 {
            if PlayerInventory::is_valid_hotbar_index(slot_with_stack as usize) {
                player.inventory.set_selected_slot(slot_with_stack as u8);
            } else {
                player
                    .inventory
                    .swap_slot_with_hotbar(slot_with_stack as usize);
            }
        } else if player.gamemode.load() == GameMode::Creative {
            player.inventory.swap_stack_with_hotbar(stack);
        } else if let Some(hook) = BLOCK_PICK_HOOK.get() {
            // Vanilla inventory selection takes precedence. The callback can
            // provide the exact requested stack from an external inventory.
            hook(player, &stack);
        }

        player.try_send_client_packet(&CSetSelectedSlot::new(
            player.inventory.get_selected_slot() as i8
        ));
        player
            .player_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .send_content_updates();
    }

    pub fn handle_pick_item_from_entity(
        &self,
        player: &Arc<Player>,
        pick_item: &SPickItemFromEntity,
    ) {
        let world = player.world();
        let Some(target) = world.get_entity_or_part(pick_item.id.0) else {
            return;
        };

        if !player.can_interact_with_entity(target.as_ref(), 3.0) {
            return;
        }

        if let Some(stack) = target.get_pick_result() {
            let slot_with_stack = player.inventory().get_slot_with_stack(&stack);

            if slot_with_stack != -1 {
                if PlayerInventory::is_valid_hotbar_index(slot_with_stack as usize) {
                    player.inventory.set_selected_slot(slot_with_stack as u8);
                } else {
                    player
                        .inventory
                        .swap_slot_with_hotbar(slot_with_stack as usize);
                }
            } else if player.gamemode.load() == GameMode::Creative {
                player.inventory.swap_stack_with_hotbar(stack);
            }

            player.try_send_client_packet(&CSetSelectedSlot::new(
                player.inventory.get_selected_slot() as i8,
            ));
            player
                .player_screen_handler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_content_updates();
        }
    }
}
