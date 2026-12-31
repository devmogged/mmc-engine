//! Screen handler module.
//!
//! This module defines the core screen handler system for container UIs.
//! A screen handler manages the server-side state of a container interface,
//! handling slot layout, click processing, item transfer, and synchronization
//! with the client.
//!
//! # Core Components
//!
//! - [`ScreenHandler`] - The main trait for container screen handlers
//! - [`ScreenHandlerBehaviour`] - Shared state for all screen handlers
//! - [`InventoryPlayer`] - Interface for player interactions with containers
//! - [`ScreenProperty`] - Container UI properties (progress bars, etc.)
//!
//! # Screen Handler Lifecycle
//!
//! 1. Creation - Screen handler is created with slots and sync ID
//! 2. Opening - Player opens the container, sync handler attaches
//! 3. Interaction - Click packets are processed, items move between slots
//! 4. Closing - Container closes, cursor item is dropped/given to player
//!
//! # Slot Indexing
//!
//! Slots are indexed from 0 within each screen handler. Special values:
//! - `-1` - Cursor slot (held item)
//! - `-999` - Outside inventory (drop to world)

use crate::{
    container_click::MouseClick,
    player::player_inventory::PlayerInventory,
    slot::{NormalSlot, Slot},
    sync_handler::{SyncHandler, TrackedStack},
};
use crate::{
    inventory::{ComparableInventory, Inventory},
    window_property::PropertyDelegate,
};
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::{
    Enchantment,
    data_component_impl::{EquipmentSlot, EquipmentType, EquippableImpl},
    screen::WindowType,
    sound::Sound,
    statistic::StatisticCategory,
};
use pumpkin_protocol::{
    codec::item_stack_seralizer::OptionalItemStackHash,
    java::{
        client::play::{
            CSetContainerContent, CSetContainerProperty, CSetContainerSlot, CSetCursorItem,
            CSetPlayerInventory, CSetSelectedSlot,
        },
        server::play::SlotActionType,
    },
};
use pumpkin_util::text::TextComponent;

/// Offhand slot of the player screen handler
pub const OFF_HAND_SCREEN_SLOT: i32 = 45;

/// Equipment slot behind a player screen handler slot (armor 5-8, offhand 45)
#[must_use]
pub const fn player_screen_equipment_slot(screen_slot: usize) -> Option<EquipmentSlot> {
    match screen_slot {
        5 => Some(EquipmentSlot::HEAD),
        6 => Some(EquipmentSlot::CHEST),
        7 => Some(EquipmentSlot::LEGS),
        8 => Some(EquipmentSlot::FEET),
        45 => Some(EquipmentSlot::OFF_HAND),
        _ => None,
    }
}
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::{any::Any, collections::HashMap, sync::Arc};
use tracing::warn;

/// Slot index indicating a click outside the inventory.
const SLOT_INDEX_OUTSIDE: i32 = -999;

/// A tracked property for container UI elements.
///
/// Properties are used to synchronize UI state like furnace progress bars,
/// enchantment levels, and other visual indicators between server and client.
pub struct ScreenProperty {
    old_value: i32,
    index: u8,
    value: Arc<dyn PropertyDelegate>,
}

impl ScreenProperty {
    /// Creates a new screen property.
    ///
    /// # Arguments
    /// - `value` - The property delegate that holds the actual value
    /// - `index` - The property index for multi-value delegates
    pub fn new(value: Arc<dyn PropertyDelegate>, index: u8) -> Self {
        Self {
            old_value: value.get_property(i32::from(index)),
            index,
            value,
        }
    }

    /// Gets the current property value.
    #[must_use]
    pub fn get(&self) -> i32 {
        self.value.get_property(i32::from(self.index))
    }

    /// Sets the property value.
    pub fn set(&mut self, value: i32) {
        self.value.set_property(i32::from(self.index), value);
    }

    /// Checks if the value has changed since the last check.
    ///
    /// Updates the old value to the current value.
    pub fn has_changed(&mut self) -> bool {
        let value = self.get();
        let has_changed = !value.eq(&self.old_value);
        self.old_value = value;
        has_changed
    }
}

/// Interface for player interactions with containers.
///
/// This trait abstracts the player's ability to:
/// - Drop items into the world
/// - Receive inventory packets
/// - Change equipment
/// - Receive experience
///
/// Implementors are typically player entities that can open containers.
pub trait InventoryPlayer: Send + Sync {
    fn as_any(&self) -> &dyn std::any::Any;

    /// Reserve a complete persistent player snapshot before a native menu trial commits.
    fn prepare_menu_save(&self, _cursor: &ItemStack) -> Option<crate::native_menu::MenuSave<'_>> {
        None
    }

    /// Real persistent players must not fall back to an archive-only commit
    /// when the player checkpoint is unavailable.
    fn requires_durable_menu_checkpoint(&self) -> bool {
        false
    }
    /// Drops an item into the world.
    ///
    /// # Arguments
    /// - `item` - The item to drop
    /// - `retain_ownership` - If true, the player keeps ownership (for pickup delay)
    fn drop_item(&self, item: ItemStack, retain_ownership: bool);

    /// Drop the exact stack removed from a recipe result slot.
    fn drop_recipe_result(&self, item: ItemStack, retain_ownership: bool) {
        self.drop_item(item, retain_ownership);
    }

    /// The persistent menu already owns publication; record any local drop
    /// statistics without spawning another entity.
    fn record_durable_menu_drop(&self, _item: &ItemStack) {}

    /// Witness a successful live owned-slot commit, never a trial or cursor.
    fn record_committed_menu_inventory(
        &self,
        _before: &crate::native_menu::PlayerSnapshot,
        _after: &crate::native_menu::PlayerSnapshot,
    ) {
    }

    /// Gets the player's inventory.
    fn get_inventory(&self) -> Arc<PlayerInventory>;

    /// Checks if the player has infinite materials (creative mode).
    fn has_infinite_materials(&self) -> bool;

    /// Checks if the player is in creative mode.
    fn is_creative(&self) -> bool;

    /// Checks if the player is in spectator mode.
    fn is_spectator(&self) -> bool {
        false
    }

    /// Gets the player's experience level.
    fn experience_level(&self) -> i32;

    /// Adds or removes experience levels.
    fn add_experience_levels(&self, levels: i32);

    /// Gets the player's enchantment seed.
    fn enchantment_seed(&self) -> i32;

    /// Sets the player's enchantment seed.
    fn set_enchantment_seed(&self, seed: i32);

    /// Sends a full container content packet.
    fn enqueue_inventory_packet(
        &self,
        packet: &CSetContainerContent,
        window_type: Option<WindowType>,
    );

    /// Sends a single slot update packet.
    fn enqueue_slot_packet(
        &self,
        packet: &CSetContainerSlot,
        window_type: Option<WindowType>,
        total_slots: usize,
    );

    /// Sends a cursor item update packet.
    fn enqueue_cursor_packet(&self, packet: &CSetCursorItem);

    /// Sends a property update packet.
    fn enqueue_property_packet(
        &self,
        packet: &CSetContainerProperty,
        window_type: Option<WindowType>,
    );

    /// Sends a player inventory slot update.
    fn enqueue_slot_set_packet(&self, packet: &CSetPlayerInventory);

    /// Sends a selected slot update.
    fn enqueue_set_held_item_packet(&self, packet: &CSetSelectedSlot);

    /// Sends an equipment change packet.
    fn enqueue_equipment_change(&self, slot: &EquipmentSlot, stack: &ItemStack);

    /// Awards experience points to the player (used for furnace smelting, etc.)
    fn award_experience(&self, amount: i32);

    fn cooking_experience(&self, recipe: &str) -> Option<f32> {
        pumpkin_data::recipes::get_recipe_experience(recipe)
    }

    /// Checks the active cooking recipes for this player's world.
    fn can_cook(
        &self,
        item: &pumpkin_data::item::Item,
        kind: pumpkin_data::recipes::CookingRecipeKind,
    ) -> bool {
        pumpkin_data::recipes::get_cooking_recipe_with_ingredient(item, kind).is_some()
    }

    /// Increments a statistic for the player.
    fn increment_stat(&self, category: StatisticCategory, stat_id: i32, amount: i32);

    /// Plays a block sound at the open container position.
    fn play_block_sound(&self, sound: Sound, pitch: f32);

    /// Fires a prepare item enchant event. Returns true if cancelled.
    fn fire_prepare_item_enchant_event(
        &self,
        _item: &ItemStack,
        _level_requirements: &mut [i32; 3],
        _enchantment_id: &mut [i32; 3],
        _enchantment_level: &mut [i32; 3],
        _bookshelf_count: i32,
    ) -> bool {
        false
    }

    /// Fires an enchant item event. Returns true if cancelled.
    fn fire_enchant_item_event(
        &self,
        _item: &ItemStack,
        _option: i32,
        _exp_level_cost: i32,
        _enchantments_to_add: &mut Vec<(&'static Enchantment, i32)>,
    ) -> bool {
        false
    }

    /// Closes the player's current handled screen.
    fn close_screen_handler(&self) {}

    /// Performs anvil block damage and plays anvil sound events.
    fn use_anvil(&self, _damage_allowed: bool) {}

    /// Performs grindstone experience drop and plays grindstone sound events.
    fn use_grindstone(&self, _xp_amount: i32) {}

    /// Called when the player successfully enchants an item in an enchanting table.
    fn on_enchanted_item(&self, _levels: i32) {}

    /// Called when the player takes a crafted item from a crafting result slot.
    fn on_recipe_crafted(&self, _item: &ItemStack) {}

    /// Read-only permission check before a recipe result is removed.
    fn can_take_recipe_result(&self, _inputs: &[ItemStack], _result: &ItemStack) -> bool {
        true
    }

    /// Called when the player takes a brewed potion from a brewing stand potion slot.
    fn on_brewed_potion(&self, _stack: &ItemStack) {}

    fn game_time(&self) -> i64 {
        0
    }

    fn sync_container_world_event(&self, _event: pumpkin_data::world::WorldEvent) {}

    fn on_crafted_post_process(&self, _stack: &mut ItemStack) {}

    fn map_state(&self, _map_id: i32) -> Option<(bool, i8)> {
        None
    }
}

