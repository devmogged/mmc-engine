use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::packet::clientbound::play::RECIPE_BOOK_ADD;
use pumpkin_data::recipes::{
    CRAFTING_RECIPE_IDS, CookingRecipeType, CraftingRecipeTypes, RECIPES_COOKING, RECIPES_CRAFTING,
    RecipeCategoryTypes, RecipeIngredientTypes, RecipeResultStruct,
};
use pumpkin_macros::java_packet;
use pumpkin_util::version::JavaMinecraftVersion;
use std::borrow::Cow;
use std::{
    collections::{HashMap, HashSet},
    io::Write,
};

use crate::codec::item_stack_seralizer::ItemStackTemplateSerializer;
use crate::{ClientPacket, VarInt, WritingError, ser::NetworkWriteExt};

// Recipe Display type IDs
const RECIPE_DISPLAY_SHAPELESS: i32 = 0;
const RECIPE_DISPLAY_SHAPED: i32 = 1;
const RECIPE_DISPLAY_FURNACE: i32 = 2;

// Slot Display base type IDs (26.2)
const SLOT_DISPLAY_EMPTY: u32 = 0;
const SLOT_DISPLAY_ANY_FUEL: u32 = 1;
const SLOT_DISPLAY_ITEM: u32 = 4;
const SLOT_DISPLAY_ITEM_STACK: u32 = 5;
const SLOT_DISPLAY_COMPOSITE: u32 = 10;

const ENTRY_FLAG_NOTIFICATION: u8 = 0x01;
const ENTRY_FLAG_HIGHLIGHT: u8 = 0x02;

// RecipeBookCategory IDs
const CATEGORY_CRAFTING_BUILDING: i32 = 0;
const CATEGORY_CRAFTING_REDSTONE: i32 = 1;
const CATEGORY_CRAFTING_EQUIPMENT: i32 = 2;
const CATEGORY_CRAFTING_MISC: i32 = 3;
const CATEGORY_FURNACE_FOOD: i32 = 4;
const CATEGORY_FURNACE_BLOCKS: i32 = 5;
const CATEGORY_FURNACE_MISC: i32 = 6;
const CATEGORY_BLAST_FURNACE_BLOCKS: i32 = 7;
const CATEGORY_BLAST_FURNACE_MISC: i32 = 8;
const CATEGORY_SMOKER_FOOD: i32 = 9;
const CATEGORY_CAMPFIRE: i32 = 12;

use crate::codec::recipe::DynamicRecipe;

/// Clientbound packet that adds recipes to the client's recipe book.
/// `replace = true` means the client replaces its current recipe list.
#[java_packet(RECIPE_BOOK_ADD)]
pub struct CRecipeBookAdd<'a> {
    pub replace: bool,
    pub dynamic_recipes: &'a [DynamicRecipe],
}

impl<'a> CRecipeBookAdd<'a> {
    #[must_use]
    pub const fn new(replace: bool, dynamic_recipes: &'a [DynamicRecipe]) -> Self {
        Self {
            replace,
            dynamic_recipes,
        }
    }

    #[must_use]
    pub const fn with_blocked_vanilla(
        self,
        blocked: Option<&'a HashSet<&'static str>>,
    ) -> FilteredRecipeBookAdd<'a> {
        FilteredRecipeBookAdd {
            packet: self,
            blocked,
        }
    }
}

pub struct FilteredRecipeBookAdd<'a> {
    packet: CRecipeBookAdd<'a>,
    blocked: Option<&'a HashSet<&'static str>>,
}

impl crate::MultiVersionJavaPacket for FilteredRecipeBookAdd<'_> {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        <CRecipeBookAdd<'_> as crate::MultiVersionJavaPacket>::to_id(version)
    }
}

impl ClientPacket for FilteredRecipeBookAdd<'_> {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        self.packet
            .write_selected(write, *version, None, self.blocked)
    }
}

/// Adds only the requested recipe displays, retaining their registry-wide display and group IDs.
pub struct CRecipeBookUnlock<'a> {
    pub dynamic_recipes: &'a [DynamicRecipe],
    pub recipe_ids: &'a [&'a str],
    pub blocked_vanilla: Option<&'a HashSet<&'static str>>,
}

impl crate::MultiVersionJavaPacket for CRecipeBookUnlock<'_> {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        <CRecipeBookAdd<'_> as crate::MultiVersionJavaPacket>::to_id(version)
    }
}

impl ClientPacket for CRecipeBookUnlock<'_> {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        CRecipeBookAdd::new(false, self.dynamic_recipes).write_selected(
            write,
            *version,
            Some(self.recipe_ids),
            self.blocked_vanilla,
        )
    }
}

fn recipe_selected(selection: Option<&[&str]>, id: Option<&str>) -> bool {
    selection.is_none_or(|ids| {
        id.is_some_and(|id| {
            let id = id.strip_prefix("minecraft:").unwrap_or(id);
            ids.iter()
                .any(|candidate| candidate.strip_prefix("minecraft:").unwrap_or(candidate) == id)
        })
    })
}

const fn crafting_displayable(recipe: &CraftingRecipeTypes) -> bool {
    !matches!(
        recipe,
        CraftingRecipeTypes::CraftingSpecial(_) | CraftingRecipeTypes::CraftingDecoratedPot { .. }
    )
}

