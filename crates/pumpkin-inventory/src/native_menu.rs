//! Vanilla chest layout and click handling backed by a mod's committed inventory.

use std::{
    any::Any,
    sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError},
};

use pumpkin_data::{
    data_component_impl::{BundleContentsImpl, EquipmentSlot},
    item_stack::ItemStack,
    screen::WindowType,
};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_protocol::java::server::play::SlotActionType;

use crate::{
    SimpleInventory,
    entity_equipment::EntityEquipment,
    generic_container_screen_handler::GenericContainerScreenHandler,
    inventory::{Clearable, Inventory},
    player::{player_inventory::PlayerInventory, player_screen_handler::PlayerScreenHandler},
    screen_handler::{
        CraftReceipts, InventoryPlayer, MenuAction, ScreenHandler, ScreenHandlerBehaviour,
        SlotClickEffect, SlotClickEffects,
    },
    slot::{NormalSlot, Slot},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SlotAccess {
    pub take: bool,
    pub insert: bool,
}

/// Inventory shared by all open views of the same mod-owned record.
pub struct MenuInventory {
    stacks: Mutex<Vec<ItemStack>>,
    size: usize,
}

impl MenuInventory {
    #[must_use]
    pub fn new(stacks: Vec<ItemStack>) -> Option<Self> {
        let size = stacks.len();
        ((9..=54).contains(&size) && size.is_multiple_of(9)).then_some(Self {
            stacks: Mutex::new(stacks),
            size,
        })
    }

    #[must_use]
    pub const fn size(&self) -> usize {
        self.size
    }
}

struct MenuSlot {
    slot: NormalSlot,
    access: SlotAccess,
}

impl Slot for MenuSlot {
    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.slot.get_inventory()
    }
    fn get_index(&self) -> usize {
        self.slot.get_index()
    }
    fn set_id(&self, id: usize) {
        self.slot.set_id(id);
    }
    fn mark_dirty(&self) {
        self.slot.mark_dirty();
    }
    fn can_insert(&self, _: &ItemStack) -> bool {
        self.access.insert
    }
    fn can_take_items(&self, _: &dyn InventoryPlayer) -> bool {
        self.access.take
    }
    fn allow_modification(&self, _: &dyn InventoryPlayer) -> bool {
        self.access.take || self.access.insert
    }
}

#[derive(Clone)]
pub struct PlayerSnapshot {
    main: [ItemStack; PlayerInventory::MAIN_SIZE],
    equipment: EntityEquipment,
    selected: u8,
}

impl PlayerSnapshot {
    pub fn capture(inventory: &PlayerInventory) -> Self {
        let main = inventory
            .main_inventory
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let equipment = inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Self {
            main,
            equipment,
            selected: inventory.get_selected_slot(),
        }
    }

    #[must_use]
    pub const fn main(&self) -> &[ItemStack; PlayerInventory::MAIN_SIZE] {
        &self.main
    }

    #[must_use]
    pub const fn equipment(&self) -> &EntityEquipment {
        &self.equipment
    }

    #[must_use]
    pub const fn selected(&self) -> u8 {
        self.selected
    }

    #[must_use]
    pub fn same_state(&self, other: &Self) -> bool {
        self.selected == other.selected
            && same_stacks(&self.main, &other.main)
            && self.equipment.equipment.len() == other.equipment.equipment.len()
            && self.equipment.equipment.iter().all(|(slot, stack)| {
                other
                    .equipment
                    .equipment
                    .get(slot)
                    .is_some_and(|other| same_stack(stack, other))
            })
    }

