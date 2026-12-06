use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
};

use pumpkin_data::item_stack::ItemStack;

pub struct Recipe {
    pub input: ItemStack,
    pub ingredient: u16,
    pub output: ItemStack,
}

struct Recipes {
    by_input: HashMap<u16, Vec<Recipe>>,
    ingredients: HashSet<u16>,
}

static RECIPES: OnceLock<Recipes> = OnceLock::new();

pub fn install(recipes: Vec<Recipe>) -> bool {
    let mut by_input = HashMap::<u16, Vec<Recipe>>::new();
    let mut ingredients = HashSet::new();
    for recipe in recipes {
        let group = by_input.entry(recipe.input.item.id).or_default();
        if group.iter().any(|existing| {
            existing.ingredient == recipe.ingredient
                && existing.input.are_items_and_components_equal(&recipe.input)
        }) {
            return false;
        }
        ingredients.insert(recipe.ingredient);
        group.push(recipe);
    }
    RECIPES
        .set(Recipes {
            by_input,
            ingredients,
        })
        .is_ok()
}

fn for_input(input: &ItemStack) -> impl Iterator<Item = &'static Recipe> {
    RECIPES
        .get()
        .and_then(|recipes| recipes.by_input.get(&input.item.id))
        .into_iter()
        .flatten()
        .filter(|recipe| recipe.input.are_items_and_components_equal(input))
}

#[must_use]
pub fn is_input(input: &ItemStack) -> bool {
    for_input(input).next().is_some()
}

#[must_use]
pub fn is_ingredient(item: u16) -> bool {
    RECIPES
        .get()
        .is_some_and(|recipes| recipes.ingredients.contains(&item))
}

#[must_use]
pub fn result(input: &ItemStack, ingredient: u16) -> Option<&'static ItemStack> {
    for_input(input)
        .find(|recipe| recipe.ingredient == ingredient)
        .map(|recipe| &recipe.output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::{data_component_impl::PotionContentsImpl, item::Item};

    #[test]
    fn brewing_input_matches_components_but_not_count() {
        let mut input = ItemStack::new(1, &Item::POTION);
        input.set_data_component(PotionContentsImpl {
            potion_id: None,
            custom_color: None,
            custom_effects: Vec::new(),
            custom_name: Some("test.base".to_owned()),
        });
        let recipe = Recipe {
            input: input.clone(),
            output: ItemStack::new(1, &Item::GLASS_BOTTLE),
            ingredient: Item::REDSTONE.id,
        };
        assert!(install(vec![recipe]));
        assert_eq!(
            result(&input.copy_with_count(2), Item::REDSTONE.id).map(|s| s.item.id),
            Some(Item::GLASS_BOTTLE.id)
        );
        assert!(!is_input(&ItemStack::new(1, &Item::POTION)));
        assert!(result(&input, Item::GLOWSTONE_DUST.id).is_none());
        assert!(is_ingredient(Item::REDSTONE.id));
    }
}