const fn cooking_recipe_id(recipe: &CookingRecipeType) -> &str {
    match recipe {
        CookingRecipeType::Smelting(r)
        | CookingRecipeType::Blasting(r)
        | CookingRecipeType::Smoking(r)
        | CookingRecipeType::CampfireCooking(r) => r.recipe_id,
    }
}

fn write_item_slot_display(
    write: &mut impl Write,
    item: &Item,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    // A custom item id means nothing to the client; a stack display carries its vanilla view.
    if item.id >= Item::VANILLA_COUNT {
        return write_item_stack_slot_display(write, item, 1, version);
    }
    write.write_var_int(&VarInt(SLOT_DISPLAY_ITEM as i32))?;
    write.write_var_int(&VarInt(item.id as i32))?;
    Ok(())
}

fn write_item_stack_slot_display(
    write: &mut impl Write,
    item: &Item,
    count: u8,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    let static_item = Item::from_id(item.id)
        .ok_or_else(|| WritingError::Message(format!("item id {} must exist", item.id)))?;
    let stack = ItemStack::new(count, static_item);
    // A result without an `id` lowers to air, which vanilla rejects as an item stack
    if stack.is_empty() {
        return write_empty_slot_display(write, version);
    }
    write.write_var_int(&VarInt(SLOT_DISPLAY_ITEM_STACK as i32))?;
    ItemStackTemplateSerializer::from(stack).write_with_version(write, &version)
}

fn write_empty_slot_display(
    write: &mut impl Write,
    _version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    write.write_var_int(&VarInt(SLOT_DISPLAY_EMPTY as i32))?;
    Ok(())
}

fn write_any_fuel_slot_display(
    write: &mut impl Write,
    _version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    write.write_var_int(&VarInt(SLOT_DISPLAY_ANY_FUEL as i32))?;
    Ok(())
}

fn resolve_item_tag(tag: &str, version: JavaMinecraftVersion) -> Option<Vec<&'static Item>> {
    let tag = tag.strip_prefix('#').unwrap_or(tag);
    let full_tag = if tag.contains(':') {
        Cow::Borrowed(tag)
    } else {
        Cow::Owned(format!("minecraft:{tag}"))
    };

    let item_names =
        pumpkin_data::tag::get_registry_key_tags(version, pumpkin_data::tag::RegistryKey::Item)
            .and_then(|map| map.get(full_tag.as_ref()))
            .map(|t| t.0)
            .or_else(|| {
                pumpkin_data::tag::get_tag_values(
                    pumpkin_data::tag::RegistryKey::Item,
                    full_tag.as_ref(),
                )
            })
            .unwrap_or_default();

    let mut items: Vec<&'static Item> = item_names
        .iter()
        .filter_map(|name| Item::from_registry_key(name))
        .collect();
    // Mod and datapack tags exist only in the runtime overlay.
    for id in
        pumpkin_data::tag_overlay::members(pumpkin_data::tag::RegistryKey::Item, full_tag.as_ref())
    {
        if let Some(item) = Item::from_id(id)
            && !items.iter().any(|known| known.id == item.id)
        {
            items.push(item);
        }
    }
    if items.is_empty() { None } else { Some(items) }
}

fn write_ingredient_slot_display(
    write: &mut impl Write,
    ingredient: &RecipeIngredientTypes,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    match ingredient {
        RecipeIngredientTypes::Simple(id) => {
            let key = id.strip_prefix("minecraft:").unwrap_or(id);
            if let Some(item) = Item::from_registry_key(key) {
                write_item_slot_display(write, item, version)?;
            } else {
                write_empty_slot_display(write, version)?;
            }
        }
        RecipeIngredientTypes::Tagged(tag) => {
            if let Some(items) = resolve_item_tag(tag, version) {
                if items.len() == 1 {
                    write_item_slot_display(write, items[0], version)?;
                } else {
                    write.write_var_int(&VarInt(SLOT_DISPLAY_COMPOSITE as i32))?;
                    write.write_var_int(&VarInt(items.len() as i32))?;
                    for item in &items {
                        write_item_slot_display(write, item, version)?;
                    }
                }
            } else {
                write_empty_slot_display(write, version)?;
            }
        }
        RecipeIngredientTypes::OneOf(ids) => {
            let mut items: Vec<&Item> = Vec::new();
            for id in *ids {
                let key = id.strip_prefix("minecraft:").unwrap_or(id);
                if let Some(item) = Item::from_registry_key(key) {
                    items.push(item);
                }
            }
            if items.is_empty() {
                write_empty_slot_display(write, version)?;
            } else if items.len() == 1 {
                write_item_slot_display(write, items[0], version)?;
            } else {
                write.write_var_int(&VarInt(SLOT_DISPLAY_COMPOSITE as i32))?;
                write.write_var_int(&VarInt(items.len() as i32))?;
                for item in &items {
                    write_item_slot_display(write, item, version)?;
                }
            }
        }
    }
    Ok(())
}

/// The client-side item IDs an ingredient accepts, or `None` when it cannot be expressed.
///
/// Vanilla's `Ingredient` rejects empty sets and air, and a named tag reference only decodes
/// when the client holds that tag, so requirements are always sent as direct item lists.
fn client_item_ids(items: impl IntoIterator<Item = &'static Item>) -> Option<Vec<i32>> {
    let mut ids = Vec::new();
    for item in items {
        let id = i32::from(item.vanilla_view().id);
        if id != i32::from(Item::AIR.id) && !ids.contains(&id) {
            ids.push(id);
        }
    }
    (!ids.is_empty()).then_some(ids)
}