/// Gives a stack to the player or drops it if inventory is full.
///
/// Tries to insert the stack into the player's inventory first,
/// and drops it in the world if there's no room.
pub fn offer_or_drop_stack(player: &dyn InventoryPlayer, stack: ItemStack) {
    // TODO: Super weird disconnect logic in vanilla, investigate this later
    player.get_inventory().offer_or_drop_stack(stack, player);
}

/// A side effect of a click that can be deferred until its inventory change commits.
pub enum SlotClickEffect {
    Drop(ItemStack, bool),
    Equipment(EquipmentSlot, ItemStack),
    ItemAction(MenuAction),
}

impl SlotClickEffect {
    pub fn apply(self, player: &dyn InventoryPlayer) {
        match self {
            Self::Drop(stack, retain_ownership) => player.drop_item(stack, retain_ownership),
            Self::Equipment(slot, stack) => player.enqueue_equipment_change(&slot, &stack),
            Self::ItemAction(action) => action(player),
        }
    }
}

/// Exact conserved resource delta of a native craft.
///
/// The real matched ingredients are consumed and the actual result/remainders
/// are produced. Only the native `ResultSlot` emits these; a port never
/// supplies a recipe receipt.
#[derive(Clone)]
pub struct CraftReceipt {
    pub consumed: Vec<ItemStack>,
    pub produced: Vec<ItemStack>,
}

pub struct CraftReceipts {
    valid: bool,
    entries: Vec<CraftReceipt>,
}

impl Default for CraftReceipts {
    fn default() -> Self {
        Self {
            valid: true,
            entries: Vec::new(),
        }
    }
}

impl CraftReceipts {
    #[must_use]
    pub fn checked(&self) -> Option<&[CraftReceipt]> {
        self.valid.then_some(self.entries.as_slice())
    }

    fn record(&mut self, receipt: CraftReceipt, exact_result: bool) {
        if self.entries.len() >= 128
            || !exact_result
            || receipt.consumed.is_empty()
            || receipt.produced.is_empty()
        {
            self.valid = false;
        } else {
            self.entries.push(receipt);
        }
    }
}

/// Gives the vanilla click handler either the live inventory or a trial inventory.
pub enum SlotClickEffects<'a> {
    Immediate,
    Staged {
        inventory: &'a Arc<PlayerInventory>,
        effects: &'a mut Vec<SlotClickEffect>,
    },
    /// A private actual player crafting trial. The recipient must validate
    /// the native receipts with the complete grid/player/cursor/cargo images.
    StagedCrafting {
        inventory: &'a Arc<PlayerInventory>,
        effects: &'a mut Vec<SlotClickEffect>,
        crafts: &'a mut CraftReceipts,
    },
}

impl SlotClickEffects<'_> {
    pub(crate) fn inventory(&self, player: &dyn InventoryPlayer) -> Arc<PlayerInventory> {
        match self {
            Self::Immediate => player.get_inventory(),
            Self::Staged { inventory, .. } | Self::StagedCrafting { inventory, .. } => {
                Arc::clone(inventory)
            }
        }
    }

    pub(crate) fn drop_item(
        &mut self,
        player: &dyn InventoryPlayer,
        stack: ItemStack,
        retain: bool,
    ) {
        match self {
            Self::Immediate => player.drop_item(stack, retain),
            Self::Staged { effects, .. } | Self::StagedCrafting { effects, .. } => {
                effects.push(SlotClickEffect::Drop(stack, retain));
            }
        }
    }

    fn drop_taken_item(
        &mut self,
        player: &dyn InventoryPlayer,
        slot: &dyn crate::slot::Slot,
        stack: ItemStack,
    ) {
        if matches!(self, Self::Immediate) && slot.is_recipe_result() {
            player.drop_recipe_result(stack, true);
        } else {
            self.drop_item(player, stack, true);
        }
    }

    pub(crate) fn equipment(
        &mut self,
        player: &dyn InventoryPlayer,
        slot: &EquipmentSlot,
        stack: &ItemStack,
    ) {
        match self {
            Self::Immediate => player.enqueue_equipment_change(slot, stack),
            Self::Staged { effects, .. } | Self::StagedCrafting { effects, .. } => {
                effects.push(SlotClickEffect::Equipment(slot.clone(), stack.clone()));
            }
        }
    }
}

impl SlotClickEffects<'_> {
    pub(crate) const fn is_staged(&self) -> bool {
        matches!(self, Self::Staged { .. } | Self::StagedCrafting { .. })
    }

    pub(crate) fn record_craft(&mut self, receipt: CraftReceipt, exact_result: bool) {
        if let Self::StagedCrafting { crafts, .. } = self {
            crafts.record(receipt, exact_result);
        }
    }

    /// Craft statistics and actual result notification follow the successful
    /// native proposal, not a shadow-grid mutation that may later refuse.
    pub(crate) fn recipe_taken(&mut self, player: &dyn InventoryPlayer, stack: &ItemStack) {
        let grant = |player: &dyn InventoryPlayer, stack: &ItemStack| {
            player.increment_stat(
                StatisticCategory::Crafted,
                i32::from(stack.item.id),
                i32::from(stack.item_count),
            );
            player.on_recipe_crafted(stack);
        };
        match self {
            Self::Immediate => grant(player, stack),
            Self::Staged { effects, .. } | Self::StagedCrafting { effects, .. } => {
                let stack = stack.clone();
                effects.push(SlotClickEffect::ItemAction(Arc::new(move |player| {
                    grant(player, &stack);
                })));
            }
        }
    }
}

pub type MenuAction = Arc<dyn Fn(&dyn InventoryPlayer) + Send + Sync>;

/// A replacement pair for one normal click. Feedback runs only after the menu commits.
pub struct StackInteraction {
    pub cursor: ItemStack,
    pub slot: ItemStack,
    pub after_commit: Option<MenuAction>,
}

impl StackInteraction {
    fn fits(&self, slot: &dyn Slot) -> bool {
        (self.cursor.is_empty() || self.cursor.item_count <= self.cursor.get_max_stack_size())
            && (self.slot.is_empty()
                || (slot.can_insert(&self.slot)
                    && self.slot.item_count <= slot.get_max_item_count_for_stack(&self.slot)))
    }
}

/// Inspect the cursor and clicked slot, in that order. Return None for vanilla handling.
pub type StackInteractionHook = fn(&ItemStack, &ItemStack, &MouseClick) -> Option<StackInteraction>;
static STACK_INTERACTION: OnceLock<StackInteractionHook> = OnceLock::new();

pub fn install_stack_interaction(hook: StackInteractionHook) {
    let _ = STACK_INTERACTION.set(hook);
}

// Additive: old item hooks remain loadable; only the opt-in hook sees the actor.
pub type PlayerStackInteractionHook =
    fn(&dyn InventoryPlayer, &ItemStack, &ItemStack, &MouseClick) -> Option<StackInteraction>;
static PLAYER_STACK_INTERACTION: OnceLock<PlayerStackInteractionHook> = OnceLock::new();

pub fn install_player_stack_interaction(hook: PlayerStackInteractionHook) {
    let _ = PLAYER_STACK_INTERACTION.set(hook);
}

