use pumpkin_data::item_stack::ItemStack;
use pumpkin_inventory::crafting::recipe_placement::{Batch, Placement, plan};
pub use pumpkin_inventory::crafting::recipe_provider::IngredientRef as GenericIngredient;

/// Match `PlaceRecipeHelper` on 2x2 and 3x3 grids, including a centered single row/column.
pub(super) fn shaped_slots<'a>(
    grid: &mut [Option<GenericIngredient<'a>>],
    width: usize,
    pattern: &[impl AsRef<str>],
    lookup: impl Fn(char) -> Option<GenericIngredient<'a>>,
) -> bool {
    let Some(row) = pattern.first() else {
        return false;
    };
    let columns = row.as_ref().chars().count();
    if columns == 0 || columns > width || pattern.len() > width {
        return false;
    }
    let x = (width - columns) / 2;
    let y = (width - pattern.len()) / 2;
    for (row, line) in pattern.iter().enumerate() {
        if line.as_ref().chars().count() != columns {
            return false;
        }
        for (col, key) in line.as_ref().chars().enumerate() {
            if key != ' ' {
                let Some(ingredient) = lookup(key) else {
                    return false;
                };
                grid[(row + y) * width + col + x] = Some(ingredient);
            }
        }
    }
    true
}

pub(super) fn plan_placement(
    inputs: &[ItemStack],
    player: &[ItemStack],
    slots: &[Option<GenericIngredient<'_>>],
    shaped: bool,
    all: bool,
) -> Option<Placement> {
    // Only items we actually have can be candidates, even for very large tags.
    let mut ingredients = Vec::with_capacity(slots.len());
    for slot in slots {
        let mut options = Vec::new();
        if let Some(ingredient) = slot {
            for stack in inputs.iter().chain(player) {
                if !stack.is_empty()
                    && !options.contains(&stack.item)
                    && ingredient.match_item(stack.item)
                {
                    options.push(stack.item);
                }
            }
            if options.is_empty() {
                return None;
            }
        }
        ingredients.push(options);
    }
    let batch = if all {
        Batch::Maximum
    } else {
        Batch::Increment
    };
    plan(inputs, player, &ingredients, shaped, batch, &|_, _, _| true)
}