    pub fn project(&self, inventory: &PlayerInventory) {
        inventory
            .main_inventory
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&self.main);
        inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&self.equipment);
        inventory.set_selected_slot(self.selected);
    }

    pub fn commit(
        self,
        inventory: &PlayerInventory,
        expected: &Self,
        persist: impl FnOnce(&Self) -> bool,
    ) -> bool {
        self.commit_projected(inventory, expected, |after| persist(after), None)
    }

    fn commit_projected(
        mut self,
        inventory: &PlayerInventory,
        expected: &Self,
        persist: impl FnOnce(&mut Self) -> bool,
        event: Option<&dyn InventoryPlayer>,
    ) -> bool {
        let mut equipment = inventory
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Other player inventory operations can read the main inventory before equipment.
        let mut main = match inventory.main_inventory.try_write() {
            Ok(main) => main,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        if inventory.get_selected_slot() != expected.selected
            || !same_stacks(&main[..], &expected.main)
            || equipment.equipment.len() != expected.equipment.equipment.len()
            || equipment.equipment.iter().any(|(slot, stack)| {
                expected
                    .equipment
                    .equipment
                    .get(slot)
                    .is_none_or(|other| !same_stack(stack, other))
            })
            || !persist(&mut self)
        {
            return false;
        }
        let changed = event
            .filter(|_| !self.same_state(expected))
            .map(|player| (player, self.clone()));
        *main = self.main;
        *equipment = self.equipment;
        drop(main);
        drop(equipment);
        if let Some((player, after)) = changed {
            player.record_committed_menu_inventory(expected, &after);
        }
        true
    }

    /// A transactional menu projects player slots onto a trial inventory. Its
    /// regular slot listener cannot witness them; only the accepted player
    /// before/after images may publish one inventory-change observation.
    #[must_use]
    pub fn commit_with_inventory_event(
        self,
        inventory: &PlayerInventory,
        expected: &Self,
        player: &dyn InventoryPlayer,
        persist: impl FnOnce(&Self) -> bool,
    ) -> bool {
        self.commit_projected(inventory, expected, |after| persist(after), Some(player))
    }

    /// Allow the persistence callback to install a fully validated owner-item
    /// afterimage in this same staged player trial. No live slot is mutated
    /// unless the whole persistence callback accepts, and the inventory event
    /// observes the final (not the intermediate projected) player.
    #[must_use]
    pub fn commit_with_inventory_event_edit(
        self,
        inventory: &PlayerInventory,
        expected: &Self,
        player: &dyn InventoryPlayer,
        persist: impl FnOnce(&mut Self) -> bool,
    ) -> bool {
        self.commit_projected(inventory, expected, persist, Some(player))
    }

    /// Compare one physical owner slot in this trial, preserving the item and
    /// quantity. The caller must validate any allowed component transformation.
    pub fn replace_owner_slot(
        &mut self,
        slot: usize,
        expected: &ItemStack,
        replacement: ItemStack,
    ) -> bool {
        if expected.is_empty()
            || expected.item != replacement.item
            || expected.item_count != replacement.item_count
        {
            return false;
        }
        if let Some(entry) = self.main.get_mut(slot) {
            if !same_stack(entry, expected) {
                return false;
            }
            *entry = replacement;
            return true;
        }
        let Some(equipment) = slot
            .checked_sub(PlayerInventory::MAIN_SIZE)
            .and_then(|index| {
                [
                    EquipmentSlot::FEET,
                    EquipmentSlot::LEGS,
                    EquipmentSlot::CHEST,
                    EquipmentSlot::HEAD,
                    EquipmentSlot::OFF_HAND,
                ]
                .get(index)
                .cloned()
            })
        else {
            return false;
        };
        if !same_stack(&self.equipment.get(&equipment), expected) {
            return false;
        }
        self.equipment.put(&equipment, replacement);
        true
    }

    pub fn record_equipment_changes(
        &self,
        before: &Self,
        inventory: &PlayerInventory,
        effects: &mut Vec<SlotClickEffect>,
    ) {
        for slot in inventory.equipment_slots.values() {
            let stack = self.equipment.get(slot);
            if !same_stack(&before.equipment.get(slot), &stack) {
                effects.push(SlotClickEffect::Equipment(slot.clone(), stack));
            }
        }
        let main_hand = &self.main[usize::from(self.selected)];
        if !same_stack(&before.main[usize::from(before.selected)], main_hand) {
            effects.push(SlotClickEffect::Equipment(
                EquipmentSlot::MAIN_HAND,
                main_hand.clone(),
            ));
        }
    }
}

/// A private 27-slot trial with the actual owner's insertion rule. The rule
/// observes only the native stack; it does not access or mutate live storage.
pub type WornCargoAdmission = dyn Fn(&ItemStack) -> bool + Send + Sync;

struct WornCargoInventory {
    inner: SimpleInventory,
    admits: Arc<WornCargoAdmission>,
}

impl Clearable for WornCargoInventory {
    fn clear(&self) {
        self.inner.clear();
    }
}

impl Inventory for WornCargoInventory {
    fn size(&self) -> usize {
        self.inner.size()
    }

    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    fn get_stack(&self, slot: usize) -> ItemStack {
        self.inner.get_stack(slot)
    }

    fn remove_stack(&self, slot: usize) -> ItemStack {
        self.inner.remove_stack(slot)
    }

    fn remove_stack_specific(&self, slot: usize, amount: u8) -> ItemStack {
        self.inner.remove_stack_specific(slot, amount)
    }

    fn set_stack(&self, slot: usize, stack: ItemStack) {
        self.inner.set_stack(slot, stack);
    }