fn stack_interaction(
    player: &dyn InventoryPlayer,
    cursor: &ItemStack,
    slot: &ItemStack,
    button: &MouseClick,
) -> Option<StackInteraction> {
    PLAYER_STACK_INTERACTION
        .get()
        .and_then(|hook| hook(player, cursor, slot, button))
        .or_else(|| {
            STACK_INTERACTION
                .get()
                .and_then(|hook| hook(cursor, slot, button))
        })
}

#[test]
fn stack_interactions_check_both_outputs_and_the_destination_slot() {
    use crate::{SimpleInventory, slot::ArmorSlot};
    use pumpkin_data::item::Item;

    let inventory = Arc::new(SimpleInventory::new(1));
    let normal = NormalSlot::new(inventory.clone(), 0);
    let head = ArmorSlot::new(inventory, 0, EquipmentSlot::HEAD);
    let mut change = StackInteraction {
        cursor: ItemStack::new(1, &Item::DIAMOND_PICKAXE),
        slot: ItemStack::new(64, &Item::WHEAT_SEEDS),
        after_commit: None,
    };
    assert!(change.fits(&normal));
    assert!(!change.fits(&head));
    change.slot.item_count = 65;
    assert!(!change.fits(&normal));
    change.slot = ItemStack::EMPTY.clone();
    change.cursor.item_count = 2;
    assert!(!change.fits(&normal));
}

/// Exact server-side native gesture preimage before blocking inventory listeners.
///
/// A paid worn view may not substitute a changed physical item, cursor, result,
/// grid, or cargo after those listeners return. This is not a client-provided
/// stack image or an additional public port API.
pub struct WornClickBefore {
    pub player: crate::native_menu::PlayerSnapshot,
    pub grid: Vec<ItemStack>,
    pub cargo: Vec<ItemStack>,
    pub cursor: ItemStack,
    pub preview: ItemStack,
    pub revision: i32,
    pub recipe_revision: u64,
    pub epoch: u64,
}

/// Exact owner-side pre-listener image for an ordinary cursor return. A client
/// state ID is carried only as a match to the native revision, never as a
/// proposed item image.
pub struct PlayerReturnBefore {
    pub screen_slot: i32,
    pub inventory_slot: usize,
    pub revision: i32,
    pub player: crate::native_menu::PlayerSnapshot,
    pub cursor: ItemStack,
}

/// The opt-in stale-presentation return is either an unchanged ordinary
/// click path, a checked payment, or a refusal without client hash admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerReturnClick {
    Ordinary,
    Committed,
    Refused,
}

/// An opaque, owner-local lease. Its lifetime protects an exact current
/// native view through the already staged player-only durable commit.
pub trait PlayerReturnCommitLease {}

/// The native packet handler lends this one-use fence only for its actual
/// pre-listener return image. Acquisition must not wait with a screen locked.
pub trait PlayerReturnCommitFence {
    fn try_enter(&mut self) -> Option<Box<dyn PlayerReturnCommitLease + '_>>;
}

/// Native `RecipeBook` placement quote for a negotiated private inventory.
///
/// Ordinary placement still uses the existing native planner. An extension
/// must settle the exact ordered input and player before/after images instead
/// of allowing a shadow-grid write.
pub struct WornRecipeBookPlan<'a> {
    pub player_before: &'a [ItemStack],
    pub grid_before: &'a [ItemStack],
    pub placement: Option<crate::crafting::recipe_placement::Placement>,
    pub recipe_id: Option<&'a str>,
    pub revision: Option<u64>,
}

/// The main trait for container screen handlers.
///
/// Screen handlers manage the server-side state of container UIs like chests,
/// furnaces, crafting tables, etc. They handle:
/// - Slot layout and management
/// - Click processing
/// - Item transfer logic (shift-click)
/// - Client synchronization
///
/// # Implementation
///
/// Implementors must provide:
/// - [`get_behaviour`](ScreenHandler::get_behaviour) and [`get_behaviour_mut`](ScreenHandler::get_behaviour_mut)
/// - [`quick_move`](ScreenHandler::quick_move) for shift-click behavior
/// - [`as_any`](ScreenHandler::as_any) for downcasting
// ScreenHandler.java
// TODO: Fully implement this
pub trait ScreenHandler: Send + Sync {
    // --- Synchronous Methods ---

    /// Gets the window type for this screen handler.
    fn window_type(&self) -> Option<WindowType> {
        self.get_behaviour().window_type
    }

    /// Returns this screen handler as an Any reference.
    fn as_any(&self) -> &dyn Any;

    /// Returns this screen handler as a mutable Any reference.
    fn as_any_mut(&mut self) -> &mut dyn Any;

    /// Take an action scheduled by the click, to run after releasing the screen lock.
    fn take_slot_action(&mut self) -> Option<MenuAction> {
        None
    }

    /// Gets the sync ID for this screen handler.
    fn sync_id(&self) -> u8 {
        self.get_behaviour().sync_id
    }

    /// Only the actual acknowledged private player extension carries
    /// this unique connection/view token. Ordinary screens are not tagged.
    fn worn_cargo_session_token(&self) -> Option<[u8; 16]> {
        None
    }

    /// Capture the actual negotiated private player's complete gesture
    /// before real blocking inventory listeners. Ordinary screens retain
    /// their existing Java click semantics.
    fn worn_click_before(
        &self,
        _player: &dyn InventoryPlayer,
        _revision: i32,
    ) -> Option<WornClickBefore> {
        None
    }

    /// Settle exactly the one pre-event native gesture. Refused gestures
    /// must not install client-predicted slot hashes as authoritative state.
    fn on_worn_slot_click(
        &mut self,
        _slot: i32,
        _button: i32,
        _action: SlotActionType,
        _player: &dyn InventoryPlayer,
        _before: &WornClickBefore,
    ) -> bool {
        false
    }

    /// Observe a narrow ordinary player return before blocking click listeners.
    /// Ordinary handlers do not opt in.
    fn player_return_before(
        &self,
        _slot: i32,
        _button: i32,
        _action: &SlotActionType,
        _player: &dyn InventoryPlayer,
        _revision: i32,
    ) -> Option<PlayerReturnBefore> {
        None
    }

    /// The native owner has checked the actual packet revision again, and
    /// lends the same active-view fence to this single gesture.
    fn on_player_return_slot_click(
        &mut self,
        slot: i32,
        button: i32,
        action: SlotActionType,
        player: &dyn InventoryPlayer,
        _before: &PlayerReturnBefore,
        _fence: &mut dyn PlayerReturnCommitFence,
    ) -> PlayerReturnClick {
        self.on_slot_click(slot, button, action, player);
        PlayerReturnClick::Ordinary
    }

    /// Mark an opt-in view retired before an actual close can publish or settle.
    /// Existing ordinary and negotiated handlers retain their close behavior.
    fn begin_ordinary_close(&mut self) {}

    fn player_return_unretired(&self) -> bool {
        false
    }

    /// Settle only an actual native recipe-book quote while this screen is
    /// current and locked. Ordinary screens do not implement this path.
    fn settle_worn_recipe_book(
        &mut self,
        _player: &dyn InventoryPlayer,
        _plan: WornRecipeBookPlan<'_>,
    ) -> bool {
        false
    }

    /// Checks if the player can use this container.
    fn can_use(&self, _player: &dyn InventoryPlayer) -> bool {
        true
    }

    /// Gets a reference to the screen handler behaviour.
    fn get_behaviour(&self) -> &ScreenHandlerBehaviour;

    /// Gets a mutable reference to the screen handler behaviour.
    fn get_behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour;

    /// Adds a slot to this screen handler.
    ///
    /// Assigns an ID and sets up tracking for the slot.
    fn add_slot(&mut self, slot: Arc<dyn Slot>) -> Arc<dyn Slot> {
        let behaviour = self.get_behaviour_mut();
        slot.set_id(behaviour.slots.len());
        behaviour.slots.push(slot.clone());
        behaviour.tracked_stacks.push(ItemStack::EMPTY.clone());
        behaviour.previous_tracked_stacks.push(TrackedStack::EMPTY);

        slot
    }

    /// Adds hotbar slots (0-8) from the player inventory.
    fn add_player_hotbar_slots(&mut self, player_inventory: &Arc<dyn Inventory>) {
        for i in 0..9 {
            self.add_slot(Arc::new(NormalSlot::new(player_inventory.clone(), i)));
        }
    }

    /// Adds main inventory slots (9-35) from the player inventory.
    fn add_player_inventory_slots(&mut self, player_inventory: &Arc<dyn Inventory>) {
        for i in 0..3 {
            for j in 0..9 {
                self.add_slot(Arc::new(NormalSlot::new(
                    player_inventory.clone(),
                    j + (i + 1) * 9,
                )));
            }
        }
    }

