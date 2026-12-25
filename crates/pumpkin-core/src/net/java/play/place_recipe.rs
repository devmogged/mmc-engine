#[allow(clippy::wildcard_imports)]
use super::*;

impl JavaClient {
    #[allow(clippy::too_many_lines)]
    pub fn handle_place_recipe(
        &self,
        server: &Arc<Server>,
        player: &Arc<Player>,
        packet: &SPlaceRecipe,
    ) {
        use crate::net::java::recipe_helper::{GenericIngredient, plan_placement, shaped_slots};
        use crate::server::recipe::DynamicRecipe;
        use pumpkin_data::recipes::{CookingRecipeType, CraftingRecipeTypes, RECIPES_COOKING};
        use pumpkin_data::screen::WindowType;
        use pumpkin_inventory::{
            crafting::{
                crafting_screen_handler::{
                    CraftingTableScreenHandler, recipe_result_cycling_enabled,
                },
                recipe_provider::RecipeProvider,
            },
            player::player_screen_handler::PlayerScreenHandler,
            screen_handler::WornRecipeBookPlan,
        };
        use pumpkin_protocol::codec::recipe::OwnedCookingRecipeType;
        use pumpkin_protocol::java::client::play::{
            dynamic_recipe_displays, vanilla_crafting_displays,
        };

        let Ok(target_id) = usize::try_from(packet.recipe_display_id.0) else {
            return;
        };
        if player.is_spectator() {
            return;
        }
        let use_max = packet.use_max_items;

        let mut click_event = crate::plugin::api::events::player::player_recipe_book_click::PlayerRecipeBookClickEvent::new(
            player.clone(),
            format!("display_{}", packet.recipe_display_id.0),
            use_max,
        );
        click_event = server.plugin_manager.fire_blocking(server, click_event);
        if click_event.cancelled {
            return;
        }

        let crafting_display_count = vanilla_crafting_displays().count();
        let dynamic_offset = crafting_display_count + RECIPES_COOKING.len();
        let recipe_revision = server.recipe_manager.recipe_revision();
        let dynamic_recipes = server.recipe_manager.get_dynamic_recipes();
        let blocked = server.recipe_manager.blocked_vanilla_recipes();

        let screen = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (window_type, grid_width, crafting_inv) = {
            let handler = screen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if handler.sync_id() != packet.container_id as u8
                || !handler.can_use(player.as_ref())
                || !handler
                    .get_behaviour()
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
            {
                return;
            }
            let win_type = handler.window_type();
            match win_type {
                Some(WindowType::Crafting) => (
                    win_type,
                    3usize,
                    handler.get_behaviour().slots[1].get_inventory(),
                ),
                None => (
                    win_type,
                    2usize,
                    handler.get_behaviour().slots[1].get_inventory(),
                ),
                Some(WindowType::Furnace | WindowType::BlastFurnace | WindowType::Smoker) => (
                    win_type,
                    1usize,
                    handler.get_behaviour().slots[0].get_inventory(),
                ),
                _ => return,
            }
        };

        let is_cooking_window = matches!(
            window_type,
            Some(WindowType::Furnace | WindowType::BlastFurnace | WindowType::Smoker)
        );
        let grid_size = if is_cooking_window {
            1
        } else {
            grid_width * grid_width
        };
        let mut ingredient_slots: Vec<Option<GenericIngredient<'_>>> = vec![None; grid_size];
        let mut cooking_id: Option<&str> = None;
        let mut crafting_id = None;
        let mut shaped = false;

        let dynamic = target_id
            .checked_sub(dynamic_offset)
            .and_then(|index| dynamic_recipe_displays(&dynamic_recipes).nth(index));
        if is_cooking_window {
            let Some(index) = target_id.checked_sub(crafting_display_count) else {
                return;
            };
            ingredient_slots[0] = Some(match (window_type, RECIPES_COOKING.get(index), dynamic) {
                (Some(WindowType::Furnace), Some(CookingRecipeType::Smelting(r)), _)
                | (Some(WindowType::BlastFurnace), Some(CookingRecipeType::Blasting(r)), _)
                | (Some(WindowType::Smoker), Some(CookingRecipeType::Smoking(r)), _)
                    if blocked
                        .as_ref()
                        .is_none_or(|ids| !ids.contains(r.recipe_id)) =>
                {
                    cooking_id = Some(r.recipe_id);
                    GenericIngredient::Vanilla(&r.ingredient)
                }
                (
                    Some(WindowType::Furnace),
                    _,
                    Some(DynamicRecipe::Cooking(OwnedCookingRecipeType::Smelting(r))),
                )
                | (
                    Some(WindowType::BlastFurnace),
                    _,
                    Some(DynamicRecipe::Cooking(OwnedCookingRecipeType::Blasting(r))),
                )
                | (
                    Some(WindowType::Smoker),
                    _,
                    Some(DynamicRecipe::Cooking(OwnedCookingRecipeType::Smoking(r))),
                ) => {
                    cooking_id = Some(&r.recipe_id);
                    GenericIngredient::Dynamic(&r.ingredient)
                }
                _ => return,
            });
        } else if target_id < crafting_display_count {
            let Some((recipe, id)) = vanilla_crafting_displays().nth(target_id) else {
                return;
            };
            if blocked.as_ref().is_some_and(|ids| ids.contains(id)) {
                return;
            }
            crafting_id = Some(id);

            match recipe {
                CraftingRecipeTypes::CraftingShaped { pattern, key, .. } => {
                    shaped = true;
                    if !shaped_slots(&mut ingredient_slots, grid_width, pattern, |ch| {
                        key.iter()
                            .find(|(k, _)| *k == ch)
                            .map(|(_, ing)| GenericIngredient::Vanilla(ing))
                    }) {
                        return;
                    }
                }
                CraftingRecipeTypes::CraftingShapeless { ingredients, .. } => {
                    if ingredients.len() > grid_size {
                        return;
                    }
                    for (i, ing) in ingredients.iter().enumerate() {
                        ingredient_slots[i] = Some(GenericIngredient::Vanilla(ing));
                    }
                }
                CraftingRecipeTypes::CraftingTransmute {
                    input,
                    material,
                    material_count,
                    ..
                } => {
                    let needed_materials = usize::from(material_count.0.max(1));
                    if grid_size > needed_materials {
                        ingredient_slots[0] = Some(GenericIngredient::Vanilla(input));
                        for slot in ingredient_slots.iter_mut().skip(1).take(needed_materials) {
                            *slot = Some(GenericIngredient::Vanilla(material));
                        }
                    }
                }
                _ => return,
            }
        } else {
            let Some(DynamicRecipe::Crafting(crafting)) = dynamic else {
                return;
            };
            match crafting {
                pumpkin_protocol::codec::recipe::OwnedCraftingRecipe::Native { .. } => return,
                pumpkin_protocol::codec::recipe::OwnedCraftingRecipe::Shaped {
                    recipe_id,
                    pattern,
                    key,
                    ..
                } => {
                    crafting_id = recipe_id.as_deref();
                    shaped = true;
                    if !shaped_slots(&mut ingredient_slots, grid_width, pattern, |ch| {
                        key.iter()
                            .find(|(k, _)| *k == ch)
                            .map(|(_, ing)| GenericIngredient::Dynamic(ing))
                    }) {
                        return;
                    }
                }

                pumpkin_protocol::codec::recipe::OwnedCraftingRecipe::Dye {
                    recipe_id,
                    target,
                    dye,
                    ..
                } => {
                    crafting_id = recipe_id.as_deref();
                    if grid_size < 2 {
                        return;
                    }
                    ingredient_slots[0] = Some(GenericIngredient::Dynamic(target));
                    ingredient_slots[1] = Some(GenericIngredient::Dynamic(dye));
                }
                pumpkin_protocol::codec::recipe::OwnedCraftingRecipe::Shapeless {
                    recipe_id,
                    ingredients,
                    ..
                } => {
                    crafting_id = recipe_id.as_deref();
                    if ingredients.len() > grid_size {
                        return;
                    }
                    for (i, ing) in ingredients.iter().enumerate() {
                        ingredient_slots[i] = Some(GenericIngredient::Dynamic(ing));
                    }
                }
            }
        }

        let current_screen = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !Arc::ptr_eq(&screen, &current_screen) {
            return;
        }
        let mut handler = current_screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if server.recipe_manager.recipe_revision() != recipe_revision
            || handler.sync_id() != packet.container_id as u8
            || !handler.can_use(player.as_ref())
            || !handler
                .get_behaviour()
                .cursor_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        {
            return;
        }
        let inputs = (0..grid_size)
            .map(|index| crafting_inv.get_stack(index))
            .collect::<Vec<_>>();
        if handler.worn_cargo_session_token().is_some() {
            // The actual extended player view has a PRIVATE projected
            // crafting inventory. The ordinary branch below would debit
            // real player slots while writing only that unowned shadow.
            // Quote the same native recipe placement, release the read
            // guard, then settle its entire before/after under the view's
            // existing physical owner/grid/cursor journal.
            if window_type.is_some() || grid_size != 4 || cooking_id.is_some() {
                return;
            }
            let main = player
                .inventory
                .main_inventory
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let placement = plan_placement(&inputs, &main, &ingredient_slots, shaped, use_max);
            let plan = WornRecipeBookPlan {
                player_before: &main,
                grid_before: &inputs,
                placement,
                recipe_id: crafting_id.filter(|_| recipe_result_cycling_enabled()),
                revision: recipe_revision,
            };
            handler.settle_worn_recipe_book(player.as_ref(), plan);
            handler.send_content_updates();
            return;
        }
        let cooking = if let Some(id) = cooking_id {
            use crate::block::entities::{BlockEntity, furnace_like_block_entity::cooking_machine};
            let Some((furnace, _)) = cooking_machine(crafting_inv.as_ref()) else {
                return;
            };
            let Some(live) = player.world().get_block_entity(&furnace.get_position()) else {
                return;
            };
            if !std::ptr::addr_eq(
                std::ptr::from_ref(live.as_any()),
                std::ptr::from_ref(BlockEntity::as_any(furnace)),
            ) {
                return;
            }
            Some((furnace, id))
        } else {
            None
        };
        let mut inventory = player
            .inventory
            .main_inventory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = plan_placement(&inputs, &*inventory, &ingredient_slots, shaped, use_max);
        if let Some((furnace, id)) = cooking {
            let target = next.as_ref().map_or(&inputs[0], |plan| &plan.input[0]);
            if target.is_empty() || !furnace.place_cooking_recipe(server, &inputs[0], target, id) {
                return;
            }
        }
        if let Some(next) = next {
            if !is_cooking_window {
                for (slot, stack) in next.input.into_iter().enumerate() {
                    crafting_inv.set_stack(slot, stack);
                }
            }
            inventory.clone_from_slice(&next.player);
        }
        drop(inventory);
        // The same inputs may already be present with no spare item to increment the batch.
        if recipe_result_cycling_enabled()
            && server.recipe_manager.recipe_revision() == recipe_revision
            && let Some(id) = crafting_id
        {
            let active = handler.as_any();
            if let Some(menu) = active.downcast_ref::<CraftingTableScreenHandler>() {
                menu.select_crafting_recipe_by_id(id);
            } else if let Some(menu) = active.downcast_ref::<PlayerScreenHandler>() {
                menu.select_crafting_recipe_by_id(id);
            }
        }
        handler.send_content_updates();
    }
}
