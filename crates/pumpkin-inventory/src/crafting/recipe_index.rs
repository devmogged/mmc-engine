//! Pre-compiled inverted index over vanilla `RECIPES_CRAFTING` for O(1)-candidate crafting lookup.

use std::sync::LazyLock;

use pumpkin_data::item::Item;
use pumpkin_data::recipes::{
    CraftingRecipeTypes, RECIPES_CRAFTING, RecipeIngredientTypes, RecipeResultStruct,
    SpecialCraftingRecipe,
};
use pumpkin_data::tag::{self, RegistryKey};
use rustc_hash::FxHashMap;

use super::recipes::RecipeInputInventory;

#[derive(Clone, Debug)]
enum CompiledIngredient {
    Empty,
    Single(u16),
    Multi(Box<[u16]>),
}

impl CompiledIngredient {
    fn compile(ingredient: &RecipeIngredientTypes) -> Self {
        match ingredient {
            RecipeIngredientTypes::Simple(key) => key
                .strip_prefix("minecraft:")
                .and_then(Item::from_registry_key)
                .map_or(Self::Empty, |item| Self::Single(item.id)),
            RecipeIngredientTypes::Tagged(raw_tag) => {
                let stripped = raw_tag.strip_prefix('#').unwrap_or(raw_tag);
                let ids = tag::get_tag_ids(RegistryKey::Item, stripped).or_else(|| {
                    stripped.strip_prefix("minecraft:").map_or_else(
                        || {
                            if stripped.contains(':') {
                                None
                            } else {
                                let mut full = String::with_capacity(10 + stripped.len());
                                full.push_str("minecraft:");
                                full.push_str(stripped);
                                tag::get_tag_ids(RegistryKey::Item, &full)
                            }
                        },
                        |unprefixed| tag::get_tag_ids(RegistryKey::Item, unprefixed),
                    )
                });
                ids.map_or(Self::Empty, Self::from_unsorted_slice)
            }
            RecipeIngredientTypes::OneOf(keys) => {
                let mut ids: Vec<u16> = keys
                    .iter()
                    .filter_map(|key| {
                        key.strip_prefix("minecraft:")
                            .and_then(Item::from_registry_key)
                            .map(|item| item.id)
                    })
                    .collect();
                ids.sort_unstable();
                ids.dedup();
                Self::from_sorted_vec(ids)
            }
        }
    }

    fn from_unsorted_slice(slice: &[u16]) -> Self {
        let mut ids = slice.to_vec();
        ids.sort_unstable();
        ids.dedup();
        Self::from_sorted_vec(ids)
    }

    fn from_sorted_vec(ids: Vec<u16>) -> Self {
        match ids.len() {
            0 => Self::Empty,
            1 => Self::Single(ids[0]),
            _ => Self::Multi(ids.into_boxed_slice()),
        }
    }

    #[inline]
    fn matches(&self, item_id: u16) -> bool {
        match self {
            Self::Empty => false,
            Self::Single(id) => *id == item_id,
            Self::Multi(ids) => ids.binary_search(&item_id).is_ok(),
        }
    }

    #[inline]
    fn ids(&self) -> &[u16] {
        match self {
            Self::Empty => &[],
            Self::Single(id) => std::slice::from_ref(id),
            Self::Multi(ids) => ids,
        }
    }
}

struct CompiledShaped {
    width: usize,
    height: usize,
    count: usize,
    symmetrical: bool,
    slots: Box<[Option<CompiledIngredient>]>,
    result: &'static RecipeResultStruct,
}

impl CompiledShaped {
    fn matches(&self, grid: &GridSnapshot) -> bool {
        if self.height != grid.input_height
            || self.width != grid.input_width
            || self.count != grid.count
        {
            return false;
        }
        if self.matches_orientation(grid, false) {
            return true;
        }
        !self.symmetrical && self.matches_orientation(grid, true)
    }

    fn matches_orientation(&self, grid: &GridSnapshot, mirrored: bool) -> bool {
        for y in 0..self.height {
            let row_offset = (y + grid.top_y) * grid.width;
            for x in 0..self.width {
                let grid_x = if mirrored {
                    grid.top_x + grid.input_width - 1 - x
                } else {
                    grid.top_x + x
                };
                let slot_id = grid.slot_id(row_offset + grid_x);
                match (&self.slots[y * self.width + x], slot_id) {
                    (None, None) => {}
                    (Some(ing), Some(id)) if ing.matches(id) => {}
                    _ => return false,
                }
            }
        }
        true
    }
}