fn registry_item(id: &str) -> Option<&'static Item> {
    Item::from_registry_key(id.strip_prefix("minecraft:").unwrap_or(id))
}

fn ingredient_requirement(
    ingredient: &RecipeIngredientTypes,
    version: JavaMinecraftVersion,
) -> Option<Vec<i32>> {
    match ingredient {
        RecipeIngredientTypes::Simple(id) => client_item_ids(registry_item(id)),
        RecipeIngredientTypes::Tagged(tag) => client_item_ids(resolve_item_tag(tag, version)?),
        RecipeIngredientTypes::OneOf(ids) => {
            client_item_ids(ids.iter().filter_map(|id| registry_item(id)))
        }
    }
}

/// Write the `craftingRequirements: Option<List<Ingredient>>` field.
///
/// It only drives the recipe book's craftable highlight, so a recipe with an ingredient the
/// client cannot decode is still shown, just without requirements.
fn write_requirements(
    write: &mut impl Write,
    requirements: Option<Vec<Vec<i32>>>,
) -> Result<(), WritingError> {
    let Some(requirements) = requirements else {
        return write.write_bool(false);
    };
    write.write_bool(true)?;
    write.write_var_int(&VarInt(requirements.len() as i32))?;
    for ids in requirements {
        // `ByteBufCodecs.holderSet`: VarInt(n + 1) then n registry IDs.
        write.write_var_int(&VarInt(ids.len() as i32 + 1))?;
        for id in ids {
            write.write_var_int(&VarInt(id))?;
        }
    }
    Ok(())
}

fn write_crafting_requirements(
    write: &mut impl Write,
    slots: &[&RecipeIngredientTypes],
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    let requirements = slots
        .iter()
        .map(|slot| ingredient_requirement(slot, version))
        .collect();
    write_requirements(write, requirements)
}

fn write_result_slot_display(
    write: &mut impl Write,
    result: &RecipeResultStruct,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    let key = result.id.strip_prefix("minecraft:").unwrap_or(result.id);
    if let Some(item) = Item::from_registry_key(key) {
        write_item_stack_slot_display(write, item, result.count, version)?;
    } else {
        write_empty_slot_display(write, version)?;
    }
    Ok(())
}

fn write_optional_var_int(write: &mut impl Write, value: Option<i32>) -> Result<(), WritingError> {
    let encoded = value.map_or(Ok(0), |v| {
        v.checked_add(1)
            .ok_or_else(|| WritingError::Message(format!("group id {v} overflow")))
    })?;
    write.write_var_int(&VarInt(encoded))?;
    Ok(())
}
const fn entry_flags(replace: bool, notification: bool, highlight: bool) -> u8 {
    if replace {
        return 0;
    }

    (if notification {
        ENTRY_FLAG_NOTIFICATION
    } else {
        0
    }) | (if highlight { ENTRY_FLAG_HIGHLIGHT } else { 0 })
}

const fn crafting_category(cat: &RecipeCategoryTypes) -> i32 {
    match cat {
        RecipeCategoryTypes::Equipment => CATEGORY_CRAFTING_EQUIPMENT,
        RecipeCategoryTypes::Building | RecipeCategoryTypes::Blocks => CATEGORY_CRAFTING_BUILDING,
        RecipeCategoryTypes::Restone => CATEGORY_CRAFTING_REDSTONE,
        RecipeCategoryTypes::Food | RecipeCategoryTypes::Misc => CATEGORY_CRAFTING_MISC,
    }
}

