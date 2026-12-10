use std::{
    borrow::Cow,
    collections::HashSet,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use pumpkin_data::{
    item::Item,
    recipes::{
        CookingRecipeKind, CookingRecipeType, RECIPES_COOKING, get_cooking_recipe_with_ingredient,
        get_recipe_experience,
    },
};

use pumpkin_inventory::crafting::recipe_provider::RecipeProvider;
pub use pumpkin_protocol::codec::recipe::DynamicRecipe;
use pumpkin_protocol::codec::recipe::{OwnedCookingRecipe, OwnedCookingRecipeType};

use crate::world::World;

#[derive(Clone)]
pub struct CookingRecipe {
    pub id: Cow<'static, str>,
    pub result: &'static Item,
    pub count: u8,
    pub ticks: i32,
}

const fn cooking_definition(
    recipe: &DynamicRecipe,
) -> Option<(CookingRecipeKind, &OwnedCookingRecipe)> {
    let DynamicRecipe::Cooking(recipe) = recipe else {
        return None;
    };
    Some(match recipe {
        OwnedCookingRecipeType::Blasting(recipe) => (CookingRecipeKind::Blasting, recipe),
        OwnedCookingRecipeType::Smelting(recipe) => (CookingRecipeKind::Smelting, recipe),
        OwnedCookingRecipeType::Smoking(recipe) => (CookingRecipeKind::Smoking, recipe),
        OwnedCookingRecipeType::CampfireCooking(recipe) => {
            (CookingRecipeKind::CampfireCooking, recipe)
        }
    })
}

pub fn cooking_recipe(
    world: &World,
    item: &Item,
    kind: CookingRecipeKind,
) -> Option<CookingRecipe> {
    if *item == Item::AIR {
        return None;
    }
    if let Some(server) = world.server.upgrade() {
        return server.recipe_manager.cooking_for(item, &kind);
    }
    let recipe = get_cooking_recipe_with_ingredient(item, kind)?;
    Some(CookingRecipe {
        id: Cow::Borrowed(recipe.recipe_id),
        result: Item::from_registry_key(recipe.result.id)?,
        count: recipe.result.count,
        ticks: recipe.cookingtime,
    })
}

pub struct RecipeManager {
    dynamic_recipes: RwLock<Option<Arc<[DynamicRecipe]>>>,
    blocked_vanilla_recipes: RwLock<Option<Arc<HashSet<&'static str>>>>,
    revision: AtomicU64,
}

impl Default for RecipeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RecipeManager {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            dynamic_recipes: RwLock::new(None),
            blocked_vanilla_recipes: RwLock::new(None),
            revision: AtomicU64::new(1),
        }
    }

    fn cooking_for(&self, item: &Item, kind: &CookingRecipeKind) -> Option<CookingRecipe> {
        self.find_cooking(item, kind, |_| true)
    }

    pub fn cooking_choices(
        &self,
        item: &Item,
        kind: &CookingRecipeKind,
        limit: usize,
    ) -> Vec<CookingRecipe> {
        let mut choices = Vec::new();
        let _ = self.find_cooking(item, kind, |recipe| {
            choices.push(recipe.clone());
            choices.len() >= limit
        });
        choices
    }

    pub fn preferred_cooking(
        &self,
        item: &Item,
        kind: &CookingRecipeKind,
        preferred: &str,
    ) -> Option<CookingRecipe> {
        self.find_cooking(item, kind, |recipe| recipe.id == preferred)
    }

    fn find_cooking(
        &self,
        item: &Item,
        kind: &CookingRecipeKind,
        mut accept: impl FnMut(&CookingRecipe) -> bool,
    ) -> Option<CookingRecipe> {
        if *item == Item::AIR {
            return None;
        }
        let dynamic_guard = self
            .dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dynamic = dynamic_guard
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(cooking_definition)
            .filter_map(|(candidate_kind, recipe)| {
                if std::mem::discriminant(kind) != std::mem::discriminant(&candidate_kind)
                    || !recipe.ingredient.match_item(item)
                    || !(1..=i32::from(u16::MAX)).contains(&recipe.cooking_time)
                    || recipe.result.count == 0
                {
                    return None;
                }
                let result = Item::from_registry_key(&recipe.result.item_id)?;
                Some(CookingRecipe {
                    id: Cow::Owned(recipe.recipe_id.to_string()),
                    result,
                    count: recipe.result.count,
                    ticks: recipe.cooking_time,
                })
            })
            .find(&mut accept);
        drop(dynamic_guard);
        dynamic.or_else(|| {
            let blocked = self.blocked_vanilla_recipes();
            RECIPES_COOKING
                .iter()
                .filter_map(|recipe| {
                    let ((CookingRecipeType::Blasting(recipe), CookingRecipeKind::Blasting)
                    | (CookingRecipeType::Smelting(recipe), CookingRecipeKind::Smelting)
                    | (CookingRecipeType::Smoking(recipe), CookingRecipeKind::Smoking)
                    | (
                        CookingRecipeType::CampfireCooking(recipe),
                        CookingRecipeKind::CampfireCooking,
                    )) = (recipe, kind)
                    else {
                        return None;
                    };
                    if blocked
                        .as_ref()
                        .is_some_and(|ids| ids.contains(recipe.recipe_id))
                        || !recipe.ingredient.match_item(item)
                    {
                        return None;
                    }
                    Some(CookingRecipe {
                        id: Cow::Borrowed(recipe.recipe_id),
                        result: Item::from_registry_key(recipe.result.id)?,
                        count: recipe.result.count,
                        ticks: recipe.cookingtime,
                    })
                })
                .find(accept)
        })
    }

    #[must_use]
    pub fn cooking_experience(&self, id: &str) -> Option<f32> {
        self.dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(cooking_definition)
            .find(|(_, recipe)| recipe.recipe_id.as_ref() == id)
            .map(|(_, recipe)| recipe.experience)
            .or_else(|| {
                if self
                    .blocked_vanilla_recipes()
                    .as_ref()
                    .is_some_and(|ids| ids.contains(id))
                {
                    None
                } else {
                    get_recipe_experience(id)
                }
            })
    }

    fn empty_dynamic_recipes() -> Arc<[DynamicRecipe]> {
        static EMPTY: std::sync::OnceLock<Arc<[DynamicRecipe]>> = std::sync::OnceLock::new();
        Arc::clone(EMPTY.get_or_init(|| Arc::from([])))
    }

    pub fn add_recipe(&self, recipe: DynamicRecipe) {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = recipes.as_deref().map_or_else(Vec::new, ToOwned::to_owned);
        next.push(recipe);
        *recipes = Some(Arc::from(next));
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub fn add_recipes(&self, new_recipes: impl IntoIterator<Item = DynamicRecipe>) {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = recipes.as_deref().map_or_else(Vec::new, ToOwned::to_owned);
        next.extend(new_recipes);
        *recipes = (!next.is_empty()).then(|| Arc::from(next));
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub fn set_recipes(&self, new_recipes: Vec<DynamicRecipe>) {
        self.set_datapack_recipes(new_recipes, HashSet::new());
    }

    pub fn set_datapack_recipes(
        &self,
        new_recipes: Vec<DynamicRecipe>,
        mut blocked: HashSet<&'static str>,
    ) {
        blocked.shrink_to_fit();
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *recipes = (!new_recipes.is_empty()).then(|| Arc::from(new_recipes));
        *self
            .blocked_vanilla_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            (!blocked.is_empty()).then(|| Arc::new(blocked));
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub fn clear(&self) {
        self.set_recipes(Vec::new());
    }

    #[must_use]
    pub fn blocked_vanilla_recipes(&self) -> Option<Arc<HashSet<&'static str>>> {
        self.blocked_vanilla_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn get_dynamic_recipes_internal(&self) -> Arc<[DynamicRecipe]> {
        self.dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(Self::empty_dynamic_recipes)
    }
}

impl RecipeProvider for RecipeManager {
    fn blocked_vanilla_recipes(&self) -> Option<Arc<HashSet<&'static str>>> {
        self.blocked_vanilla_recipes()
    }

    fn get_dynamic_recipes(&self) -> Arc<[DynamicRecipe]> {
        self.get_dynamic_recipes_internal()
    }

    fn recipe_revision(&self) -> Option<u64> {
        Some(self.revision.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cooking_choice_is_ordered_by_native_priority_and_resolved_again_after_reload() {
        use pumpkin_protocol::codec::recipe::{OwnedRecipeIngredient, OwnedRecipeResult};
        let manager = RecipeManager::new();
        let recipe = |id: &str, result: &str| {
            DynamicRecipe::Cooking(OwnedCookingRecipeType::Smelting(OwnedCookingRecipe {
                recipe_id: id.into(),
                category: pumpkin_data::recipes::RecipeCategoryTypes::Misc,
                group: None,
                ingredient: OwnedRecipeIngredient::Simple("minecraft:raw_iron".into()),
                cooking_time: 40,
                experience: 0.5,
                result: OwnedRecipeResult {
                    item_id: result.into(),
                    count: 1,
                },
            }))
        };
        let kind = CookingRecipeKind::Smelting;
        manager.set_recipes(vec![
            recipe("test:first", "minecraft:gold_ingot"),
            recipe("test:second", "minecraft:diamond"),
        ]);
        let choices = manager.cooking_choices(&Item::RAW_IRON, &kind, 3);
        assert_eq!(choices.len(), 3);
        assert_eq!(choices[0].id, "test:first");
        assert_eq!(choices[1].id, "test:second");
        assert_eq!(
            manager
                .preferred_cooking(&Item::RAW_IRON, &kind, "test:second")
                .map(|r| r.result),
            Some(&Item::DIAMOND)
        );
        manager.set_recipes(vec![recipe("test:first", "minecraft:gold_ingot")]);
        assert!(
            manager
                .preferred_cooking(&Item::RAW_IRON, &kind, "test:second")
                .is_none()
        );
        assert_eq!(
            manager
                .cooking_for(&Item::RAW_IRON, &kind)
                .map(|r| r.id.into_owned())
                .as_deref(),
            Some("test:first")
        );
    }

    #[test]
    fn generated_cooking_recipe_obeys_pack_filters_and_reload() {
        let manager = RecipeManager::new();
        let id = "minecraft:iron_ingot_from_smelting_raw_iron";
        assert_eq!(
            manager
                .cooking_for(&Item::RAW_IRON, &CookingRecipeKind::Smelting)
                .unwrap()
                .id,
            id
        );
        manager.set_datapack_recipes(Vec::new(), HashSet::from([id]));
        assert!(
            manager
                .cooking_for(&Item::RAW_IRON, &CookingRecipeKind::Smelting)
                .is_none()
        );
        assert!(
            manager
                .cooking_for(&Item::RAW_IRON, &CookingRecipeKind::Blasting)
                .is_some()
        );
        assert!(manager.cooking_experience(id).is_none());
        manager.set_datapack_recipes(Vec::new(), HashSet::new());
        assert!(
            manager
                .cooking_for(&Item::RAW_IRON, &CookingRecipeKind::Smelting)
                .is_some()
        );
    }
}