struct CompiledShapeless {
    ingredients: Box<[CompiledIngredient]>,
    result: &'static RecipeResultStruct,
}

impl CompiledShapeless {
    fn matches(&self, grid: &GridSnapshot) -> bool {
        if grid.count != self.ingredients.len() {
            return false;
        }
        if self.ingredients.len() <= 16 {
            let mut used_mask: u16 = 0;
            for slot_idx in 0..grid.size {
                let Some(item_id) = grid.slot_id(slot_idx) else {
                    continue;
                };
                let mut matched = false;
                for (i, ing) in self.ingredients.iter().enumerate() {
                    let bit = 1u16 << i;
                    if (used_mask & bit) == 0 && ing.matches(item_id) {
                        used_mask |= bit;
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    return false;
                }
            }
        } else {
            let mut used = vec![false; self.ingredients.len()];
            for slot_idx in 0..grid.size {
                let Some(item_id) = grid.slot_id(slot_idx) else {
                    continue;
                };
                let mut matched = false;
                for (i, ing) in self.ingredients.iter().enumerate() {
                    if !used[i] && ing.matches(item_id) {
                        used[i] = true;
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    return false;
                }
            }
        }
        true
    }
}

enum CompiledVanillaRecipe {
    Shaped(CompiledShaped),
    Shapeless(CompiledShapeless),
    /// Handled by the existing full `ItemStack` matcher (Transmute, `DecoratedPot`, Special).
    Delegate(&'static CraftingRecipeTypes),
}

pub(super) struct GridSnapshot {
    pub width: usize,
    pub height: usize,
    pub size: usize,
    pub count: usize,
    pub top_x: usize,
    pub top_y: usize,
    pub input_width: usize,
    pub input_height: usize,
    inline_ids: [Option<u16>; 9],
    overflow_ids: Option<Vec<Option<u16>>>,
    unique_inline: [u16; 9],
    unique_len: usize,
    unique_overflow: Option<Vec<u16>>,
}

impl GridSnapshot {
    pub(super) fn capture(inventory: &dyn RecipeInputInventory) -> Self {
        let width = inventory.get_width();
        let height = inventory.get_height();
        let size = inventory.size();
        if width == 0 || size == 0 || !size.is_multiple_of(width) {
            return Self {
                width,
                height,
                size,
                count: 0,
                top_x: 0,
                top_y: 0,
                input_width: 0,
                input_height: 0,
                inline_ids: [None; 9],
                overflow_ids: None,
                unique_inline: [0; 9],
                unique_len: 0,
                unique_overflow: None,
            };
        }

        let mut inline_ids = [None; 9];
        let mut overflow_ids = (size > 9).then(|| vec![None; size]);
        let mut unique_inline = [0u16; 9];
        let mut unique_len = 0usize;
        let mut unique_overflow: Option<Vec<u16>> = None;

        let mut count = 0usize;
        let mut top_x = usize::MAX;
        let mut top_y = usize::MAX;
        let mut bottom_x = 0usize;
        let mut bottom_y = 0usize;

        for i in 0..size {
            let stack = inventory.get_stack(i);
            if stack.is_empty() {
                continue;
            }
            let x = i % width;
            let y = i / width;
            top_x = top_x.min(x);
            top_y = top_y.min(y);
            bottom_x = bottom_x.max(x);
            bottom_y = bottom_y.max(y);
            count += 1;

            let id = stack.item.id;
            if let Some(vec) = &mut overflow_ids {
                vec[i] = Some(id);
            } else {
                inline_ids[i] = Some(id);
            }

            if let Some(vec) = &mut unique_overflow {
                if !vec.contains(&id) {
                    vec.push(id);
                }
            } else if !unique_inline[..unique_len].contains(&id) {
                if unique_len < unique_inline.len() {
                    unique_inline[unique_len] = id;
                    unique_len += 1;
                } else {
                    let mut vec = Vec::with_capacity(unique_inline.len() + 8);
                    vec.extend_from_slice(&unique_inline);
                    vec.push(id);
                    unique_overflow = Some(vec);
                }
            }
        }

        let (top_x, top_y, input_width, input_height) = if count == 0 {
            (0, 0, 0, 0)
        } else {
            (top_x, top_y, bottom_x + 1 - top_x, bottom_y + 1 - top_y)
        };

        Self {
            width,
            height,
            size,
            count,
            top_x,
            top_y,
            input_width,
            input_height,
            inline_ids,
            overflow_ids,
            unique_inline,
            unique_len,
            unique_overflow,
        }
    }

    #[inline]
    fn slot_id(&self, index: usize) -> Option<u16> {
        self.overflow_ids.as_ref().map_or_else(
            || self.inline_ids.get(index).copied().flatten(),
            |vec| vec.get(index).copied().flatten(),
        )
    }

    #[inline]
    fn unique_ids(&self) -> &[u16] {
        self.unique_overflow
            .as_deref()
            .unwrap_or(&self.unique_inline[..self.unique_len])
    }
}

struct CandidateBuffer {
    inline: [u16; 32],
    inline_len: usize,
    overflow: Option<Vec<u16>>,
}

impl CandidateBuffer {
    const fn new() -> Self {
        Self {
            inline: [0; 32],
            inline_len: 0,
            overflow: None,
        }
    }

    #[inline]
    fn extend_from_slice(&mut self, items: &[u16]) {
        if items.is_empty() {
            return;
        }
        if let Some(vec) = &mut self.overflow {
            vec.extend_from_slice(items);
        } else if self.inline_len + items.len() <= self.inline.len() {
            self.inline[self.inline_len..self.inline_len + items.len()].copy_from_slice(items);
            self.inline_len += items.len();
        } else {
            let mut vec = Vec::with_capacity((self.inline_len + items.len()).max(64));
            vec.extend_from_slice(&self.inline[..self.inline_len]);
            vec.extend_from_slice(items);
            self.overflow = Some(vec);
        }
    }

    fn sort_and_dedup(&mut self) -> &[u16] {
        if let Some(vec) = &mut self.overflow {
            vec.sort_unstable();
            vec.dedup();
            return vec.as_slice();
        }
        let slice = &mut self.inline[..self.inline_len];
        slice.sort_unstable();
        let mut write = 0usize;
        for read in 0..slice.len() {
            if write == 0 || slice[read] != slice[write - 1] {
                slice[write] = slice[read];
                write += 1;
            }
        }
        self.inline_len = write;
        &self.inline[..self.inline_len]
    }
}

pub(super) enum MatchedVanilla<'a, R> {
    Simple(&'a RecipeResultStruct),
    Delegate(R),
}

pub(super) struct VanillaCraftingIndex {
    entries: Box<[CompiledVanillaRecipe]>,
    shaped_by_dim_item: FxHashMap<(u8, u8, u8, u16), Vec<u16>>,
    shapeless_by_count_item: FxHashMap<(u8, u16), Vec<u16>>,
    special_by_item: FxHashMap<u16, Vec<u16>>,
    decorated_pot: Vec<u16>,
    repair_item: Vec<u16>,
    fallback: Vec<u16>,
    overflow_tail: &'static [CraftingRecipeTypes],
}

fn is_pattern_symmetrical_horizontally(pattern: &[&str]) -> bool {
    let width = pattern.first().copied().map_or(0, str::len);
    for row in pattern {
        if !row.is_ascii() || row.len() != width {
            return false;
        }
        let bytes = row.as_bytes();
        for j in 0..width / 2 {
            if bytes[j] != bytes[width - j - 1] {
                return false;
            }
        }
    }
    true
}

fn pick_smallest_anchor<'a>(
    candidates: impl IntoIterator<Item = &'a CompiledIngredient>,
) -> Option<&'a CompiledIngredient> {
    candidates
        .into_iter()
        .filter(|ing| !ing.ids().is_empty())
        .min_by_key(|ing| ing.ids().len())
}

fn special_anchor_ingredient(special: &SpecialCraftingRecipe) -> Option<CompiledIngredient> {
    let pick_two = |a: &RecipeIngredientTypes, b: &RecipeIngredientTypes| {
        let ca = CompiledIngredient::compile(a);
        let cb = CompiledIngredient::compile(b);
        match (ca.ids().len(), cb.ids().len()) {
            (0, _) | (_, 0) => None,
            (la, lb) if la <= lb => Some(ca),
            _ => Some(cb),
        }
    };
    match special {
        SpecialCraftingRecipe::Dye { target, dye, .. }
        | SpecialCraftingRecipe::FireworkStarFade { target, dye, .. } => pick_two(target, dye),
        SpecialCraftingRecipe::Imbue {
            source, material, ..
        }
        | SpecialCraftingRecipe::BookCloning {
            source, material, ..
        } => pick_two(source, material),
        SpecialCraftingRecipe::ShieldDecoration { banner, target, .. } => pick_two(banner, target),
        SpecialCraftingRecipe::BannerDuplicate { banner, .. } => {
            Some(CompiledIngredient::compile(banner))
        }
        SpecialCraftingRecipe::FireworkStar { fuel, dye, .. } => pick_two(fuel, dye),
        SpecialCraftingRecipe::FireworkRocket { shell, fuel, .. } => pick_two(shell, fuel),
        SpecialCraftingRecipe::MapExtending { map, material, .. } => pick_two(map, material),
        SpecialCraftingRecipe::RepairItem => None,
    }
}

fn compile_shaped_recipe(
    recipe: &'static CraftingRecipeTypes,
    recipe_idx: u16,
    key: &[(char, RecipeIngredientTypes)],
    pattern: &[&str],
    result: &'static RecipeResultStruct,
    shaped_by_dim_item: &mut FxHashMap<(u8, u8, u8, u16), Vec<u16>>,
    fallback: &mut Vec<u16>,
) -> CompiledVanillaRecipe {
    let height = pattern.len();
    let width = pattern.first().copied().map_or(0, str::len);
    let rectangular = height > 0
        && width > 0
        && pattern
            .iter()
            .all(|row| row.is_ascii() && row.len() == width);
    if !rectangular {
        fallback.push(recipe_idx);
        return CompiledVanillaRecipe::Delegate(recipe);
    }

    let mut slots = Vec::with_capacity(width * height);
    let mut count = 0usize;
    for row in pattern {
        for ch in row.chars() {
            if ch == ' ' {
                slots.push(None);
            } else if let Some((_, ing)) = key.iter().find(|(k, _)| *k == ch) {
                count += 1;
                slots.push(Some(CompiledIngredient::compile(ing)));
            } else {
                fallback.push(recipe_idx);
                return CompiledVanillaRecipe::Delegate(recipe);
            }
        }
    }
    if count == 0 {
        fallback.push(recipe_idx);
        return CompiledVanillaRecipe::Delegate(recipe);
    }

    let anchor_ids: Vec<u16> = pick_smallest_anchor(slots.iter().flatten())
        .map_or_else(Vec::new, |ing| ing.ids().to_vec());
    let compiled = CompiledShaped {
        width,
        height,
        count,
        symmetrical: is_pattern_symmetrical_horizontally(pattern),
        slots: slots.into_boxed_slice(),
        result,
    };
    if anchor_ids.is_empty() {
        fallback.push(recipe_idx);
    } else if let (Ok(w), Ok(h), Ok(c)) = (
        u8::try_from(width),
        u8::try_from(height),
        u8::try_from(count),
    ) {
        for id in anchor_ids {
            shaped_by_dim_item
                .entry((w, h, c, id))
                .or_default()
                .push(recipe_idx);
        }
    } else {
        fallback.push(recipe_idx);
    }
    CompiledVanillaRecipe::Shaped(compiled)
}

fn compile_shapeless_recipe(
    recipe_idx: u16,
    ingredients: &[RecipeIngredientTypes],
    result: &'static RecipeResultStruct,
    shapeless_by_count_item: &mut FxHashMap<(u8, u16), Vec<u16>>,
    fallback: &mut Vec<u16>,
) -> CompiledVanillaRecipe {
    let compiled_ingredients: Vec<CompiledIngredient> = ingredients
        .iter()
        .map(CompiledIngredient::compile)
        .collect();
    let anchor_ids: Vec<u16> = pick_smallest_anchor(compiled_ingredients.iter())
        .map_or_else(Vec::new, |ing| ing.ids().to_vec());
    let count = compiled_ingredients.len();
    if anchor_ids.is_empty() {
        fallback.push(recipe_idx);
    } else if let Ok(c) = u8::try_from(count) {
        for id in anchor_ids {
            shapeless_by_count_item
                .entry((c, id))
                .or_default()
                .push(recipe_idx);
        }
    } else {
        fallback.push(recipe_idx);
    }
    CompiledVanillaRecipe::Shapeless(CompiledShapeless {
        ingredients: compiled_ingredients.into_boxed_slice(),
        result,
    })
}

impl VanillaCraftingIndex {
    fn build() -> Self {
        let mut entries = Vec::with_capacity(RECIPES_CRAFTING.len());
        let mut shaped_by_dim_item: FxHashMap<(u8, u8, u8, u16), Vec<u16>> = FxHashMap::default();
        let mut shapeless_by_count_item: FxHashMap<(u8, u16), Vec<u16>> = FxHashMap::default();
        let mut special_by_item: FxHashMap<u16, Vec<u16>> = FxHashMap::default();
        let mut decorated_pot = Vec::new();
        let mut repair_item = Vec::new();
        let mut fallback = Vec::new();
        let mut overflow_tail: &'static [CraftingRecipeTypes] = &[];

        for (raw_idx, recipe) in RECIPES_CRAFTING.iter().enumerate() {
            let Ok(recipe_idx) = u16::try_from(raw_idx) else {
                overflow_tail = &RECIPES_CRAFTING[raw_idx..];
                break;
            };
            let entry = match recipe {
                CraftingRecipeTypes::CraftingShaped {
                    key,
                    pattern,
                    result,
                    ..
                } => compile_shaped_recipe(
                    recipe,
                    recipe_idx,
                    key,
                    pattern,
                    result,
                    &mut shaped_by_dim_item,
                    &mut fallback,
                ),
                CraftingRecipeTypes::CraftingShapeless {
                    ingredients,
                    result,
                    ..
                } => compile_shapeless_recipe(
                    recipe_idx,
                    ingredients,
                    result,
                    &mut shapeless_by_count_item,
                    &mut fallback,
                ),
                CraftingRecipeTypes::CraftingTransmute { input, .. } => {
                    let compiled_input = CompiledIngredient::compile(input);
                    let ids = compiled_input.ids();
                    if ids.is_empty() {
                        fallback.push(recipe_idx);
                    } else {
                        for &id in ids {
                            special_by_item.entry(id).or_default().push(recipe_idx);
                        }
                    }
                    CompiledVanillaRecipe::Delegate(recipe)
                }
                CraftingRecipeTypes::CraftingDecoratedPot { .. } => {
                    decorated_pot.push(recipe_idx);
                    CompiledVanillaRecipe::Delegate(recipe)
                }
                CraftingRecipeTypes::CraftingSpecial(special) => {
                    if matches!(special, SpecialCraftingRecipe::RepairItem) {
                        repair_item.push(recipe_idx);
                    } else if let Some(anchor) = special_anchor_ingredient(special)
                        && !anchor.ids().is_empty()
                    {
                        for &id in anchor.ids() {
                            special_by_item.entry(id).or_default().push(recipe_idx);
                        }
                    } else {
                        fallback.push(recipe_idx);
                    }
                    CompiledVanillaRecipe::Delegate(recipe)
                }
            };
            entries.push(entry);
        }

        Self {
            entries: entries.into_boxed_slice(),
            shaped_by_dim_item,
            shapeless_by_count_item,
            special_by_item,
            decorated_pot,
            repair_item,
            fallback,
            overflow_tail,
        }
    }