/// Write a single `RecipeDisplayEntry` + flags byte.
/// Returns `Ok(true)` if written, `Ok(false)` if skipped (special recipe).
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn write_entry(
    write: &mut impl Write,
    display_id: i32,
    version: JavaMinecraftVersion,
    group_id: Option<i32>,
    flags: u8,
    crafting_table: &Item,
    furnace: &Item,
    blast_furnace: &Item,
    smoker: &Item,
    campfire: &Item,
    crafting_recipe: Option<&CraftingRecipeTypes>,
    cooking_recipe: Option<(&CookingRecipeType, i32)>,
) -> Result<bool, WritingError> {
    if let Some(recipe) = crafting_recipe {
        match recipe {
            CraftingRecipeTypes::CraftingShaped {
                category,
                pattern,
                key,
                result,
                ..
            } => {
                // Compute width and height from pattern
                let height = pattern.len() as i32;
                let width = pattern.first().map_or(0, |r| r.len()) as i32;

                // RecipeDisplayId
                write.write_var_int(&VarInt(display_id))?;
                // RecipeDisplay type = shaped (1)
                write.write_var_int(&VarInt(RECIPE_DISPLAY_SHAPED))?;
                // width, height
                write.write_var_int(&VarInt(width))?;
                write.write_var_int(&VarInt(height))?;
                // ingredients: flat list, row by row
                write.write_var_int(&VarInt(width * height))?;
                for row in *pattern {
                    for ch in row.chars() {
                        if ch == ' ' {
                            write_empty_slot_display(write, version)?;
                        } else if let Some((_, ingredient)) = key.iter().find(|(k, _)| *k == ch) {
                            write_ingredient_slot_display(write, ingredient, version)?;
                        } else {
                            write_empty_slot_display(write, version)?;
                        }
                    }
                }
                // result
                write_result_slot_display(write, result, version)?;
                // craftingStation
                write_item_slot_display(write, crafting_table, version)?;
                // group: OptionalVarInt
                write_optional_var_int(write, group_id)?;
                // category
                write.write_var_int(&VarInt(crafting_category(category)))?;
                // craftingRequirements: one HolderSet per non-empty grid slot
                // (Ingredient cannot be empty, so empty slots must be excluded)
                {
                    let mut slots: Vec<&RecipeIngredientTypes> = Vec::new();
                    for row in *pattern {
                        for ch in row.chars() {
                            if ch != ' '
                                && let Some((_, ing)) = key.iter().find(|(k, _)| *k == ch)
                            {
                                slots.push(ing);
                            }
                        }
                    }
                    write_crafting_requirements(write, &slots, version)?;
                };
                write.write_u8(flags)?;
            }
            CraftingRecipeTypes::CraftingShapeless {
                category,
                ingredients,
                result,
                ..
            } => {
                // RecipeDisplayId
                write.write_var_int(&VarInt(display_id))?;
                // RecipeDisplay type = shapeless (0)
                write.write_var_int(&VarInt(RECIPE_DISPLAY_SHAPELESS))?;
                // ingredients list
                write.write_var_int(&VarInt(ingredients.len() as i32))?;
                for ing in *ingredients {
                    write_ingredient_slot_display(write, ing, version)?;
                }
                // result
                write_result_slot_display(write, result, version)?;
                // craftingStation
                write_item_slot_display(write, crafting_table, version)?;
                // group: OptionalVarInt
                write_optional_var_int(write, group_id)?;
                // category
                write.write_var_int(&VarInt(crafting_category(category)))?;
                // craftingRequirements: one HolderSet per ingredient
                {
                    let slots: Vec<&RecipeIngredientTypes> = ingredients.iter().collect();
                    write_crafting_requirements(write, &slots, version)?;
                };
                write.write_u8(flags)?;
            }
            CraftingRecipeTypes::CraftingTransmute {
                category,
                input,
                material,
                result,
                ..
            } => {
                // Transmute shown as shapeless with 2 ingredients
                write.write_var_int(&VarInt(display_id))?;
                write.write_var_int(&VarInt(RECIPE_DISPLAY_SHAPELESS))?;
                // 2 ingredients
                write.write_var_int(&VarInt(2))?;
                write_ingredient_slot_display(write, input, version)?;
                write_ingredient_slot_display(write, material, version)?;
                write_result_slot_display(write, result, version)?;
                write_item_slot_display(write, crafting_table, version)?;
                write_optional_var_int(write, group_id)?;
                write.write_var_int(&VarInt(crafting_category(category)))?;
                // craftingRequirements: input + material
                write_crafting_requirements(write, &[input, material], version)?;
                write.write_u8(flags)?;
            }
            // Skip special/decorated_pot recipes as they have no useful display
            CraftingRecipeTypes::CraftingDecoratedPot { .. }
            | CraftingRecipeTypes::CraftingSpecial(_) => {
                return Ok(false);
            }
        }
        return Ok(true);
    }

    if let Some((recipe, book_category)) = cooking_recipe {
        let (cooking, station) = match recipe {
            CookingRecipeType::Smelting(r) => (r, furnace),
            CookingRecipeType::Blasting(r) => (r, blast_furnace),
            CookingRecipeType::Smoking(r) => (r, smoker),
            CookingRecipeType::CampfireCooking(r) => (r, campfire),
        };

        write.write_var_int(&VarInt(display_id))?;
        // RecipeDisplay type = furnace (2)
        write.write_var_int(&VarInt(RECIPE_DISPLAY_FURNACE))?;
        // ingredient
        write_ingredient_slot_display(write, &cooking.ingredient, version)?;
        // fuel: AnyFuel
        write_any_fuel_slot_display(write, version)?;
        // result
        write_result_slot_display(write, &cooking.result, version)?;
        // craftingStation
        write_item_slot_display(write, station, version)?;
        // duration
        write.write_var_int(&VarInt(cooking.cookingtime))?;
        // experience
        write.write_f32_be(cooking.experience)?;
        // group: OptionalVarInt
        write_optional_var_int(write, group_id)?;
        // category
        write.write_var_int(&VarInt(book_category))?;
        // craftingRequirements: the single ingredient
        write_crafting_requirements(write, &[&cooking.ingredient], version)?;
        write.write_u8(flags)?;
        return Ok(true);
    }

    Ok(false)
}

impl ClientPacket for CRecipeBookAdd<'_> {
    fn write_packet_data(
        &self,
        write: impl Write,
        version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        self.write_selected(write, *version, None, None)
    }
}

