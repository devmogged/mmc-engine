//! A real secondary click on an ordinary slot of the player's own inventory.
//! Unlike item-over-item trial callbacks, settlement runs once under the native player save.
use std::sync::{Arc, OnceLock, atomic::Ordering};

use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::{
    Inventory, native_menu::MenuSave, player::player_inventory::SelectionGuard,
    screen_handler::ScreenHandler,
};

use super::Player;

/// The two live vanilla participants and the already-held save/selection guards.
/// A handler must never reacquire the screen, cursor, or player save from inside this call.
pub struct SecondaryInventoryPress<'a, 'save, 'selection> {
    pub physical_slot: usize,
    pub clicked: &'a ItemStack,
    pub cursor: &'a mut ItemStack,
    pub save: &'a MenuSave<'save>,
    pub selection: &'a SelectionGuard<'selection>,
}

/// Result of the synchronous native proposal. The optional presentation effect
/// runs only after the inventory, cursor, save and screen guards have been released.
pub enum SecondaryInventoryOutcome {
    Pass,
    Handled,
    /// A recognized, unchanged refusal with actor feedback only.
    HandledWithEffect(Box<dyn FnOnce(&Player)>),
    Committed(Box<dyn FnOnce(&Player)>),
}

/// The cheap predicate examines the actual cursor and clicked stack, in that order.
pub struct SecondaryInventoryHook {
    pub interested: fn(&ItemStack, &ItemStack) -> bool,
    pub settle: fn(&Player, SecondaryInventoryPress<'_, '_, '_>) -> SecondaryInventoryOutcome,
}

static HOOK: OnceLock<SecondaryInventoryHook> = OnceLock::new();

pub fn install(hook: SecondaryInventoryHook) -> bool {
    HOOK.set(hook).is_ok()
}

fn inventory_slot(
    player: &Player,
    handler: &dyn ScreenHandler,
    menu_slot: usize,
) -> Option<(usize, ItemStack)> {
    // Player menu: 0 result; 1..4 crafting; 5..8 armour; 9..44 storage/hotbar.
    // The matching native backing pointer and its own slot index are authoritative.
    if !(9..=44).contains(&menu_slot) || handler.sync_id() != 0 || !handler.can_use(player) {
        return None;
    }
    let slot = handler.get_behaviour().slots.get(menu_slot)?;
    let real: Arc<dyn Inventory> = player.inventory.clone();
    let index = slot.get_index();
    if index >= 36 || slot.is_recipe_result() || !Arc::ptr_eq(&slot.get_inventory(), &real) {
        return None;
    }
    let stack = slot.get_cloned_stack();
    if stack.is_empty() || !slot.can_take_items(player) || !slot.can_insert(&stack) {
        return None;
    }
    Some((index, stack))
}

pub(super) fn handle(player: &Player, raw: i16, revision: i32) -> bool {
    let (Some(hook), Ok(raw)) = (HOOK.get(), usize::try_from(raw)) else {
        return false;
    };
    if player.is_creative() || player.is_spectator() || !player.living_entity.is_alive() {
        return false;
    }
    let base: Arc<std::sync::Mutex<dyn ScreenHandler>> = player.player_screen_handler.clone();
    let Some((index, clicked, cursor)) = (|| {
        let active = player.current_screen_handler.try_lock().ok()?.clone();
        if !Arc::ptr_eq(&base, &active) {
            return None;
        }
        let screen = active.try_lock().ok()?;
        let (index, clicked) = inventory_slot(player, &*screen, raw)?;
        let cursor = screen.get_behaviour().cursor_stack.try_lock().ok()?.clone();
        Some((index, clicked, cursor))
    })() else {
        return false;
    };
    if cursor.is_empty() || !(hook.interested)(&cursor, &clicked) {
        return false;
    }
    let Some(server) = player.world().server.upgrade() else {
        return true;
    };
    // Recognize using actual contents, even if its packet revision is old. Deferring a
    // recognized stale press to vanilla would let its predicted swap take effect.
    // Revalidate the original concrete screen, revision, slot and both stacks under the
    // transition lock. A registered proposal whose participants changed is never retried.
    let outcome = server
        .player_data_storage
        .with_checked_transfer_cursor(
            player,
            |active, handler| {
                Arc::ptr_eq(active, &base)
                    && !player.is_creative()
                    && !player.is_spectator()
                    && player.living_entity.is_alive()
                    && handler.get_behaviour().revision.load(Ordering::Relaxed) as i32 == revision
                    && inventory_slot(player, handler, raw)
                        .is_some_and(|(i, live)| i == index && live.are_equal(&clicked))
            },
            |save, live, selection| {
                if !live.are_equal(&cursor) {
                    return Some(SecondaryInventoryOutcome::Handled);
                }
                Some((hook.settle)(
                    player,
                    SecondaryInventoryPress {
                        physical_slot: index,
                        clicked: &clicked,
                        cursor: live,
                        save,
                        selection,
                    },
                ))
            },
        )
        .unwrap_or(SecondaryInventoryOutcome::Handled);
    let handled = !matches!(outcome, SecondaryInventoryOutcome::Pass);
    if handled {
        // Native clicks may already be predicted by the client. Send the actual result even on a
        // no-spend refusal; never hold the current-screen pointer while acquiring its screen.
        let active = player
            .current_screen_handler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if Arc::ptr_eq(&base, &active) {
            let actual = {
                let mut screen = base
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                screen.update_to_client();
                screen.get_behaviour().slots[raw].get_cloned_stack()
            };
            if !actual.are_equal(&clicked) {
                player.sync_screen_slot_equipment(raw, &actual);
            }
        }
    }
    if let SecondaryInventoryOutcome::Committed(after)
    | SecondaryInventoryOutcome::HandledWithEffect(after) = outcome
    {
        after(player);
    }
    handled
}