    fn is_valid_slot_for(&self, slot: usize, stack: &ItemStack) -> bool {
        slot < 27 && (self.admits)(stack)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Exact private trial output.
///
/// The live owner item has NOT been rewritten.
/// The caller must validate the physical shell, grid, native craft receipts,
/// cursor, player and real drop plan in one journal before any publication.
pub struct WornCargoProposal {
    pub player: PlayerSnapshot,
    pub grid: Vec<ItemStack>,
    pub cargo: Vec<ItemStack>,
    pub cursor: ItemStack,
    pub effects: Vec<SlotClickEffect>,
    pub crafts: CraftReceipts,
}

/// Actual native `PlayerScreenHandler` trial with the real 46 base slots and 27
/// extra owner cargo slots. Never install this shadow as the live payer.
pub struct WornCargoTrial {
    inner: PlayerScreenHandler,
    player: Arc<PlayerInventory>,
    cargo: Arc<WornCargoInventory>,
}

impl WornCargoTrial {
    pub fn new(
        sync_id: u8,
        live: &PlayerInventory,
        provider: Option<Arc<dyn crate::crafting::recipe_provider::RecipeProvider>>,
        admits: Arc<WornCargoAdmission>,
    ) -> Option<Self> {
        let player = Arc::new(
            PlayerInventory::new(
                Arc::new(Mutex::new(EntityEquipment::new())),
                Arc::clone(&live.equipment_slots),
            )
            .with_equipment_profile(live.equipment_profile().cloned()),
        );
        let cargo = Arc::new(WornCargoInventory {
            inner: SimpleInventory::new(27),
            admits,
        });
        let mut inner = PlayerScreenHandler::new(&player, None, sync_id, provider);
        if !inner.attach_worn_cargo_trial(cargo.clone()) {
            return None;
        }
        Some(Self {
            inner,
            player,
            cargo,
        })
    }

    pub fn project(
        &mut self,
        player: &PlayerSnapshot,
        grid: &[ItemStack],
        cargo: &[ItemStack],
        cursor: &ItemStack,
    ) -> bool {
        if grid.len() != 4 || cargo.len() != 27 {
            return false;
        }
        player.project(&self.player);
        if !self.inner.replace_worn_trial_grid(grid) {
            return false;
        }
        self.cargo
            .inner
            .stacks
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from_slice(cargo);
        *self
            .inner
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = cursor.clone();
        true
    }

    /// Refresh the ordinary native player slots without rewriting the active
    /// ordered grid/cargo/cursor (and without restarting its result selection).
    pub fn refresh_player(&self, player: &PlayerSnapshot) {
        player.project(&self.player);
    }

    /// The last visible private projection must not silently pay a newer
    /// externally edited ordinary player slot or selected hotbar index.
    pub fn matches_live_player(&self, actual: &PlayerSnapshot) -> bool {
        PlayerSnapshot::capture(&self.player).same_state(actual)
    }

    pub fn send_content_updates(&mut self) {
        self.inner.send_content_updates();
    }

    pub fn sync_state(&mut self) {
        self.inner.sync_state();
    }

    pub fn behaviour(&self) -> &ScreenHandlerBehaviour {
        self.inner.get_behaviour()
    }

    pub fn behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour {
        self.inner.get_behaviour_mut()
    }

    pub fn cancel_drag(&mut self) {
        self.inner.get_behaviour_mut().drag_slots.clear();
    }

    /// The real native slot logic stages the entire actual click against a
    /// previously observed complete projection. On refusal the caller restores
    /// its beforeimage and cancels drag. A successful no-change drag may retain
    /// the real native drag state. No effects or inventory publication happen here.
    pub fn propose(
        &mut self,
        player: &dyn InventoryPlayer,
        slot: i32,
        button: i32,
        action: SlotActionType,
    ) -> Option<WornCargoProposal> {
        if player.is_spectator()
            || player.is_creative()
            || (slot != -999 && !(0..73).contains(&slot))
        {
            return None;
        }
        let mut effects = Vec::new();
        let mut crafts = CraftReceipts::default();
        self.inner.on_slot_click_with_effects(
            slot,
            button,
            action,
            player,
            &mut SlotClickEffects::StagedCrafting {
                inventory: &self.player,
                effects: &mut effects,
                crafts: &mut crafts,
            },
        );
        crafts.checked()?;
        Some(self.capture_proposal(effects, crafts))
    }

    fn capture_proposal(
        &self,
        effects: Vec<SlotClickEffect>,
        crafts: CraftReceipts,
    ) -> WornCargoProposal {
        WornCargoProposal {
            player: PlayerSnapshot::capture(&self.player),
            grid: self.inner.crafting_grid(),
            cargo: self
                .cargo
                .inner
                .stacks
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            cursor: self
                .inner
                .get_behaviour()
                .cursor_stack
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            effects,
            crafts,
        }
    }

    /// Materialize the native `RecipeBook`'s whole checked placement quote
    /// only in this private trial. No result was taken, and there is no
    /// independent cargo/owner edit or effect. The caller must journal it.
    pub fn recipe_book_proposal(
        &self,
        before: &PlayerSnapshot,
        placement: crate::crafting::recipe_placement::Placement,
    ) -> Option<WornCargoProposal> {
        if placement.input.len() != 4 {
            return None;
        }
        let mut player = before.clone();
        player.main = placement.player.try_into().ok()?;
        let mut proposal = self.capture_proposal(Vec::new(), CraftReceipts::default());
        proposal.player = player;
        proposal.grid = placement.input;
        Some(proposal)
    }

    pub fn select_recipe_by_id(&self, id: &str) -> bool {
        self.inner.select_crafting_recipe_by_id(id)
    }

    /// A genuine close is a proposal too: its unfinished real crafting grid
    /// must be returned with the same player journal, not a second untracked
    /// inventory drop. A worn-owner exit preserves the actual carried cursor.
    pub fn close_proposal(&mut self, preserve_cursor: bool) -> WornCargoProposal {
        let mut proposal = self.capture_proposal(Vec::new(), CraftReceipts::default());
        self.finish_grid_on_close(&mut proposal, preserve_cursor);
        proposal
    }

    /// Use after an accepted-looking owner-removal click, before validation
    /// and publication. All grid refunds and overflow remain proposed only.
    pub fn finish_grid_on_close(
        &mut self,
        proposal: &mut WornCargoProposal,
        preserve_cursor: bool,
    ) {
        proposal.player.project(&self.player);
        for slot in &mut proposal.grid {
            let mut remainder = std::mem::replace(slot, ItemStack::EMPTY.clone());
            if !remainder.is_empty() {
                self.player.insert_stack_anywhere(&mut remainder);
                if !remainder.is_empty() {
                    proposal
                        .effects
                        .push(SlotClickEffect::Drop(remainder, false));
                }
            }
        }
        if !preserve_cursor && !proposal.cursor.is_empty() {
            // As in NativeMenu::close_transactional, retain a full-inventory
            // cursor for the base player's real cursor instead of duplicating it.
            self.player.insert_stack_anywhere(&mut proposal.cursor);
        }
        proposal.player = PlayerSnapshot::capture(&self.player);
    }
}

#[test]
fn worn_private_projection_tracks_exact_live_player_and_selection() {
    use pumpkin_data::item::Item;
    let gear = [
        (36, EquipmentSlot::FEET),
        (37, EquipmentSlot::LEGS),
        (38, EquipmentSlot::CHEST),
        (39, EquipmentSlot::HEAD),
        (40, EquipmentSlot::OFF_HAND),
    ]
    .into_iter()
    .collect();
    let live = PlayerInventory::new(Arc::new(Mutex::new(EntityEquipment::new())), Arc::new(gear));
    live.set_stack(0, ItemStack::new(2, &Item::STONE));
    let mut trial = WornCargoTrial::new(7, &live, None, Arc::new(|_| true)).unwrap();
    let before = PlayerSnapshot::capture(&live);
    assert!(trial.project(
        &before,
        &vec![ItemStack::EMPTY.clone(); 4],
        &vec![ItemStack::EMPTY.clone(); 27],
        ItemStack::EMPTY
    ));
    assert!(trial.matches_live_player(&before));
    live.set_stack(0, ItemStack::new(1, &Item::STONE));
    let changed = PlayerSnapshot::capture(&live);
    assert!(!trial.matches_live_player(&changed));
    trial.refresh_player(&changed);
    assert!(trial.matches_live_player(&changed));
    // A real native selection guard excludes another physical selection CAS
    // until the journal's real before/after slots are decided.
    let gate = live.try_selection_gate().unwrap();
    assert!(live.try_selection_gate().is_none());
    drop(gate);
    live.set_selected_slot(1);
    assert!(!trial.matches_live_player(&PlayerSnapshot::capture(&live)));
}

fn same_stack(left: &ItemStack, right: &ItemStack) -> bool {
    (left.is_empty() && right.is_empty())
        || (left.item_count == right.item_count && left.are_items_and_components_equal(right))
}

fn same_stacks(left: &[ItemStack], right: &[ItemStack]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| same_stack(left, right))
}

/// A full player-file snapshot reserved before the inventory CAS. Holding the
/// guard prevents another save from capturing the pre-click player afterwards.
pub struct MenuSave<'a> {
    pub before_order: u64,
    pub order: u64,
    pub nbt: NbtCompound,
    pub predecessor: (i64, [u8; 32]),
    _guard: MutexGuard<'a, ()>,
}