impl CRecipeBookAdd<'_> {
    #[allow(clippy::too_many_lines)]
    fn write_selected(
        &self,
        write: impl Write,
        version: JavaMinecraftVersion,
        selection: Option<&[&str]>,
        blocked: Option<&HashSet<&'static str>>,
    ) -> Result<(), WritingError> {
        let mut write = write;
        let vanilla_selected = |id: &str| {
            blocked.is_none_or(|ids| !ids.contains(id)) && recipe_selected(selection, Some(id))
        };

        // Station items (these IDs are stable across all versions we support)
        let crafting_table = Item::from_registry_key("crafting_table")
            .ok_or_else(|| WritingError::Message("crafting_table item must exist".into()))?;
        let furnace = Item::from_registry_key("furnace")
            .ok_or_else(|| WritingError::Message("furnace item must exist".into()))?;
        let blast_furnace = Item::from_registry_key("blast_furnace")
            .ok_or_else(|| WritingError::Message("blast_furnace item must exist".into()))?;
        let smoker = Item::from_registry_key("smoker")
            .ok_or_else(|| WritingError::Message("smoker item must exist".into()))?;
        let campfire = Item::from_registry_key("campfire")
            .ok_or_else(|| WritingError::Message("campfire item must exist".into()))?;

        // First pass - count and skip CraftingSpecial and CraftingDecoratedPot entries.
        let crafting_count: usize = RECIPES_CRAFTING
            .iter()
            .zip(CRAFTING_RECIPE_IDS)
            .filter(|(recipe, id)| crafting_displayable(recipe) && vanilla_selected(id))
            .count();
        let cooking_count = RECIPES_COOKING
            .iter()
            .filter(|recipe| vanilla_selected(cooking_recipe_id(recipe)))
            .count();
        let dynamic_count = self
            .dynamic_recipes
            .iter()
            .filter(|r| {
                matches!(r, DynamicRecipe::Crafting(_) | DynamicRecipe::Cooking(_))
                    && !matches!(
                        r,
                        DynamicRecipe::Crafting(
                            crate::codec::recipe::OwnedCraftingRecipe::Native { .. }
                        )
                    )
                    && recipe_selected(selection, r.recipe_id())
            })
            .count();
        let total = crafting_count + cooking_count + dynamic_count;

        // Entry count (VarInt)
        write.write_var_int(&VarInt(total as i32))?;

        let mut display_id: i32 = 0;
        let mut group_ids: HashMap<Cow<'_, str>, i32> = HashMap::new();
        let mut next_group_id: i32 = 0;
        let highlight = !self.replace;

        // Write crafting recipes
        for (recipe, id) in RECIPES_CRAFTING.iter().zip(CRAFTING_RECIPE_IDS) {
            let (group, notification) = match recipe {
                CraftingRecipeTypes::CraftingShaped {
                    group,
                    show_notification,
                    ..
                } => (group.map(Cow::Borrowed), *show_notification),
                CraftingRecipeTypes::CraftingShapeless { group, .. }
                | CraftingRecipeTypes::CraftingTransmute { group, .. } => {
                    (group.map(Cow::Borrowed), true)
                }
                CraftingRecipeTypes::CraftingDecoratedPot { .. }
                | CraftingRecipeTypes::CraftingSpecial(_) => (None, true),
            };
            let group_id = resolve_group_id_owned(&mut group_ids, &mut next_group_id, group);
            if !crafting_displayable(recipe) {
                continue;
            }
            if !vanilla_selected(id) {
                display_id += 1;
                continue;
            }
            let flags = entry_flags(self.replace, notification, highlight);
            let written = write_entry(
                &mut write,
                display_id,
                version,
                group_id,
                flags,
                crafting_table,
                furnace,
                blast_furnace,
                smoker,
                campfire,
                Some(recipe),
                None,
            )?;
            if written {
                display_id += 1;
            }
        }

        // Write cooking recipes
        for recipe in RECIPES_COOKING {
            let (book_category, group) = match recipe {
                CookingRecipeType::Smelting(r) => (
                    match r.category {
                        RecipeCategoryTypes::Food => CATEGORY_FURNACE_FOOD,
                        RecipeCategoryTypes::Blocks => CATEGORY_FURNACE_BLOCKS,
                        _ => CATEGORY_FURNACE_MISC,
                    },
                    r.group,
                ),
                CookingRecipeType::Blasting(r) => (
                    match r.category {
                        RecipeCategoryTypes::Blocks => CATEGORY_BLAST_FURNACE_BLOCKS,
                        _ => CATEGORY_BLAST_FURNACE_MISC,
                    },
                    r.group,
                ),
                CookingRecipeType::Smoking(r) => (CATEGORY_SMOKER_FOOD, r.group),
                CookingRecipeType::CampfireCooking(r) => (CATEGORY_CAMPFIRE, r.group),
            };
            let group_id = resolve_group_id_owned(
                &mut group_ids,
                &mut next_group_id,
                group.map(Cow::Borrowed),
            );
            if !vanilla_selected(cooking_recipe_id(recipe)) {
                display_id += 1;
                continue;
            }
            let flags = entry_flags(self.replace, true, highlight);
            write_entry(
                &mut write,
                display_id,
                version,
                group_id,
                flags,
                crafting_table,
                furnace,
                blast_furnace,
                smoker,
                campfire,
                None,
                Some((recipe, book_category)),
            )?;
            display_id += 1;
        }

        // Write dynamic recipes
        for recipe in self.dynamic_recipes {
            let selected = recipe_selected(selection, recipe.recipe_id());
            match recipe {
                DynamicRecipe::Crafting(crafting) => {
                    let (group, flags) = match crafting {
                        crate::codec::recipe::OwnedCraftingRecipe::Native { .. } => continue,
                        crate::codec::recipe::OwnedCraftingRecipe::Shaped {
                            group,
                            show_notification,
                            ..
                        } => (
                            group.as_deref().map(Cow::Borrowed),
                            entry_flags(self.replace, *show_notification, highlight),
                        ),
                        crate::codec::recipe::OwnedCraftingRecipe::Dye { group, .. }
                        | crate::codec::recipe::OwnedCraftingRecipe::Shapeless { group, .. } => (
                            group.as_deref().map(Cow::Borrowed),
                            entry_flags(self.replace, true, highlight),
                        ),
                    };
                    let group_id =
                        resolve_group_id_owned(&mut group_ids, &mut next_group_id, group);
                    if !selected {
                        display_id += 1;
                        continue;
                    }
                    write_dynamic_crafting_entry(
                        &mut write,
                        display_id,
                        version,
                        group_id,
                        flags,
                        crafting_table,
                        crafting,
                    )?;
                }
                DynamicRecipe::Cooking(cooking) => {
                    let (book_category, group, owned_cooking) = match cooking {
                        crate::codec::recipe::OwnedCookingRecipeType::Smelting(r) => (
                            match r.category {
                                RecipeCategoryTypes::Food => CATEGORY_FURNACE_FOOD,
                                RecipeCategoryTypes::Blocks => CATEGORY_FURNACE_BLOCKS,
                                _ => CATEGORY_FURNACE_MISC,
                            },
                            r.group.as_deref().map(Cow::Borrowed),
                            r,
                        ),
                        crate::codec::recipe::OwnedCookingRecipeType::Blasting(r) => (
                            match r.category {
                                RecipeCategoryTypes::Blocks => CATEGORY_BLAST_FURNACE_BLOCKS,
                                _ => CATEGORY_BLAST_FURNACE_MISC,
                            },
                            r.group.as_deref().map(Cow::Borrowed),
                            r,
                        ),
                        crate::codec::recipe::OwnedCookingRecipeType::Smoking(r) => (
                            CATEGORY_SMOKER_FOOD,
                            r.group.as_deref().map(Cow::Borrowed),
                            r,
                        ),
                        crate::codec::recipe::OwnedCookingRecipeType::CampfireCooking(r) => {
                            (CATEGORY_CAMPFIRE, r.group.as_deref().map(Cow::Borrowed), r)
                        }
                    };
                    let station = match cooking {
                        crate::codec::recipe::OwnedCookingRecipeType::Smelting(_) => furnace,
                        crate::codec::recipe::OwnedCookingRecipeType::Blasting(_) => blast_furnace,
                        crate::codec::recipe::OwnedCookingRecipeType::Smoking(_) => smoker,
                        crate::codec::recipe::OwnedCookingRecipeType::CampfireCooking(_) => {
                            campfire
                        }
                    };

                    let group_id =
                        resolve_group_id_owned(&mut group_ids, &mut next_group_id, group);
                    if !selected {
                        display_id += 1;
                        continue;
                    }
                    let flags = entry_flags(self.replace, true, highlight);
                    write_dynamic_cooking_entry(
                        &mut write,
                        display_id,
                        version,
                        group_id,
                        flags,
                        station,
                        owned_cooking,
                        book_category,
                    )?;
                }
                DynamicRecipe::Brewing(_)
                | DynamicRecipe::Stonecutting(_)
                | DynamicRecipe::SmithingTransform(_)
                | DynamicRecipe::SmithingTrim(_)
                | DynamicRecipe::SpecialCrafting(_) => {
                    // Non-crafting/cooking recipes are not displayed in the recipe book
                    continue;
                }
            }
            display_id += 1;
        }

        // replace flag
        write.write_bool(self.replace)?;
        Ok(())
    }
}

