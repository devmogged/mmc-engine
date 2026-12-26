use std::collections::HashSet;
use std::sync::{Arc, OnceLock, RwLock};

use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::DataComponentImpl;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::recipes::{RECIPES_STONECUTTING, RecipeCategoryTypes, StonecutterRecipe};
use pumpkin_data::tag::Taggable;

const INTERNER_SHARDS: usize = 64;
static RECIPE_STR_INTERNER: OnceLock<[RwLock<HashSet<Arc<str>>>; INTERNER_SHARDS]> =
    OnceLock::new();

#[inline]
fn interner_shard(s: &str) -> usize {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in s.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash as usize) & (INTERNER_SHARDS - 1)
}

/// Interns a recipe string into a shared `Arc<str>`.
#[must_use]
pub fn intern_recipe_str(s: &str) -> Arc<str> {
    let shards =
        RECIPE_STR_INTERNER.get_or_init(|| std::array::from_fn(|_| RwLock::new(HashSet::new())));
    let shard = &shards[interner_shard(s)];
    if let Some(existing) = shard
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(s)
    {
        return Arc::clone(existing);
    }
    let mut guard = shard
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = guard.get(s) {
        return Arc::clone(existing);
    }
    let arc: Arc<str> = Arc::from(s);
    guard.insert(Arc::clone(&arc));
    arc
}

/// Drops cached interner references after datapack recipe loading completes.
pub fn clear_recipe_str_interner() {
    if let Some(shards) = RECIPE_STR_INTERNER.get() {
        for shard in shards {
            let mut guard = shard
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clear();
            guard.shrink_to_fit();
        }
    }
}

#[derive(Clone, Debug)]
pub enum OwnedRecipeIngredient {
    Simple(Arc<str>),
    Tagged(Arc<str>),
    OneOf(Vec<Arc<str>>),
}

impl OwnedRecipeIngredient {
    #[must_use]
    pub fn match_item(&self, item: &Item) -> bool {
        match self {
            Self::Simple(id) => item.has_id(id),
            Self::Tagged(tag) => item.is_tagged_with(tag).unwrap_or(false),
            Self::OneOf(ids) => ids.iter().any(|id| item.has_id(id)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct OwnedRecipeResult {
    pub item_id: Arc<str>,
    pub count: u8,
    // TODO: Add components/enchantments if needed for the display result
}

#[derive(Clone, Debug)]
pub enum OwnedCraftingRecipe {
    Native {
        recipe_id: Arc<str>,
        serializer: Arc<str>,
    },
    Dye {
        recipe_id: Option<Arc<str>>,
        category: RecipeCategoryTypes,
        group: Option<Arc<str>>,
        target: OwnedRecipeIngredient,
        dye: OwnedRecipeIngredient,
        result: OwnedRecipeResult,
    },
    Shaped {
        recipe_id: Option<Arc<str>>,
        exclusions: Vec<Arc<str>>,
        category: RecipeCategoryTypes,
        group: Option<Arc<str>>,
        show_notification: bool,
        key: Vec<(char, OwnedRecipeIngredient)>,
        pattern: Vec<Arc<str>>,
        result: OwnedRecipeResult,
    },
    Shapeless {
        recipe_id: Option<Arc<str>>,
        exclusions: Vec<Arc<str>>,
        category: RecipeCategoryTypes,
        group: Option<Arc<str>>,
        ingredients: Vec<OwnedRecipeIngredient>,
        result: OwnedRecipeResult,
    },
}

impl OwnedCraftingRecipe {
    #[must_use]
    pub fn exclusions(&self) -> &[Arc<str>] {
        match self {
            Self::Shaped { exclusions, .. } | Self::Shapeless { exclusions, .. } => exclusions,
            Self::Dye { .. } | Self::Native { .. } => &[],
        }
    }
}

#[derive(Clone, Debug)]
pub struct OwnedCookingRecipe {
    pub recipe_id: Arc<str>,
    pub category: RecipeCategoryTypes,
    pub group: Option<Arc<str>>,
    pub ingredient: OwnedRecipeIngredient,
    pub cooking_time: i32,
    pub experience: f32,
    pub result: OwnedRecipeResult,
}

#[derive(Clone, Debug)]
pub enum OwnedCookingRecipeType {
    Blasting(OwnedCookingRecipe),
    Smelting(OwnedCookingRecipe),
    Smoking(OwnedCookingRecipe),
    CampfireCooking(OwnedCookingRecipe),
}

#[derive(Clone, Debug)]
pub struct OwnedBrewingRecipe {
    pub recipe_id: Arc<str>,
    pub input_item: Arc<str>,
    pub input_potion: Option<Arc<str>>,
    pub reagent: Arc<str>,
    pub output_item: Arc<str>,
    pub output_potion: Option<Arc<str>>,
}

#[derive(Clone, Debug)]
pub struct OwnedStonecutterRecipe {
    pub recipe_id: Arc<str>,
    pub show_notification: bool,
    pub group: Option<Arc<str>>,
    pub ingredient: OwnedRecipeIngredient,
    pub result: OwnedRecipeResult,
}

pub enum StonecuttingRecipe<'a> {
    Vanilla(&'static StonecutterRecipe),
    Dynamic(&'a OwnedStonecutterRecipe),
}

/// The menu sends a button index, so the client and server must filter the same ordered list.
pub fn stonecutting_recipes<'a, S: std::hash::BuildHasher>(
    dynamic: &'a [DynamicRecipe],
    blocked: Option<&'a HashSet<&'static str, S>>,
) -> impl Iterator<Item = StonecuttingRecipe<'a>> {
    RECIPES_STONECUTTING
        .into_iter()
        .filter(move |r| blocked.is_none_or(|ids| !ids.contains(r.recipe_id)))
        .map(StonecuttingRecipe::Vanilla)
        .chain(dynamic.iter().filter_map(|recipe| match recipe {
            DynamicRecipe::Stonecutting(r) => Some(StonecuttingRecipe::Dynamic(r)),
            _ => None,
        }))
}

impl StonecuttingRecipe<'_> {
    #[must_use]
    pub fn matches(&self, item: &Item) -> bool {
        match self {
            Self::Vanilla(r) => r.ingredient.match_item(item),
            Self::Dynamic(r) => r.ingredient.match_item(item),
        }
    }

    #[must_use]
    pub fn result(&self) -> StonecutterRecipeChoice {
        match self {
            Self::Vanilla(r) => StonecutterRecipeChoice {
                result_id: r.result.id.to_string(),
                count: r.result.count,
                components: r.result.components,
            },
            Self::Dynamic(r) => StonecutterRecipeChoice {
                result_id: r.result.item_id.to_string(),
                count: r.result.count,
                components: &[],
            },
        }
    }
}

pub struct StonecutterRecipeChoice {
    pub result_id: String,
    pub count: u8,
    pub components: &'static [(DataComponent, &'static dyn DataComponentImpl)],
}