    /// Adds all player inventory slots (main + hotbar).
    fn add_player_slots(&mut self, player_inventory: &Arc<dyn Inventory>) {
        self.add_player_inventory_slots(player_inventory);
        self.add_player_hotbar_slots(player_inventory);
    }

    /// Records a received hash for a slot (for sync tracking).
    fn set_received_hash(&mut self, slot: usize, hash: OptionalItemStackHash) {
        let behaviour = self.get_behaviour_mut();
        if slot < behaviour.previous_tracked_stacks.len() {
            behaviour.previous_tracked_stacks[slot].set_received_hash(hash);
        } else {
            warn!(
                "Incorrect slot index: {} available slots: {}",
                slot,
                behaviour.previous_tracked_stacks.len()
            );
        }
    }

    /// Records a received stack for a slot (for sync tracking).
    fn set_received_stack(&mut self, slot: usize, stack: ItemStack) {
        let behaviour = self.get_behaviour_mut();
        behaviour.previous_tracked_stacks[slot].set_received_stack(stack);
    }

    /// Records a received cursor hash (for sync tracking).
    fn set_received_cursor_hash(&mut self, hash: OptionalItemStackHash) {
        let behaviour = self.get_behaviour_mut();
        behaviour.previous_cursor_stack.set_received_hash(hash);
    }

    /// Adds a property to track.
    fn add_property(&mut self, property: ScreenProperty) {
        let behaviour = self.get_behaviour_mut();
        behaviour.properties.push(property);
        behaviour.tracked_property_values.push(0);
    }

    /// Adds multiple properties to track.
    fn add_properties(&mut self, properties: Vec<ScreenProperty>) {
        for property in properties {
            self.add_property(property);
        }
    }

