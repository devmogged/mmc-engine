use std::{
    any::Any,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use crate::inventory::Inventory;
use pumpkin_data::{
    item_stack::ItemStack,
    screen::WindowType,
    statistic::{CustomStatistic, StatisticCategory},
};

use crate::{
    player::player_inventory::PlayerInventory,
    screen_handler::{
        InventoryPlayer, MenuAction, ScreenHandler, ScreenHandlerBehaviour, offer_or_drop_stack,
    },
    slot::{NormalSlot, Slot},
};

type MerchantValidityCheck = Box<dyn Fn(&dyn InventoryPlayer) -> bool + Send + Sync>;
pub type ManagedOfferAction = Arc<dyn Fn(&dyn InventoryPlayer, Option<usize>) + Send + Sync>;

pub struct MerchantScreenHandler {
    pub inventory: Arc<dyn Inventory>,
    behaviour: ScreenHandlerBehaviour,
    selected_offer: usize,
    active_offer: Option<usize>,
    pub offers: Vec<pumpkin_protocol::java::client::play::MerchantOffer>,
    pub on_trade: Option<Box<dyn Fn(usize) + Send + Sync>>,
    pub on_trade_updated: Option<Box<dyn Fn(bool) + Send + Sync>>,
    pub on_close: Option<Box<dyn Fn() + Send + Sync>>,
    pub validity_check: Option<MerchantValidityCheck>,
    result_taken: Arc<AtomicBool>,
    managed_offer: Option<ManagedOfferAction>,
    pending_trade: Option<MenuAction>,
}

impl MerchantScreenHandler {
    pub fn new(
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        inventory: Arc<dyn Inventory>,
        offers: Vec<pumpkin_protocol::java::client::play::MerchantOffer>,
    ) -> Self {
        let result_taken = Arc::new(AtomicBool::new(false));
        let mut behaviour = ScreenHandlerBehaviour::new(sync_id, Some(WindowType::Merchant));
        behaviour.container_slots = 3;
        let mut handler = Self {
            inventory,
            behaviour,
            selected_offer: 0,
            active_offer: None,
            offers,
            on_trade: None,
            on_trade_updated: None,
            on_close: None,
            validity_check: None,
            result_taken: result_taken.clone(),
            managed_offer: None,
            pending_trade: None,
        };

        handler.inventory.on_open();

        for i in 0..2 {
            handler.add_slot(Arc::new(NormalSlot::new(handler.inventory.clone(), i)));
        }
        handler.add_slot(Arc::new(MerchantResultSlot::new(
            handler.inventory.clone(),
            2,
            result_taken,
        )));

        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();
        handler.add_player_slots(&player_inventory);

        handler
    }

    /// Project offers whose settlement is owned by an external transaction.
    /// Projected payment and result items cannot move through the normal handlers.
    pub fn manage_offers(&mut self, action: ManagedOfferAction) {
        self.managed_offer = Some(action);
        self.update_result_slot();
    }

    pub fn managed_cycle_action(&self) -> Option<MenuAction> {
        let cycle = self.managed_offer.clone()?;
        Some(Arc::new(move |player| cycle(player, None)))
    }

    pub fn replace_managed_offers(
        &mut self,
        offers: Vec<pumpkin_protocol::java::client::play::MerchantOffer>,
    ) {
        self.offers = offers;
        if self.selected_offer >= self.offers.len() {
            self.selected_offer = 0;
        }
        self.update_result_slot();
        self.send_content_updates();
    }

    pub fn set_selected_offer(&mut self, index: usize) {
        if index >= self.offers.len() {
            return;
        }
        self.selected_offer = index;
        if self.managed_offer.is_some() {
            self.update_result_slot();
            self.send_content_updates();
            return;
        }
        self.try_move_items(index);
        self.update_result_slot();
        self.notify_trade_updated();
        self.send_content_updates();
    }

    #[must_use]
    pub const fn has_active_offer(&self) -> bool {
        self.active_offer.is_some()
    }

    fn try_move_items(&mut self, index: usize) {
        let Some(offer) = self.offers.get(index) else {
            return;
        };
        let cost_a = offer.base_cost_a.0.as_ref().clone();
        let cost_b = offer.cost_b.as_ref().map(|cost| cost.0.as_ref().clone());
        let player_slots_end = self.get_behaviour().slots.len() as i32;

        for index in 0..2 {
            let mut stack = self.inventory.get_stack(index);
            if !stack.is_empty() && !self.insert_item(&mut stack, 3, player_slots_end, true) {
                return;
            }
            self.inventory.set_stack(index, stack);
        }

        if !self.inventory.get_stack(0).is_empty() || !self.inventory.get_stack(1).is_empty() {
            return;
        }

        self.move_from_inventory_to_payment_slot(0, &cost_a);
        if let Some(cost_b) = cost_b {
            self.move_from_inventory_to_payment_slot(1, &cost_b);
        }
    }

    fn adjusted_cost_a(offer: &pumpkin_protocol::java::client::play::MerchantOffer) -> ItemStack {
        let mut cost = offer.base_cost_a.0.as_ref().clone();
        let demand = i32::from(cost.item_count).saturating_mul(offer.demand) as f32;
        let demand_bonus = (demand * offer.price_multiplier).floor().max(0.0) as i32;
        let count = i32::from(cost.item_count)
            .saturating_add(demand_bonus)
            .saturating_add(offer.special_price)
            .clamp(1, i32::from(cost.get_max_stack_size()));
        cost.set_count(count as u8);
        cost
    }

    fn matches_cost(cost: &ItemStack, input: &ItemStack) -> bool {
        !input.is_empty()
            && cost.are_items_and_components_equal(input)
            && input.item_count >= cost.item_count
    }

    fn satisfies(
        offer: &pumpkin_protocol::java::client::play::MerchantOffer,
        input_a: &ItemStack,
        input_b: &ItemStack,
    ) -> bool {
        Self::matches_cost(&Self::adjusted_cost_a(offer), input_a)
            && offer.cost_b.as_ref().map_or_else(
                || input_b.is_empty(),
                |cost_b| Self::matches_cost(&cost_b.0, input_b),
            )
    }

    fn input_order(
        offer: &pumpkin_protocol::java::client::play::MerchantOffer,
        input_a: &ItemStack,
        input_b: &ItemStack,
    ) -> Option<bool> {
        if Self::satisfies(offer, input_a, input_b) {
            Some(false)
        } else if Self::satisfies(offer, input_b, input_a) {
            Some(true)
        } else {
            None
        }
    }

    fn matching_offer(&self, input_a: &ItemStack, input_b: &ItemStack) -> Option<usize> {
        if self.selected_offer > 0 && self.selected_offer < self.offers.len() {
            return Self::satisfies(&self.offers[self.selected_offer], input_a, input_b)
                .then_some(self.selected_offer);
        }

        self.offers
            .iter()
            .position(|offer| Self::satisfies(offer, input_a, input_b))
    }

    fn find_active_offer(&self, input_a: &ItemStack, input_b: &ItemStack) -> Option<usize> {
        self.matching_offer(input_a, input_b)
            .filter(|&index| !self.offers[index].is_out_of_stock())
            .or_else(|| {
                self.matching_offer(input_b, input_a)
                    .filter(|&index| !self.offers[index].is_out_of_stock())
            })
    }

    fn consume_payment(&self, slot: usize, count: u8) {
        let mut stack = self.inventory.get_stack(slot);
        stack.decrement(count);
        if stack.is_empty() {
            stack = ItemStack::EMPTY.clone();
        }
        self.inventory.set_stack(slot, stack);
        self.get_behaviour().slots[slot].mark_dirty();
    }

    fn complete_trade(&mut self, player: &dyn InventoryPlayer) -> bool {
        let Some(offer_index) = self.active_offer else {
            return false;
        };
        let Some(offer) = self.offers.get(offer_index) else {
            return false;
        };
        if offer.is_out_of_stock() {
            return false;
        }

        let input_a = self.inventory.get_stack(0);
        let input_b = self.inventory.get_stack(1);
        let Some(swapped) = Self::input_order(offer, &input_a, &input_b) else {
            return false;
        };
        let cost_a = Self::adjusted_cost_a(offer).item_count;
        let cost_b = offer.cost_b.as_ref().map(|cost| cost.0.item_count);

        self.consume_payment(usize::from(swapped), cost_a);
        if let Some(cost_b) = cost_b {
            self.consume_payment(usize::from(!swapped), cost_b);
        }
        self.offers[offer_index].uses += 1;

        if let Some(on_trade) = &self.on_trade {
            on_trade(offer_index);
        }
        player.increment_stat(
            StatisticCategory::Custom,
            CustomStatistic::TradedWithVillager as i32,
            1,
        );
        true
    }

    /// Completes a trade selected through Bedrock's item-stack request protocol.
    ///
    /// Bedrock moves the result directly between named containers instead of
    /// sending Java's slot-click action, so the caller has already validated
    /// that the result can be inserted into its destination.
    pub fn complete_bedrock_trade(&mut self, player: &dyn InventoryPlayer) -> bool {
        if self.managed_offer.is_some() || !self.complete_trade(player) {
            return false;
        }
        self.update_result_slot();
        self.notify_trade_updated();
        self.send_content_updates();
        true
    }

    fn can_fully_insert(&self, stack: &ItemStack, start: usize, end: usize) -> bool {
        let mut remaining = stack.item_count;
        for slot in &self.get_behaviour().slots[start..end] {
            if !slot.can_insert(stack) {
                continue;
            }
            let existing = slot.get_cloned_stack();
            let capacity = if existing.is_empty() {
                slot.get_max_item_count_for_stack(stack)
            } else if existing.are_items_and_components_equal(stack)
                && stack.are_items_and_components_equal(&existing)
            {
                slot.get_max_item_count_for_stack(&existing)
                    .saturating_sub(existing.item_count)
            } else {
                0
            };
            remaining = remaining.saturating_sub(capacity);
            if remaining == 0 {
                return true;
            }
        }
        false
    }

    fn move_from_inventory_to_payment_slot(&self, payment_slot: usize, cost: &ItemStack) {
        let mut payment = self.inventory.get_stack(payment_slot);

        for slot in &self.get_behaviour().slots[3..] {
            let mut source = slot.get_stack();
            if source.is_empty()
                || source.item.id != cost.item.id
                || !cost.are_items_and_components_equal(&source)
                || (!payment.is_empty()
                    && (!source.are_items_and_components_equal(&payment)
                        || !payment.are_items_and_components_equal(&source)))
            {
                continue;
            }

            if payment.is_empty() {
                payment = source.copy_with_count(0);
            }
            let moved = source
                .item_count
                .min(source.get_max_stack_size() - payment.item_count);
            payment.increment(moved);
            source.decrement(moved);
            if source.is_empty() {
                source = ItemStack::EMPTY.clone();
            }
            slot.set_stack(source);
            if payment.item_count == payment.get_max_stack_size() {
                break;
            }
        }
        self.inventory.set_stack(payment_slot, payment);
    }

    pub fn update_result_slot(&mut self) {
        if self.managed_offer.is_some() {
            let selected = self.offers.get(self.selected_offer);
            for (slot, stack) in [
                selected.map(Self::adjusted_cost_a),
                selected
                    .and_then(|offer| offer.cost_b.as_ref())
                    .map(|stack| stack.0.as_ref().clone()),
                selected
                    .filter(|offer| !offer.is_out_of_stock())
                    .map(|offer| offer.output.0.as_ref().clone()),
            ]
            .into_iter()
            .enumerate()
            {
                self.inventory
                    .set_stack(slot, stack.unwrap_or_else(|| ItemStack::EMPTY.clone()));
            }
            return;
        }
        let input_a = self.inventory.get_stack(0);
        let input_b = self.inventory.get_stack(1);
        self.active_offer = self.find_active_offer(&input_a, &input_b);

        if let Some(index) = self.active_offer {
            self.inventory
                .set_stack(2, (*self.offers[index].output.0).clone());
        } else {
            self.inventory.set_stack(2, ItemStack::EMPTY.clone());
        }
    }

    fn notify_trade_updated(&self) {
        if self.inventory.get_stack(0).is_empty() && self.inventory.get_stack(1).is_empty() {
            return;
        }
        if let Some(on_trade_updated) = &self.on_trade_updated {
            on_trade_updated(self.active_offer.is_some());
        }
    }
}

impl ScreenHandler for MerchantScreenHandler {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn can_use(&self, player: &dyn InventoryPlayer) -> bool {
        self.validity_check
            .as_ref()
            .is_none_or(|check| check(player))
    }

    fn get_behaviour(&self) -> &ScreenHandlerBehaviour {
        &self.behaviour
    }

    fn get_behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour {
        &mut self.behaviour
    }

    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        if let Some(on_close) = &self.on_close {
            on_close();
        }
        self.default_on_closed(player);
        self.inventory.on_close();
        if self.managed_offer.is_some() {
            self.inventory.clear();
            return;
        }
        // Vanilla drops items from merchant container on close
        for i in 0..2 {
            // Drop inputs only, output is virtual/ghost in some sense or just cleared
            let stack = self.inventory.remove_stack(i);
            if !stack.is_empty() {
                offer_or_drop_stack(player, stack);
            }
        }
        // Clear output slot
        self.inventory.set_stack(2, ItemStack::EMPTY.clone());
    }

    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        const PLAYER_INVENTORY_START: i32 = 3;
        const PLAYER_HOTBAR_START: i32 = 30;

        let slot = self.get_behaviour().slots[slot_index as usize].clone();
        let mut stack = slot.get_cloned_stack();
        if stack.is_empty() {
            return ItemStack::EMPTY.clone();
        }
        let original = stack.clone();
        let player_slots_end = self.get_behaviour().slots.len() as i32;

        if slot_index == 2 {
            if !self.can_fully_insert(
                &stack,
                PLAYER_INVENTORY_START as usize,
                player_slots_end as usize,
            ) || !self.insert_item(&mut stack, PLAYER_INVENTORY_START, player_slots_end, true)
            {
                return ItemStack::EMPTY.clone();
            }
        } else if slot_index < PLAYER_INVENTORY_START {
            if !self.insert_item(&mut stack, PLAYER_INVENTORY_START, player_slots_end, false) {
                return ItemStack::EMPTY.clone();
            }
        } else if slot_index < PLAYER_HOTBAR_START {
            if !self.insert_item(&mut stack, PLAYER_HOTBAR_START, player_slots_end, false) {
                return ItemStack::EMPTY.clone();
            }
        } else if !self.insert_item(
            &mut stack,
            PLAYER_INVENTORY_START,
            PLAYER_HOTBAR_START,
            false,
        ) {
            return ItemStack::EMPTY.clone();
        }

        if stack.item_count == original.item_count {
            return ItemStack::EMPTY.clone();
        }
        if stack.is_empty() {
            slot.set_stack(ItemStack::EMPTY.clone());
        } else {
            slot.set_stack(stack.clone());
        }

        let mut taken = original.clone();
        taken.set_count(original.item_count - stack.item_count);
        slot.on_take_item(player, &taken);
        if slot_index == 2 {
            slot.on_quick_move_crafted(stack, original.clone());
            self.result_taken.store(false, Ordering::Relaxed);
            if !self.complete_trade(player) {
                return ItemStack::EMPTY.clone();
            }
            self.update_result_slot();
        }

        original
    }

    fn on_slot_click(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: pumpkin_protocol::java::server::play::SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        if let Some(action) = &self.managed_offer {
            use pumpkin_protocol::java::server::play::SlotActionType;
            if slot_index == 2
                && button == 0
                && matches!(
                    action_type,
                    SlotActionType::Pickup | SlotActionType::QuickMove
                )
                && self
                    .offers
                    .get(self.selected_offer)
                    .is_some_and(|offer| !offer.is_out_of_stock())
            {
                let action = Arc::clone(action);
                let index = self.selected_offer;
                self.pending_trade = Some(Arc::new(move |player| action(player, Some(index))));
            }
            return;
        }
        if slot_index == 2 {
            self.update_result_slot();
        }
        self.result_taken.store(false, Ordering::Relaxed);
        self.internal_on_slot_click(slot_index, button, action_type, player);
        if self.result_taken.swap(false, Ordering::Relaxed) {
            self.complete_trade(player);
        }
        self.update_result_slot();
        self.notify_trade_updated();
        self.send_content_updates();
    }

    fn take_slot_action(&mut self) -> Option<MenuAction> {
        self.pending_trade.take()
    }
}

struct MerchantResultSlot {
    inventory: Arc<dyn Inventory>,
    index: usize,
    id: AtomicU8,
    result_taken: Arc<AtomicBool>,
}

impl MerchantResultSlot {
    fn new(inventory: Arc<dyn Inventory>, index: usize, result_taken: Arc<AtomicBool>) -> Self {
        Self {
            inventory,
            index,
            id: AtomicU8::new(0),
            result_taken,
        }
    }
}

impl Slot for MerchantResultSlot {
    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.inventory.clone()
    }

    fn get_index(&self) -> usize {
        self.index
    }

    fn set_id(&self, id: usize) {
        self.id.store(id as u8, Ordering::Relaxed);
    }

    fn take_stack(&self, _amount: u8) -> ItemStack {
        self.inventory.remove_stack(self.index)
    }

    fn on_take_item(&self, _player: &dyn InventoryPlayer, _stack: &ItemStack) {
        self.result_taken.store(true, Ordering::Relaxed);
        self.mark_dirty();
    }

    fn can_insert(&self, _stack: &ItemStack) -> bool {
        false
    }

    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
}
