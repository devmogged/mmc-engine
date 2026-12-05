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
        use pumpkin_data::entity::{entity_from_egg, spawn_egg_ids};

        let world = player.world();
        let Some(target) = world.get_entity_by_id(pick_item.id.0) else {
            return;
        };

        let p_eye = player.get_entity().get_eye_pos();
        let t_eye = target.get_eye_pos();
        let dx = p_eye.x - t_eye.x;
        let dy = p_eye.y - t_eye.y;
        let dz = p_eye.z - t_eye.z;
        if dx * dx + dy * dy + dz * dz > 64.0 {
            return;
        }

        let target_type_id = target.get_entity().entity_type.id;
        let mut found_egg: Option<u16> = None;
        for &egg_id in &spawn_egg_ids() {
            if let Some(et) = entity_from_egg(egg_id)
                && et.id == target_type_id
            {
                found_egg = Some(egg_id);
                break;
            }
        }

        if let Some(item) = found_egg.and_then(Item::from_id) {
            let stack = ItemStack::new(1, item);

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
