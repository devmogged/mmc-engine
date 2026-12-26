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
const RECIPE_DISPLAY_STONECUTTER: i32 = 3;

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
const CATEGORY_STONECUTTER: i32 = 10;
const CATEGORY_CAMPFIRE: i32 = 12;

use crate::codec::recipe::DynamicRecipe;

/// Target maximum payload size per `CRecipeBookAdd` packet chunk (1 MiB),
/// staying well below the 2 MiB uncompressed framing limit (`MAX_PACKET_SIZE`)
/// and the client's 8 MiB decompressed packet limit.
pub const MAX_RECIPE_BOOK_CHUNK_BYTES: usize = 1024 * 1024;

/// Pre-encoded `CRecipeBookAdd` payload chunk ready to frame and send.
pub struct CRecipeBookAddChunk {
    data: Vec<u8>,
}

impl CRecipeBookAddChunk {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }
}

impl crate::MultiVersionJavaPacket for CRecipeBookAddChunk {
    fn to_id(version: JavaMinecraftVersion) -> i32 {
        <CRecipeBookAdd<'_> as crate::MultiVersionJavaPacket>::to_id(version)
    }
}

impl ClientPacket for CRecipeBookAddChunk {
    fn write_packet_data(
        &self,
        mut write: impl Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        write.write_slice(&self.data)?;
        Ok(())
    }
}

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
        write_unlock_indexed(
            write,
            *version,
            self.dynamic_recipes,
            self.recipe_ids,
            self.blocked_vanilla,
        )
    }
}

#[derive(Clone, Copy)]
enum IndexedVanillaKind {
    Crafting(usize),
    Cooking(usize),
}

#[derive(Clone, Copy)]
struct IndexedVanillaEntry {
    id: &'static str,
    display_id: i32,
    group_id: Option<i32>,
    kind: IndexedVanillaKind,
}

struct VanillaRecipeIndex {
    by_key: HashMap<&'static str, Vec<IndexedVanillaEntry>>,
    group_ids: HashMap<&'static str, i32>,
    next_group_id: i32,
    next_display_id: i32,
}

fn vanilla_recipe_index() -> &'static VanillaRecipeIndex {
    static INDEX: std::sync::OnceLock<VanillaRecipeIndex> = std::sync::OnceLock::new();
    INDEX.get_or_init(|| {
        let mut by_key: HashMap<&'static str, Vec<IndexedVanillaEntry>> =
            HashMap::with_capacity(RECIPES_CRAFTING.len() + RECIPES_COOKING.len());
        let mut group_ids: HashMap<&'static str, i32> = HashMap::new();
        let mut next_group_id: i32 = 0;
        let mut display_id: i32 = 0;

        for (idx, (recipe, &id)) in RECIPES_CRAFTING.iter().zip(CRAFTING_RECIPE_IDS).enumerate() {
            let group = match recipe {
                CraftingRecipeTypes::CraftingShaped { group, .. }
                | CraftingRecipeTypes::CraftingShapeless { group, .. }
                | CraftingRecipeTypes::CraftingTransmute { group, .. } => *group,
                CraftingRecipeTypes::CraftingDecoratedPot { .. }
                | CraftingRecipeTypes::CraftingSpecial(_) => None,
            };
            let group_id = group.map(|g| {
                *group_ids.entry(g).or_insert_with(|| {
                    let gid = next_group_id;
                    next_group_id += 1;
                    gid
                })
            });
            if !crafting_displayable(recipe) {
                continue;
            }
            let norm = id.strip_prefix("minecraft:").unwrap_or(id);
            by_key.entry(norm).or_default().push(IndexedVanillaEntry {
                id,
                display_id,
                group_id,
                kind: IndexedVanillaKind::Crafting(idx),
            });
            display_id += 1;
        }

        for (idx, recipe) in RECIPES_COOKING.iter().enumerate() {
            let group = match recipe {
                CookingRecipeType::Smelting(r)
                | CookingRecipeType::Blasting(r)
                | CookingRecipeType::Smoking(r)
                | CookingRecipeType::CampfireCooking(r) => r.group,
            };
            let group_id = group.map(|g| {
                *group_ids.entry(g).or_insert_with(|| {
                    let gid = next_group_id;
                    next_group_id += 1;
                    gid
                })
            });
            let id = cooking_recipe_id(recipe);
            let norm = id.strip_prefix("minecraft:").unwrap_or(id);
            by_key.entry(norm).or_default().push(IndexedVanillaEntry {
                id,
                display_id,
                group_id,
                kind: IndexedVanillaKind::Cooking(idx),
            });
            display_id += 1;
        }

        VanillaRecipeIndex {
            by_key,
            group_ids,
            next_group_id,
            next_display_id: display_id,
        }
    })
}

#[derive(Clone, Copy)]
struct IndexedDynamicEntry {
    index: usize,
    display_id: i32,
    group_id: Option<i32>,
}

