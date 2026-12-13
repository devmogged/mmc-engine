//! Plan recipe placement on a finite input grid before changing either inventory.
use pumpkin_data::{item::Item, item_stack::ItemStack};

const MAX_INPUTS: usize = 9;

/// Each group holds one exact item/component template and the total available count.
struct Group {
    stack: ItemStack,
    count: usize,
}

fn groups(inputs: &[ItemStack], player: &[ItemStack]) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    for stack in inputs.iter().chain(player).filter(|s| !s.is_empty()) {
        if let Some(group) = groups
            .iter_mut()
            .find(|g| g.stack.are_items_and_components_equal(stack))
        {
            group.count += usize::from(stack.item_count);
        } else {
            groups.push(Group {
                stack: stack.copy_with_count(1),
                count: usize::from(stack.item_count),
            });
        }
    }
    groups
}

fn augment(
    slot: usize,
    edges: &[Vec<usize>],
    owners: &mut [Option<usize>],
    seen: &mut [bool],
) -> bool {
    for &copy in &edges[slot] {
        if std::mem::replace(&mut seen[copy], true) {
            continue;
        }
        if owners[copy].is_none_or(|owner| augment(owner, edges, owners, seen)) {
            owners[copy] = Some(slot);
            return true;
        }
    }
    false
}