impl<'a> MenuSave<'a> {
    #[must_use]
    pub const fn new(
        before_order: u64,
        order: u64,
        nbt: NbtCompound,
        predecessor: (i64, [u8; 32]),
        guard: MutexGuard<'a, ()>,
    ) -> Self {
        Self {
            before_order,
            order,
            nbt,
            predecessor,
            _guard: guard,
        }
    }
}

/// The complete trial, borrowed while the checked player inventory is locked.
pub struct MenuTransfer<'a> {
    pub before_container: &'a [ItemStack],
    pub after_container: &'a [ItemStack],
    pub overflow: &'a [ItemStack],
    pub before_player: &'a PlayerSnapshot,
    pub after_player: &'a PlayerSnapshot,
    pub before_cursor: &'a ItemStack,
    pub after_cursor: &'a ItemStack,
    pub drops: &'a [ItemStack],
    pub player_save: Option<&'a MenuSave<'a>>,
}

impl MenuTransfer<'_> {
    #[must_use]
    pub fn container_changed(&self) -> bool {
        !same_stacks(self.before_container, self.after_container)
    }
}

pub type PersistMenu = dyn Fn(&dyn InventoryPlayer, &MenuTransfer<'_>) -> bool + Send + Sync;
pub type ValidateMenu = dyn Fn(&dyn InventoryPlayer) -> bool + Send + Sync;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GhostClickKind {
    Pickup,
    QuickMove,
    Drag,
    SelectOne,
}

pub struct GhostClick {
    pub kind: GhostClickKind,
    pub slot: Option<usize>,
    pub player_slot: Option<usize>,
    pub button: i32,
    pub drag_slots: u64,
    pub stack: ItemStack,
    pub cursor: ItemStack,
}

pub type GhostAction = dyn Fn(&dyn InventoryPlayer, &GhostClick) + Send + Sync;

#[derive(Clone)]
struct GhostOwner {
    slot: u8,
    stack: ItemStack,
}

impl GhostOwner {
    fn matches(&self, player: &PlayerInventory) -> bool {
        player.get_selected_slot() == self.slot
            && same_stack(&self.stack, &player.get_stack(usize::from(self.slot)))
    }

    fn blocks_click(&self, size: usize, slot: i32, button: i32, action: &SlotActionType) -> bool {
        usize::try_from(slot).ok() == Some(size + 27 + usize::from(self.slot))
            || (*action == SlotActionType::Swap && button == i32::from(self.slot))
    }
}

struct GhostView {
    key: (u64, u64),
    owner: Option<GhostOwner>,
    samples: u64,
    action: Arc<GhostAction>,
    drag: Option<(i32, u64)>,
}

/// Close a transactional menu without creating an unjournaled item entity.
/// Any remainder stays on the cursor and is carried to the player's own screen.
pub fn settle_cursor(
    player: &dyn InventoryPlayer,
    inventory: &PlayerInventory,
    trial: &PlayerInventory,
    cursor: &Mutex<ItemStack>,
    persist: &PersistMenu,
) {
    let old = cursor
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if old.is_empty() {
        return;
    }
    let before = PlayerSnapshot::capture(inventory);
    before.project(trial);
    let mut remaining = old.clone();
    trial.insert_stack_anywhere(&mut remaining);
    if same_stack(&old, &remaining) {
        return;
    }
    if remaining.is_empty() {
        remaining = ItemStack::EMPTY.clone();
    }
    let after = PlayerSnapshot::capture(trial);
    let save = player.prepare_menu_save(&old);
    let mut effects = Vec::new();
    after.record_equipment_changes(&before, inventory, &mut effects);
    if after.commit_with_inventory_event(inventory, &before, player, |after| {
        persist(
            player,
            &MenuTransfer {
                before_container: &[],
                after_container: &[],
                overflow: &[],
                before_player: &before,
                after_player: after,
                before_cursor: &old,
                after_cursor: &remaining,
                drops: &[],
                player_save: save.as_ref(),
            },
        )
    }) {
        *cursor.lock().unwrap_or_else(PoisonError::into_inner) = remaining;
        for effect in effects {
            effect.apply(player);
        }
    }
}

/// Runs a vanilla click against trial slots. A failed write preserves the live inventories,
/// cursor and world, and sends the old view back to the player.
pub struct NativeMenu {
    inner: GenericContainerScreenHandler,
    inventory: Arc<MenuInventory>,
    access: Vec<SlotAccess>,
    player_inventory: Arc<PlayerInventory>,
    trial_inventory: Arc<SimpleInventory>,
    trial_player: Arc<PlayerInventory>,
    persist: Arc<PersistMenu>,
    validity: Option<Arc<ValidateMenu>>,
    actions: Vec<(usize, MenuAction)>,
    /// Action slots that also fire while the cursor holds a stack, one bit per slot.
    cursor_actions: u64,
    pending_action: Option<MenuAction>,
    preserve_cursor_on_close: bool,
    ghost: Option<GhostView>,
}

impl NativeMenu {
    #[must_use]
    pub fn new(
        sync_id: u8,
        player: &dyn InventoryPlayer,
        inventory: Arc<MenuInventory>,
        access: Vec<SlotAccess>,
        persist: Arc<PersistMenu>,
    ) -> Option<Self> {
        if inventory.size() != access.len() {
            return None;
        }
        let rows = u8::try_from(inventory.size() / 9).ok()?;
        let window = match rows {
            1 => WindowType::Generic9x1,
            2 => WindowType::Generic9x2,
            3 => WindowType::Generic9x3,
            4 => WindowType::Generic9x4,
            5 => WindowType::Generic9x5,
            6 => WindowType::Generic9x6,
            _ => return None,
        };
        let player_inventory = player.get_inventory();
        let trial_inventory = Arc::new(SimpleInventory::new(inventory.size()));
        let trial_player = Arc::new(
            PlayerInventory::new(
                Arc::new(Mutex::new(EntityEquipment::new())),
                Arc::clone(&player_inventory.equipment_slots),
            )
            .with_equipment_profile(player_inventory.equipment_profile().cloned()),
        );
        let mut inner = GenericContainerScreenHandler::new(
            window,
            sync_id,
            &trial_player,
            trial_inventory.clone(),
            rows,
            9,
            player.is_spectator(),
        );
        for (index, &access) in access.iter().enumerate() {
            let slot = MenuSlot {
                slot: NormalSlot::new(trial_inventory.clone(), index),
                access,
            };
            slot.set_id(index);
            inner.get_behaviour_mut().slots[index] = Arc::new(slot);
        }
        let menu = Self {
            inner,
            inventory,
            access,
            player_inventory,
            trial_inventory,
            trial_player,
            persist,
            validity: None,
            actions: Vec::new(),
            cursor_actions: 0,
            pending_action: None,
            preserve_cursor_on_close: false,
            ghost: None,
        };
        menu.refresh();
        Some(menu)
    }

    pub fn set_validity(&mut self, validity: Arc<ValidateMenu>) {
        self.validity = Some(validity);
    }

    /// Make this private view a read-only sample editor bound to the selected stack.
    pub fn set_ghost(&mut self, key: (u64, u64), samples: u64, action: Arc<GhostAction>) -> bool {
        if samples == 0
            || samples >> self.inventory.size() != 0
            || self
                .access
                .iter()
                .any(|access| access.take || access.insert)
        {
            return false;
        }
        let slot = self.player_inventory.get_selected_slot();
        let stack = self.player_inventory.get_stack(usize::from(slot));
        if stack.is_empty() || slot >= 9 {
            return false;
        }
        let index = self.inventory.size() + 27 + usize::from(slot);
        let locked = MenuSlot {
            slot: NormalSlot::new(self.trial_player.clone(), usize::from(slot)),
            access: SlotAccess {
                take: false,
                insert: false,
            },
        };
        locked.set_id(index);
        self.inner.get_behaviour_mut().slots[index] = Arc::new(locked);
        self.ghost = Some(GhostView {
            key,
            owner: Some(GhostOwner { slot, stack }),
            samples,
            action,
            drag: None,
        });
        true
    }

    /// Dispatch stock clicks on read-only sample slots after releasing the menu lock.
    /// Player inventory and cursor operations retain their normal handling.
    pub fn set_catalogue_actions(
        &mut self,
        key: (u64, u64),
        samples: u64,
        action: Arc<GhostAction>,
    ) -> bool {
        if samples == 0
            || samples >> self.inventory.size() != 0
            || self
                .access
                .iter()
                .any(|access| access.take || access.insert)
        {
            return false;
        }
        self.ghost = Some(GhostView {
            key,
            owner: None,
            samples,
            action,
            drag: None,
        });
        true
    }

    #[must_use]
    pub fn is_ghost_view(&self, key: (u64, u64)) -> bool {
        self.ghost.as_ref().is_some_and(|ghost| ghost.key == key)
    }

    fn queue_ghost_click(&mut self, click: GhostClick) {
        let Some(ghost) = &self.ghost else {
            return;
        };
        let owner = ghost.owner.clone();
        let action = Arc::clone(&ghost.action);
        let validity = self.validity.clone();
        self.pending_action = Some(Arc::new(move |player| {
            if owner
                .as_ref()
                .is_none_or(|owner| owner.matches(&player.get_inventory()))
                && validity.as_ref().is_none_or(|check| check(player))
            {
                action(player, &click);
            }
        }));
    }

    fn ghost_drag(&mut self, slot: i32, button: i32, creative: bool) -> bool {
        let Some(ghost) = &mut self.ghost else {
            return false;
        };
        let phase = button & 3;
        let mode = button >> 2;
        if phase == 0 {
            ghost.drag = (matches!(mode, 0 | 1) || (mode == 2 && creative)).then_some((mode, 0));
            return ghost.drag.is_none();
        }
        let Some((expected, mask)) = ghost.drag.as_mut() else {
            return true;
        };
        if *expected != mode {
            ghost.drag = None;
            self.inner.get_behaviour_mut().drag_slots.clear();
            return true;
        }
        if phase == 1 {
            if let Ok(index) = usize::try_from(slot)
                && index < self.inventory.size()
            {
                *mask |= ghost.samples & (1 << index);
                return true;
            }
            return false;
        }
        let mask = *mask;
        ghost.drag = None;
        if phase != 2 || mask == 0 {
            return phase != 2;
        }
        self.inner.get_behaviour_mut().drag_slots.clear();
        let cursor = self.cursor_stack();
        if !cursor.is_empty() {
            self.queue_ghost_click(GhostClick {
                kind: GhostClickKind::Drag,
                slot: None,
                player_slot: None,
                button: mode,
                drag_slots: mask,
                stack: ItemStack::EMPTY.clone(),
                cursor,
            });
        }
        true
    }

    fn handle_ghost_click(
        &mut self,
        slot: i32,
        button: i32,
        action: &SlotActionType,
        player: &dyn InventoryPlayer,
    ) -> bool {
        let Some(ghost) = &mut self.ghost else {
            return false;
        };
        if ghost
            .owner
            .as_ref()
            .is_some_and(|owner| owner.blocks_click(self.inventory.size(), slot, button, action))
        {
            return true;
        }
        if *action == SlotActionType::QuickCraft {
            return ghost.owner.is_some()
                && self.ghost_drag(slot, button, player.has_infinite_materials());
        }
        ghost.drag = None;
        self.inner.get_behaviour_mut().drag_slots.clear();
        let Ok(index) = usize::try_from(slot) else {
            return false;
        };
        let container = index < self.inventory.size();
        let sample = container && ghost.samples & (1 << index) != 0;
        if ghost.owner.is_none() && !sample {
            return container;
        }
        let kind = match action {
            SlotActionType::Throw if sample && ghost.owner.is_none() && button == 0 => {
                GhostClickKind::SelectOne
            }
            SlotActionType::Pickup if container && matches!(button, 0 | 1) => {
                GhostClickKind::Pickup
            }
            SlotActionType::QuickMove if (!container || sample) && matches!(button, 0 | 1) => {
                GhostClickKind::QuickMove
            }
            SlotActionType::Clone if sample => return !player.has_infinite_materials(),
            _ => return container,
        };
        let Some(screen_slot) = self.inner.get_behaviour().slots.get(index) else {
            return true;
        };
        let player_slot = (!container).then(|| screen_slot.get_index());
        let stack = if let Some(index) = player_slot {
            self.player_inventory.get_stack(index)
        } else {
            screen_slot.get_stack()
        };
        self.queue_ghost_click(GhostClick {
            kind,
            slot: Some(index),
            player_slot,
            button,
            drag_slots: 0,
            stack,
            cursor: self.cursor_stack(),
        });
        true
    }

    pub fn set_slot_action(&mut self, index: usize, action: MenuAction) -> bool {
        if self
            .access
            .get(index)
            .is_none_or(|slot| slot.take || slot.insert)
            || self.actions.iter().any(|(slot, _)| *slot == index)
        {
            return false;
        }
        self.actions.push((index, action));
        true
    }

    /// Lets the given action slots fire on a left click with a stack on the cursor too.
    /// Fails unless every set bit names an action slot.
    pub fn accept_cursor_clicks(&mut self, slots: u64) -> bool {
        let known = self
            .actions
            .iter()
            .filter_map(|(slot, _)| {
                u32::try_from(*slot)
                    .ok()
                    .and_then(|slot| 1u64.checked_shl(slot))
            })
            .fold(0, |mask, bit| mask | bit);
        if slots & !known != 0 {
            return false;
        }
        self.cursor_actions = slots;
        true
    }

    #[must_use]
    pub fn cursor_stack(&self) -> ItemStack {
        self.inner
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Retain the cursor for the player's next screen, rather than detaching it
    /// into an unopened handler where ordinary saves cannot observe it.
    pub const fn preserve_cursor_for_reopen(&mut self) {
        self.preserve_cursor_on_close = true;
    }

    /// Replaces the cursor only while it still equals `expected`, then syncs the client.
    pub fn replace_cursor(&mut self, expected: &ItemStack, replacement: ItemStack) -> bool {
        let mut cursor = self
            .inner
            .get_behaviour()
            .cursor_stack
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !cursor.are_equal(expected) {
            return false;
        }
        *cursor = replacement;
        drop(cursor);
        self.send_content_updates();
        true
    }

    fn project_slots(&self, stacks: &[ItemStack]) {
        let mut slots = self
            .trial_inventory
            .stacks
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        for (slot, stack) in slots.iter_mut().zip(stacks) {
            if !same_stack(slot, stack) {
                slot.clone_from(stack);
                if let Some(bundle) = slot.get_data_component_mut::<BundleContentsImpl>() {
                    bundle.selected_item = BundleContentsImpl::NO_SELECTED_ITEM_INDEX;
                }
            }
        }
    }

    fn refresh(&self) {
        self.project_slots(
            &self
                .inventory
                .stacks
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        PlayerSnapshot::capture(&self.player_inventory).project(&self.trial_player);
    }

    #[must_use]
    pub fn is_view_of(&self, inventory: &Arc<MenuInventory>) -> bool {
        Arc::ptr_eq(&self.inventory, inventory)
    }

    /// Restore matching slots first, then fit displaced and loose stacks wherever possible.
    /// A missing target slot means the source stack is loose.
    pub fn restore_matching(
        &mut self,
        player: &dyn InventoryPlayer,
        targets: &[(usize, Option<usize>)],
    ) -> bool {
        if player.is_spectator()
            || !self.can_use(player)
            || self.ghost.is_some()
            || targets.is_empty()
            || targets.len() > self.inventory.size()
        {
            return false;
        }
        let mut sources = [false; 54];
        let mut destinations = [false; 41];
        for &(source, destination) in targets {
            if !self.access.get(source).is_some_and(|access| access.take)
                || std::mem::replace(&mut sources[source], true)
            {
                return false;
            }
            if let Some(slot) = destination
                && (slot >= destinations.len()
                    || (slot >= PlayerInventory::MAIN_SIZE
                        && !self.player_inventory.equipment_slots.contains_key(&slot))
                    || std::mem::replace(&mut destinations[slot], true))
            {
                return false;
            }
        }

        let mut stored = self
            .inventory
            .stacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let before = PlayerSnapshot::capture(&self.player_inventory);
        before.project(&self.trial_player);
        let mut proposed = stored.clone();
        let mut displaced = Vec::new();
        let mut loose = Vec::new();
        for &(source, destination) in targets {
            if proposed[source].is_empty() {
                continue;
            }
            let stack = std::mem::replace(&mut proposed[source], ItemStack::EMPTY.clone());
            if let Some(slot) = destination {
                displaced.push(self.trial_player.get_stack(slot));
                self.trial_player.set_stack(slot, stack);
            } else {
                loose.push(stack);
            }
        }
        if displaced.is_empty() && loose.is_empty() {
            return false;
        }
        displaced.append(&mut loose);
        displaced.retain_mut(|stack| {
            self.trial_player.insert_stack_anywhere(stack);
            !stack.is_empty()
        });
        let after = PlayerSnapshot::capture(&self.trial_player);
        let mut effects = Vec::new();
        after.record_equipment_changes(&before, &self.player_inventory, &mut effects);
        let cursor = self.cursor_stack();
        let save = player.prepare_menu_save(&cursor);
        if !after.commit_with_inventory_event(
            &self.player_inventory,
            &before,
            player,
            |after_player| {
                (self.persist)(
                    player,
                    &MenuTransfer {
                        before_container: &stored,
                        after_container: &proposed,
                        overflow: &displaced,
                        before_player: &before,
                        after_player,
                        before_cursor: &cursor,
                        after_cursor: &cursor,
                        drops: &[],
                        player_save: save.as_ref(),
                    },
                )
            },
        ) {
            drop(stored);
            self.refresh();
            return false;
        }
        self.project_slots(&proposed);
        *stored = proposed;
        drop(stored);
        for effect in effects {
            effect.apply(player);
        }
        self.inner.send_content_updates();
        true
    }
}

impl ScreenHandler for NativeMenu {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    fn take_slot_action(&mut self) -> Option<MenuAction> {
        self.pending_action.take()
    }
    fn can_use(&self, player: &dyn InventoryPlayer) -> bool {
        self.ghost
            .as_ref()
            .and_then(|ghost| ghost.owner.as_ref())
            .is_none_or(|owner| owner.matches(&self.player_inventory))
            && self.validity.as_ref().is_none_or(|check| check(player))
    }
    fn get_behaviour(&self) -> &ScreenHandlerBehaviour {
        self.inner.get_behaviour()
    }
    fn get_behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour {
        self.inner.get_behaviour_mut()
    }
    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot: i32) -> ItemStack {
        self.inner.quick_move(player, slot)
    }

    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        if std::mem::take(&mut self.preserve_cursor_on_close) {
            return;
        }
        settle_cursor(
            player,
            &self.player_inventory,
            &self.trial_player,
            &self.inner.get_behaviour().cursor_stack,
            &*self.persist,
        );
    }

    fn send_content_updates(&mut self) {
        self.refresh();
        self.inner.send_content_updates();
    }

    fn set_selected_bundle_item_index(&mut self, slot_index: i32, selected_item_index: i32) {
        let Ok(index) = usize::try_from(slot_index) else {
            return;
        };
        if self.ghost.as_ref().is_some_and(|ghost| {
            index < self.inventory.size()
                || ghost.owner.as_ref().is_some_and(|owner| {
                    index == self.inventory.size() + 27 + usize::from(owner.slot)
                })
        }) {
            return;
        }
        if index < self.inventory.size() {
            self.inner
                .set_selected_bundle_item_index(slot_index, selected_item_index);
        } else if let Some(slot) = self.inner.get_behaviour().slots.get(index) {
            let mut slots = self
                .player_inventory
                .main_inventory
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(bundle) = slots
                .get_mut(slot.get_index())
                .and_then(|stack| stack.get_data_component_mut::<BundleContentsImpl>())
            {
                bundle.toggle_selected_item(selected_item_index);
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Keep the transaction and its lock and effect ordering together"
    )]
    fn on_slot_click(
        &mut self,
        slot: i32,
        button: i32,
        action: SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        if player.is_spectator() || !self.can_use(player) {
            return;
        }
        if self.handle_ghost_click(slot, button, &action, player) {
            return;
        }
        if let Ok(slot) = usize::try_from(slot)
            && let Some((_, callback)) = self.actions.iter().find(|(index, _)| *index == slot)
        {
            let cursor_allowed = u32::try_from(slot)
                .ok()
                .and_then(|slot| 1u64.checked_shl(slot))
                .is_some_and(|bit| self.cursor_actions & bit != 0);
            if matches!(action, SlotActionType::Pickup)
                && button == 0
                && (cursor_allowed
                    || self
                        .inner
                        .get_behaviour()
                        .cursor_stack
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_empty())
            {
                self.pending_action = Some(Arc::clone(callback));
            }
            return;
        }
        let mut stored = self
            .inventory
            .stacks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let view_is_current = same_stacks(
            &stored,
            &self
                .trial_inventory
                .stacks
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        );
        if !view_is_current {
            self.project_slots(&stored);
            return;
        }
        let before = PlayerSnapshot::capture(&self.player_inventory);
        before.project(&self.trial_player);
        let cursor = self.inner.get_behaviour().cursor_stack.clone();
        let old_cursor = cursor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut effects = Vec::new();
        self.inner.on_slot_click_with_effects(
            slot,
            button,
            action,
            player,
            &mut SlotClickEffects::Staged {
                inventory: &self.trial_player,
                effects: &mut effects,
            },
        );
        let proposed = self
            .trial_inventory
            .stacks
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let changed = !same_stacks(&stored, &proposed);
        let after = PlayerSnapshot::capture(&self.trial_player);
        after.record_equipment_changes(&before, &self.player_inventory, &mut effects);
        let new_cursor = cursor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let drops: Vec<_> = effects
            .iter()
            .filter_map(|effect| match effect {
                SlotClickEffect::Drop(stack, _) => Some(stack.clone()),
                SlotClickEffect::Equipment(..) | SlotClickEffect::ItemAction(_) => None,
            })
            .collect();
        let player_changed = !before.same_state(&after)
            || !same_stack(&old_cursor, &new_cursor)
            || !drops.is_empty();
        let save = (changed || player_changed)
            .then(|| player.prepare_menu_save(&old_cursor))
            .flatten();
        let owner_unchanged = self.ghost.as_ref().is_none_or(|ghost| {
            !changed
                && ghost.owner.as_ref().is_none_or(|owner| {
                    after.selected == owner.slot
                        && same_stack(&after.main[usize::from(owner.slot)], &owner.stack)
                })
        });
        let committed = owner_unchanged
            && after.commit_with_inventory_event(
                &self.player_inventory,
                &before,
                player,
                |after_player| {
                    (!changed && !player_changed)
                        || (self.persist)(
                            player,
                            &MenuTransfer {
                                before_container: &stored,
                                after_container: &proposed,
                                overflow: &[],
                                before_player: &before,
                                after_player,
                                before_cursor: &old_cursor,
                                after_cursor: &new_cursor,
                                drops: &drops,
                                player_save: save.as_ref(),
                            },
                        )
                },
            );
        if committed {
            if changed {
                stored.clone_from(&proposed);
            }
        } else {
            *cursor.lock().unwrap_or_else(PoisonError::into_inner) = old_cursor;
        }
        drop(proposed);
        drop(stored);
        if committed {
            for effect in effects {
                // The saved-data checkpoint owns staged world drops.
                if save.is_some()
                    && let SlotClickEffect::Drop(stack, _) = &effect
                {
                    player.record_durable_menu_drop(stack);
                    continue;
                }
                effect.apply(player);
            }
        } else {
            self.refresh();
            self.inner.sync_state();
        }
    }
}