struct DynamicRecipeIndex {
    ptr: usize,
    len: usize,
    fingerprint: u64,
    by_key: HashMap<String, Vec<IndexedDynamicEntry>>,
}

fn dynamic_recipes_fingerprint(recipes: &[DynamicRecipe]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    recipes.len().hash(&mut hasher);
    for idx in [
        0,
        recipes.len() / 3,
        (recipes.len() * 2) / 3,
        recipes.len().saturating_sub(1),
    ] {
        if let Some(r) = recipes.get(idx) {
            r.recipe_id().hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn dynamic_recipe_index(recipes: &[DynamicRecipe]) -> std::sync::Arc<DynamicRecipeIndex> {
    static CACHE: std::sync::Mutex<Option<std::sync::Arc<DynamicRecipeIndex>>> =
        std::sync::Mutex::new(None);
    let ptr = recipes.as_ptr() as usize;
    let len = recipes.len();
    let fingerprint = dynamic_recipes_fingerprint(recipes);
    if let Some(cached) = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        && cached.ptr == ptr
        && cached.len == len
        && cached.fingerprint == fingerprint
    {
        return std::sync::Arc::clone(cached);
    }

    let vanilla = vanilla_recipe_index();
    let mut group_ids: HashMap<Cow<'_, str>, i32> = vanilla
        .group_ids
        .iter()
        .map(|(&k, &v)| (Cow::Borrowed(k), v))
        .collect();
    let mut next_group_id = vanilla.next_group_id;
    let mut display_id = vanilla.next_display_id;
    let mut by_key: HashMap<String, Vec<IndexedDynamicEntry>> = HashMap::new();

    for (index, recipe) in recipes.iter().enumerate() {
        let group = match recipe {
            DynamicRecipe::Crafting(c) => match c {
                crate::codec::recipe::OwnedCraftingRecipe::Native { .. } => continue,
                crate::codec::recipe::OwnedCraftingRecipe::Shaped { group, .. }
                | crate::codec::recipe::OwnedCraftingRecipe::Dye { group, .. }
                | crate::codec::recipe::OwnedCraftingRecipe::Shapeless { group, .. } => {
                    group.as_deref().map(Cow::Borrowed)
                }
            },
            DynamicRecipe::Cooking(c) => match c {
                crate::codec::recipe::OwnedCookingRecipeType::Smelting(r)
                | crate::codec::recipe::OwnedCookingRecipeType::Blasting(r)
                | crate::codec::recipe::OwnedCookingRecipeType::Smoking(r)
                | crate::codec::recipe::OwnedCookingRecipeType::CampfireCooking(r) => {
                    r.group.as_deref().map(Cow::Borrowed)
                }
            },
            // StonecutterRecipe.group() returns the empty group, even for named inputs.
            DynamicRecipe::Stonecutting(_) => None,
            DynamicRecipe::Brewing(_)
            | DynamicRecipe::SmithingTransform(_)
            | DynamicRecipe::SmithingTrim(_)
            | DynamicRecipe::SpecialCrafting(_) => continue,
        };
        let group_id = resolve_group_id_owned(&mut group_ids, &mut next_group_id, group);
        if let Some(id) = recipe.recipe_id() {
            let norm = id.strip_prefix("minecraft:").unwrap_or(id);
            by_key
                .entry(norm.to_owned())
                .or_default()
                .push(IndexedDynamicEntry {
                    index,
                    display_id,
                    group_id,
                });
        }
        display_id += 1;
    }

    let built = std::sync::Arc::new(DynamicRecipeIndex {
        ptr,
        len,
        fingerprint,
        by_key,
    });
    *CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::sync::Arc::clone(&built));
    built
}

#[derive(Clone, Copy)]
enum MatchedUnlock {
    VanillaCrafting {
        idx: usize,
        display_id: i32,
        group_id: Option<i32>,
    },
    VanillaCooking {
        idx: usize,
        display_id: i32,
        group_id: Option<i32>,
    },
    Dynamic {
        idx: usize,
        display_id: i32,
        group_id: Option<i32>,
    },
}

impl MatchedUnlock {
    const fn display_id(self) -> i32 {
        match self {
            Self::VanillaCrafting { display_id, .. }
            | Self::VanillaCooking { display_id, .. }
            | Self::Dynamic { display_id, .. } => display_id,
        }
    }
}

#[allow(clippy::too_many_lines)]
fn write_unlock_indexed(
    mut write: impl Write,
    version: JavaMinecraftVersion,
    dynamic_recipes: &[DynamicRecipe],
    recipe_ids: &[&str],
    blocked: Option<&HashSet<&'static str>>,
) -> Result<(), WritingError> {
    if recipe_ids.is_empty() {
        write.write_var_int(&VarInt(0))?;
        write.write_bool(false)?;
        return Ok(());
    }
    let vanilla = vanilla_recipe_index();
    let dyn_index = (!dynamic_recipes.is_empty()).then(|| dynamic_recipe_index(dynamic_recipes));
    let mut matched: Vec<MatchedUnlock> = Vec::with_capacity(recipe_ids.len());
    for &requested in recipe_ids {
        let norm = requested.strip_prefix("minecraft:").unwrap_or(requested);
        if let Some(entries) = vanilla.by_key.get(norm) {
            for entry in entries {
                if blocked.is_some_and(|ids| ids.contains(entry.id)) {
                    continue;
                }
                matched.push(match entry.kind {
                    IndexedVanillaKind::Crafting(idx) => MatchedUnlock::VanillaCrafting {
                        idx,
                        display_id: entry.display_id,
                        group_id: entry.group_id,
                    },
                    IndexedVanillaKind::Cooking(idx) => MatchedUnlock::VanillaCooking {
                        idx,
                        display_id: entry.display_id,
                        group_id: entry.group_id,
                    },
                });
            }
        }
        if let Some(dyn_idx) = &dyn_index
            && let Some(entries) = dyn_idx.by_key.get(norm)
        {
            for entry in entries {
                matched.push(MatchedUnlock::Dynamic {
                    idx: entry.index,
                    display_id: entry.display_id,
                    group_id: entry.group_id,
                });
            }
        }
    }
    if matched.is_empty() {
        write.write_var_int(&VarInt(0))?;
        write.write_bool(false)?;
        return Ok(());
    }
    if matched.len() > 1 {
        matched.sort_unstable_by_key(|entry| entry.display_id());
        matched.dedup_by_key(|entry| entry.display_id());
    }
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
    let mut entries = Vec::with_capacity(matched.len() * 64);
    let mut entry_buf = Vec::with_capacity(256);
    let mut count: i32 = 0;
    for item in matched {
        entry_buf.clear();
        match item {
            MatchedUnlock::VanillaCrafting {
                idx,
                display_id,
                group_id,
            } => {
                let recipe = &RECIPES_CRAFTING[idx];
                let notification = match recipe {
                    CraftingRecipeTypes::CraftingShaped {
                        show_notification, ..
                    } => *show_notification,
                    _ => true,
                };
                if write_entry(
                    &mut entry_buf,
                    display_id,
                    version,
                    group_id,
                    entry_flags(false, notification, true),
                    crafting_table,
                    furnace,
                    blast_furnace,
                    smoker,
                    campfire,
                    Some(recipe),
                    None,
                )? {
                    entries.extend_from_slice(&entry_buf);
                    count += 1;
                }
            }
            MatchedUnlock::VanillaCooking {
                idx,
                display_id,
                group_id,
            } => {
                let recipe = &RECIPES_COOKING[idx];
                let book_category = match recipe {
                    CookingRecipeType::Smelting(r) => match r.category {
                        RecipeCategoryTypes::Food => CATEGORY_FURNACE_FOOD,
                        RecipeCategoryTypes::Blocks => CATEGORY_FURNACE_BLOCKS,
                        _ => CATEGORY_FURNACE_MISC,
                    },
                    CookingRecipeType::Blasting(r) => match r.category {
                        RecipeCategoryTypes::Blocks => CATEGORY_BLAST_FURNACE_BLOCKS,
                        _ => CATEGORY_BLAST_FURNACE_MISC,
                    },
                    CookingRecipeType::Smoking(_) => CATEGORY_SMOKER_FOOD,
                    CookingRecipeType::CampfireCooking(_) => CATEGORY_CAMPFIRE,
                };
                write_entry(
                    &mut entry_buf,
                    display_id,
                    version,
                    group_id,
                    entry_flags(false, true, true),
                    crafting_table,
                    furnace,
                    blast_furnace,
                    smoker,
                    campfire,
                    None,
                    Some((recipe, book_category)),
                )?;
                entries.extend_from_slice(&entry_buf);
                count += 1;
            }
            MatchedUnlock::Dynamic {
                idx,
                display_id,
                group_id,
            } => match &dynamic_recipes[idx] {
                DynamicRecipe::Crafting(crafting) => {
                    let flags = match crafting {
                        crate::codec::recipe::OwnedCraftingRecipe::Shaped {
                            show_notification,
                            ..
                        } => entry_flags(false, *show_notification, true),
                        _ => entry_flags(false, true, true),
                    };
                    write_dynamic_crafting_entry(
                        &mut entry_buf,
                        display_id,
                        version,
                        group_id,
                        flags,
                        crafting_table,
                        crafting,
                    )?;
                    entries.extend_from_slice(&entry_buf);
                    count += 1;
                }
                DynamicRecipe::Cooking(cooking) => {
                    let (book_category, owned_cooking, station) = match cooking {
                        crate::codec::recipe::OwnedCookingRecipeType::Smelting(r) => (
                            match r.category {
                                RecipeCategoryTypes::Food => CATEGORY_FURNACE_FOOD,
                                RecipeCategoryTypes::Blocks => CATEGORY_FURNACE_BLOCKS,
                                _ => CATEGORY_FURNACE_MISC,
                            },
                            r,
                            furnace,
                        ),
                        crate::codec::recipe::OwnedCookingRecipeType::Blasting(r) => (
                            match r.category {
                                RecipeCategoryTypes::Blocks => CATEGORY_BLAST_FURNACE_BLOCKS,
                                _ => CATEGORY_BLAST_FURNACE_MISC,
                            },
                            r,
                            blast_furnace,
                        ),
                        crate::codec::recipe::OwnedCookingRecipeType::Smoking(r) => {
                            (CATEGORY_SMOKER_FOOD, r, smoker)
                        }
                        crate::codec::recipe::OwnedCookingRecipeType::CampfireCooking(r) => {
                            (CATEGORY_CAMPFIRE, r, campfire)
                        }
                    };
                    write_dynamic_cooking_entry(
                        &mut entry_buf,
                        display_id,
                        version,
                        group_id,
                        entry_flags(false, true, true),
                        station,
                        owned_cooking,
                        book_category,
                    )?;
                    entries.extend_from_slice(&entry_buf);
                    count += 1;
                }
                DynamicRecipe::Stonecutting(cut) => {
                    write_dynamic_stonecutting_entry(
                        &mut entry_buf,
                        display_id,
                        version,
                        entry_flags(false, cut.show_notification, true),
                        cut,
                    )?;
                    entries.extend_from_slice(&entry_buf);
                    count += 1;
                }
                _ => {}
            },
        }
    }
    write.write_var_int(&VarInt(count))?;
    write.write_slice(&entries)?;
    write.write_bool(false)?;
    Ok(())
}

#[must_use]
pub fn recipe_key_matches(id: &str, requested: &str) -> bool {
    id.strip_prefix("minecraft:").unwrap_or(id)
        == requested.strip_prefix("minecraft:").unwrap_or(requested)
}

fn recipe_selected(selection: Option<&[&str]>, id: Option<&str>) -> bool {
    selection.is_none_or(|ids| {
        id.is_some_and(|id| {
            ids.iter()
                .any(|candidate| recipe_key_matches(id, candidate))
        })
    })
}

const fn crafting_displayable(recipe: &CraftingRecipeTypes) -> bool {
    !matches!(
        recipe,
        CraftingRecipeTypes::CraftingSpecial(_) | CraftingRecipeTypes::CraftingDecoratedPot { .. }
    )
}

/// Display IDs reserve vanilla positions even for recipes hidden by a datapack.
pub fn vanilla_crafting_displays()
-> impl Iterator<Item = (&'static CraftingRecipeTypes, &'static str)> {
    RECIPES_CRAFTING
        .iter()
        .zip(CRAFTING_RECIPE_IDS)
        .filter(|(recipe, _)| crafting_displayable(recipe))
        .map(|(recipe, id)| (recipe, *id))
}

/// Only these entries occupy IDs after the vanilla crafting and cooking displays.
pub fn dynamic_recipe_displays(recipes: &[DynamicRecipe]) -> impl Iterator<Item = &DynamicRecipe> {
    use crate::codec::recipe::OwnedCraftingRecipe;
    recipes.iter().filter(|recipe| {
        matches!(
            recipe,
            DynamicRecipe::Cooking(_)
                | DynamicRecipe::Stonecutting(_)
                | DynamicRecipe::Crafting(
                    OwnedCraftingRecipe::Shaped { .. }
                        | OwnedCraftingRecipe::Shapeless { .. }
                        | OwnedCraftingRecipe::Dye { .. }
                )
        )
    })
}

const fn cooking_recipe_id(recipe: &CookingRecipeType) -> &str {
    match recipe {
        CookingRecipeType::Smelting(r)
        | CookingRecipeType::Blasting(r)
        | CookingRecipeType::Smoking(r)
        | CookingRecipeType::CampfireCooking(r) => r.recipe_id,
    }
}

/// Match recipe keys to the same IDs used by full sync and incremental unlocks.
pub fn recipe_display_ids<'a, S: std::hash::BuildHasher>(
    recipes: &'a [DynamicRecipe],
    blocked: Option<&'a HashSet<&'static str, S>>,
) -> impl Iterator<Item = (usize, Option<&'a str>)> {
    let vanilla = vanilla_crafting_displays()
        .map(|(_, id)| id)
        .chain(RECIPES_COOKING.iter().map(cooking_recipe_id));
    let offset = vanilla_crafting_displays().count() + RECIPES_COOKING.len();
    vanilla
        .enumerate()
        .filter(move |(_, id)| blocked.is_none_or(|ids| !ids.contains(id)))
        .map(|(index, id)| (index, Some(id)))
        .chain(
            dynamic_recipe_displays(recipes)
                .enumerate()
                .map(move |(index, recipe)| (offset + index, recipe.recipe_id())),
        )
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
    write_stack_display(write, ItemStack::new(count, static_item), version)
}

pub(super) fn write_stack_display(
    write: &mut impl Write,
    stack: ItemStack,
    version: JavaMinecraftVersion,
) -> Result<(), WritingError> {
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
        .filter_map(Item::from_registry_key)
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

#[derive(Clone, Copy)]
pub(super) enum IngredientView {
    Carrier,
    VanillaOnly,
}

/// The client-side item IDs an ingredient accepts, or `None` when it cannot be expressed.
///
/// Vanilla's `Ingredient` rejects empty sets and air, and a named tag reference only decodes
/// when the client holds that tag, so requirements are always sent as direct item lists.
fn client_item_ids(
    items: impl IntoIterator<Item = &'static Item>,
    view: IngredientView,
) -> Option<Vec<i32>> {
    let mut ids = Vec::new();
    for item in items {
        if matches!(view, IngredientView::VanillaOnly) && item.id >= Item::VANILLA_COUNT {
            continue;
        }
        let id = i32::from(item.vanilla_view().id);
        if id != i32::from(Item::AIR.id) && !ids.contains(&id) {
            ids.push(id);
        }
    }
    (!ids.is_empty()).then_some(ids)
}

pub(super) fn registry_item(id: &str) -> Option<&'static Item> {
    Item::from_registry_key(id.strip_prefix("minecraft:").unwrap_or(id))
}

pub(super) fn ingredient_requirement(
    ingredient: &RecipeIngredientTypes,
    version: JavaMinecraftVersion,
    view: IngredientView,
) -> Option<Vec<i32>> {
    match ingredient {
        RecipeIngredientTypes::Simple(id) => client_item_ids(registry_item(id), view),
        RecipeIngredientTypes::Tagged(tag) => {
            client_item_ids(resolve_item_tag(tag, version)?, view)
        }
        RecipeIngredientTypes::OneOf(ids) => {
            client_item_ids(ids.iter().filter_map(|id| registry_item(id)), view)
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
        write_holder_set(write, &ids)?;
    }
    Ok(())
}

pub(super) fn write_holder_set(write: &mut impl Write, ids: &[i32]) -> Result<(), WritingError> {
    // `ByteBufCodecs.holderSet`: VarInt(n + 1) then n registry IDs.
    write.write_var_int(&VarInt(ids.len() as i32 + 1))?;
    for &id in ids {
        write.write_var_int(&VarInt(id))?;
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
        .map(|slot| ingredient_requirement(slot, version, IngredientView::Carrier))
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
    /// Splits this recipe-book update into packets whose payloads stay within `max_chunk_bytes`
    /// whenever individual entries fit.
    ///
    /// When `self.replace` is `true`, only the first chunk sets the wire `replace` flag so
    /// subsequent chunks append to the client's recipe book while keeping initial-sync entry flags.
    pub fn encode_chunks(
        &self,
        version: JavaMinecraftVersion,
        blocked: Option<&HashSet<&'static str>>,
        max_chunk_bytes: usize,
    ) -> Result<Vec<CRecipeBookAddChunk>, WritingError> {
        // Entry count VarInt (up to 5 bytes) + replace bool (1 byte).
        const CHUNK_ENVELOPE_BYTES: usize = 6;
        let mut chunks = Vec::new();
        let mut current = Vec::new();
        let mut count: i32 = 0;

        let flush = |chunks: &mut Vec<CRecipeBookAddChunk>,
                     current: &mut Vec<u8>,
                     count: &mut i32|
         -> Result<(), WritingError> {
            let chunk_replace = self.replace && chunks.is_empty();
            let mut data = Vec::with_capacity(CHUNK_ENVELOPE_BYTES + current.len());
            data.write_var_int(&VarInt(*count))?;
            data.extend_from_slice(current);
            data.write_bool(chunk_replace)?;
            chunks.push(CRecipeBookAddChunk { data });
            current.clear();
            *count = 0;
            Ok(())
        };

        self.for_each_entry(version, None, blocked, |entry| {
            if count > 0
                && current
                    .len()
                    .saturating_add(entry.len())
                    .saturating_add(CHUNK_ENVELOPE_BYTES)
                    > max_chunk_bytes
            {
                flush(&mut chunks, &mut current, &mut count)?;
            }
            current.extend_from_slice(entry);
            count += 1;
            Ok(())
        })?;

        if count > 0 || chunks.is_empty() {
            flush(&mut chunks, &mut current, &mut count)?;
        }
        Ok(chunks)
    }

    fn write_selected(
        &self,
        mut write: impl Write,
        version: JavaMinecraftVersion,
        selection: Option<&[&str]>,
        blocked: Option<&HashSet<&'static str>>,
    ) -> Result<(), WritingError> {
        let mut entries = Vec::new();
        let mut count: i32 = 0;
        self.for_each_entry(version, selection, blocked, |entry| {
            entries.extend_from_slice(entry);
            count += 1;
            Ok(())
        })?;
        write.write_var_int(&VarInt(count))?;
        write.write_slice(&entries)?;
        write.write_bool(self.replace)?;
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn for_each_entry(
        &self,
        version: JavaMinecraftVersion,
        selection: Option<&[&str]>,
        blocked: Option<&HashSet<&'static str>>,
        mut emit: impl FnMut(&[u8]) -> Result<(), WritingError>,
    ) -> Result<(), WritingError> {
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

        let mut display_id: i32 = 0;
        let mut group_ids: HashMap<Cow<'_, str>, i32> = HashMap::new();
        let mut next_group_id: i32 = 0;
        let highlight = !self.replace;
        let mut entry_buf = Vec::with_capacity(256);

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
            entry_buf.clear();
            let written = write_entry(
                &mut entry_buf,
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
                emit(&entry_buf)?;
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
            entry_buf.clear();
            write_entry(
                &mut entry_buf,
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
            emit(&entry_buf)?;
        }

        // Write dynamic recipes
        for recipe in dynamic_recipe_displays(self.dynamic_recipes) {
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
                    entry_buf.clear();
                    write_dynamic_crafting_entry(
                        &mut entry_buf,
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
                    entry_buf.clear();
                    write_dynamic_cooking_entry(
                        &mut entry_buf,
                        display_id,
                        version,
                        group_id,
                        flags,
                        station,
                        owned_cooking,
                        book_category,
                    )?;
                }
                DynamicRecipe::Stonecutting(cut) => {
                    if !selected {
                        display_id += 1;
                        continue;
                    }
                    entry_buf.clear();
                    write_dynamic_stonecutting_entry(
                        &mut entry_buf,
                        display_id,
                        version,
                        entry_flags(self.replace, cut.show_notification, highlight),
                        cut,
                    )?;
                }
                DynamicRecipe::Brewing(_)
                | DynamicRecipe::SmithingTransform(_)
                | DynamicRecipe::SmithingTrim(_)
                | DynamicRecipe::SpecialCrafting(_) => {
                    // These recipe kinds do not get a display ID in this implementation.
                    continue;
                }
            }
            display_id += 1;
            emit(&entry_buf)?;
        }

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

pub(super) fn dynamic_ingredient_requirement(
    ingredient: &crate::codec::recipe::OwnedRecipeIngredient,
    version: JavaMinecraftVersion,
    view: IngredientView,
) -> Option<Vec<i32>> {
    match ingredient {
        crate::codec::recipe::OwnedRecipeIngredient::Simple(id) => {
            client_item_ids(registry_item(id), view)
        }
        crate::codec::recipe::OwnedRecipeIngredient::Tagged(tag) => {
            client_item_ids(resolve_item_tag(tag, version)?, view)
        }
        crate::codec::recipe::OwnedRecipeIngredient::OneOf(ids) => {
            client_item_ids(ids.iter().filter_map(|id| registry_item(id)), view)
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
        .map(|slot| dynamic_ingredient_requirement(slot, version, IngredientView::Carrier))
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
            let width = pattern.first().map_or(0, |row| row.len()) as i32;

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

fn write_dynamic_stonecutting_entry(
    write: &mut impl Write,
    display_id: i32,
    version: JavaMinecraftVersion,
    flags: u8,
    cut: &crate::codec::recipe::OwnedStonecutterRecipe,
) -> Result<(), WritingError> {
    write.write_var_int(&VarInt(display_id))?;
    write.write_var_int(&VarInt(RECIPE_DISPLAY_STONECUTTER))?;
    write_dynamic_ingredient_slot_display(write, &cut.ingredient, version)?;
    write_dynamic_result_slot_display(write, &cut.result, version)?;
    write_item_slot_display(write, &Item::STONECUTTER, version)?;
    write_optional_var_int(write, None)?;
    write.write_var_int(&VarInt(CATEGORY_STONECUTTER))?;
    write_dynamic_requirements(write, [&cut.ingredient], version)?;
    write.write_u8(flags)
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
    use crate::{
        codec::recipe::{
            OwnedCookingRecipe, OwnedCookingRecipeType, OwnedCraftingRecipe, OwnedRecipeIngredient,
            OwnedRecipeResult, OwnedStonecutterRecipe,
        },
        ser::NetworkReadExt,
    };

    #[test]
    fn recipe_display_ids_match_single_unlock_in_mixed_pack()
    -> Result<(), Box<dyn std::error::Error>> {
        let ingredient = OwnedRecipeIngredient::Simple("minecraft:stone".into());
        let result = OwnedRecipeResult {
            item_id: "minecraft:diorite".into(),
            count: 1,
        };
        let recipes = [
            DynamicRecipe::Stonecutting(OwnedStonecutterRecipe {
                recipe_id: "test:cut".into(),
                group: Some("ignored-by-stonecutting".into()),
                show_notification: false,
                ingredient: ingredient.clone(),
                result: OwnedRecipeResult {
                    item_id: "minecraft:diorite".into(),
                    count: 2,
                },
            }),
            DynamicRecipe::Cooking(OwnedCookingRecipeType::Smelting(OwnedCookingRecipe {
                recipe_id: "test:cook".into(),
                category: RecipeCategoryTypes::Blocks,
                group: None,
                ingredient: ingredient.clone(),
                result: result.clone(),
                cooking_time: 200,
                experience: 0.1,
            })),
            DynamicRecipe::Crafting(OwnedCraftingRecipe::Native {
                recipe_id: "test:native".into(),
                serializer: "test:native".into(),
            }),
            DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
                recipe_id: Some("test:craft".into()),
                exclusions: Vec::new(),
                category: RecipeCategoryTypes::Blocks,
                group: None,
                ingredients: vec![ingredient],
                result,
            }),
        ];
        let blocked = HashSet::from([CRAFTING_RECIPE_IDS[0]]);
        let ids = recipe_display_ids(&recipes, Some(&blocked))
            .filter(|(_, key)| key.is_some_and(|id| id.starts_with("test:")))
            .collect::<Vec<_>>();
        let offset = vanilla_crafting_displays().count() + RECIPES_COOKING.len();
        assert_eq!(
            ids,
            [
                (offset, Some("test:cut")),
                (offset + 1, Some("test:cook")),
                (offset + 2, Some("test:craft"))
            ]
        );
        let mut bytes = Vec::new();
        CRecipeBookUnlock {
            dynamic_recipes: &recipes,
            recipe_ids: &["test:craft"],
            blocked_vanilla: Some(&blocked),
        }
        .write_packet_data(&mut bytes, &JavaMinecraftVersion::V_26_3)?;
        let mut reader = bytes.as_slice();
        assert_eq!(reader.get_var_int()?.0, 1);
        assert_eq!(reader.get_var_int()?.0, (offset + 2) as i32);
        assert_eq!(reader.get_var_int()?.0, RECIPE_DISPLAY_SHAPELESS);

        check_stonecutting_wire(&recipes, &blocked, offset)?;
        Ok(())
    }

    fn check_stonecutting_wire(
        recipes: &[DynamicRecipe],
        blocked: &HashSet<&'static str>,
        offset: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Decode the real fields, not just the ID. A shared encoder bug could
        // otherwise pass a full-versus-incremental byte comparison.
        let version = JavaMinecraftVersion::V_26_3;
        let mut unlock = Vec::new();
        CRecipeBookUnlock {
            dynamic_recipes: recipes,
            recipe_ids: &["test:cut"],
            blocked_vanilla: Some(blocked),
        }
        .write_packet_data(&mut unlock, &version)?;
        let mut reader = unlock.as_slice();
        assert_eq!(reader.get_var_int()?.0, 1);
        assert_eq!(reader.get_var_int()?.0, offset as i32);
        assert_eq!(reader.get_var_int()?.0, 3); // stonecutter display
        assert_eq!(reader.get_var_int()?.0, 4); // simple input
        assert_eq!(reader.get_var_int()?.0, i32::from(Item::STONE.id));
        assert_eq!(reader.get_var_int()?.0, 5); // result stack template
        assert_eq!(reader.get_var_int()?.0, i32::from(Item::DIORITE.id));
        assert_eq!(reader.get_var_int()?.0, 2);
        assert_eq!(reader.get_var_int()?.0, 0); // no added components
        assert_eq!(reader.get_var_int()?.0, 0); // no removed components
        assert_eq!(reader.get_var_int()?.0, 4);
        assert_eq!(reader.get_var_int()?.0, i32::from(Item::STONECUTTER.id));
        assert_eq!(reader.get_var_int()?.0, 0); // absent group
        assert_eq!(reader.get_var_int()?.0, 10); // stonecutter book category
        assert!(reader.get_bool()?); // craftable requirements present
        assert_eq!(reader.get_var_int()?.0, 1);
        assert_eq!(reader.get_var_int()?.0, 2); // direct holder set, one member
        assert_eq!(reader.get_var_int()?.0, i32::from(Item::STONE.id));
        assert_eq!(reader, &[2, 0]); // highlighted with no toast; not replacement
        let mut scanned = Vec::new();
        CRecipeBookAdd::new(false, recipes).write_selected(
            &mut scanned,
            version,
            Some(&["test:cut"]),
            Some(blocked),
        )?;
        assert_eq!(unlock, scanned);
        // The complete replacement packet must advertise the same entry with no toast/highlight.
        let mut advertised = Vec::new();
        let packet = CRecipeBookAdd::new(true, recipes);
        packet.for_each_entry(version, None, Some(blocked), |entry| {
            if entry.starts_with(&unlock[1..unlock.len() - 2]) {
                advertised.push(entry.to_vec());
            }
            Ok(())
        })?;
        let mut expected = unlock[1..unlock.len() - 1].to_vec();
        *expected.last_mut().ok_or("missing flags")? = 0;
        assert_eq!(advertised, [expected]);
        Ok(())
    }

    #[test]
    fn encode_chunks_splits_payload_and_preserves_entries_and_replace_semantics()
    -> Result<(), Box<dyn std::error::Error>> {
        let ingredient = OwnedRecipeIngredient::Simple("minecraft:stone".into());
        let result = OwnedRecipeResult {
            item_id: "minecraft:diorite".into(),
            count: 1,
        };
        let recipes: Vec<DynamicRecipe> = (0..64)
            .map(|i| {
                DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
                    recipe_id: Some(format!("test:chunk_{i}").into()),
                    exclusions: Vec::new(),
                    category: RecipeCategoryTypes::Blocks,
                    group: Some("test:shared_group".into()),
                    ingredients: vec![ingredient.clone()],
                    result: result.clone(),
                })
            })
            .collect();
        let blocked: HashSet<&'static str> = CRAFTING_RECIPE_IDS
            .iter()
            .copied()
            .chain(RECIPES_COOKING.iter().map(cooking_recipe_id))
            .collect();
        let version = JavaMinecraftVersion::V_26_3;

        for replace in [true, false] {
            let packet = CRecipeBookAdd::new(replace, &recipes);
            let mut single = Vec::new();
            packet
                .with_blocked_vanilla(Some(&blocked))
                .write_packet_data(&mut single, &version)?;
            let mut single_reader = single.as_slice();
            let single_count = single_reader.get_var_int()?.0;
            assert_eq!(single_count, recipes.len() as i32);
            let single_entries = &single_reader[..single_reader.len() - 1];
            let single_replace = single_reader[single_reader.len() - 1] != 0;
            assert_eq!(single_replace, replace);

            let max_chunk_bytes = 256;
            let chunks = CRecipeBookAdd::new(replace, &recipes).encode_chunks(
                version,
                Some(&blocked),
                max_chunk_bytes,
            )?;
            assert!(chunks.len() > 1, "expected multiple chunks");

            let mut combined_entries = Vec::new();
            let mut combined_count = 0;
            for (idx, chunk) in chunks.iter().enumerate() {
                assert!(
                    chunk.as_bytes().len() <= max_chunk_bytes,
                    "chunk {idx} exceeded max_chunk_bytes: {}",
                    chunk.as_bytes().len()
                );
                let mut reader = chunk.as_bytes();
                let count = reader.get_var_int()?.0;
                assert!(count > 0);
                combined_count += count;
                let entries = &reader[..reader.len() - 1];
                let chunk_replace = reader[reader.len() - 1] != 0;
                assert_eq!(chunk_replace, replace && idx == 0);
                combined_entries.extend_from_slice(entries);
            }
            assert_eq!(combined_count, single_count);
            assert_eq!(combined_entries, single_entries);
        }

        // Empty replace=true still emits a single clearing packet.
        let empty_chunks =
            CRecipeBookAdd::new(true, &[]).encode_chunks(version, Some(&blocked), 256)?;
        assert_eq!(empty_chunks.len(), 1);
        assert_eq!(empty_chunks[0].as_bytes(), &[0, 1]);
        Ok(())
    }

    #[test]
    fn unlock_indexed_matches_full_scan_byte_for_byte() -> Result<(), Box<dyn std::error::Error>> {
        let ingredient = OwnedRecipeIngredient::Simple("minecraft:stone".into());
        let result = OwnedRecipeResult {
            item_id: "minecraft:diorite".into(),
            count: 1,
        };
        let recipes = vec![
            DynamicRecipe::Cooking(OwnedCookingRecipeType::Smelting(OwnedCookingRecipe {
                recipe_id: "test:cook".into(),
                category: RecipeCategoryTypes::Blocks,
                group: Some("test_group".into()),
                ingredient: ingredient.clone(),
                result: result.clone(),
                experience: 0.1,
                cooking_time: 200,
            })),
            DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
                recipe_id: Some("test:craft".into()),
                exclusions: Vec::new(),
                category: RecipeCategoryTypes::Blocks,
                group: Some("test_group".into()),
                ingredients: vec![ingredient],
                result,
            }),
        ];
        let blocked = HashSet::from([CRAFTING_RECIPE_IDS[0]]);
        let requested = [
            "test:craft",
            CRAFTING_RECIPE_IDS[0],
            CRAFTING_RECIPE_IDS[1],
            "minecraft:oak_planks",
            "oak_planks",
            "test:cook",
            "nonexistent:recipe",
        ];
        let mut indexed_bytes = Vec::new();
        CRecipeBookUnlock {
            dynamic_recipes: &recipes,
            recipe_ids: &requested,
            blocked_vanilla: Some(&blocked),
        }
        .write_packet_data(&mut indexed_bytes, &JavaMinecraftVersion::V_26_3)?;

        let mut scan_bytes = Vec::new();
        CRecipeBookAdd::new(false, &recipes).write_selected(
            &mut scan_bytes,
            JavaMinecraftVersion::V_26_3,
            Some(&requested),
            Some(&blocked),
        )?;
        assert_eq!(indexed_bytes, scan_bytes);
        Ok(())
    }
}