    pub(super) fn for_each_vanilla<R, B, D, F>(
        &self,
        grid: &GridSnapshot,
        mut is_blocked: B,
        mut eval_delegate: D,
        mut on_match: F,
    ) -> bool
    where
        B: FnMut(usize) -> bool,
        D: FnMut(&'static CraftingRecipeTypes) -> Option<R>,
        F: FnMut(&'static CraftingRecipeTypes, MatchedVanilla<'_, R>) -> bool,
    {
        let mut candidates = CandidateBuffer::new();
        let unique = grid.unique_ids();
        let shaped_dims = u8::try_from(grid.input_width)
            .ok()
            .zip(u8::try_from(grid.input_height).ok());
        let count_u8 = u8::try_from(grid.count).ok();

        for &id in unique {
            if let (Some((w, h)), Some(c)) = (shaped_dims, count_u8)
                && let Some(list) = self.shaped_by_dim_item.get(&(w, h, c, id))
            {
                candidates.extend_from_slice(list);
            }
            if let Some(c) = count_u8
                && let Some(list) = self.shapeless_by_count_item.get(&(c, id))
            {
                candidates.extend_from_slice(list);
            }
            if let Some(list) = self.special_by_item.get(&id) {
                candidates.extend_from_slice(list);
            }
        }

        if grid.count == 4 && grid.width == 3 && grid.height == 3 {
            candidates.extend_from_slice(&self.decorated_pot);
        }
        if grid.count == 2 && unique.len() == 1 {
            candidates.extend_from_slice(&self.repair_item);
        }
        if !self.fallback.is_empty() {
            candidates.extend_from_slice(&self.fallback);
        }

        for &recipe_idx in candidates.sort_and_dedup() {
            let raw_idx = usize::from(recipe_idx);
            if is_blocked(raw_idx) {
                continue;
            }
            match &self.entries[raw_idx] {
                CompiledVanillaRecipe::Shaped(shaped) => {
                    if shaped.matches(grid)
                        && !on_match(
                            &RECIPES_CRAFTING[raw_idx],
                            MatchedVanilla::Simple(shaped.result),
                        )
                    {
                        return false;
                    }
                }
                CompiledVanillaRecipe::Shapeless(shapeless) => {
                    if shapeless.matches(grid)
                        && !on_match(
                            &RECIPES_CRAFTING[raw_idx],
                            MatchedVanilla::Simple(shapeless.result),
                        )
                    {
                        return false;
                    }
                }
                CompiledVanillaRecipe::Delegate(recipe) => {
                    if let Some(res) = eval_delegate(recipe)
                        && !on_match(recipe, MatchedVanilla::Delegate(res))
                    {
                        return false;
                    }
                }
            }
        }

        for (offset, recipe) in self.overflow_tail.iter().enumerate() {
            let raw_idx = self.entries.len() + offset;
            if is_blocked(raw_idx) {
                continue;
            }
            if let Some(res) = eval_delegate(recipe)
                && !on_match(recipe, MatchedVanilla::Delegate(res))
            {
                return false;
            }
        }
        true
    }
}

pub(super) static VANILLA_CRAFTING_INDEX: LazyLock<VanillaCraftingIndex> =
    LazyLock::new(VanillaCraftingIndex::build);

#[cfg(test)]
mod tests {
    use pumpkin_data::item::Item;
    use pumpkin_data::item_stack::ItemStack;