fn resolve_group_id_owned<'a>(
    group_ids: &mut HashMap<Cow<'a, str>, i32>,
    next_group_id: &mut i32,
    group: Option<Cow<'a, str>>,
) -> Option<i32> {
    let key = group?;
    Some(*group_ids.entry(key).or_insert_with(|| {
        let id = *next_group_id;
        *next_group_id += 1;
        id
    }))
}

fn write_dynamic_ingredient_slot_display(
    write: &mut impl Write,
    ingredient: &crate::codec::recipe::OwnedRecipeIngredient,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    match ingredient {
        crate::codec::recipe::OwnedRecipeIngredient::Simple(id) => {
            let key = id.strip_prefix("minecraft:").unwrap_or(id);
            if let Some(item) = Item::from_registry_key(key) {
                write_item_slot_display(write, item, version)?;
            } else {
                write_empty_slot_display(write, version)?;
            }
        }
        crate::codec::recipe::OwnedRecipeIngredient::Tagged(tag) => {
            if let Some(items) = resolve_item_tag(tag, version) {
                if items.len() == 1 {
                    write_item_slot_display(write, items[0], version)?;
                } else {
                    write.write_var_int(&VarInt(SLOT_DISPLAY_COMPOSITE as i32))?;
                    write.write_var_int(&VarInt(items.len() as i32))?;
                    for item in &items {
                        write_item_slot_display(write, item, version)?;
                    }
                }
            } else {
                write_empty_slot_display(write, version)?;
            }
        }
        crate::codec::recipe::OwnedRecipeIngredient::OneOf(ids) => {
            let items: Vec<&Item> = ids
                .iter()
                .filter_map(|id| {
                    let key = id.strip_prefix("minecraft:").unwrap_or(id);
                    Item::from_registry_key(key)
                })
                .collect();

            if items.is_empty() {
                write_empty_slot_display(write, version)?;
            } else if items.len() == 1 {
                write_item_slot_display(write, items[0], version)?;
            } else {
                write.write_var_int(&VarInt(SLOT_DISPLAY_COMPOSITE as i32))?;
                write.write_var_int(&VarInt(items.len() as i32))?;
                for item in &items {
                    write_item_slot_display(write, item, version)?;
                }
            }
        }
    }
    Ok(())
}

