use pumpkin_data::item_stack::ItemStack;
use std::sync::RwLock;

#[expect(clippy::module_inception)]
mod inventory;
mod simple_inventory;

pub use inventory::*;
pub use simple_inventory::*;

/// [`Inventory::update_stack`] for slots behind one lock: the write lock is held from read to
/// write, so a parallel write can't land in between and get overwritten.
// TODO `Inventory::update_stack` promises a write-back only on `true`, but the callback runs on the
// stored slot, so a callback that mutates and returns `false` still changes it. No caller does.
pub fn update_locked_stack<S: AsMut<[ItemStack]> + ?Sized>(
    stacks: &RwLock<S>,
    slot: usize,
    update: &mut dyn FnMut(&mut ItemStack) -> bool,
) -> bool {
    stacks
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
        .get_mut(slot)
        .is_some_and(update)
}

/// Like `update_locked_stack`, but fail on contention and publish only on success.
pub fn try_update_locked_stack<S: AsMut<[ItemStack]> + ?Sized>(
    stacks: &RwLock<S>,
    slot: usize,
    update: &mut dyn FnMut(&mut ItemStack) -> bool,
) -> bool {
    let Ok(mut stacks) = stacks.try_write() else {
        return false;
    };
    let Some(stack) = stacks.as_mut().get_mut(slot) else {
        return false;
    };
    let mut next = stack.clone();
    if !update(&mut next) {
        return false;
    }
    *stack = next;
    true
}

/// Nonblocking atomic update of every slot behind one inventory lock.
/// The callback sees a private copy; false leaves the stored inventory intact.
pub fn try_update_locked_inventory<S: AsMut<[ItemStack]>>(
    stacks: &RwLock<S>,
    update: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
) -> bool {
    let Ok(mut stacks) = stacks.try_write() else {
        return false;
    };
    let current = stacks.as_mut();
    let mut next = current.to_vec();
    if !update(current, &mut next) {
        return false;
    }
    current.clone_from_slice(&next);
    true
}

/// Update one slot inside a lazily-allocated boxed slot array behind an `RwLock`.
/// Avoids allocating the backing array when the container is empty and the update leaves the slot empty.
pub fn update_lazy_locked_stack<const N: usize>(
    stacks: &RwLock<Option<Box<[ItemStack; N]>>>,
    slot: usize,
    update: &mut dyn FnMut(&mut ItemStack) -> bool,
) -> bool {
    if slot >= N {
        return false;
    }
    let mut guard = stacks
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(arr) = guard.as_deref_mut() {
        return update(&mut arr[slot]);
    }
    let mut next = ItemStack::EMPTY.clone();
    if !update(&mut next) {
        return false;
    }
    if !next.is_empty() {
        let mut arr = Box::new(std::array::from_fn(|_| ItemStack::EMPTY.clone()));
        arr[slot] = next;
        *guard = Some(arr);
    }
    true
}

/// Like `update_lazy_locked_stack`, but fail on contention and publish only on success.
pub fn try_update_lazy_locked_stack<const N: usize>(
    stacks: &RwLock<Option<Box<[ItemStack; N]>>>,
    slot: usize,
    update: &mut dyn FnMut(&mut ItemStack) -> bool,
) -> bool {
    if slot >= N {
        return false;
    }
    let Ok(mut guard) = stacks.try_write() else {
        return false;
    };
    let mut next = guard
        .as_deref()
        .map_or_else(|| ItemStack::EMPTY.clone(), |arr| arr[slot].clone());
    if !update(&mut next) {
        return false;
    }
    if let Some(arr) = guard.as_deref_mut() {
        arr[slot] = next;
    } else if !next.is_empty() {
        let mut arr = Box::new(std::array::from_fn(|_| ItemStack::EMPTY.clone()));
        arr[slot] = next;
        *guard = Some(arr);
    }
    true
}

/// Nonblocking atomic update of every slot inside a lazily-allocated boxed slot array.
pub fn try_update_lazy_locked_inventory<const N: usize>(
    stacks: &RwLock<Option<Box<[ItemStack; N]>>>,
    update: &mut dyn FnMut(&[ItemStack], &mut [ItemStack]) -> bool,
) -> bool {
    let Ok(mut guard) = stacks.try_write() else {
        return false;
    };
    if let Some(arr) = guard.as_deref_mut() {
        let mut next = arr.to_vec();
        if !update(arr.as_slice(), &mut next) {
            return false;
        }
        if next.iter().all(ItemStack::is_empty) {
            *guard = None;
        } else {
            arr.clone_from_slice(&next);
        }
        return true;
    }
    let empty: [ItemStack; N] = std::array::from_fn(|_| ItemStack::EMPTY.clone());
    let mut next = empty.to_vec();
    if !update(&empty, &mut next) {
        return false;
    }
    if next.iter().any(|s| !s.is_empty()) {
        let mut arr = Box::new(std::array::from_fn(|_| ItemStack::EMPTY.clone()));
        arr.clone_from_slice(&next);
        *guard = Some(arr);
    }
    true
}

// Utility functions for split_stack
pub fn split_stack_slice(stacks: &mut [ItemStack], slot: usize, amount: u8) -> ItemStack {
    if slot < stacks.len() && !stacks[slot].is_empty() && amount > 0 {
        stacks[slot].split(amount)
    } else {
        ItemStack::EMPTY.clone()
    }
}