impl StonecutterRecipeChoice {
    #[must_use]
    pub fn assemble(&self) -> ItemStack {
        let key = self
            .result_id
            .strip_prefix("minecraft:")
            .unwrap_or(&self.result_id);
        let Some(item) = Item::from_registry_key(key) else {
            return ItemStack::EMPTY.clone();
        };
        let mut stack = ItemStack::new(self.count, item);
        for (component, value) in self.components {
            stack.patch.push((*component, Some(value.clone_dyn())));
        }
        stack
    }
}

#[derive(Clone, Debug)]
pub struct OwnedSmithingTransformRecipe {
    pub recipe_id: Arc<str>,
    pub template: OwnedRecipeIngredient,
    pub base: OwnedRecipeIngredient,
    pub addition: OwnedRecipeIngredient,
    pub result: OwnedRecipeResult,
}

#[derive(Clone, Debug)]
pub struct OwnedSmithingTrimRecipe {
    pub recipe_id: Arc<str>,
    pub template: OwnedRecipeIngredient,
    pub base: OwnedRecipeIngredient,
    pub addition: OwnedRecipeIngredient,
    pub pattern: Arc<str>,
}

#[derive(Clone, Debug)]
pub struct OwnedSpecialCraftingRecipe {
    pub recipe_id: Arc<str>,
    pub category: RecipeCategoryTypes,
}

#[derive(Clone, Debug)]
pub enum DynamicRecipe {
    Crafting(OwnedCraftingRecipe),
    Cooking(OwnedCookingRecipeType),
    Brewing(OwnedBrewingRecipe),
    Stonecutting(OwnedStonecutterRecipe),
    SmithingTransform(OwnedSmithingTransformRecipe),
    SmithingTrim(OwnedSmithingTrimRecipe),
    SpecialCrafting(OwnedSpecialCraftingRecipe),
}

impl DynamicRecipe {
    #[must_use]
    pub fn recipe_id(&self) -> Option<&str> {
        match self {
            Self::Crafting(
                OwnedCraftingRecipe::Shaped { recipe_id, .. }
                | OwnedCraftingRecipe::Shapeless { recipe_id, .. }
                | OwnedCraftingRecipe::Dye { recipe_id, .. },
            ) => recipe_id.as_deref(),
            Self::Crafting(OwnedCraftingRecipe::Native { recipe_id, .. }) => Some(recipe_id),
            Self::Cooking(
                OwnedCookingRecipeType::Blasting(r)
                | OwnedCookingRecipeType::Smelting(r)
                | OwnedCookingRecipeType::Smoking(r)
                | OwnedCookingRecipeType::CampfireCooking(r),
            ) => Some(&r.recipe_id),
            Self::Brewing(r) => Some(&r.recipe_id),
            Self::Stonecutting(r) => Some(&r.recipe_id),
            Self::SmithingTransform(r) => Some(&r.recipe_id),
            Self::SmithingTrim(r) => Some(&r.recipe_id),
            Self::SpecialCrafting(r) => Some(&r.recipe_id),
        }
    }
}