fn dynamic_ingredient_requirement(
    ingredient: &crate::codec::recipe::OwnedRecipeIngredient,
    version: JavaMinecraftVersion,
) -> Option<Vec<i32>> {
    match ingredient {
        crate::codec::recipe::OwnedRecipeIngredient::Simple(id) => {
            client_item_ids(registry_item(id))
        }
        crate::codec::recipe::OwnedRecipeIngredient::Tagged(tag) => {
            client_item_ids(resolve_item_tag(tag, version)?)
        }
        crate::codec::recipe::OwnedRecipeIngredient::OneOf(ids) => {
            client_item_ids(ids.iter().filter_map(|id| registry_item(id)))
        }
    }
}

fn write_dynamic_requirements<'a>(
    write: &mut impl Write,
    slots: impl IntoIterator<Item = &'a crate::codec::recipe::OwnedRecipeIngredient>,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    let requirements = slots
        .into_iter()
        .map(|slot| dynamic_ingredient_requirement(slot, version))
        .collect();
    write_requirements(write, requirements)
}

fn write_dynamic_result_slot_display(
    write: &mut impl Write,
    result: &crate::codec::recipe::OwnedRecipeResult,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
    let key = result
        .item_id
        .strip_prefix("minecraft:")
        .unwrap_or(&result.item_id);
    if let Some(item) = Item::from_registry_key(key) {
        write_item_stack_slot_display(write, item, result.count, version)?;
    } else {
        write_empty_slot_display(write, version)?;
    }
    Ok(())
}