    /// Called when the container is closed by the player.
    ///
    /// Default implementation drops the cursor item.
    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        self.default_on_closed(player);
    }

    /// Default close behavior - drops the cursor item.
    fn default_on_closed(&mut self, player: &dyn InventoryPlayer) {
        let behaviour = self.get_behaviour_mut();

        let mut cursor_stack_lock = behaviour
            .cursor_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if !cursor_stack_lock.is_empty() {
            offer_or_drop_stack(player, cursor_stack_lock.clone());
            *cursor_stack_lock = ItemStack::EMPTY.clone();
        }
    }

    /// Drops all items from an inventory into the world.
    fn drop_inventory(&self, player: &dyn InventoryPlayer, inventory: Arc<dyn Inventory>) {
        for i in 0..inventory.size() {
            offer_or_drop_stack(player, inventory.remove_stack(i));
        }
    }

    /// Copies tracked slot state from another screen handler.
    ///
    /// Used when reopening a container to restore previous state.
    fn copy_shared_slots(&mut self, other: Arc<Mutex<dyn ScreenHandler>>) {
        let mut table: HashMap<ComparableInventory, HashMap<usize, usize>> = HashMap::new();
        let other_binding = other
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let other_behaviour = other_binding.get_behaviour();

        for (i, other_slot) in other_behaviour.slots.iter().enumerate() {
            let mut hash_map = HashMap::new();
            hash_map.insert(other_slot.get_index(), i);
            table.insert(
                ComparableInventory(other_slot.get_inventory().clone()),
                hash_map,
            );
        }

        for i in 0..self.get_behaviour().slots.len() {
            let slot = self.get_behaviour().slots[i].clone();
            let inventory = slot.get_inventory();
            let index = slot.get_index();

            if let Some(hash_map) = table.get(&ComparableInventory(inventory.clone()))
                && let Some(other_index) = hash_map.get(&index)
            {
                self.get_behaviour_mut().tracked_stacks[i] =
                    other_behaviour.tracked_stacks[*other_index].clone();
                self.get_behaviour_mut().previous_tracked_stacks[i] =
                    other_behaviour.previous_tracked_stacks[*other_index].clone();
            }
        }
    }

    /// Synchronizes the full state to the client.
    ///
    /// Captures current slot states and sends a full update packet.
    fn sync_state(&mut self) {
        let behaviour = self.get_behaviour_mut();
        let mut previous_tracked_stacks = Vec::new();

        for i in 0..behaviour.slots.len() {
            let stack = behaviour.slots[i].get_cloned_stack();
            previous_tracked_stacks.push(stack.clone());
            behaviour.previous_tracked_stacks[i].set_received_stack(stack);
        }

        let cursor_stack = behaviour
            .cursor_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        behaviour
            .previous_cursor_stack
            .set_received_stack(cursor_stack.clone());

        for i in 0..behaviour.properties.len() {
            let property_val = behaviour.properties[i].get();
            behaviour.tracked_property_values[i] = property_val;
        }

        let next_revision = behaviour.next_revision();

        if let Some(sync_handler) = behaviour.sync_handler.as_ref() {
            sync_handler.update_state(
                behaviour,
                &previous_tracked_stacks,
                &cursor_stack,
                &behaviour.tracked_property_values,
                next_revision,
            );
        }
    }

    /// Adds a listener for slot and property changes.
    fn add_listener(&mut self, listener: Arc<dyn ScreenHandlerListener>) {
        // Dimension transfer reuses the physical player menu and its same native listener.
        let listeners = &mut self.get_behaviour_mut().listeners;
        if !listeners
            .iter()
            .any(|existing| Arc::ptr_eq(existing, &listener))
        {
            listeners.push(listener);
            self.send_content_updates();
        }
    }

    /// Attaches a sync handler and performs initial sync.
    fn update_sync_handler(&mut self, sync_handler: Arc<SyncHandler>) {
        let behaviour = self.get_behaviour_mut();
        behaviour.sync_handler = Some(sync_handler);
        self.sync_state();
    }

    /// Sends all updates to the client.
    ///
    /// Updates tracked slots and properties.
    fn update_to_client(&mut self) {
        let mut changed = Vec::new();
        for i in 0..self.get_behaviour().slots.len() {
            let slot = self.get_behaviour().slots[i].clone();
            if self.update_tracked_slot(i, slot.get_cloned_stack()) {
                changed.push(i);
            }
        }
        self.notify_changed_slots(&changed);

        let behaviour = self.get_behaviour_mut();
        let mut prop_vec = vec![];
        for (idx, prop) in behaviour.properties.iter_mut().enumerate() {
            let value = prop.get();
            if prop.has_changed() {
                prop_vec.push((idx, value));
            }
        }

        for (idx, value) in prop_vec {
            self.update_tracked_properties(idx as i32, value);
            self.check_property_updates(idx as i32, value);
        }

        self.sync_state();
    }

    /// Updates a tracked property value.
    fn update_tracked_properties(&mut self, idx: i32, value: i32) {
        let behaviour = self.get_behaviour_mut();
        if idx <= behaviour.tracked_property_values.len() as i32 {
            behaviour.tracked_property_values[idx as usize] = value;
            for listener in &behaviour.listeners {
                listener.on_property_update(behaviour, idx as u8, value);
            }
        }
    }

    /// Checks if a property needs to be synced to the client.
    fn check_property_updates(&mut self, idx: i32, value: i32) {
        let behaviour = self.get_behaviour_mut();
        if !behaviour.disable_sync
            && let Some(old_value) = behaviour.tracked_property_values.get(idx as usize)
        {
            let old_value = *old_value;
            if old_value != value {
                behaviour
                    .tracked_property_values
                    .insert(idx as usize, value);
                if let Some(ref sync_handler) = behaviour.sync_handler {
                    sync_handler.update_property(behaviour, idx, value);
                }
            }
        }
    }

    /// Updates the tracked state of a slot.
    fn update_tracked_slot(&mut self, slot: usize, stack: ItemStack) -> bool {
        let behaviour = self.get_behaviour_mut();
        let other_stack = &behaviour.tracked_stacks[slot];
        if !other_stack.are_equal(&stack) {
            behaviour.tracked_stacks[slot] = stack.clone();

            for listener in &behaviour.listeners {
                listener.on_slot_update(behaviour, slot as u8, stack.clone());
            }
            return true;
        }
        false
    }

    fn notify_changed_slots(&self, changed: &[usize]) {
        if !changed.is_empty() {
            let behaviour = self.get_behaviour();
            for listener in &behaviour.listeners {
                listener.on_slots_changed(behaviour, changed);
            }
        }
    }

    /// Checks if a slot needs to be synced to the client.
    fn check_slot_updates(&mut self, slot: usize, stack: ItemStack) {
        let behaviour = self.get_behaviour_mut();
        if !behaviour.disable_sync {
            let prev_stack = &mut behaviour.previous_tracked_stacks[slot];

            if !prev_stack.is_in_sync(&stack) {
                prev_stack.set_received_stack(stack.clone());
                let next_revision = behaviour.next_revision();
                if let Some(sync_handler) = behaviour.sync_handler.as_ref() {
                    sync_handler.update_slot(behaviour, slot, &stack, next_revision);
                }
            }
        }
    }

    /// Checks if the cursor stack needs to be synced.
    fn check_cursor_stack_updates(&mut self) {
        let behaviour = self.get_behaviour_mut();
        if !behaviour.disable_sync && !behaviour.cursor_sync_suspended {
            let cursor_stack = behaviour
                .cursor_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !behaviour.previous_cursor_stack.is_in_sync(&cursor_stack) {
                behaviour
                    .previous_cursor_stack
                    .set_received_stack(cursor_stack.clone());
                if let Some(sync_handler) = behaviour.sync_handler.as_ref() {
                    sync_handler.update_cursor_stack(&cursor_stack);
                }
            }
        }
    }

    /// Sends all content updates to listeners and sync handler.
    fn send_content_updates(&mut self) {
        let slots_len = self.get_behaviour().slots.len();
        let mut changed = Vec::new();

        for i in 0..slots_len {
            let slot = self.get_behaviour().slots[i].clone();
            let stack = slot.get_cloned_stack();

            if self.update_tracked_slot(i, stack.clone()) {
                changed.push(i);
            }
            self.check_slot_updates(i, stack);
        }
        self.notify_changed_slots(&changed);

        self.check_cursor_stack_updates();

        let behaviour = self.get_behaviour_mut();
        let mut prop_vec = vec![];
        for (idx, prop) in behaviour.properties.iter_mut().enumerate() {
            let value = prop.get();
            if prop.has_changed() {
                prop_vec.push((idx, value));
            }
        }

        for (idx, value) in prop_vec {
            self.update_tracked_properties(idx as i32, value);
            self.check_property_updates(idx as i32, value);
        }
    }

    /// Checks if a slot index is valid.
    fn is_slot_valid(&self, slot: i32) -> bool {
        slot == -1 || slot == -999 || slot < self.get_behaviour().slots.len() as i32
    }

    /// Disables synchronization (for batch operations).
    fn disable_sync(&mut self) {
        let behaviour = self.get_behaviour_mut();
        behaviour.disable_sync = true;
    }

    /// Re-enables synchronization.
    fn enable_sync(&mut self) {
        let behaviour = self.get_behaviour_mut();
        behaviour.disable_sync = false;
    }

    /// Gets the screen handler slot index for an inventory slot.
    fn get_slot_index(&self, inventory: &Arc<dyn Inventory>, slot: usize) -> Option<usize> {
        (0..self.get_behaviour().slots.len()).find(|&i| {
            Arc::ptr_eq(&self.get_behaviour().slots[i].get_inventory(), inventory)
                && self.get_behaviour().slots[i].get_index() == slot
        })
    }

    /// Performs a quick move (shift-click) from a slot.
    ///
    /// Must be implemented by concrete screen handlers to define
    /// where items go when shift-clicked from specific slots.
    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack;

    /// A transactional player menu can defer native crafting/equipment/drop
    /// effects. Existing ordinary handlers retain their established behavior.
    fn quick_move_with_effects(
        &mut self,
        player: &dyn InventoryPlayer,
        slot_index: i32,
        _effects: &mut SlotClickEffects<'_>,
    ) -> ItemStack {
        self.quick_move(player, slot_index)
    }

    /// An appended owner-backed player trial must never accept an ordinary
    /// unjournaled immediate click.
    fn allows_immediate_slot_click(&self) -> bool {
        true
    }

    /// An explicitly tracked, journaled owner-backed player menu may expose
    /// its actual ordered live crafting grid for ordinary player-file recovery.
    /// The shadow trial alone never advertises this persistent owner.
    fn journaled_player_grid(&self) -> Option<Vec<ItemStack>> {
        None
    }

    /// A closing, explicitly tracked owner screen may move unpaid-for-return
    /// grid ingredients to the existing native recovery buffer when durable
    /// settlement was refused. Never include a cargo shadow or result preview.
    fn take_unsettled_journaled_grid(&mut self) -> Option<Vec<ItemStack>> {
        None
    }

    /// Handles a button click event (e.g., enchantment selection, beacon effects).
    fn on_button_click(&mut self, _player: &dyn InventoryPlayer, _button_id: i32) -> bool {
        false
    }

    /// Inserts an item into a range of slots.
    ///
    /// First tries to stack with existing items, then fills empty slots.
    fn insert_item(
        &mut self,
        stack: &mut ItemStack,
        start_index: i32,
        end_index: i32,
        from_last: bool,
    ) -> bool {
        let mut success = false;
        let mut current_index = if from_last {
            end_index - 1
        } else {
            start_index
        };

        if stack.is_stackable() {
            while !stack.is_empty()
                && (if from_last {
                    current_index >= start_index
                } else {
                    current_index < end_index
                })
            {
                let slot = self.get_behaviour().slots[current_index as usize].clone();
                let mut slot_stack = slot.get_stack();

                if self.get_behaviour().can_put_in_slot(current_index as usize)
                    && !slot_stack.is_empty()
                    && slot_stack.are_items_and_components_equal(stack)
                    && slot.can_insert(stack)
                {
                    let combined_count = slot_stack.item_count + stack.item_count;
                    let max_slot_count = slot.get_max_item_count_for_stack(&slot_stack);
                    if combined_count <= max_slot_count {
                        stack.set_count(0);
                        slot_stack.set_count(combined_count);
                        slot.set_stack(slot_stack);
                        success = true;
                    } else if slot_stack.item_count < max_slot_count {
                        stack.decrement(max_slot_count - slot_stack.item_count);
                        slot_stack.set_count(max_slot_count);
                        slot.set_stack(slot_stack);
                        success = true;
                    }
                }

                if from_last {
                    current_index -= 1;
                } else {
                    current_index += 1;
                }
            }
        }

        if !stack.is_empty() {
            if from_last {
                current_index = end_index - 1;
            } else {
                current_index = start_index;
            }

            while if from_last {
                current_index >= start_index
            } else {
                current_index < end_index
            } {
                let slot = self.get_behaviour().slots[current_index as usize].clone();
                let slot_stack = slot.get_stack();

                if self.get_behaviour().can_put_in_slot(current_index as usize)
                    && slot_stack.is_empty()
                    && slot.can_insert(stack)
                {
                    let max_count = slot.get_max_item_count_for_stack(stack);
                    slot.set_stack(stack.split(max_count.min(stack.item_count)));
                    slot.mark_dirty();
                    success = true;
                    break;
                }

                if from_last {
                    current_index -= 1;
                } else {
                    current_index += 1;
                }
            }
        }

        success
    }

    /// Toggles the selected item index on a bundle in `slot_index` (`AbstractContainerMenu.setSelectedBundleItemIndex`).
    fn set_selected_bundle_item_index(&mut self, slot_index: i32, selected_item_index: i32) {
        let Ok(slot_index) = usize::try_from(slot_index) else {
            return;
        };
        let slots = &self.get_behaviour().slots;
        if slot_index >= slots.len() {
            return;
        }
        let slot = slots[slot_index].clone();
        let mut stack = slot.get_stack();
        if stack
            .get_data_component::<pumpkin_data::data_component_impl::BundleContentsImpl>()
            .is_none()
        {
            return;
        }
        if let Some(bundle) =
            stack.get_data_component_mut::<pumpkin_data::data_component_impl::BundleContentsImpl>()
        {
            bundle.toggle_selected_item(selected_item_index);
            slot.get_inventory().set_stack(slot.get_index(), stack);
        }
    }

    /// Handles a slot click event.
    ///
    /// Override for custom click handling. Return true to prevent default handling.
    fn handle_slot_click(
        &self,
        _player: &dyn InventoryPlayer,
        _click_type: MouseClick,
        _slot: Arc<dyn Slot>,
        _slot_stack: ItemStack,
        _cursor_stack: ItemStack,
    ) -> bool {
        // TODO: required for bundle in the future
        false
    }

    /// Cancels any client-side changes and resynchronizes the state.
    fn cancel(&mut self) {
        self.sync_state();
    }

    /// Public entry point for slot click handling.
    fn on_slot_click(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        self.internal_on_slot_click(slot_index, button, action_type, player);
    }

    /// Internal slot click handling implementation.
    ///
    /// Handles all click types: pickup, quick move, swap, throw, drag, clone.
    fn internal_on_slot_click(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        self.on_slot_click_with_effects(
            slot_index,
            button,
            action_type,
            player,
            &mut SlotClickEffects::Immediate,
        );
    }

    #[expect(clippy::too_many_lines)]
    fn on_slot_click_with_effects(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: SlotActionType,
        player: &dyn InventoryPlayer,
        effects: &mut SlotClickEffects<'_>,
    ) {
        if !effects.is_staged() && !self.allows_immediate_slot_click() {
            return;
        }
        if action_type == SlotActionType::PickupAll && button == 0 {
            let behavior = self.get_behaviour_mut();
            let mut cursor_stack = behavior
                .cursor_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut to_pick_up = cursor_stack.get_max_stack_size() - cursor_stack.item_count;

            for (index, slot) in behavior.slots.iter().enumerate() {
                if to_pick_up == 0 {
                    break;
                }

                let item_stack = slot.get_cloned_stack();
                if !item_stack.are_items_and_components_equal(&cursor_stack) {
                    continue;
                }

                if !behavior.can_grab_from_slot(index) || !slot.allow_modification(player) {
                    continue;
                }

                let taken_stack = slot.safe_take_with_effects(
                    item_stack.item_count.min(to_pick_up),
                    cursor_stack.get_max_stack_size() - cursor_stack.item_count,
                    player,
                    effects,
                );
                to_pick_up -= taken_stack.item_count;
                cursor_stack.increment(taken_stack.item_count);
            }
        } else if action_type == SlotActionType::QuickCraft {
            let drag_type = button & 3;
            let drag_button = (button >> 2) & 3;
            let behaviour = self.get_behaviour_mut();
            if drag_type == 0 {
                behaviour.drag_slots.clear();
            } else if drag_type == 1 {
                if slot_index < 0 {
                    warn!("Invalid slot index for drag action: {slot_index}. Must be >= 0");
                    return;
                }
                let cursor_stack = behaviour
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);

                let slot = &behaviour.slots[slot_index as usize];
                let stack = slot.get_stack();
                if behaviour.can_put_in_slot(slot_index as usize)
                    && !cursor_stack.is_empty()
                    && slot.can_insert(&cursor_stack)
                    && (stack.are_items_and_components_equal(&cursor_stack) || stack.is_empty())
                    && slot.get_max_item_count_for_stack(&cursor_stack) > stack.item_count
                {
                    behaviour.drag_slots.push(slot_index as u32);
                }
            } else if drag_type == 2 && !behaviour.drag_slots.is_empty() {
                // process drag end
                if behaviour.drag_slots.len() == 1 {
                    let slot = behaviour.drag_slots[0] as i32;
                    behaviour.drag_slots.clear();
                    self.on_slot_click_with_effects(
                        slot,
                        drag_button,
                        SlotActionType::Pickup,
                        player,
                        effects,
                    );

                    return;
                }
                if drag_button == 2 && !player.has_infinite_materials() {
                    return; // Only creative
                }

                let mut cursor_stack = behaviour
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let initial_count = cursor_stack.item_count;
                let slots_count = behaviour.drag_slots.len();
                for slot_index in &behaviour.drag_slots {
                    let Some(slot) = behaviour.slots.get(*slot_index as usize).cloned() else {
                        continue;
                    };
                    let stack = slot.get_stack();

                    if behaviour.can_put_in_slot(*slot_index as usize)
                        && (stack.are_items_and_components_equal(&cursor_stack) || stack.is_empty())
                        && slot.can_insert(&cursor_stack)
                    {
                        let mut inserting_count = match drag_button {
                            0 => (initial_count as usize)
                                .checked_div(slots_count)
                                .map_or(0, |c| c as u8),
                            1 => 1,
                            2 => {
                                cursor_stack.item_count = cursor_stack.get_max_stack_size();
                                cursor_stack.item_count
                            }
                            _ => 0,
                        };
                        inserting_count = inserting_count
                            .min(
                                slot.get_max_item_count_for_stack(&cursor_stack)
                                    .saturating_sub(stack.item_count),
                            )
                            .min(cursor_stack.item_count);
                        if inserting_count > 0 {
                            let mut new_stack = stack;
                            if new_stack.is_empty() {
                                new_stack = cursor_stack.copy_with_count(0);
                            }
                            new_stack.increment(inserting_count);
                            slot.set_stack(new_stack);
                            if drag_button != 2 {
                                cursor_stack.decrement(inserting_count);
                            }
                            if cursor_stack.is_empty() {
                                *cursor_stack = ItemStack::EMPTY.clone();
                                break;
                            }
                        }
                    }
                }

                if drag_button == 2 {
                    *cursor_stack = ItemStack::EMPTY.clone();
                }
                behaviour.drag_slots.clear();
            }
        } else if action_type == SlotActionType::Throw {
            if slot_index >= 0
                && self.get_behaviour().can_grab_from_slot(slot_index as usize)
                && self
                    .get_behaviour()
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
            {
                let slot = self.get_behaviour().slots[slot_index as usize].clone();
                let prev_stack = slot.get_cloned_stack();
                if !prev_stack.is_empty() {
                    if button == 1 {
                        // Throw all
                        while slot
                            .get_cloned_stack()
                            .are_items_and_components_equal(&prev_stack)
                        {
                            let drop_stack = slot.safe_take_with_effects(
                                prev_stack.item_count,
                                u8::MAX,
                                player,
                                effects,
                            );
                            if drop_stack.is_empty() {
                                break;
                            }
                            effects.drop_taken_item(player, slot.as_ref(), drop_stack);
                        }
                    } else {
                        let drop_stack = slot.safe_take_with_effects(1, u8::MAX, player, effects);
                        if !drop_stack.is_empty() {
                            effects.drop_taken_item(player, slot.as_ref(), drop_stack);
                        }
                    }
                    if self.window_type().is_none() {
                        let remaining = slot.get_cloned_stack();
                        if (5..9).contains(&slot_index) && remaining.is_empty() {
                            let eq_slot = prev_stack
                                .get_data_component::<EquippableImpl>()
                                .map_or(&EquipmentSlot::MAIN_HAND, |e| e.slot);
                            effects.equipment(player, eq_slot, ItemStack::EMPTY);
                        } else if slot_index == OFF_HAND_SCREEN_SLOT {
                            effects.equipment(
                                player,
                                &EquipmentSlot::OFF_HAND,
                                if remaining.is_empty() {
                                    ItemStack::EMPTY
                                } else {
                                    &remaining
                                },
                            );
                        }
                    }
                }
            }
        } else if action_type == SlotActionType::Clone {
            if player.has_infinite_materials() && slot_index >= 0 {
                let behaviour = self.get_behaviour_mut();
                let mut cursor_stack = behaviour
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !cursor_stack.is_empty() {
                    return;
                }
                let slot = behaviour.slots[slot_index as usize].clone();
                let stack = slot.get_stack();
                *cursor_stack = stack.copy_with_count(stack.get_max_stack_size());
            }
        } else if (action_type == SlotActionType::Pickup
            || action_type == SlotActionType::QuickMove)
            && (button == 0 || button == 1)
        {
            let click_type = if button == 0 {
                MouseClick::Left
            } else {
                MouseClick::Right
            };

            // Drop item if outside inventory
            if slot_index == SLOT_INDEX_OUTSIDE {
                let mut cursor_stack = self
                    .get_behaviour()
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !cursor_stack.is_empty() {
                    if click_type == MouseClick::Left {
                        effects.drop_item(player, cursor_stack.clone(), true);
                        *cursor_stack = ItemStack::EMPTY.clone();
                    } else {
                        effects.drop_item(player, cursor_stack.split(1), true);
                    }
                }
            } else if action_type == SlotActionType::QuickMove {
                if slot_index < 0 {
                    return;
                }

                let slot = self.get_behaviour().slots[slot_index as usize].clone();

                if !self.get_behaviour().can_grab_from_slot(slot_index as usize)
                    || !slot.can_take_items(player)
                {
                    return;
                }

                let mut moved_stack = self.quick_move_with_effects(player, slot_index, effects);

                while !moved_stack.is_empty()
                    && ItemStack::are_items_and_components_equal(
                        &slot.get_cloned_stack(),
                        &moved_stack,
                    )
                {
                    moved_stack = self.quick_move_with_effects(player, slot_index, effects);
                }
            } else {
                // Pickup
                if slot_index < 0 {
                    return;
                }

                let slot = self.get_behaviour().slots[slot_index as usize].clone();

                if click_type == MouseClick::Left {
                    slot.on_click(player);
                }

                let slot_stack = slot.get_cloned_stack();
                let can_put = self.get_behaviour().can_put_in_slot(slot_index as usize);
                let can_grab = self.get_behaviour().can_grab_from_slot(slot_index as usize);
                let mut cursor_stack = self
                    .get_behaviour()
                    .cursor_stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);

                // Item overrides can run against trial inventories. Keep even sound effects
                // out of the proposal until the container and cursor are committed together.
                if can_put
                    && can_grab
                    && !slot.is_recipe_result()
                    && let Some(change) =
                        stack_interaction(player, &cursor_stack, &slot_stack, &click_type)
                    && slot.allow_modification(player)
                    && change.fits(slot.as_ref())
                {
                    if self.window_type().is_none()
                        && let Some(equipment) = player_screen_equipment_slot(slot_index as usize)
                    {
                        effects.equipment(player, &equipment, &change.slot);
                    }
                    slot.set_stack_prev(change.slot, slot_stack);
                    *cursor_stack = change.cursor;
                    drop(cursor_stack);
                    if let Some(action) = change.after_commit {
                        match effects {
                            SlotClickEffects::Immediate => action(player),
                            SlotClickEffects::Staged { effects, .. }
                            | SlotClickEffects::StagedCrafting { effects, .. } => {
                                effects.push(SlotClickEffect::ItemAction(action));
                            }
                        }
                    }
                    return;
                }

                // 26.3 Bundle click overrides (`AbstractContainerMenu.tryItemClickBehaviourOverride`):
                // 1. `BundleItem.overrideStackedOnOther` (bundle on cursor)
                if cursor_stack
                    .get_data_component::<pumpkin_data::data_component_impl::BundleContentsImpl>()
                    .is_some()
                {
                    if click_type == MouseClick::Left && !slot_stack.is_empty() {
                        if can_grab
                            && slot.can_take_items(player)
                            && pumpkin_data::data_component_impl::BundleContentsImpl::can_item_be_in_bundle(&slot_stack)
                        {
                            let max_to_add = cursor_stack
                                .get_data_component::<pumpkin_data::data_component_impl::BundleContentsImpl>()
                                .map_or(0, |b| b.max_amount_to_add(&slot_stack));
                            if max_to_add > 0 {
                                let mut taken =
                                    slot.safe_take_with_effects(slot_stack.item_count, max_to_add, player, effects);
                                if !taken.is_empty()
                                    && let Some(bundle) = cursor_stack.get_data_component_mut::<pumpkin_data::data_component_impl::BundleContentsImpl>()
                                {
                                    bundle.try_insert(&mut taken);
                                }
                            }
                        }
                        slot.mark_dirty();
                        return;
                    } else if click_type == MouseClick::Right && slot_stack.is_empty() {
                        if can_put
                            && let Some(bundle) = cursor_stack.get_data_component_mut::<pumpkin_data::data_component_impl::BundleContentsImpl>()
                        {
                            bundle.move_selected_into(|extracted| {
                                if slot.can_insert(&extracted) {
                                    slot.insert_stack(extracted)
                                } else {
                                    extracted
                                }
                            });
                        }
                        slot.mark_dirty();
                        return;
                    }
                }

                // 2. `BundleItem.overrideOtherStackedOnMe` (bundle in slot)
                if slot_stack
                    .get_data_component::<pumpkin_data::data_component_impl::BundleContentsImpl>()
                    .is_some()
                {
                    if click_type == MouseClick::Left && cursor_stack.is_empty() {
                        if slot_stack
                            .get_data_component::<pumpkin_data::data_component_impl::BundleContentsImpl>()
                            .is_some_and(|b| {
                                b.selected_item
                                    != pumpkin_data::data_component_impl::BundleContentsImpl::NO_SELECTED_ITEM_INDEX
                            })
                        {
                            let mut inner_slot_stack = slot.get_stack();
                            if let Some(bundle) = inner_slot_stack.get_data_component_mut::<pumpkin_data::data_component_impl::BundleContentsImpl>() {
                                bundle.toggle_selected_item(
                                    pumpkin_data::data_component_impl::BundleContentsImpl::NO_SELECTED_ITEM_INDEX,
                                );
                                slot.get_inventory()
                                    .set_stack(slot.get_index(), inner_slot_stack);
                            }
                        }
                    } else if click_type == MouseClick::Left && !cursor_stack.is_empty() {
                        if can_put
                            && slot.allow_modification(player)
                            && slot.can_insert(&cursor_stack)
                        {
                            let mut inner_slot_stack = slot.get_stack();
                            if let Some(bundle) = inner_slot_stack.get_data_component_mut::<pumpkin_data::data_component_impl::BundleContentsImpl>()
                                && bundle.try_insert(&mut cursor_stack)
                            {
                                if cursor_stack.item_count == 0 {
                                    *cursor_stack = ItemStack::EMPTY.clone();
                                }
                                slot.set_stack(inner_slot_stack);
                            }
                        }
                        slot.mark_dirty();
                        return;
                    } else if click_type == MouseClick::Right && cursor_stack.is_empty() {
                        if can_grab && slot.can_take_items(player) && slot.allow_modification(player) {
                            let mut inner_slot_stack = slot.get_stack();
                            if let Some(bundle) = inner_slot_stack.get_data_component_mut::<pumpkin_data::data_component_impl::BundleContentsImpl>()
                                && let Some(extracted) = bundle.try_extract()
                            {
                                *cursor_stack = extracted;
                                slot.set_stack(inner_slot_stack);
                            }
                        }
                        slot.mark_dirty();
                        return;
                    } else if slot_stack
                        .get_data_component::<pumpkin_data::data_component_impl::BundleContentsImpl>()
                        .is_some_and(|b| {
                            b.selected_item
                                != pumpkin_data::data_component_impl::BundleContentsImpl::NO_SELECTED_ITEM_INDEX
                        })
                    {
                        let mut inner_slot_stack = slot.get_stack();
                        if let Some(bundle) = inner_slot_stack.get_data_component_mut::<pumpkin_data::data_component_impl::BundleContentsImpl>() {
                            bundle.toggle_selected_item(
                                pumpkin_data::data_component_impl::BundleContentsImpl::NO_SELECTED_ITEM_INDEX,
                            );
                            slot.get_inventory()
                                .set_stack(slot.get_index(), inner_slot_stack);
                        }
                    }
                }

                let equipment_slot = cursor_stack
                    .get_data_component::<EquippableImpl>()
                    .map_or(&EquipmentSlot::MAIN_HAND, |equippable| equippable.slot);

                if self.handle_slot_click(
                    player,
                    click_type.clone(),
                    slot.clone(),
                    slot_stack.clone(),
                    cursor_stack.clone(),
                ) {
                    return;
                }

                if slot_stack.is_empty() {
                    if can_put && !cursor_stack.is_empty() {
                        if self.window_type().is_none()
                            && equipment_slot.slot_type() == EquipmentType::HumanoidArmor
                            && (5..9).contains(&slot_index)
                            && slot.can_insert(&cursor_stack)
                        {
                            let equipped = cursor_stack.copy_with_count(1);
                            effects.equipment(player, equipment_slot, &equipped);
                        } else if self.window_type().is_none() && slot_index == OFF_HAND_SCREEN_SLOT
                        {
                            let transfer_count = if click_type == MouseClick::Left {
                                cursor_stack.item_count
                            } else {
                                1
                            };
                            let equipped = cursor_stack.copy_with_count(transfer_count);
                            effects.equipment(player, &EquipmentSlot::OFF_HAND, &equipped);
                        }

                        let transfer_count = if click_type == MouseClick::Left {
                            cursor_stack.item_count
                        } else {
                            1
                        };
                        *cursor_stack =
                            slot.insert_stack_count(cursor_stack.clone(), transfer_count);
                    }
                } else {
                    let can_take = slot.can_take_items(player);
                    if cursor_stack.is_empty() && can_grab && can_take {
                        let take_count = if click_type == MouseClick::Left {
                            slot_stack.item_count
                        } else {
                            slot_stack.item_count.div_ceil(2)
                        };
                        let taken = slot.try_take_stack_range(take_count, u8::MAX, player);
                        if let Some(taken) = taken {
                            // Reverse order of operations, shouldn't affect anything
                            *cursor_stack = taken.clone();
                            slot.on_take_item_with_effects(player, &taken, effects);

                            if self.window_type().is_none() && (5..9).contains(&slot_index) {
                                let equipment_slot = cursor_stack
                                    .get_data_component::<EquippableImpl>()
                                    .map_or(&EquipmentSlot::MAIN_HAND, |equippable| {
                                        equippable.slot
                                    });
                                effects.equipment(player, equipment_slot, ItemStack::EMPTY);
                            } else if self.window_type().is_none()
                                && slot_index == OFF_HAND_SCREEN_SLOT
                            {
                                // A right click leaves half the stack in the offhand
                                let remaining = slot.get_cloned_stack();
                                effects.equipment(
                                    player,
                                    &EquipmentSlot::OFF_HAND,
                                    if remaining.is_empty() {
                                        ItemStack::EMPTY
                                    } else {
                                        &remaining
                                    },
                                );
                            }
                        }
                    } else if can_put && !cursor_stack.is_empty() && slot.can_insert(&cursor_stack)
                    {
                        let matching_stack =
                            ItemStack::are_items_and_components_equal(&slot_stack, &cursor_stack);
                        if !matching_stack && (!can_grab || !can_take) {
                            return;
                        }
                        if self.window_type().is_none()
                            && equipment_slot.slot_type() == EquipmentType::HumanoidArmor
                            && (5..9).contains(&slot_index)
                        {
                            effects.equipment(player, equipment_slot, &cursor_stack);
                        } else if self.window_type().is_none() && slot_index == OFF_HAND_SCREEN_SLOT
                        {
                            effects.equipment(player, &EquipmentSlot::OFF_HAND, &cursor_stack);
                        }

                        if matching_stack {
                            let insert_count = if click_type == MouseClick::Left {
                                cursor_stack.item_count
                            } else {
                                1
                            };
                            *cursor_stack =
                                slot.insert_stack_count(cursor_stack.clone(), insert_count);
                        } else if cursor_stack.item_count
                            <= slot.get_max_item_count_for_stack(&cursor_stack)
                        {
                            let old_cursor_stack = cursor_stack.clone();
                            *cursor_stack = slot_stack;
                            slot.set_stack(old_cursor_stack);
                        }
                    } else if can_grab
                        && can_take
                        && ItemStack::are_items_and_components_equal(&slot_stack, &cursor_stack)
                    {
                        let taken = slot.try_take_stack_range(
                            slot_stack.item_count,
                            cursor_stack
                                .get_max_stack_size()
                                .saturating_sub(cursor_stack.item_count),
                            player,
                        );

                        if let Some(taken) = taken {
                            cursor_stack.increment(taken.item_count);
                            slot.on_take_item_with_effects(player, &taken, effects);
                        }
                    }
                }

                slot.mark_dirty();
            }
        } else if action_type == SlotActionType::Swap && ((0..9).contains(&button) || button == 40)
        {
            if slot_index < 0 {
                return;
            }
            let player_inventory = effects.inventory(player);
            let mut button_stack = player_inventory.get_stack(button as usize);
            let source_slot = self.get_behaviour().slots[slot_index as usize].clone();
            let source_stack = source_slot.get_cloned_stack();
            let can_put = self.get_behaviour().can_put_in_slot(slot_index as usize);
            let can_grab = self.get_behaviour().can_grab_from_slot(slot_index as usize);

            if !button_stack.is_empty() || !source_stack.is_empty() {
                if button_stack.is_empty() {
                    if can_grab && source_slot.can_take_items(player) {
                        player_inventory.set_stack(button as usize, source_stack.clone());
                        source_slot.set_stack(ItemStack::EMPTY.clone());
                        source_slot.on_take_item_with_effects(player, &source_stack, effects);
                    }
                } else if can_put
                    && source_stack.is_empty()
                    && source_slot.can_insert(&button_stack)
                {
                    let max_count = source_slot.get_max_item_count_for_stack(&button_stack);
                    if button_stack.item_count > max_count {
                        source_slot.set_stack(button_stack.split(max_count));
                        player_inventory.set_stack(button as usize, button_stack);
                    } else {
                        player_inventory.set_stack(button as usize, ItemStack::EMPTY.clone());
                        source_slot.set_stack(button_stack);
                    }
                } else if can_grab
                    && can_put
                    && source_slot.can_take_items(player)
                    && source_slot.can_insert(&button_stack)
                {
                    let max_count = source_slot.get_max_item_count_for_stack(&button_stack);
                    if button_stack.item_count > max_count {
                        source_slot.set_stack(button_stack.split(max_count));
                        player_inventory.set_stack(button as usize, button_stack);
                        source_slot.on_take_item_with_effects(player, &source_stack, effects);

                        let mut displaced_stack = source_stack;
                        player_inventory.insert_stack_anywhere(&mut displaced_stack);
                        if !displaced_stack.is_empty() {
                            effects.drop_item(player, displaced_stack, true);
                        }
                    } else {
                        player_inventory.set_stack(button as usize, source_stack.clone());
                        source_slot.set_stack(button_stack);
                        source_slot.on_take_item_with_effects(player, &source_stack, effects);
                    }
                }
            }
        }
    }
}

