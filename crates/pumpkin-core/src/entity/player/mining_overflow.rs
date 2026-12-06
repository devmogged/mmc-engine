//! Optional storage attached to native mining tools.
use std::{collections::BTreeMap, sync::OnceLock};

use crate::entity::{EntityBase, player::Player};
use pumpkin_data::{
    data_component_impl::{ContainerImpl, EquipmentSlot},
    item_stack::ItemStack,
};

static CAPACITIES: OnceLock<BTreeMap<u16, u8>> = OnceLock::new();

pub fn install(capacities: BTreeMap<u16, u8>) -> bool {
    capacities.is_empty() || CAPACITIES.set(capacities).is_ok()
}

fn capacity(tool: &ItemStack) -> Option<u8> {
    CAPACITIES.get()?.get(&tool.item.id).copied()
}

fn merge(into: &mut ItemStack, offered: &mut ItemStack) {
    if offered.is_empty() || into.is_empty() || !into.are_items_and_components_equal(offered) {
        return;
    }
    let add = offered
        .item_count
        .min(into.get_max_stack_size().saturating_sub(into.item_count));
    into.set_count(into.item_count + add);
    offered.decrement(add);
}

fn insert_into(main: &mut [ItemStack], offered: &mut ItemStack) {
    for stack in &mut *main {
        merge(stack, offered);
    }
    for stack in main.iter_mut().filter(|stack| stack.is_empty()) {
        if offered.is_empty() {
            break;
        }
        let count = offered.get_max_stack_size().min(offered.item_count);
        *stack = offered.copy_with_count(count);
        offered.decrement(count);
    }
}

fn store(contents: &mut ContainerImpl, slots: u8, offered: &mut ItemStack) {
    for (_, stack) in &mut contents.items {
        merge(stack, offered);
    }
    while !offered.is_empty()
        && let Some(slot) =
            (0..slots).find(|slot| !contents.items.iter().any(|(used, _)| slot == used))
    {
        let count = offered.get_max_stack_size().min(offered.item_count);
        contents.items.push((slot, offered.copy_with_count(count)));
        offered.decrement(count);
    }
    contents.items.sort_by_key(|(slot, _)| *slot);
}

/// Apply the storage policy to the actual held tool and exact rolled loot.
/// The ordinary block break owns drops returned by this function.
pub fn capture(player: &Player, tool: &ItemStack, mut loot: Vec<ItemStack>) -> Vec<ItemStack> {
    let Some(slots) = capacity(tool) else {
        return loot;
    };
    if loot.is_empty() {
        return loot;
    }
    let inventory = player.inventory();
    let Some(selection) = inventory.try_selection_gate() else {
        return loot;
    };
    let mut equipment = inventory
        .entity_equipment
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut main = inventory
        .main_inventory
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let selected = usize::from(inventory.get_selected_slot());
    if main.iter().any(ItemStack::is_empty) || main[selected].to_nbt() != tool.to_nbt() {
        return loot;
    }
    let mut contents = main[selected]
        .get_data_component::<ContainerImpl>()
        .cloned()
        .unwrap_or(ContainerImpl { items: Vec::new() });
    let mut offhand = equipment.get(&EquipmentSlot::OFF_HAND);
    let mut offhand_changed = false;
    let mut retained = false;
    for stack in &mut loot {
        let offered = stack.item_count;
        merge(&mut main[selected], stack);
        let before = stack.item_count;
        merge(&mut offhand, stack);
        offhand_changed |= before != stack.item_count;
        insert_into(&mut *main, stack);
        store(&mut contents, slots, stack);
        retained |= offered != stack.item_count;
    }
    if !retained {
        return loot;
    }
    if offhand_changed {
        equipment.put(&EquipmentSlot::OFF_HAND, offhand);
    }
    main[selected].set_data_component(contents);
    drop(main);
    drop(equipment);
    drop(selection);
    player.sync_inventory_to_client();
    loot.retain(|stack| !stack.is_empty());
    loot
}

fn take_first_fitting(tool: &mut ItemStack, slots: &mut [ItemStack]) -> bool {
    if capacity(tool).is_none() {
        return false;
    }
    let Some(mut contents) = tool.get_data_component::<ContainerImpl>().cloned() else {
        return false;
    };
    for index in 0..contents.items.len() {
        let (_, stack) = &mut contents.items[index];
        let count = stack.item_count;
        insert_into(slots, stack);
        if stack.item_count != count {
            if stack.is_empty() {
                contents.items.remove(index);
            }
            tool.set_data_component(contents);
            return true;
        }
    }
    false
}

pub(super) fn inventory_tick(player: &Player) {
    if CAPACITIES.get().is_none()
        || !player
            .get_entity()
            .tick_count
            .load(std::sync::atomic::Ordering::Relaxed)
            .unsigned_abs()
            .is_multiple_of(3)
    {
        return;
    }
    let inventory = player.inventory();
    let mut equipment = inventory
        .entity_equipment
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut main = inventory
        .main_inventory
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut changed = false;
    for index in 0..main.len() {
        if capacity(&main[index]).is_none() {
            continue;
        }
        // Leave the slot occupied while returning cargo so it cannot receive its own contents.
        let mut tool = main[index].clone();
        if take_first_fitting(&mut tool, &mut *main) {
            main[index] = tool;
            changed = true;
        }
    }
    let mut offhand = equipment.get(&EquipmentSlot::OFF_HAND);
    if take_first_fitting(&mut offhand, &mut *main) {
        equipment.put(&EquipmentSlot::OFF_HAND, offhand);
        changed = true;
    }
    drop(main);
    drop(equipment);
    if changed {
        player.sync_inventory_to_client();
    }
}

pub(super) fn break_contents(tool: &ItemStack) -> Option<Vec<ItemStack>> {
    capacity(tool)?;
    Some(
        tool.get_data_component::<ContainerImpl>()?
            .items
            .iter()
            .map(|(_, stack)| stack.clone())
            .collect(),
    )
}