    use crate::crafting::crafting_inventory::CraftingInventory;
    use crate::inventory::Inventory;

    use super::{CandidateBuffer, GridSnapshot};

    #[test]
    fn grid_snapshot_handles_zero_width_and_empty_grid() {
        let zero_width = CraftingInventory::new(0, 3);
        let snap = GridSnapshot::capture(&zero_width);
        assert_eq!(snap.count, 0);
        assert_eq!(snap.top_x, 0);
        assert_eq!(snap.top_y, 0);
        assert_eq!(snap.input_width, 0);
        assert_eq!(snap.input_height, 0);
        assert!(snap.unique_ids().is_empty());
        assert_eq!(snap.slot_id(0), None);

        let empty = CraftingInventory::new(3, 3);
        let snap = GridSnapshot::capture(&empty);
        assert_eq!(snap.count, 0);
        assert_eq!(snap.top_x, 0);
        assert_eq!(snap.top_y, 0);
        assert_eq!(snap.input_width, 0);
        assert_eq!(snap.input_height, 0);
    }

    #[test]
    fn grid_snapshot_handles_large_non_square_grid_over_nine_slots() {
        let inv = CraftingInventory::new(4, 3);
        inv.set_stack(1, ItemStack::new(1, &Item::DIAMOND));
        inv.set_stack(10, ItemStack::new(1, &Item::STICK));
        inv.set_stack(11, ItemStack::new(1, &Item::DIAMOND));

        let snap = GridSnapshot::capture(&inv);
        assert_eq!(snap.size, 12);
        assert_eq!(snap.count, 3);
        assert_eq!(snap.top_x, 1);
        assert_eq!(snap.top_y, 0);
        assert_eq!(snap.input_width, 3);
        assert_eq!(snap.input_height, 3);
        assert_eq!(snap.slot_id(1), Some(Item::DIAMOND.id));
        assert_eq!(snap.slot_id(10), Some(Item::STICK.id));
        assert_eq!(snap.slot_id(11), Some(Item::DIAMOND.id));
        assert_eq!(snap.slot_id(0), None);
        assert_eq!(snap.slot_id(99), None);
        assert_eq!(snap.unique_ids().len(), 2);
    }

    #[test]
    fn candidate_buffer_sorts_dedups_and_spills_past_inline_capacity() {
        let mut buf = CandidateBuffer::new();
        buf.extend_from_slice(&[5, 2, 5, 1, 2]);
        assert_eq!(buf.sort_and_dedup(), &[1, 2, 5]);

        let mut big = CandidateBuffer::new();
        let batch_a: Vec<u16> = (0..25).rev().collect();
        let batch_b: Vec<u16> = (15..45).rev().collect();
        big.extend_from_slice(&batch_a);
        big.extend_from_slice(&batch_b);
        let expected: Vec<u16> = (0..45).collect();
        assert_eq!(big.sort_and_dedup(), expected.as_slice());
    }
}