pub trait ScreenHandlerListener: Send + Sync {
    /// One native broadcast of actual changes. Full indices address the exact tracked slot images.
    fn on_slots_changed(&self, _handler: &ScreenHandlerBehaviour, _changed: &[usize]) {}

    fn on_slot_update(
        &self,
        _screen_handler: &ScreenHandlerBehaviour,
        _slot: u8,
        _stack: ItemStack,
    ) {
    }
    fn on_property_update(
        &self,
        _screen_handler: &ScreenHandlerBehaviour,
        _property: u8,
        _value: i32,
    ) {
    }
}

pub type SharedScreenHandler = Arc<Mutex<dyn ScreenHandler>>;

pub trait ScreenHandlerFactory: Send + Sync {
    fn create_screen_handler(
        &self,
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        player: &dyn InventoryPlayer,
    ) -> Option<SharedScreenHandler>;
    fn get_display_name(&self) -> TextComponent;
}

pub struct ScreenHandlerBehaviour {
    /// Slots in this screen handler (includes both container and player slots).
    pub slots: Vec<Arc<dyn Slot>>,
    /// Sync ID for client-server matching (matches the window ID in protocol).
    pub sync_id: u8,
    /// Registered listeners for slot/property changes.
    pub listeners: Vec<Arc<dyn ScreenHandlerListener>>,
    /// Sync handler for sending updates to the client.
    pub sync_handler: Option<Arc<SyncHandler>>,
    /// Current tracked stacks for comparison with previous state.
    //TODO: Check if this is needed
    pub tracked_stacks: Vec<ItemStack>,
    /// The item currently held by the player's cursor (held item).
    pub cursor_stack: Arc<Mutex<ItemStack>>,
    /// Previous tracked stacks for detecting changes that need syncing.
    pub previous_tracked_stacks: Vec<TrackedStack>,
    /// Previous cursor stack for detecting cursor changes.
    pub previous_cursor_stack: TrackedStack,
    /// Revision counter for sync tracking (increments on each change).
    pub revision: AtomicU32,
    /// Whether sync is temporarily disabled (for batch operations).
    pub disable_sync: bool,
    /// A retired native base inventory may still sync its real player slots,
    /// but the Java cursor-only packet has NO window ID. Only the currently
    /// negotiated owner view may publish that global cursor until native close.
    pub cursor_sync_suspended: bool,
    /// Container properties (furnace progress, enchantment levels, etc.).
    pub properties: Vec<ScreenProperty>,
    /// Tracked property values for detecting changes.
    pub tracked_property_values: Vec<i32>,
    /// The window type for this container ( determines client UI).
    pub window_type: Option<WindowType>,
    /// Slots selected during a drag operation (for multi-slot distribution).
    pub drag_slots: Vec<u32>,
    /// Whether players can grab items out of the inventory.
    pub allow_grab_items: bool,
    /// Whether players can put items into the inventory from their own.
    pub allow_put_items: bool,
    /// Number of slots that belong to the container (not the player inventory).
    pub container_slots: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickType {
    Left,
    Right,
    ShiftLeft,
    ShiftRight,
    Middle,
    Drop,
    ControlDrop,
    DoubleClick,
    NumberKey(u8),
    Unknown,
}

impl ScreenHandlerBehaviour {
    #[must_use]
    pub fn new(sync_id: u8, window_type: Option<WindowType>) -> Self {
        Self {
            slots: Vec::new(),
            sync_id,
            listeners: Vec::new(),
            sync_handler: None,
            tracked_stacks: Vec::new(),
            cursor_stack: Arc::new(Mutex::new(ItemStack::EMPTY.clone())),
            previous_tracked_stacks: Vec::new(),
            previous_cursor_stack: TrackedStack::EMPTY,
            revision: AtomicU32::new(0),
            disable_sync: false,
            cursor_sync_suspended: false,
            properties: Vec::new(),
            tracked_property_values: Vec::new(),
            window_type,
            drag_slots: Vec::new(),
            allow_grab_items: true,
            allow_put_items: true,
            container_slots: 0,
        }
    }

    pub(crate) const fn can_put_in_slot(&self, index: usize) -> bool {
        index >= self.container_slots || self.allow_put_items
    }

    const fn can_grab_from_slot(&self, index: usize) -> bool {
        index >= self.container_slots || self.allow_grab_items
    }

    pub fn next_revision(&self) -> u32 {
        self.revision.fetch_add(1, Ordering::Relaxed);
        self.revision.fetch_and(32767, Ordering::Relaxed) & 32767
    }
}