fn write_dynamic_crafting_entry(
    write: &mut impl Write,
    display_id: i32,
    version: JavaMinecraftVersion,
    group_id: Option<i32>,
    flags: u8,
    crafting_table: &Item,
    recipe: &crate::codec::recipe::OwnedCraftingRecipe,
) -> Result<(), WritingError> {
    match recipe {
        crate::codec::recipe::OwnedCraftingRecipe::Shaped {
            category,
            pattern,
            key,
            result,
            ..
        } => {
            let height = pattern.len() as i32;
            let width = pattern.first().map_or(0, String::len) as i32;

            write.write_var_int(&VarInt(display_id))?;
            write.write_var_int(&VarInt(RECIPE_DISPLAY_SHAPED))?;
            write.write_var_int(&VarInt(width))?;
            write.write_var_int(&VarInt(height))?;
            write.write_var_int(&VarInt(width * height))?;
            for row in pattern {
                for ch in row.chars() {
                    if ch == ' ' {
                        write_empty_slot_display(write, version)?;
                    } else if let Some((_, ingredient)) = key.iter().find(|(k, _)| *k == ch) {
                        write_dynamic_ingredient_slot_display(write, ingredient, version)?;
                    } else {
                        write_empty_slot_display(write, version)?;
                    }
                }
            }
            write_dynamic_result_slot_display(write, result, version)?;
            write_item_slot_display(write, crafting_table, version)?;
            write_optional_var_int(write, group_id)?;
            write.write_var_int(&VarInt(crafting_category(category)))?;

            let mut slots: Vec<&crate::codec::recipe::OwnedRecipeIngredient> = Vec::new();
            for row in pattern {
                for ch in row.chars() {
                    if ch != ' '
                        && let Some((_, ing)) = key.iter().find(|(k, _)| *k == ch)
                    {
                        slots.push(ing);
                    }
                }
            }
            write_dynamic_requirements(write, slots, version)?;
            write.write_u8(flags)?;
        }
        crate::codec::recipe::OwnedCraftingRecipe::Native { .. } => {}
        crate::codec::recipe::OwnedCraftingRecipe::Dye {
            category,
            target,
            dye,
            result,
            ..
        } => {
            // The recipe book shows a minimum two-slot example; actual assembly
            // remains dynamic and preserves the target's components.
            write_dynamic_crafting_entry(
                write,
                display_id,
                version,
                group_id,
                flags,
                crafting_table,
                &crate::codec::recipe::OwnedCraftingRecipe::Shapeless {
                    recipe_id: None,
                    exclusions: Vec::new(),
                    category: category.clone(),
                    group: None,
                    ingredients: vec![target.clone(), dye.clone()],
                    result: result.clone(),
                },
            )?;
        }
        crate::codec::recipe::OwnedCraftingRecipe::Shapeless {
            category,
            ingredients,
            result,
            ..
        } => {
            write.write_var_int(&VarInt(display_id))?;
            write.write_var_int(&VarInt(RECIPE_DISPLAY_SHAPELESS))?;
            write.write_var_int(&VarInt(ingredients.len() as i32))?;
            for ing in ingredients {
                write_dynamic_ingredient_slot_display(write, ing, version)?;
            }
            write_dynamic_result_slot_display(write, result, version)?;
            write_item_slot_display(write, crafting_table, version)?;
            write_optional_var_int(write, group_id)?;
            write.write_var_int(&VarInt(crafting_category(category)))?;

            write_dynamic_requirements(write, ingredients, version)?;
            write.write_u8(flags)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_dynamic_cooking_entry(
    write: &mut impl Write,
    display_id: i32,
    version: JavaMinecraftVersion,
    group_id: Option<i32>,
    flags: u8,
    station: &Item,
    cooking: &crate::codec::recipe::OwnedCookingRecipe,
    book_category: i32,
) -> Result<(), WritingError> {
    write.write_var_int(&VarInt(display_id))?;
    write.write_var_int(&VarInt(RECIPE_DISPLAY_FURNACE))?;
    write_dynamic_ingredient_slot_display(write, &cooking.ingredient, version)?;
    write_any_fuel_slot_display(write, version)?;
    write_dynamic_result_slot_display(write, &cooking.result, version)?;
    write_item_slot_display(write, station, version)?;
    write.write_var_int(&VarInt(cooking.cooking_time))?;
    write.write_f32_be(cooking.experience)?;
    write_optional_var_int(write, group_id)?;
    write.write_var_int(&VarInt(book_category))?;
    write_dynamic_requirements(write, [&cooking.ingredient], version)?;
    write.write_u8(flags)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::recipe::{OwnedCraftingRecipe, OwnedRecipeIngredient, OwnedRecipeResult};
    use crate::ser::NetworkReadExt;

    #[test]
    fn air_result_writes_the_empty_slot_display() {
        let result = RecipeResultStruct {
            id: "minecraft:air",
            count: 1,
            components: &[],
        };
        for version in [JavaMinecraftVersion::V_1_21_2, JavaMinecraftVersion::V_26_3] {
            let mut bytes = Vec::new();
            write_result_slot_display(&mut bytes, &result, version).unwrap();
            assert_eq!(bytes, [SLOT_DISPLAY_EMPTY as u8]);
        }
    }

    #[test]
    fn vanilla_recipes_serialize_for_every_recipe_book_version() {
        let packet = CRecipeBookAdd::new(true, &[]);
        for version in [JavaMinecraftVersion::V_1_21_2, JavaMinecraftVersion::V_26_3] {
            packet.write_packet_data(Vec::new(), &version).unwrap();
        }
    }

    #[test]
    fn recipe_reward_only_sends_requested_display_with_original_id() {
        let dynamic = |id: &str| {
            DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
                recipe_id: Some(id.to_owned()),
                exclusions: Vec::new(),
                category: RecipeCategoryTypes::Misc,
                group: None,
                ingredients: vec![OwnedRecipeIngredient::Simple("minecraft:stick".to_owned())],
                result: OwnedRecipeResult {
                    item_id: "minecraft:torch".to_owned(),
                    count: 1,
                },
            })
        };
        let recipes = [dynamic("mod:first"), dynamic("mod:second")];
        let packet = CRecipeBookUnlock {
            dynamic_recipes: &recipes,
            recipe_ids: &["mod:second", "mod:missing", "mod:second"],
            blocked_vanilla: None,
        };
        let mut bytes = Vec::new();
        packet
            .write_packet_data(&mut bytes, &JavaMinecraftVersion::V_26_3)
            .unwrap();
        let mut data = bytes.as_slice();
        assert_eq!(data.get_var_int().unwrap().0, 1);
        let vanilla_count = RECIPES_CRAFTING
            .iter()
            .filter(|r| crafting_displayable(r))
            .count()
            + RECIPES_COOKING.len();
        assert_eq!(data.get_var_int().unwrap().0, vanilla_count as i32 + 1);
        assert_eq!(bytes.last(), Some(&0));
    }

    /// #1147: a mod tag the client doesn't hold, or air, made the client disconnect.
    #[test]
    fn requirements_never_reference_unknown_tags_or_air() {
        let requirements = |ingredient: OwnedRecipeIngredient| {
            let mut bytes = Vec::new();
            write_dynamic_requirements(&mut bytes, [&ingredient], JavaMinecraftVersion::V_26_3)
                .unwrap();
            bytes
        };
        for unknown in [
            OwnedRecipeIngredient::Tagged("c:ingots/not_a_real_tag".to_owned()),
            OwnedRecipeIngredient::Simple("minecraft:air".to_owned()),
            OwnedRecipeIngredient::Simple("mod:not_an_item".to_owned()),
        ] {
            assert_eq!(requirements(unknown), [0], "requirements must be absent");
        }
        let mut expected = vec![1, 1, 2];
        expected
            .write_var_int(&VarInt(i32::from(Item::STICK.id)))
            .unwrap();
        let stick = OwnedRecipeIngredient::Simple("minecraft:stick".to_owned());
        assert_eq!(requirements(stick), expected);
        let planks = requirements(OwnedRecipeIngredient::Tagged("minecraft:planks".to_owned()));
        assert!(planks.len() > 3 && planks[..2] == [1, 1]);
    }

    #[test]
    fn filtered_vanilla_recipe_is_not_unlocked() {
        let blocked = HashSet::from(["minecraft:bookshelf"]);
        let packet = CRecipeBookUnlock {
            dynamic_recipes: &[],
            recipe_ids: &["bookshelf", "oak_planks"],
            blocked_vanilla: Some(&blocked),
        };
        let mut bytes = Vec::new();
        packet
            .write_packet_data(&mut bytes, &JavaMinecraftVersion::V_26_3)
            .unwrap();
        assert_eq!(bytes.as_slice().get_var_int().unwrap().0, 1);
    }

    #[test]
    fn recipe_reward_can_select_a_vanilla_recipe_by_id() {
        let packet = CRecipeBookUnlock {
            dynamic_recipes: &[],
            recipe_ids: &["oak_planks"],
            blocked_vanilla: None,
        };
        let mut bytes = Vec::new();
        packet
            .write_packet_data(&mut bytes, &JavaMinecraftVersion::V_26_3)
            .unwrap();
        assert_eq!(bytes.as_slice().get_var_int().unwrap().0, 1);
    }
}