/// A capacitated bipartite match, represented by at most nine copies of each group.
/// Augmenting paths preserve narrow tag choices when a broad alternative overlaps.
fn assignment(
    groups: &[Group],
    ingredients: &[Vec<&'static Item>],
    batch: u8,
    accepts: &impl Fn(usize, &ItemStack, u8) -> bool,
) -> Option<Vec<Option<usize>>> {
    let mut copies = Vec::new();
    for (index, group) in groups.iter().enumerate() {
        if group.stack.get_max_stack_size() >= batch {
            copies.extend(std::iter::repeat_n(
                index,
                (group.count / usize::from(batch)).min(ingredients.len()),
            ));
        }
    }
    let mut owners = vec![None; copies.len()];
    let mut edges = Vec::with_capacity(ingredients.len());
    for (slot, alternatives) in ingredients.iter().enumerate() {
        edges.push(
            copies
                .iter()
                .enumerate()
                .filter_map(|(copy, &g)| {
                    let item = &groups[g].stack;
                    (alternatives.contains(&item.item) && accepts(slot, item, batch))
                        .then_some(copy)
                })
                .collect::<Vec<_>>(),
        );
    }
    for (slot, alternatives) in ingredients.iter().enumerate() {
        if !alternatives.is_empty()
            && !augment(slot, &edges, &mut owners, &mut vec![false; copies.len()])
        {
            return None;
        }
    }
    let mut result = vec![None; ingredients.len()];
    for (copy, owner) in owners.into_iter().enumerate() {
        if let Some(slot) = owner {
            result[slot] = Some(copies[copy]);
        }
    }
    Some(result)
}

fn debit(stacks: &mut [ItemStack], template: &ItemStack, mut count: u8) -> u8 {
    if count == 0 {
        return 0;
    }
    for stack in stacks
        .iter_mut()
        .filter(|s| s.are_items_and_components_equal(template))
    {
        let take = count.min(stack.item_count);
        stack.decrement(take);
        if stack.is_empty() {
            stack.clear();
        }
        count -= take;
        if count == 0 {
            break;
        }
    }
    count
}

fn return_to_player(player: &mut [ItemStack], mut stack: ItemStack) -> bool {
    for target in player.iter_mut() {
        if !target.are_items_and_components_equal(&stack) {
            continue;
        }
        let take = stack.item_count.min(
            target
                .get_max_stack_size()
                .saturating_sub(target.item_count),
        );
        target.increment(take);
        stack.decrement(take);
        if stack.is_empty() {
            return true;
        }
    }
    for target in player.iter_mut().filter(|s| s.is_empty()) {
        let take = stack.item_count.min(stack.get_max_stack_size());
        *target = stack.copy_with_count(take);
        stack.decrement(take);
        if stack.is_empty() {
            return true;
        }
    }
    stack.is_empty()
}

pub struct Placement {
    pub input: Vec<ItemStack>,
    pub player: Vec<ItemStack>,
}

#[derive(Clone, Copy)]
pub enum Batch {
    Single,
    Increment,
    Maximum,
}

/// Normal clicks add one craft. Shift-click tries the largest stack that fits.
pub fn plan(
    inputs: &[ItemStack],
    player: &[ItemStack],
    ingredients: &[Vec<&'static Item>],
    shaped: bool,
    batch: Batch,
    accepts: &impl Fn(usize, &ItemStack, u8) -> bool,
) -> Option<Placement> {
    if ingredients.is_empty()
        || ingredients.len() > MAX_INPUTS
        || inputs.len() < ingredients.len()
        || ingredients.iter().all(Vec::is_empty)
    {
        return None;
    }
    let groups = groups(inputs, player);
    let try_count = |count| plan_batch(inputs, player, &groups, ingredients, count, accepts);
    match batch {
        Batch::Single => return try_count(1),
        Batch::Increment => {
            return try_count(
                current_batch(inputs, ingredients, shaped)
                    .unwrap_or(0)
                    .checked_add(1)?,
            );
        }
        Batch::Maximum => {}
    }
    let stack_limit = inputs
        .iter()
        .chain(player)
        .filter(|s| !s.is_empty())
        .map(ItemStack::get_max_stack_size)
        .max()?;
    let upper = ingredients
        .iter()
        .filter(|items| !items.is_empty())
        .map(|items| {
            inputs
                .iter()
                .chain(player)
                .filter(|s| !s.is_empty() && items.contains(&s.item))
                .fold(0u8, |count, stack| count.saturating_add(stack.item_count))
        })
        .min()?
        .min(stack_limit);
    (1..=upper).rev().find_map(try_count)
}

/// Use the existing ingredients first and return unused inputs to the main inventory.
/// Reject the whole transfer if an input would have to be dropped.
fn plan_batch(
    inputs: &[ItemStack],
    player: &[ItemStack],
    groups: &[Group],
    ingredients: &[Vec<&'static Item>],
    batch: u8,
    accepts: &impl Fn(usize, &ItemStack, u8) -> bool,
) -> Option<Placement> {
    let assigned = assignment(groups, ingredients, batch, accepts)?;
    let mut old = inputs.to_vec();
    let mut next_player = player.to_vec();
    let mut next_inputs = vec![ItemStack::EMPTY.clone(); inputs.len()];
    for (slot, group) in assigned.into_iter().enumerate() {
        if let Some(group) = group {
            let stack = &groups[group].stack;
            let rest = debit(&mut old, stack, batch);
            if debit(&mut next_player, stack, rest) != 0 {
                return None;
            }
            next_inputs[slot] = stack.copy_with_count(batch);
        }
    }
    for remaining in old.into_iter().filter(|s| !s.is_empty()) {
        if !return_to_player(&mut next_player, remaining) {
            return None;
        }
    }
    Some(Placement {
        input: next_inputs,
        player: next_player,
    })
}

/// Vanilla normal placement increments an already-matching grid by one batch.
/// Shapeless grids may contain their matching stacks in any order.
fn current_batch(
    inputs: &[ItemStack],
    ingredients: &[Vec<&'static Item>],
    shaped: bool,
) -> Option<u8> {
    let occupied = inputs.iter().filter(|s| !s.is_empty()).collect::<Vec<_>>();
    let nonempty = ingredients.iter().filter(|g| !g.is_empty()).count();
    if occupied.len() != nonempty || nonempty == 0 {
        return None;
    }
    if shaped {
        if inputs
            .iter()
            .enumerate()
            .any(|(i, s)| match ingredients.get(i) {
                Some(group) if !group.is_empty() => s.is_empty() || !group.contains(&s.item),
                _ => !s.is_empty(),
            })
        {
            return None;
        }
    } else {
        // Each occupied slot is distinct, even when two stacks have the same item.
        let single = occupied
            .iter()
            .map(|s| Group {
                stack: s.copy_with_count(1),
                count: 1,
            })
            .collect::<Vec<_>>();
        assignment(&single, ingredients, 1, &|_, _, _| true)?;
    }
    occupied.iter().map(|s| s.item_count).min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipe_placement_reserves_exact_ingredients_and_returns_old_inputs()
    -> Result<(), &'static str> {
        let inputs = [ItemStack::new(1, &Item::DIRT), ItemStack::EMPTY.clone()];
        let inventory = [
            ItemStack::new(2, &Item::STONE),
            ItemStack::new(3, &Item::GRANITE),
        ];
        let ingredients = [vec![&Item::STONE, &Item::GRANITE], vec![&Item::STONE]];
        let place = |ingredients: &[Vec<&'static Item>], batch| {
            plan(
                &inputs,
                &inventory,
                ingredients,
                false,
                batch,
                &|_, _, _| true,
            )
        };
        // Requiring one of each leaves both stacks occupied with nowhere for the dirt.
        let exact = [vec![&Item::GRANITE], vec![&Item::STONE]];
        assert!(place(&exact, Batch::Single).is_none());
        let placement =
            place(&ingredients, Batch::Maximum).ok_or("the stone slot can receive dirt")?;
        assert_eq!(placement.input[0].item, &Item::GRANITE);
        assert_eq!(placement.input[1].item, &Item::STONE);
        assert!(placement.input.iter().all(|s| s.item_count == 2));
        assert_eq!(placement.player[0].item, &Item::DIRT);
        assert_eq!(placement.player[1].item_count, 1);
        Ok(())
    }
}
