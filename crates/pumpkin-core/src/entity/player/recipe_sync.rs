use std::sync::atomic::Ordering::Relaxed;

use pumpkin_data::{item::Item, item_stack::ItemStack};
use pumpkin_inventory::{
    Inventory,
    screen_handler::ScreenHandler,
    stonecutter_screen_handler::{StonecutterRecipeChoice, StonecutterScreenHandler},
};
use pumpkin_protocol::{
    codec::item_stack_seralizer::ItemStackSerializer,
    java::client::play::{CSetContainerSlot, CUpdateRecipes},
};
use pumpkin_util::version::JavaMinecraftVersion;

use super::Player;
use crate::{net::ClientPlatform, server::Server};

pub(super) fn custom_input(handler: &dyn ScreenHandler) -> Option<u16> {
    let menu = handler
        .as_any()
        .downcast_ref::<StonecutterScreenHandler>()?;
    let id = menu.state.input_item.load(Relaxed);
    (id >= Item::VANILLA_COUNT).then_some(id)
}

impl Player {
    pub(super) fn refresh_stonecutter(&self, handler: &dyn ScreenHandler) -> bool {
        if let Some(server) = self.world().server.upgrade() {
            return self.queue_recipe_inputs(&server, handler.as_any().downcast_ref());
        }
        false
    }

    pub(crate) fn reload_recipe_inputs(&self, server: &Server) {
        let current = self
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut handler = current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let menu = handler.as_any().downcast_ref::<StonecutterScreenHandler>();
        if let Some(menu) = menu {
            // A previously selected index may now name another recipe, or none at all.
            menu.set_selected_recipe(u8::MAX);
        }
        self.queue_recipe_inputs(server, menu);
        if menu.is_some() {
            handler.update_to_client();
        }
    }

    pub(super) fn queue_recipe_inputs(
        &self,
        server: &Server,
        menu: Option<&StonecutterScreenHandler>,
    ) -> bool {
        let ClientPlatform::Java(client) = self.client.as_ref() else {
            return false;
        };
        if !server.advanced_config.recipe.send_recipes
            || client.version.load() != JavaMinecraftVersion::V_26_3
        {
            return false;
        }
        let Some(inputs) = server.recipe_manager.java_inputs() else {
            return false;
        };
        let packet = if let Some(menu) = menu
            && custom_input(menu).is_some()
        {
            let input = menu.input_inventory.get_stack(0);
            let choices = menu.get_available_recipes(&input);
            inputs
                .for_stonecutter(
                    input.item,
                    choices.iter().map(StonecutterRecipeChoice::assemble),
                )
                .and_then(|data| client.serialize_packet(&CUpdateRecipes::new(&data)))
        } else {
            client.serialize_packet(&inputs.packet())
        };
        match packet {
            Ok(data) => client.try_enqueue_packet(data),
            Err(err) => {
                tracing::warn!("Failed to send Java recipe inputs: {err}");
                return false;
            }
        }
        if let Some(menu) = menu
            && menu.state.input_item.load(Relaxed) != Item::AIR.id
        {
            // StonecutterMenu.slotsChanged compares item types, ignoring components.
            // Clear client prediction before the full sync, even across equal carriers.
            let empty = ItemStackSerializer::from(ItemStack::EMPTY.clone());
            let clear = CSetContainerSlot::new(
                menu.sync_id() as i8,
                menu.get_behaviour().revision.load(Relaxed) as i32,
                0,
                &empty,
            );
            if let Ok(data) = client.serialize_packet(&clear) {
                client.try_enqueue_packet(data);
            }
        }
        true
    }
}
