//! Crafting screen handler implementation.
//!
//! This module provides screen handlers for crafting mechanics:
//! - [`CraftingScreenHandler`] - Trait for crafting screen handlers
//! - [`CraftingTableScreenHandler`] - The 3x3 crafting table UI
//! - [`ResultSlot`] - The special result slot that shows crafted items
//!
//! # Recipe Matching
//!
//! Crafting recipes are matched against the items in the crafting grid.
//! The system supports:
//! - Shaped recipes (specific patterns)
//! - Shapeless recipes (any arrangement)
//! - Transmute recipes (upgrading items)
//! - Special recipes (like decorated pots)

use pumpkin_data::data_component::DataComponent;
use pumpkin_data::data_component_impl::DataComponentImpl;
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::recipe_provider::{GenericRecipe, RecipeProvider};
use super::recipes::{RecipeFinderScreenHandler, RecipeInputInventory};
use crate::crafting::crafting_inventory::CraftingInventory;
use crate::player::player_inventory::PlayerInventory;
use crate::screen_handler::{
    InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, ScreenHandlerListener,
};
use crate::slot::{NormalSlot, Slot};

use crate::inventory::Inventory;
use pumpkin_data::data_component_impl::{
    BannerPatternsImpl, BaseColorImpl, DamageImpl, DyeImpl, DyedColorImpl, EnchantmentsImpl,
    FireworkExplosionImpl, FireworkExplosionShape, FireworksImpl, MapIdImpl, MapPostProcessing,
    MapPostProcessingImpl, MaxDamageImpl, PotDecorationsImpl, PotionContentsImpl,
    ProvidesPotteryPatternImpl, WrittenBookContentImpl,
};
use pumpkin_data::dye_color::DyeColor;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::recipes::{
    CRAFTING_RECIPE_IDS, CraftingRecipeTypes, RECIPES_CRAFTING, RecipeResultStruct,
    SpecialCraftingRecipe,
};
use pumpkin_data::screen::WindowType;
use pumpkin_data::statistic::StatisticCategory;
use pumpkin_data::tag;
use pumpkin_data::tag::Taggable;
use pumpkin_protocol::codec::recipe::{DynamicRecipe, OwnedCraftingRecipe};
use pumpkin_protocol::java::server::play::SlotActionType;
use sha2::{Digest, Sha256};

// Opt-in from the native Polymorph mod during startup. Without the mod, a
// right-click on a crafting output retains vanilla Pickup semantics.
static RECIPE_RESULT_CYCLING: AtomicBool = AtomicBool::new(false);

pub fn enable_recipe_result_cycling() {
    RECIPE_RESULT_CYCLING.store(true, Ordering::Release);
}

pub fn recipe_result_cycling_enabled() -> bool {
    RECIPE_RESULT_CYCLING.load(Ordering::Acquire)
}

/// Finishes a matched datapack crafting recipe by its id, like a Java recipe class
/// overriding `assemble` and `getRemainingItems`. `grid` holds every input slot
/// in order. Returning false rejects the match.
pub type CraftingFinisher =
    fn(recipe_id: &str, grid: &[ItemStack], result: &mut RecipeResult) -> bool;

static CRAFTING_FINISHER: OnceLock<CraftingFinisher> = OnceLock::new();

/// Installs the process-wide finisher for datapack crafting recipes. Only the first call wins.
pub fn set_crafting_finisher(finisher: CraftingFinisher) -> bool {
    CRAFTING_FINISHER.set(finisher).is_ok()
}

/// Matches a registered native serializer against the complete positioned grid.
pub type NativeCraftingMatcher = fn(&str, &str, &dyn RecipeInputInventory) -> Option<RecipeResult>;

struct NativeCraftingHooks {
    registered: fn(&str) -> bool,
    matcher: NativeCraftingMatcher,
}

static NATIVE_CRAFTING: OnceLock<NativeCraftingHooks> = OnceLock::new();

/// Install the process-wide native serializer hooks before datapacks load.
pub fn set_native_crafting_matcher(
    registered: fn(&str) -> bool,
    matcher: NativeCraftingMatcher,
) -> bool {
    NATIVE_CRAFTING
        .set(NativeCraftingHooks {
            registered,
            matcher,
        })
        .is_ok()
}

#[must_use]
pub fn native_crafting_serializer_registered(serializer: &str) -> bool {
    NATIVE_CRAFTING
        .get()
        .is_some_and(|hooks| (hooks.registered)(serializer))
}

/// Apply a registered finisher to a matched smithing transform. Smithing consumes
/// one of each input and has no per-slot remainder support.
pub(crate) fn finish_smithing(
    id: &str,
    grid: &[ItemStack; 3],
    stack: ItemStack,
) -> Option<ItemStack> {
    let Some(finisher) = CRAFTING_FINISHER.get() else {
        return Some(stack);
    };
    let mut result = RecipeResult::from_stack(stack, None);
    if !finisher(id, grid, &mut result)
        || result
            .remaining_items
            .as_ref()
            .is_some_and(|slots| slots.iter().any(Option::is_some))
    {
        return None;
    }
    let output = result.to_item_stack();
    (!output.is_empty() && output.item_count <= output.get_max_stack_size()).then_some(output)
}

fn finish_dynamic(
    recipe: &OwnedCraftingRecipe,
    inventory: &dyn RecipeInputInventory,
    result: &mut RecipeResult,
) -> bool {
    let (
        Some(finisher),
        OwnedCraftingRecipe::Shaped {
            recipe_id: Some(id),
            ..
        }
        | OwnedCraftingRecipe::Shapeless {
            recipe_id: Some(id),
            ..
        }
        | OwnedCraftingRecipe::Dye {
            recipe_id: Some(id),
            ..
        },
    ) = (CRAFTING_FINISHER.get(), recipe)
    else {
        return true;
    };
    let grid: Vec<_> = (0..inventory.size())
        .map(|slot| inventory.get_stack(slot))
        .collect();
    finisher(id, &grid, result)
}

/// The result slot in a crafting screen.
pub struct ResultSlot {
    /// The crafting inventory (grid) that provides recipe input.
    pub inventory: Arc<dyn RecipeInputInventory>,
    /// Protocol ID for this slot (assigned by screen handler).
    pub id: AtomicU8,
    /// The cached result item stack.
    pub result: Arc<Mutex<ItemStack>>,
    /// Provider for dynamic recipes.
    pub recipe_provider: Option<Arc<dyn RecipeProvider>>,
    /// A menu-local choice is valid only for the exact grid that was presented
    /// when the player selected it. Never persist an ordinal across grid edits.
    selection: Mutex<Option<CraftingChoice>>,
    recipe_owner: Option<Arc<PlayerInventory>>,
    /// Zero means either no reliable recipe revision or a cache that must be
    /// regenerated. The server's recipe catalog starts with revision one.
    cached_recipe_revision: AtomicU64,
}

enum PreferredRecipe {
    Matched(usize, RecipeResult),
    Fallback(Option<String>, RecipeResult),
}

struct CraftingChoice {
    ordinal: usize,
    grid: Vec<ItemStack>,
    recipe_id: Option<String>,
    output: ItemStack,
    remainders: Vec<Option<ItemStack>>,
}

fn equal_crafting_grid(expected: &[ItemStack], actual: &[ItemStack]) -> bool {
    expected.len() == actual.len()
        && expected.iter().zip(actual).all(|(left, right)| {
            // Crafting reduces ingredient counts. Keep the chosen result for
            // repeated shift-click crafts while the same nonempty ingredients
            // and components still occupy the same slots; an actual item or
            // component replacement, including removal, invalidates it.
            left.is_empty() == right.is_empty()
                && (left.is_empty() || left.are_items_and_components_equal(right))
        })
}

fn equal_optional_stack(expected: Option<&ItemStack>, actual: Option<&ItemStack>) -> bool {
    match (expected, actual) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.item_count == right.item_count && left.are_items_and_components_equal(right)
        }
        _ => false,
    }
}

pub struct RecipeResult {
    pub item_id: String,
    pub count: u8,
    pub pot_decorations: Option<[ItemStack; 4]>,
    pub components: &'static [(DataComponent, &'static dyn DataComponentImpl)],
    pub assembled_stack: Option<ItemStack>,
    pub remaining_items: Option<Vec<Option<ItemStack>>>,
    explicit_remainders: bool,
}

impl RecipeResult {
    #[must_use]
    pub const fn simple(
        item_id: String,
        count: u8,
        components: &'static [(DataComponent, &'static dyn DataComponentImpl)],
    ) -> Self {
        Self {
            item_id,
            count,
            pot_decorations: None,
            components,
            assembled_stack: None,
            remaining_items: None,
            explicit_remainders: false,
        }
    }

    #[must_use]
    pub fn from_stack(stack: ItemStack, remaining_items: Option<Vec<Option<ItemStack>>>) -> Self {
        Self {
            item_id: stack.item.identifier().into_owned(),
            count: stack.item_count,
            pot_decorations: None,
            components: &[],
            assembled_stack: Some(stack),
            remaining_items,
            explicit_remainders: false,
        }
    }

    /// Apply supplied finisher remainders before an ingredient's built-in remainder.
    #[must_use]
    pub fn from_finished_stack(stack: ItemStack, remainders: Vec<Option<ItemStack>>) -> Self {
        Self {
            explicit_remainders: true,
            ..Self::from_stack(stack, Some(remainders))
        }
    }

    #[must_use]
    pub fn to_item_stack(&self) -> ItemStack {
        if let Some(stack) = &self.assembled_stack {
            return stack.clone();
        }
        let key = self
            .item_id
            .strip_prefix("minecraft:")
            .unwrap_or(&self.item_id);
        let item = Item::from_registry_key(key).unwrap_or(&Item::AIR);
        let mut stack = ItemStack::new(self.count, item);
        for (component, value) in self.components {
            stack.patch.push((*component, Some(value.clone_dyn())));
        }
        if let Some([back, left, right, front]) = &self.pot_decorations {
            stack.set_data_component(PotDecorationsImpl {
                back: Some(back.clone()),
                left: Some(left.clone()),
                right: Some(right.clone()),
                front: Some(front.clone()),
            });
        }
        stack
    }

    #[must_use]
    pub fn remaining_item_for_slot(
        &self,
        slot: usize,
        ingredient: &ItemStack,
    ) -> Option<ItemStack> {
        let remainder = self
            .remaining_items
            .as_ref()
            .and_then(|remainders| remainders.get(slot))
            .and_then(Option::as_ref);
        if self.explicit_remainders && remainder.is_some() {
            return remainder.cloned();
        }
        ingredient.crafting_remainder_or_else(|| remainder.cloned())
    }
}

#[cfg(test)]
#[test]
fn finisher_can_keep_water_in_one_of_two_bucket_slots() {
    let water = ItemStack::new(1, &Item::WATER_BUCKET);
    let result = RecipeResult::from_finished_stack(
        ItemStack::new(1, &Item::PAPER),
        vec![Some(water.clone()), None],
    );
    assert_eq!(
        result.remaining_item_for_slot(0, &water).unwrap().item,
        &Item::WATER_BUCKET
    );
    assert_eq!(
        result.remaining_item_for_slot(1, &water).unwrap().item,
        &Item::BUCKET
    );
}

#[cfg(test)]
#[test]
fn vanilla_remainder_override_suppresses_recipe_fallback() {
    use pumpkin_data::item_stack::{VanillaItemOverride, register_vanilla_item_override};

    let ingredient = ItemStack::new(1, &Item::DRAGON_BREATH);
    let result = RecipeResult::from_stack(
        ItemStack::new(1, &Item::PAPER),
        Some(vec![Some(ItemStack::new(1, &Item::GLASS_BOTTLE))]),
    );
    assert_eq!(
        result
            .remaining_item_for_slot(0, &ingredient)
            .map(|stack| stack.item.id),
        Some(Item::GLASS_BOTTLE.id)
    );
    register_vanilla_item_override(&Item::DRAGON_BREATH, VanillaItemOverride::Remainder(None));
    assert!(ingredient.crafting_remainder().is_none());
    assert!(result.remaining_item_for_slot(0, &ingredient).is_none());
    register_vanilla_item_override(
        &Item::DRAGON_BREATH,
        VanillaItemOverride::Remainder(Some(&Item::BUCKET)),
    );
    assert_eq!(
        result
            .remaining_item_for_slot(0, &ingredient)
            .map(|stack| stack.item.id),
        Some(Item::BUCKET.id)
    );
    let control = ItemStack::new(1, &Item::LAVA_BUCKET);
    assert_eq!(
        control.crafting_remainder().map(|stack| stack.item.id),
        Some(Item::BUCKET.id)
    );
}

fn resolve_result_item(result: &RecipeResultStruct, fallback: &'static Item) -> &'static Item {
    if result.id == "minecraft:air" || result.id.is_empty() {
        return fallback;
    }
    let key = result.id.strip_prefix("minecraft:").unwrap_or(result.id);
    Item::from_registry_key(key).unwrap_or(fallback)
}

fn create_transmuted_stack(
    result: &RecipeResultStruct,
    input_stack: &ItemStack,
    extra_count: u8,
) -> ItemStack {
    let target_item = resolve_result_item(result, input_stack.item);
    let mut stack =
        input_stack.transmute_copy(target_item, result.count.saturating_add(extra_count));
    for (component, value) in result.components {
        let boxed = Some(value.clone_dyn());
        if let Some((_, c)) = stack.patch.iter_mut().find(|(id, _)| id == component) {
            *c = boxed;
        } else {
            stack.patch.push((*component, boxed));
        }
    }
    stack
}

/// Vanilla `DyedItemColor.applyDyes`.
fn apply_dyes_rgb(current: Option<&DyedColorImpl>, dyes: &[DyeColor]) -> DyedColorImpl {
    let mut r_sum: i32 = 0;
    let mut g_sum: i32 = 0;
    let mut b_sum: i32 = 0;
    let mut intensity_sum: i32 = 0;
    let mut count: i32 = 0;

    if let Some(cur) = current {
        let r = (cur.rgb >> 16) & 0xFF;
        let g = (cur.rgb >> 8) & 0xFF;
        let b = cur.rgb & 0xFF;
        intensity_sum += r.max(g).max(b);
        r_sum += r;
        g_sum += g;
        b_sum += b;
        count += 1;
    }

    for dye in dyes {
        let diffuse = dye.texture_diffuse_color() as i32;
        let r = (diffuse >> 16) & 0xFF;
        let g = (diffuse >> 8) & 0xFF;
        let b = diffuse & 0xFF;
        intensity_sum += r.max(g).max(b);
        r_sum += r;
        g_sum += g;
        b_sum += b;
        count += 1;
    }

    if count == 0 {
        return DyedColorImpl { rgb: 0 };
    }

    let r_avg = r_sum / count;
    let g_avg = g_sum / count;
    let b_avg = b_sum / count;
    let avg_intensity = intensity_sum as f32 / count as f32;
    let res_intensity = r_avg.max(g_avg).max(b_avg) as f32;
    let (r, g, b) = if res_intensity > 0.0 {
        (
            (r_avg as f32 * avg_intensity / res_intensity) as i32,
            (g_avg as f32 * avg_intensity / res_intensity) as i32,
            (b_avg as f32 * avg_intensity / res_intensity) as i32,
        )
    } else {
        (0, 0, 0)
    };
    DyedColorImpl {
        rgb: ((r & 0xFF) << 16) | ((g & 0xFF) << 8) | (b & 0xFF),
    }
}

#[expect(clippy::too_many_lines)]
fn match_special_recipe(
    special: &SpecialCraftingRecipe,
    count: usize,
    inventory: &dyn RecipeInputInventory,
) -> Option<RecipeResult> {
    match special {
        SpecialCraftingRecipe::Dye {
            target,
            dye,
            result,
        } => {
            if count < 2 {
                return None;
            }
            let mut target_stack: Option<ItemStack> = None;
            let mut dyes = Vec::new();
            for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue;
                }
                if target.match_item(slot.item) {
                    if target_stack.is_some() {
                        return None;
                    }
                    target_stack = Some(slot);
                } else if dye.match_item(slot.item)
                    && let Some(d) = slot.get_data_component::<DyeImpl>()
                {
                    dyes.push(d.color);
                } else {
                    return None;
                }
            }
            let target_stack = target_stack?;
            if dyes.is_empty() {
                return None;
            }
            let new_color =
                apply_dyes_rgb(target_stack.get_data_component::<DyedColorImpl>(), &dyes);
            let mut out = create_transmuted_stack(result, &target_stack, 0);
            out.set_data_component(new_color);
            Some(RecipeResult::from_stack(out, None))
        }
        SpecialCraftingRecipe::Imbue {
            source,
            material,
            result,
        } => {
            if count != 9 || inventory.get_width() != 3 || inventory.get_height() != 3 {
                return None;
            }
            for y in 0..3 {
                for x in 0..3 {
                    let slot = inventory.get_stack(y * 3 + x);
                    if slot.is_empty() {
                        return None;
                    }
                    let expected = if x == 1 && y == 1 { source } else { material };
                    if !expected.match_item(slot.item) {
                        return None;
                    }
                }
            }
            let center = inventory.get_stack(4);
            let out_item = resolve_result_item(result, &Item::TIPPED_ARROW);
            let mut out = ItemStack::new(result.count, out_item);
            if let Some(potion) = center.get_data_component::<PotionContentsImpl>() {
                out.set_data_component(potion.clone());
            }
            Some(RecipeResult::from_stack(out, None))
        }
        SpecialCraftingRecipe::ShieldDecoration {
            banner,
            target,
            result,
        } => {
            if count != 2 {
                return None;
            }
            let mut banner_stack: Option<(ItemStack, DyeColor)> = None;
            let mut target_stack: Option<ItemStack> = None;
            for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue;
                }
                if banner.match_item(slot.item)
                    && let Some(color_name) = slot.item.registry_key.strip_suffix("_banner")
                    && let Some(color) = DyeColor::by_name(color_name)
                {
                    if banner_stack.is_some() {
                        return None;
                    }
                    banner_stack = Some((slot, color));
                } else if target.match_item(slot.item) {
                    if target_stack.is_some() {
                        return None;
                    }
                    if slot
                        .get_data_component::<BannerPatternsImpl>()
                        .is_some_and(|p| !p.layers.is_empty())
                    {
                        return None;
                    }
                    target_stack = Some(slot);
                } else {
                    return None;
                }
            }
            let (banner_stack, base_color) = banner_stack?;
            let target_stack = target_stack?;
            let mut out = create_transmuted_stack(result, &target_stack, 0);
            if let Some(patterns) = banner_stack.get_data_component::<BannerPatternsImpl>() {
                out.set_data_component(patterns.clone());
            }
            out.set_data_component(BaseColorImpl {
                color: base_color.name().to_string(),
            });
            Some(RecipeResult::from_stack(out, None))
        }
        SpecialCraftingRecipe::BannerDuplicate { banner, result } => {
            if count != 2 {
                return None;
            }
            let mut color: Option<DyeColor> = None;
            let mut source_slot_and_stack: Option<(usize, ItemStack)> = None;
            let mut has_blank = false;
            for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue;
                }
                let c_name = slot.item.registry_key.strip_suffix("_banner")?;
                let slot_color = DyeColor::by_name(c_name)?;
                if !banner.match_item(slot.item) {
                    return None;
                }
                if let Some(existing) = color {
                    if existing != slot_color {
                        return None;
                    }
                } else {
                    color = Some(slot_color);
                }
                let pattern_count = slot
                    .get_data_component::<BannerPatternsImpl>()
                    .map_or(0, |p| p.layers.len());
                if pattern_count > 6 {
                    return None;
                }
                if pattern_count > 0 {
                    if source_slot_and_stack.is_some() {
                        return None;
                    }
                    source_slot_and_stack = Some((i, slot));
                } else {
                    if has_blank {
                        return None;
                    }
                    has_blank = true;
                }
            }
            let (source_idx, source_stack) = source_slot_and_stack?;
            if !has_blank {
                return None;
            }
            let out = create_transmuted_stack(result, &source_stack, 0);
            let mut remainders = vec![None; inventory.size()];
            remainders[source_idx] = Some(source_stack.copy_with_count(1));
            Some(RecipeResult::from_stack(out, Some(remainders)))
        }
        SpecialCraftingRecipe::BookCloning {
            source,
            material,
            allowed_generations,
            result,
        } => {
            if count < 2 {
                return None;
            }
            let mut source_slot_and_stack: Option<(usize, ItemStack, WrittenBookContentImpl)> =
                None;
            let mut material_count: u8 = 0;
            for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue;
                }
                if source.match_item(slot.item) {
                    let content = slot.get_data_component::<WrittenBookContentImpl>()?.clone();
                    if content.generation < allowed_generations.0
                        || content.generation > allowed_generations.1
                        || source_slot_and_stack.is_some()
                    {
                        return None;
                    }
                    source_slot_and_stack = Some((i, slot, content));
                } else if material.match_item(slot.item) {
                    material_count = material_count.saturating_add(1);
                } else {
                    return None;
                }
            }
            let (source_idx, source_stack, mut content) = source_slot_and_stack?;
            if material_count == 0 {
                return None;
            }
            content.generation += 1;
            let mut out =
                create_transmuted_stack(result, &source_stack, material_count.saturating_sub(1));
            out.set_data_component(content);
            let mut remainders = vec![None; inventory.size()];
            remainders[source_idx] = Some(source_stack.copy_with_count(1));
            Some(RecipeResult::from_stack(out, Some(remainders)))
        }
        SpecialCraftingRecipe::FireworkStar {
            shapes,
            trail,
            twinkle,
            fuel,
            dye,
            result,
        } => {
            if count < 2 {
                return None;
            }
            let mut has_fuel = false;
            let mut has_trail = false;
            let mut has_twinkle = false;
            let mut chosen_shape: Option<FireworkExplosionShape> = None;
            let mut colors = Vec::new();
            for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue;
                }
                if twinkle.match_item(slot.item) {
                    if has_twinkle {
                        return None;
                    }
                    has_twinkle = true;
                } else if trail.match_item(slot.item) {
                    if has_trail {
                        return None;
                    }
                    has_trail = true;
                } else if fuel.match_item(slot.item) {
                    if has_fuel {
                        return None;
                    }
                    has_fuel = true;
                } else if dye.match_item(slot.item)
                    && let Some(d) = slot.get_data_component::<DyeImpl>()
                {
                    colors.push(d.color.firework_color() as i32);
                } else if let Some((shape_name, _)) =
                    shapes.iter().find(|(_, ing)| ing.match_item(slot.item))
                {
                    if chosen_shape.is_some() {
                        return None;
                    }
                    chosen_shape = Some(FireworkExplosionShape::from_name(shape_name)?);
                } else {
                    return None;
                }
            }
            if !has_fuel || colors.is_empty() {
                return None;
            }
            let out_item = resolve_result_item(result, &Item::FIREWORK_STAR);
            let mut out = ItemStack::new(result.count, out_item);
            out.set_data_component(FireworkExplosionImpl {
                shape: chosen_shape.unwrap_or(FireworkExplosionShape::SmallBall),
                colors,
                fade_colors: Vec::new(),
                has_trail,
                has_twinkle,
            });
            Some(RecipeResult::from_stack(out, None))
        }
        SpecialCraftingRecipe::FireworkStarFade {
            target,
            dye,
            result,
        } => {
            if count < 2 {
                return None;
            }
            let mut target_stack: Option<ItemStack> = None;
            let mut fade_colors = Vec::new();
            for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue;
                }
                if dye.match_item(slot.item)
                    && let Some(d) = slot.get_data_component::<DyeImpl>()
                {
                    fade_colors.push(d.color.firework_color() as i32);
                } else if target.match_item(slot.item) {
                    if target_stack.is_some() {
                        return None;
                    }
                    target_stack = Some(slot);
                } else {
                    return None;
                }
            }
            let target_stack = target_stack?;
            if fade_colors.is_empty() {
                return None;
            }
            let mut out = create_transmuted_stack(result, &target_stack, 0);
            let mut explosion = out
                .get_data_component::<FireworkExplosionImpl>()
                .cloned()
                .unwrap_or_else(|| FireworkExplosionImpl {
                    shape: FireworkExplosionShape::SmallBall,
                    colors: Vec::new(),
                    fade_colors: Vec::new(),
                    has_trail: false,
                    has_twinkle: false,
                });
            explosion.fade_colors = fade_colors;
            out.set_data_component(explosion);
            Some(RecipeResult::from_stack(out, None))
        }
        SpecialCraftingRecipe::FireworkRocket {
            shell,
            fuel,
            star,
            result,
        } => {
            if count < 2 {
                return None;
            }
            let mut has_shell = false;
            let mut fuel_count: i32 = 0;
            let mut explosions = Vec::new();
            for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue;
                }
                if shell.match_item(slot.item) {
                    if has_shell {
                        return None;
                    }
                    has_shell = true;
                } else if fuel.match_item(slot.item) {
                    fuel_count += 1;
                    if fuel_count > 3 {
                        return None;
                    }
                } else if star.match_item(slot.item) {
                    if let Some(exp) = slot.get_data_component::<FireworkExplosionImpl>() {
                        explosions.push(exp.clone());
                    }
                } else {
                    return None;
                }
            }
            if !has_shell || fuel_count < 1 {
                return None;
            }
            let out_item = resolve_result_item(result, &Item::FIREWORK_ROCKET);
            let mut out = ItemStack::new(result.count, out_item);
            out.set_data_component(FireworksImpl {
                flight_duration: fuel_count,
                explosions,
            });
            Some(RecipeResult::from_stack(out, None))
        }
        SpecialCraftingRecipe::MapExtending {
            map,
            material,
            result,
        } => {
            if count != 9 || inventory.get_width() != 3 || inventory.get_height() != 3 {
                return None;
            }
            for y in 0..3 {
                for x in 0..3 {
                    let slot = inventory.get_stack(y * 3 + x);
                    if slot.is_empty() {
                        return None;
                    }
                    let expected = if x == 1 && y == 1 { map } else { material };
                    if !expected.match_item(slot.item) {
                        return None;
                    }
                }
            }
            let center = inventory.get_stack(4);
            center.get_data_component::<MapIdImpl>()?;
            let mut out = create_transmuted_stack(result, &center, 0);
            out.set_data_component(MapPostProcessingImpl {
                processing: Some(MapPostProcessing::Scale),
            });
            Some(RecipeResult::from_stack(out, None))
        }
        SpecialCraftingRecipe::RepairItem => {
            if count != 2 {
                return None;
            }
            let mut first: Option<ItemStack> = None;
            let mut second: Option<ItemStack> = None;
            for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue;
                }
                if first.is_none() {
                    first = Some(slot);
                } else {
                    second = Some(slot);
                }
            }
            let (first, second) = (first?, second?);
            if first.item.id != second.item.id
                || first.item_count != 1
                || second.item_count != 1
                || !first.has_data_component(DataComponent::MaxDamage)
                || !second.has_data_component(DataComponent::MaxDamage)
                || !first.has_data_component(DataComponent::Damage)
                || !second.has_data_component(DataComponent::Damage)
            {
                return None;
            }
            let max1 = first.get_max_damage()?;
            let max2 = second.get_max_damage()?;
            let durability = max1.max(max2);
            let rem1 = max1 - first.get_damage();
            let rem2 = max2 - second.get_damage();
            let remaining = rem1 + rem2 + durability * 5 / 100;
            let mut out = ItemStack::new(1, first.item);
            out.set_data_component(MaxDamageImpl {
                max_damage: durability,
            });
            out.set_data_component(DamageImpl {
                damage: (durability - remaining).max(0),
            });

            let mut curses: Vec<(&'static pumpkin_data::Enchantment, i32)> = Vec::new();
            for src in [&first, &second] {
                if let Some(ench) = src.get_data_component::<EnchantmentsImpl>() {
                    for (e, lvl) in ench.enchantment.iter() {
                        if e.has_tag(&tag::Enchantment::MINECRAFT_CURSE) {
                            if let Some(existing) = curses.iter_mut().find(|(cur, _)| *cur == *e) {
                                existing.1 = existing.1.max(*lvl);
                            } else {
                                curses.push((*e, *lvl));
                            }
                        }
                    }
                }
            }
            if !curses.is_empty() {
                out.set_data_component(EnchantmentsImpl {
                    enchantment: std::borrow::Cow::Owned(curses),
                });
            }
            Some(RecipeResult::from_stack(out, None))
        }
    }
}

/// Checks if a recipe pattern is symmetrical horizontally.
fn is_symmetrical_horizontally(pattern: &[&str]) -> bool {
    let width = pattern.first().map_or(0, |s| s.len());
    for row in pattern {
        if row.len() != width {
            return false;
        }
        for j in 0..width / 2 {
            if row.chars().nth(j) != row.chars().nth(width - j - 1) {
                return false;
            }
        }
    }
    true
}

/// Checks if a crafting recipe matches the current inventory state.
#[expect(clippy::too_many_lines)]
fn recipe_matches(
    recipe: GenericRecipe<'_>,
    input_height: usize,
    input_width: usize,
    top_x: usize,
    top_y: usize,
    count: usize,
    inventory: &dyn RecipeInputInventory,
) -> Option<RecipeResult> {
    match recipe {
        GenericRecipe::Vanilla(CraftingRecipeTypes::CraftingShaped {
            key,
            pattern,
            result,
            ..
        }) => {
            #[allow(clippy::redundant_closure_for_method_calls)]
            if pattern.len() != input_height
                || pattern.first().map_or(0, |f| f.len()) != input_width
            {
                return None;
            }

            if count
                != pattern
                    .iter()
                    .map(|l| l.chars().filter(|c| *c != ' ').count())
                    .sum::<usize>()
            {
                return None;
            }

            let x_offset = top_x;
            let y_offset = top_y;

            let mut matched = true;
            'outer: for (y, row_str) in pattern.iter().enumerate() {
                for (x, current_key) in row_str.chars().enumerate() {
                    let slot = inventory
                        .get_stack((y + y_offset) * inventory.get_width() + (x + x_offset));
                    if current_key == ' ' {
                        if !slot.is_empty() {
                            matched = false;
                            break 'outer;
                        }
                        continue;
                    }

                    let Some(ingredient) = key
                        .iter()
                        .find_map(|(k, v)| (*k == current_key).then_some(v))
                    else {
                        matched = false;
                        break 'outer;
                    };

                    if !ingredient.match_item(slot.item) {
                        matched = false;
                        break 'outer;
                    }
                }
            }

            if !matched && !is_symmetrical_horizontally(pattern) {
                matched = true;
                'outer: for y in 0..pattern.len() {
                    for x in 0..pattern[y].len() {
                        let Some(current_key) = pattern[y].chars().nth(x) else {
                            matched = false;
                            break 'outer;
                        };
                        let slot = inventory.get_stack(
                            (y + y_offset) * inventory.get_width()
                                + (x_offset + input_width - 1 - x),
                        );
                        if current_key == ' ' {
                            if !slot.is_empty() {
                                matched = false;
                                break 'outer;
                            }
                            continue;
                        }
                        let Some(ingredient) = key
                            .iter()
                            .find_map(|(k, v)| (*k == current_key).then_some(v))
                        else {
                            matched = false;
                            break 'outer;
                        };
                        if !ingredient.match_item(slot.item) {
                            matched = false;
                            break 'outer;
                        }
                    }
                }
            }

            matched.then_some(RecipeResult::simple(
                result.id.to_string(),
                result.count,
                result.components,
            ))
        }
        GenericRecipe::Vanilla(CraftingRecipeTypes::CraftingShapeless {
            ingredients,
            result,
            ..
        }) => {
            if count != ingredients.len() {
                return None;
            }
            let mut ingredient_used = vec![false; ingredients.len()];
            'next_slot: for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue 'next_slot;
                }
                for i in 0..ingredients.len() {
                    if !ingredient_used[i] && ingredients[i].match_item(slot.item) {
                        ingredient_used[i] = true;
                        continue 'next_slot;
                    }
                }
                return None;
            }
            Some(RecipeResult::simple(
                result.id.to_string(),
                result.count,
                result.components,
            ))
        }
        GenericRecipe::Vanilla(CraftingRecipeTypes::CraftingTransmute {
            input,
            material,
            material_count,
            add_material_count_to_result,
            result,
            ..
        }) => {
            let (min_mat, max_mat) = *material_count;
            if count < usize::from(min_mat) + 1 || count > usize::from(max_mat) + 1 {
                return None;
            }
            let mut found_input: Option<ItemStack> = None;
            let mut mat_seen: u8 = 0;
            for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue;
                }
                if input.match_item(slot.item) {
                    if found_input.is_some() {
                        return None;
                    }
                    found_input = Some(slot);
                } else if material.match_item(slot.item) {
                    mat_seen = mat_seen.saturating_add(1);
                    if mat_seen > max_mat {
                        return None;
                    }
                } else {
                    return None;
                }
            }
            let found_input = found_input?;
            if mat_seen < min_mat {
                return None;
            }
            let extra = if *add_material_count_to_result {
                mat_seen
            } else {
                0
            };
            let out = create_transmuted_stack(result, &found_input, extra);
            if out.is_empty()
                || (out.item_count == 1 && found_input.are_items_and_components_equal(&out))
            {
                return None;
            }
            Some(RecipeResult::from_stack(out, None))
        }
        GenericRecipe::Vanilla(CraftingRecipeTypes::CraftingDecoratedPot { .. }) => {
            if count != 4 || inventory.get_width() != 3 || inventory.get_height() != 3 {
                return None;
            }
            let mut sherds = std::array::from_fn(|_| ItemStack::EMPTY.clone());
            for (idx, position) in (1..=7).step_by(2).enumerate() {
                let mut slot = inventory.get_stack(position);
                if slot.is_empty()
                    || (!slot
                        .item
                        .has_tag(&tag::Item::MINECRAFT_DECORATED_POT_INGREDIENTS)
                        && slot
                            .get_data_component::<ProvidesPotteryPatternImpl>()
                            .is_none())
                {
                    return None;
                }
                slot.item_count = 1;
                sherds[idx] = slot;
            }
            Some(RecipeResult {
                item_id: "minecraft:decorated_pot".to_string(),
                count: 1,
                pot_decorations: Some(sherds),
                components: &[],
                assembled_stack: None,
                remaining_items: None,
                explicit_remainders: false,
            })
        }
        GenericRecipe::Vanilla(CraftingRecipeTypes::CraftingSpecial(special)) => {
            match_special_recipe(special, count, inventory)
        }
        GenericRecipe::Dynamic(OwnedCraftingRecipe::Shaped {
            pattern,
            key,
            result,
            ..
        }) => {
            #[allow(clippy::redundant_closure_for_method_calls)]
            if pattern.len() != input_height
                || pattern.first().map_or(0, |f| f.len()) != input_width
            {
                return None;
            }
            if count
                != pattern
                    .iter()
                    .map(|l| l.chars().filter(|c| *c != ' ').count())
                    .sum::<usize>()
            {
                return None;
            }
            let x_offset = top_x;
            let y_offset = top_y;
            let mut matched = true;
            'outer: for (y, row_str) in pattern.iter().enumerate() {
                for (x, current_key) in row_str.chars().enumerate() {
                    let slot = inventory
                        .get_stack((y + y_offset) * inventory.get_width() + (x + x_offset));
                    if current_key == ' ' {
                        if !slot.is_empty() {
                            matched = false;
                            break 'outer;
                        }
                        continue;
                    }
                    let Some(ingredient) =
                        key.iter().find(|(k, _)| *k == current_key).map(|(_, v)| v)
                    else {
                        matched = false;
                        break 'outer;
                    };
                    if !ingredient.match_item(slot.item) {
                        matched = false;
                        break 'outer;
                    }
                }
            }
            matched.then_some(RecipeResult::simple(
                result.item_id.to_string(),
                result.count,
                &[],
            ))
        }
        GenericRecipe::Dynamic(OwnedCraftingRecipe::Dye {
            target,
            dye,
            result,
            ..
        }) => {
            if count < 2 {
                return None;
            }
            let mut target_stack = None;
            let mut dyes = Vec::new();
            for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue;
                }
                if target.match_item(slot.item) {
                    if target_stack.replace(slot).is_some() {
                        return None;
                    }
                } else if dye.match_item(slot.item)
                    && let Some(component) = slot.get_data_component::<DyeImpl>()
                {
                    dyes.push(component.color);
                } else {
                    return None;
                }
            }
            let input = target_stack?;
            if dyes.is_empty() || result.count == 0 {
                return None;
            }
            let key = result
                .item_id
                .strip_prefix("minecraft:")
                .unwrap_or(&result.item_id);
            let item = Item::from_registry_key(key)?;
            let color = apply_dyes_rgb(input.get_data_component::<DyedColorImpl>(), &dyes);
            let mut output = input.transmute_copy(item, result.count);
            output.set_data_component(color);
            Some(RecipeResult::from_stack(output, None))
        }
        GenericRecipe::Dynamic(OwnedCraftingRecipe::Native {
            recipe_id,
            serializer,
        }) => (NATIVE_CRAFTING.get()?.matcher)(serializer, recipe_id, inventory),
        GenericRecipe::Dynamic(OwnedCraftingRecipe::Shapeless {
            ingredients,
            result,
            ..
        }) => {
            if count != ingredients.len() {
                return None;
            }
            let mut ingredient_used = vec![false; ingredients.len()];
            'next_slot: for i in 0..inventory.size() {
                let slot = inventory.get_stack(i);
                if slot.is_empty() {
                    continue 'next_slot;
                }
                for i in 0..ingredients.len() {
                    if !ingredient_used[i] && ingredients[i].match_item(slot.item) {
                        ingredient_used[i] = true;
                        continue 'next_slot;
                    }
                }
                return None;
            }
            Some(RecipeResult::simple(
                result.item_id.to_string(),
                result.count,
                &[],
            ))
        }
    }
}

#[must_use]
pub fn match_crafting_recipe(
    inventory: &dyn RecipeInputInventory,
    provider: Option<&dyn RecipeProvider>,
) -> Option<RecipeResult> {
    match_crafting_recipe_with(inventory, provider, |_, result| result)
}

/// Runs `on_match` with the definition and result of the first matching recipe.
///
/// Unlike a separate matcher, this wrapper shares the exact recipe ordering and
/// ingredient/remaining-item semantics with conflict enumeration.
pub fn match_crafting_recipe_with<T>(
    inventory: &dyn RecipeInputInventory,
    provider: Option<&dyn RecipeProvider>,
    on_match: impl FnOnce(GenericRecipe<'_>, RecipeResult) -> T,
) -> Option<T> {
    let mut callback = Some(on_match);
    let mut result = None;
    for_each_matching_crafting_recipe(inventory, provider, |recipe, matched| {
        result = callback.take().map(|callback| callback(recipe, matched));
        false
    });
    result
}

/// The compiled vanilla recipe table intentionally lacks Mojang's source IDs.
/// Hash the *definition*, not its table position, so adding/reordering
/// generated recipes does not redirect a persisted Crafter choice to another
/// recipe after a binary upgrade. This is always an explicitly synthetic ID.
fn generated_crafting_identity(recipe: &CraftingRecipeTypes) -> Option<String> {
    let mut digest = Sha256::new();
    digest.update(b"moddedmc-generated-crafting-v2\0");
    digest.update(serde_json::to_vec(recipe).ok()?);

    // RecipeResultStruct's generated Serialize implementation skips its
    // data components. Include those separately, or changing a component
    // could silently redirect a persisted machine choice to a new output.
    let result = match recipe {
        CraftingRecipeTypes::CraftingShaped { result, .. }
        | CraftingRecipeTypes::CraftingShapeless { result, .. }
        | CraftingRecipeTypes::CraftingTransmute { result, .. } => Some(result),
        CraftingRecipeTypes::CraftingSpecial(special) => match special {
            SpecialCraftingRecipe::Dye { result, .. }
            | SpecialCraftingRecipe::Imbue { result, .. }
            | SpecialCraftingRecipe::ShieldDecoration { result, .. }
            | SpecialCraftingRecipe::BannerDuplicate { result, .. }
            | SpecialCraftingRecipe::BookCloning { result, .. }
            | SpecialCraftingRecipe::FireworkStar { result, .. }
            | SpecialCraftingRecipe::FireworkStarFade { result, .. }
            | SpecialCraftingRecipe::FireworkRocket { result, .. }
            | SpecialCraftingRecipe::MapExtending { result, .. } => Some(result),
            SpecialCraftingRecipe::RepairItem => None,
        },
        CraftingRecipeTypes::CraftingDecoratedPot { .. } => None,
    };
    if let Some(result) = result {
        for (component, value) in result.components {
            digest.update(component.to_name().as_bytes());
            digest.update([0]);
            digest.update(format!("{:?}", value.write_data()).as_bytes());
            digest.update([0]);
        }
    }
    let hash = digest.finalize();
    let mut key = String::from("moddedmc:generated_crafting/v2/");
    for byte in hash.iter().take(16) {
        let _ = write!(key, "{byte:02x}");
    }
    Some(key)
}

/// Stable synthetic identity for generated vanilla definitions, and authentic
/// datapack recipe IDs when the dynamic provider supplies one.
#[must_use]
pub fn crafting_recipe_identity(definition: GenericRecipe<'_>) -> Option<String> {
    match definition {
        GenericRecipe::Vanilla(recipe) => generated_crafting_identity(recipe),
        GenericRecipe::Dynamic(
            OwnedCraftingRecipe::Shaped { recipe_id, .. }
            | OwnedCraftingRecipe::Shapeless { recipe_id, .. }
            | OwnedCraftingRecipe::Dye { recipe_id, .. },
        ) => recipe_id.as_deref().map(str::to_owned),
        GenericRecipe::Dynamic(OwnedCraftingRecipe::Native { recipe_id, .. }) => {
            Some(recipe_id.to_string())
        }
    }
}

// Exclusions consult the same immutable recipe snapshot as the outer matcher.
// Cycles and excessively deep graphs fail closed rather than recurse forever.
fn excluded_match<'a>(
    recipe: &'a OwnedCraftingRecipe,
    by_id: &HashMap<&str, &'a OwnedCraftingRecipe>,
    matches: &impl Fn(&OwnedCraftingRecipe) -> bool,
    active: &mut HashSet<*const OwnedCraftingRecipe>,
    memo: &mut HashMap<*const OwnedCraftingRecipe, Option<bool>>,
) -> Option<bool> {
    let ptr = std::ptr::from_ref(recipe);
    if let Some(result) = memo.get(&ptr) {
        return *result;
    }
    if active.len() >= 32 || !active.insert(ptr) {
        return None;
    }
    let result = (|| {
        if !matches(recipe) {
            return Some(false);
        }
        for id in recipe.exclusions() {
            if let Some(other) = by_id.get(id.as_ref())
                && excluded_match(other, by_id, matches, active, memo)?
            {
                return Some(false);
            }
        }
        Some(true)
    })();
    active.remove(&ptr);
    memo.insert(ptr, result);
    result
}

struct CraftingInputShape {
    width: usize,
    height: usize,
    left: usize,
    top: usize,
    count: usize,
}

fn crafting_input_shape(inventory: &dyn RecipeInputInventory) -> Option<CraftingInputShape> {
    let inventory_width = inventory.get_width();
    if inventory_width == 0
        || inventory.size() == 0
        || !inventory.size().is_multiple_of(inventory_width)
    {
        return None;
    }
    let mut count = 0;
    let mut top_x = 9;
    let mut top_y = 9;
    let mut bottom_x = 0;
    let mut bottom_y = 0;
    for i in 0..inventory.size() {
        let x = i % inventory_width;
        let y = i / inventory_width;
        if !inventory.get_stack(i).is_empty() {
            top_x = top_x.min(x);
            top_y = top_y.min(y);
            bottom_x = bottom_x.max(x);
            bottom_y = bottom_y.max(y);
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    Some(CraftingInputShape {
        width: bottom_x + 1 - top_x,
        height: bottom_y + 1 - top_y,
        left: top_x,
        top: top_y,
        count,
    })
}

/// Enumerates every matching recipe in the same order as ordinary crafting.
/// Returns the number visited; returning `false` from the callback stops early.
///
/// For conflicting recipes the caller can build deterministic alternatives
/// without independently reimplementing recipe matching. The recipe reference
/// and its assembled result only live for the synchronous callback. Production
/// callers should enforce a small limit to avoid unbounded output on malicious
/// datapacks; this primitive deliberately does not deduplicate different recipe
/// definitions which happen to produce the same stack.
pub fn for_each_matching_crafting_recipe(
    inventory: &dyn RecipeInputInventory,
    provider: Option<&dyn RecipeProvider>,
    mut on_match: impl FnMut(GenericRecipe<'_>, RecipeResult) -> bool,
) -> usize {
    let Some(shape) = crafting_input_shape(inventory) else {
        return 0;
    };
    let mut visited = 0;

    let blocked = provider.and_then(RecipeProvider::blocked_vanilla_recipes);
    for (recipe, id) in RECIPES_CRAFTING.iter().zip(CRAFTING_RECIPE_IDS) {
        if blocked.as_ref().is_some_and(|ids| ids.contains(id)) {
            continue;
        }
        if let Some(result) = recipe_matches(
            GenericRecipe::Vanilla(recipe),
            shape.height,
            shape.width,
            shape.left,
            shape.top,
            shape.count,
            inventory,
        ) {
            visited += 1;
            if !on_match(GenericRecipe::Vanilla(recipe), result) {
                return visited;
            }
        }
    }

    if let Some(provider) = provider {
        let dynamic = provider.get_dynamic_recipes();
        let mut by_id = HashMap::new();
        // Avoid building an index for packs with no exclusion recipes.
        if dynamic.iter().any(
            |recipe| matches!(recipe, DynamicRecipe::Crafting(c) if !c.exclusions().is_empty()),
        ) {
            for recipe in dynamic.iter() {
                if let DynamicRecipe::Crafting(crafting) = recipe
                    && let Some(id) = recipe.recipe_id()
                {
                    by_id.entry(id).or_insert(crafting);
                }
            }
        }
        let mut memo = HashMap::new();
        let mut active = HashSet::new();
        let matches = |recipe: &OwnedCraftingRecipe| {
            recipe_matches(
                GenericRecipe::Dynamic(recipe),
                shape.height,
                shape.width,
                shape.left,
                shape.top,
                shape.count,
                inventory,
            )
            .is_some()
        };
        for recipe in dynamic.iter() {
            if let DynamicRecipe::Crafting(crafting) = recipe
                && let Some(mut result) = recipe_matches(
                    GenericRecipe::Dynamic(crafting),
                    shape.height,
                    shape.width,
                    shape.left,
                    shape.top,
                    shape.count,
                    inventory,
                )
                && (crafting.exclusions().is_empty()
                    || excluded_match(crafting, &by_id, &matches, &mut active, &mut memo)
                        == Some(true))
                && finish_dynamic(crafting, inventory, &mut result)
            {
                visited += 1;
                if !on_match(GenericRecipe::Dynamic(crafting), result) {
                    return visited;
                }
            }
        }
    }

    visited
}

impl ResultSlot {
    pub fn new(
        inventory: Arc<dyn RecipeInputInventory>,
        provider: Option<Arc<dyn RecipeProvider>>,
    ) -> Self {
        Self {
            inventory,
            id: AtomicU8::new(0),
            result: Arc::new(Mutex::new(ItemStack::EMPTY.clone())),
            recipe_provider: provider,
            selection: Mutex::new(None),
            recipe_owner: None,
            cached_recipe_revision: AtomicU64::new(0),
        }
    }

    fn with_recipe_owner(mut self, owner: Option<&Arc<PlayerInventory>>) -> Self {
        self.recipe_owner = owner.cloned();
        self
    }

    fn recipe_revision(&self) -> Option<u64> {
        self.recipe_provider
            .as_deref()
            .and_then(RecipeProvider::recipe_revision)
    }

    /// A result is not a durable entitlement to an item: recheck mutable
    /// recipe sources before a slot read or take, even without a grid update.
    fn current_result(&self) -> ItemStack {
        if let Some(provider) = self.recipe_provider.as_deref() {
            let revision = provider.recipe_revision();
            if revision.is_none()
                || revision == Some(0)
                || revision != Some(self.cached_recipe_revision.load(Ordering::Acquire))
            {
                return self.refill_output();
            }
        }
        self.result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn grid_snapshot(&self) -> Vec<ItemStack> {
        (0..self.inventory.size())
            .map(|index| self.inventory.get_stack(index))
            .collect()
    }

    /// Identity of the live result slot's selected recipe, including the default.
    pub(crate) fn selected_recipe_id(&self) -> Option<String> {
        if self.current_result().is_empty() {
            return None;
        }
        let selected = self
            .selection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|choice| choice.recipe_id.clone());
        selected.unwrap_or_else(|| self.recipe_at(0).and_then(|(id, _)| id))
    }

    fn recipe_at(&self, ordinal: usize) -> Option<(Option<String>, RecipeResult)> {
        let mut current = 0;
        let mut selected = None;
        for_each_matching_crafting_recipe(
            &*self.inventory,
            self.recipe_provider.as_deref(),
            |definition, recipe| {
                if current == ordinal {
                    let id = crafting_recipe_identity(definition);
                    selected = Some((id, recipe));
                    return false;
                }
                current += 1;
                current <= 64
            },
        );
        selected
    }

    /// Select a real, currently matching recipe for this menu and pin it to
    /// the current ingredient snapshot. Output must be replaced by the exact
    /// selected recipe; a different player's menu is never affected.
    pub fn select_recipe(&self, ordinal: usize) -> bool {
        if ordinal >= 64 {
            return false;
        }
        let revision_before = self.recipe_revision();
        let grid = self.grid_snapshot();
        let Some((recipe_id, recipe)) = self.recipe_at(ordinal) else {
            return false;
        };
        self.apply_recipe_selection(ordinal, grid, recipe_id, &recipe, revision_before)
    }

    /// Select a transferred recipe only when its exact ID matches the live grid.
    pub fn select_recipe_by_id(&self, id: &str) -> bool {
        let revision_before = self.recipe_revision();
        let grid = self.grid_snapshot();
        let Some(PreferredRecipe::Matched(ordinal, recipe)) = self.find_preferred_recipe(id) else {
            return false;
        };
        self.apply_recipe_selection(ordinal, grid, Some(id.to_owned()), &recipe, revision_before)
    }

    fn apply_recipe_selection(
        &self,
        ordinal: usize,
        grid: Vec<ItemStack>,
        recipe_id: Option<String>,
        recipe: &RecipeResult,
        revision_before: Option<u64>,
    ) -> bool {
        let revision_after = self.recipe_revision();
        if revision_before != revision_after {
            return false;
        }
        let output = recipe.to_item_stack();
        if let Some(owner) = &self.recipe_owner {
            owner.set_crafting_recipe_preference(recipe_id.clone());
        }
        self.pin_recipe(ordinal, grid, recipe_id, recipe, output.clone());
        *self
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = output;
        self.cached_recipe_revision
            .store(revision_after.unwrap_or(0), Ordering::Release);
        true
    }

    fn pin_recipe(
        &self,
        ordinal: usize,
        grid: Vec<ItemStack>,
        recipe_id: Option<String>,
        recipe: &RecipeResult,
        output: ItemStack,
    ) {
        let remainders = grid
            .iter()
            .enumerate()
            .map(|(slot, item)| recipe.remaining_item_for_slot(slot, item))
            .collect();
        *self
            .selection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CraftingChoice {
            ordinal,
            grid,
            recipe_id,
            output,
            remainders,
        });
    }

    fn resolve_preference(&self, grid: Vec<ItemStack>) -> Option<RecipeResult> {
        let Some(owner) = &self.recipe_owner else {
            return match_crafting_recipe(&*self.inventory, self.recipe_provider.as_deref());
        };
        let Some(preferred) = owner.crafting_recipe_preference() else {
            return match_crafting_recipe(&*self.inventory, self.recipe_provider.as_deref());
        };
        match self.find_preferred_recipe(&preferred)? {
            PreferredRecipe::Matched(ordinal, recipe) => {
                self.pin_recipe(
                    ordinal,
                    grid,
                    Some(preferred),
                    &recipe,
                    recipe.to_item_stack(),
                );
                Some(recipe)
            }
            PreferredRecipe::Fallback(id, recipe) => {
                owner.set_crafting_recipe_preference(id);
                Some(recipe)
            }
        }
    }

    /// Advance the visible result to the next genuinely matching definition,
    /// without consuming any item. A second right-click may wrap around to the
    /// engine's vanilla-first default; never enumerate unbounded datapacks.
    pub fn cycle_recipe(&self) -> bool {
        let _ = self.current_result();
        let mut count = 0usize;
        for_each_matching_crafting_recipe(
            &*self.inventory,
            self.recipe_provider.as_deref(),
            |_, _| {
                count += 1;
                count < 64
            },
        );
        if count <= 1 {
            return false;
        }
        let grid = self.grid_snapshot();
        let current = self
            .selection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|choice| equal_crafting_grid(&choice.grid, &grid))
            .map_or(0, |choice| choice.ordinal);
        self.select_recipe((current + 1) % count)
    }

    fn validated_recipe_position(
        &self,
        ordinal: usize,
        recipe_id: Option<&str>,
    ) -> Option<(usize, RecipeResult)> {
        if let Some((id, recipe)) = self.recipe_at(ordinal)
            && id.as_deref() == recipe_id
        {
            return Some((ordinal, recipe));
        }
        self.recipe_owner.as_ref()?;
        let recipe_id = recipe_id?;
        match self.find_preferred_recipe(recipe_id)? {
            PreferredRecipe::Matched(ordinal, recipe) => Some((ordinal, recipe)),
            PreferredRecipe::Fallback(_, _) => None,
        }
    }

    fn find_preferred_recipe(&self, preferred: &str) -> Option<PreferredRecipe> {
        let mut first = None;
        let mut matched = None;
        let mut ordinal = 0;
        for_each_matching_crafting_recipe(
            &*self.inventory,
            self.recipe_provider.as_deref(),
            |definition, recipe| {
                let id = crafting_recipe_identity(definition);
                if id.as_deref() == Some(preferred) {
                    matched = Some(PreferredRecipe::Matched(ordinal, recipe));
                    return false;
                }
                if first.is_none() {
                    first = Some(PreferredRecipe::Fallback(id, recipe));
                }
                ordinal += 1;
                ordinal < 64
            },
        );
        matched.or(first)
    }

    fn match_recipe(&self) -> Option<RecipeResult> {
        let grid = self.grid_snapshot();
        let selected = {
            let mut choice = self
                .selection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if choice
                .as_ref()
                .is_some_and(|choice| !equal_crafting_grid(&choice.grid, &grid))
            {
                *choice = None;
            }
            choice.as_ref().map(|choice| {
                (
                    choice.ordinal,
                    choice.recipe_id.clone(),
                    choice.output.clone(),
                    choice.remainders.clone(),
                )
            })
        };
        match selected {
            Some((ordinal, recipe_id, pinned_output, pinned_remainders)) => self
                .validated_recipe_position(ordinal, recipe_id.as_deref())
                .and_then(|(current_ordinal, result)| {
                    let output = result.to_item_stack();
                    let remainders = grid
                        .iter()
                        .enumerate()
                        .map(|(slot, item)| result.remaining_item_for_slot(slot, item))
                        .collect::<Vec<_>>();
                    let same_result = pinned_output.item_count == output.item_count
                        && pinned_output.are_items_and_components_equal(&output)
                        && pinned_remainders.len() == remainders.len()
                        && pinned_remainders
                            .iter()
                            .zip(&remainders)
                            .all(|(a, b)| equal_optional_stack(a.as_ref(), b.as_ref()));
                    if same_result && current_ordinal != ordinal {
                        self.pin_recipe(current_ordinal, grid.clone(), recipe_id, &result, output);
                    }
                    same_result.then_some(result)
                })
                .or_else(|| {
                    // A changed definition invalidates the exact result that was shown.
                    // Do not reselect it before publishing a freshly matched result.
                    *self
                        .selection
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                    if let Some(owner) = &self.recipe_owner {
                        owner.set_crafting_recipe_preference(None);
                    }
                    match_crafting_recipe(&*self.inventory, self.recipe_provider.as_deref())
                }),
            None => self.resolve_preference(grid),
        }
    }

    fn refill_output(&self) -> ItemStack {
        let revision_before = self.recipe_revision();
        let result = self.match_recipe().map_or_else(
            || ItemStack::EMPTY.clone(),
            |matched| matched.to_item_stack(),
        );
        let revision_after = self.recipe_revision();
        // If recipes changed while matching, refuse the output and force a
        // fresh resolution. Never cache a result from a mixed catalog epoch.
        let result = if revision_before == revision_after {
            result
        } else {
            ItemStack::EMPTY.clone()
        };
        *self
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = result.clone();
        self.cached_recipe_revision.store(
            if revision_before == revision_after {
                revision_after.unwrap_or(0)
            } else {
                0
            },
            Ordering::Release,
        );
        result
    }
}

impl Slot for ResultSlot {
    fn is_recipe_result(&self) -> bool {
        true
    }

    fn can_take_items(&self, player: &dyn InventoryPlayer) -> bool {
        let inputs: Vec<_> = (0..self.inventory.size())
            .map(|i| self.inventory.get_stack(i))
            .collect();
        player.can_take_recipe_result(&inputs, &self.current_result())
    }

    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.inventory.clone()
    }
    fn get_index(&self) -> usize {
        999
    }
    fn set_id(&self, id: usize) {
        self.id.store(id as u8, Ordering::Relaxed);
    }
    fn on_quick_move_crafted(&self, _stack: ItemStack, _stack_prev: ItemStack) {
        self.refill_output();
    }
    fn on_take_item(&self, player: &dyn InventoryPlayer, stack: &ItemStack) {
        player.increment_stat(
            StatisticCategory::Crafted,
            stack.item.id as i32,
            stack.item_count as i32,
        );
        player.on_recipe_crafted(stack);
        let matched_recipe = self.match_recipe();
        for i in 0..self.inventory.size() {
            let ingredient = self.inventory.get_stack(i);
            if ingredient.is_empty() {
                continue;
            }
            let remainder = matched_recipe
                .as_ref()
                .and_then(|m| m.remaining_item_for_slot(i, &ingredient))
                .or_else(|| ingredient.crafting_remainder());
            self.inventory.remove_stack_specific(i, 1);
            let Some(remainder) = remainder else {
                continue;
            };

            let remaining = self.inventory.get_stack(i);
            if remaining.is_empty() {
                self.inventory.set_stack(i, remainder);
            } else if remaining.are_items_and_components_equal(&remainder) {
                let mut merged = remaining;
                merged.increment(remainder.item_count);
                self.inventory.set_stack(i, merged);
            } else {
                let mut leftover = remainder;
                if !player.get_inventory().insert_stack_anywhere(&mut leftover) {
                    player.drop_item(leftover, false);
                }
            }
        }
        self.mark_dirty();
    }
    fn can_insert(&self, _stack: &ItemStack) -> bool {
        false
    }
    fn get_stack(&self) -> ItemStack {
        self.current_result()
    }
    fn get_cloned_stack(&self) -> ItemStack {
        self.current_result()
    }
    fn has_stack(&self) -> bool {
        !self.current_result().is_empty()
    }
    fn set_stack(&self, _stack: ItemStack) {
        self.refill_output();
    }
    fn set_stack_prev(&self, _stack: ItemStack, _previous_stack: ItemStack) {
        self.refill_output();
    }
    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
    fn get_max_item_count(&self) -> u8 {
        let mut count = u8::MAX;
        for i in 0..self.inventory.size() {
            let slot = self.inventory.get_stack(i);
            if !slot.is_empty() {
                count = count.min(slot.item_count);
            }
        }
        count
    }
    fn take_stack(&self, _amount: u8) -> ItemStack {
        self.current_result()
    }
}

impl ScreenHandlerListener for ResultSlot {
    fn on_slot_update(&self, screen_handler: &ScreenHandlerBehaviour, slot: u8, _stack: ItemStack) {
        if (0..=(self.inventory.get_width() * self.inventory.get_height()))
            .contains(&(slot as usize))
        {
            let result = self.refill_output();
            let next_revision = screen_handler.next_revision();
            if let Some(sync_handler) = screen_handler.sync_handler.as_ref() {
                sync_handler.update_slot(screen_handler, 0, &result, next_revision);
            }
        }
    }
}

pub trait CraftingScreenHandler<I: RecipeInputInventory>:
    RecipeFinderScreenHandler + ScreenHandler
{
    fn add_recipe_slots(
        &mut self,
        crafing_inventory: Arc<dyn RecipeInputInventory>,
        provider: Option<Arc<dyn RecipeProvider>>,
        player_inventory: &Arc<PlayerInventory>,
    ) -> Arc<ResultSlot> {
        let owner = recipe_result_cycling_enabled().then_some(player_inventory);
        let result_slot =
            Arc::new(ResultSlot::new(crafing_inventory.clone(), provider).with_recipe_owner(owner));
        self.add_slot(result_slot.clone());
        let width = crafing_inventory.get_width();
        let height = crafing_inventory.get_height();
        for i in 0..width {
            for j in 0..height {
                let input_slot = NormalSlot::new(crafing_inventory.clone(), j + i * width);
                self.add_slot(Arc::new(input_slot));
            }
        }
        self.add_listener(result_slot.clone());
        result_slot
    }
}

pub struct CraftingTableScreenHandler {
    behaviour: ScreenHandlerBehaviour,
    crafting_inventory: Arc<dyn RecipeInputInventory>,
    result_slot: Option<Arc<ResultSlot>>,
}

impl CraftingTableScreenHandler {
    pub fn new(
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        provider: Option<Arc<dyn RecipeProvider>>,
    ) -> Self {
        let crafting_inventory: Arc<dyn RecipeInputInventory> =
            Arc::new(CraftingInventory::new(3, 3));
        let mut crafting_table_handler = Self {
            behaviour: ScreenHandlerBehaviour::new(sync_id, Some(WindowType::Crafting)),
            crafting_inventory: crafting_inventory.clone(),
            result_slot: None,
        };
        let result =
            crafting_table_handler.add_recipe_slots(crafting_inventory, provider, player_inventory);
        crafting_table_handler.result_slot = Some(result);
        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();
        crafting_table_handler.add_player_slots(&player_inventory);
        crafting_table_handler
    }

    /// The grid visible in this specific player's crafting table.
    #[must_use]
    pub fn crafting_grid(&self) -> Vec<ItemStack> {
        self.result_slot
            .as_ref()
            .map_or_else(Vec::new, |slot| slot.grid_snapshot())
    }

    #[must_use]
    pub fn selected_recipe_id(&self) -> Option<String> {
        self.result_slot.as_ref()?.selected_recipe_id()
    }

    pub fn select_crafting_recipe(&self, ordinal: usize) -> bool {
        self.result_slot
            .as_ref()
            .is_some_and(|slot| slot.select_recipe(ordinal))
    }

    pub fn select_crafting_recipe_by_id(&self, id: &str) -> bool {
        self.result_slot
            .as_ref()
            .is_some_and(|slot| slot.select_recipe_by_id(id))
    }
}

impl RecipeFinderScreenHandler for CraftingTableScreenHandler {}

impl ScreenHandler for CraftingTableScreenHandler {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    fn get_behaviour(&self) -> &ScreenHandlerBehaviour {
        &self.behaviour
    }
    fn get_behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour {
        &mut self.behaviour
    }
    fn on_slot_click(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        let cursor_empty = self
            .behaviour
            .cursor_stack
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        if recipe_result_cycling_enabled()
            && cursor_empty
            && slot_index == 0
            && button == 1
            && action_type == SlotActionType::Pickup
            && self
                .result_slot
                .as_ref()
                .is_some_and(|slot| slot.cycle_recipe())
        {
            // The stock client may have predicted a result Pickup. A full
            // authoritative revision resets the cursor while updating result.
            self.sync_state();
            return;
        }
        self.internal_on_slot_click(slot_index, button, action_type, player);
    }
    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        self.default_on_closed(player);
        self.drop_inventory(player, self.crafting_inventory.clone());
    }
    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        let slot = self.get_behaviour().slots[slot_index as usize].clone();
        if slot.has_stack() && slot.can_take_items(player) {
            let mut slot_stack = slot.get_stack();
            let stack_prev = slot_stack.clone();
            if slot_index == 0 {
                if !self.insert_item(&mut slot_stack, 10, 46, true) {
                    return ItemStack::EMPTY.clone();
                }
            } else if (1..=9).contains(&slot_index) {
                if !self.insert_item(&mut slot_stack, 10, 46, false) {
                    return ItemStack::EMPTY.clone();
                }
            } else if (10..46).contains(&slot_index) {
                if !self.insert_item(&mut slot_stack, 1, 10, false) {
                    if slot_index < 37 {
                        if !self.insert_item(&mut slot_stack, 37, 46, false) {
                            return ItemStack::EMPTY.clone();
                        }
                    } else if !self.insert_item(&mut slot_stack, 10, 37, false) {
                        return ItemStack::EMPTY.clone();
                    }
                }
            } else if !self.insert_item(&mut slot_stack, 10, 46, false) {
                return ItemStack::EMPTY.clone();
            }
            let stack = slot_stack.clone();
            drop(slot_stack);
            if stack.is_empty() {
                slot.set_stack_prev(ItemStack::EMPTY.clone(), stack_prev.clone());
            } else {
                slot.set_stack(stack.clone());
            }
            if stack.item_count == stack_prev.item_count {
                return ItemStack::EMPTY.clone();
            }

            let mut taken_stack = stack_prev.clone();
            taken_stack.set_count(stack_prev.item_count - stack.item_count);
            slot.on_take_item(player, &taken_stack);

            if slot_index == 0 {
                slot.on_quick_move_crafted(stack.clone(), stack_prev.clone());
                if !stack.is_empty() {
                    player.drop_item(stack, false);
                }
            }
            return stack_prev;
        }
        ItemStack::EMPTY.clone()
    }
}

impl CraftingScreenHandler<CraftingInventory> for CraftingTableScreenHandler {}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::data_component_impl::EquipmentSlot;
    use pumpkin_data::item::Item;
    use pumpkin_data::sound::Sound;
    use pumpkin_protocol::java::client::play::{
        CSetContainerContent, CSetContainerProperty, CSetContainerSlot, CSetCursorItem,
        CSetPlayerInventory, CSetSelectedSlot,
    };
    use pumpkin_protocol::java::server::play::SlotActionType;

    use crate::entity_equipment::EntityEquipment;
    use crate::screen_handler::InventoryPlayer;

    struct TestPlayer {
        inventory: Arc<PlayerInventory>,
        drops: Mutex<Vec<ItemStack>>,
        recipe_drops: Mutex<Vec<ItemStack>>,
        allow_recipes: bool,
    }

    impl TestPlayer {
        fn new(inventory: Arc<PlayerInventory>) -> Self {
            Self {
                inventory,
                drops: Mutex::new(Vec::new()),
                recipe_drops: Mutex::new(Vec::new()),
                allow_recipes: true,
            }
        }
    }

    impl InventoryPlayer for TestPlayer {
        fn as_any(&self) -> &dyn Any {
            self
        }

        fn drop_item(&self, item: ItemStack, _retain_ownership: bool) {
            self.drops
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(item);
        }

        fn drop_recipe_result(&self, item: ItemStack, _retain_ownership: bool) {
            self.recipe_drops.lock().unwrap().push(item);
        }

        fn can_take_recipe_result(&self, _inputs: &[ItemStack], _result: &ItemStack) -> bool {
            self.allow_recipes
        }

        fn get_inventory(&self) -> Arc<PlayerInventory> {
            self.inventory.clone()
        }

        fn has_infinite_materials(&self) -> bool {
            false
        }

        fn is_creative(&self) -> bool {
            false
        }

        fn experience_level(&self) -> i32 {
            0
        }

        fn add_experience_levels(&self, _levels: i32) {}

        fn enchantment_seed(&self) -> i32 {
            0
        }

        fn set_enchantment_seed(&self, _seed: i32) {}

        fn enqueue_inventory_packet(
            &self,
            _packet: &CSetContainerContent,
            _window_type: Option<WindowType>,
        ) {
        }

        fn enqueue_slot_packet(
            &self,
            _packet: &CSetContainerSlot,
            _window_type: Option<WindowType>,
            _total_slots: usize,
        ) {
        }

        fn enqueue_cursor_packet(&self, _packet: &CSetCursorItem) {}

        fn enqueue_property_packet(
            &self,
            _packet: &CSetContainerProperty,
            _window_type: Option<WindowType>,
        ) {
        }

        fn enqueue_slot_set_packet(&self, _packet: &CSetPlayerInventory) {}

        fn enqueue_set_held_item_packet(&self, _packet: &CSetSelectedSlot) {}

        fn enqueue_equipment_change(&self, _slot: &EquipmentSlot, _stack: &ItemStack) {}

        fn award_experience(&self, _amount: i32) {}

        fn increment_stat(&self, _category: StatisticCategory, _stat_id: i32, _amount: i32) {}

        fn play_block_sound(&self, _sound: Sound, _pitch: f32) {}
    }

    fn test_handler() -> (CraftingTableScreenHandler, Arc<PlayerInventory>, TestPlayer) {
        let player_inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(rustc_hash::FxHashMap::default()),
        ));
        let player = TestPlayer::new(player_inventory.clone());
        let handler = CraftingTableScreenHandler::new(1, &player_inventory, None);
        (handler, player_inventory, player)
    }

    fn set_slot(handler: &CraftingTableScreenHandler, slot: usize, stack: ItemStack) {
        handler.get_behaviour().slots[slot].set_stack(stack);
    }

    fn grid_stack(handler: &CraftingTableScreenHandler, slot: usize) -> ItemStack {
        handler.get_behaviour().slots[slot].get_stack()
    }

    fn refresh_result(handler: &CraftingTableScreenHandler) {
        handler.get_behaviour().slots[0].set_stack(ItemStack::EMPTY.clone());
    }

    fn place_cake(handler: &CraftingTableScreenHandler) {
        for slot in 1..=3 {
            set_slot(handler, slot, ItemStack::new(1, &Item::MILK_BUCKET));
        }
        set_slot(handler, 4, ItemStack::new(1, &Item::SUGAR));
        set_slot(handler, 5, ItemStack::new(1, &Item::EGG));
        set_slot(handler, 6, ItemStack::new(1, &Item::SUGAR));
        for slot in 7..=9 {
            set_slot(handler, slot, ItemStack::new(1, &Item::WHEAT));
        }
    }

    fn mace_result(grid_size: u8, top_slot: usize) -> Option<String> {
        let inventory = CraftingInventory::new(grid_size, grid_size);
        inventory.set_stack(top_slot, ItemStack::new(1, &Item::HEAVY_CORE));
        inventory.set_stack(
            top_slot + usize::from(grid_size),
            ItemStack::new(1, &Item::BREEZE_ROD),
        );
        match_crafting_recipe(&inventory, None).map(|result| result.item_id)
    }

    #[test]
    fn throwing_a_recipe_result_consumes_one_recipe_and_drops_its_exact_output() {
        let (mut handler, _, player) = test_handler();
        set_slot(&handler, 1, ItemStack::new(2, &Item::OAK_LOG));
        refresh_result(&handler);
        assert_eq!(grid_stack(&handler, 0).item.id, Item::OAK_PLANKS.id);
        handler.on_slot_click(0, 0, SlotActionType::Throw, &player);
        assert_eq!(grid_stack(&handler, 1).item_count, 1);
        let drops = player.recipe_drops.lock().unwrap();
        assert_eq!(drops.len(), 1);
        assert_eq!(drops[0].item.id, Item::OAK_PLANKS.id);
        assert_eq!(drops[0].item_count, 4);
        assert!(player.drops.lock().unwrap().is_empty());
    }

    #[test]
    fn denied_recipe_cannot_be_taken_by_any_standard_result_click() {
        let (mut handler, _, mut player) = test_handler();
        player.allow_recipes = false;
        set_slot(&handler, 1, ItemStack::new(2, &Item::OAK_LOG));
        refresh_result(&handler);
        for action in [
            SlotActionType::Pickup,
            SlotActionType::QuickMove,
            SlotActionType::Swap,
            SlotActionType::Throw,
        ] {
            handler.on_slot_click(0, 0, action, &player);
            assert_eq!(grid_stack(&handler, 1).item_count, 2);
        }
        assert!(player.recipe_drops.lock().unwrap().is_empty());
        assert!(player.drops.lock().unwrap().is_empty());
    }

    #[test]
    fn dynamic_dye_preserves_target_patch_and_blends_each_dye_slot() {
        use pumpkin_data::recipes::RecipeCategoryTypes;
        use pumpkin_protocol::codec::recipe::{OwnedRecipeIngredient, OwnedRecipeResult};

        let recipe = OwnedCraftingRecipe::Dye {
            recipe_id: Some("test:dyed_helmet".into()),
            category: RecipeCategoryTypes::Misc,
            group: None,
            target: OwnedRecipeIngredient::Simple("minecraft:iron_helmet".into()),
            dye: OwnedRecipeIngredient::OneOf(vec![
                "minecraft:red_dye".into(),
                "minecraft:blue_dye".into(),
            ]),
            result: OwnedRecipeResult {
                item_id: "minecraft:iron_helmet".into(),
                count: 1,
            },
        };
        let inventory = CraftingInventory::new(2, 2);
        let mut helmet = ItemStack::new(1, &Item::IRON_HELMET);
        helmet.set_data_component(DamageImpl { damage: 7 });
        helmet.set_data_component(DyedColorImpl { rgb: 0x2468ac });
        let expected = apply_dyes_rgb(
            helmet.get_data_component::<DyedColorImpl>(),
            &[DyeColor::Red, DyeColor::Blue],
        );
        inventory.set_stack(0, helmet.clone());
        inventory.set_stack(1, ItemStack::new(4, &Item::RED_DYE));
        inventory.set_stack(2, ItemStack::new(1, &Item::BLUE_DYE));
        let matched = recipe_matches(GenericRecipe::Dynamic(&recipe), 2, 2, 0, 0, 3, &inventory)
            .unwrap()
            .to_item_stack();
        assert_eq!(matched.item_count, 1);
        assert_eq!(
            matched.get_data_component::<DamageImpl>().unwrap().damage,
            7
        );
        assert_eq!(
            matched.get_data_component::<DyedColorImpl>().unwrap().rgb,
            expected.rgb
        );
        assert_eq!(
            crafting_recipe_identity(GenericRecipe::Dynamic(&recipe)).as_deref(),
            Some("test:dyed_helmet")
        );
        inventory.set_stack(3, helmet);
        assert!(
            recipe_matches(GenericRecipe::Dynamic(&recipe), 2, 2, 0, 0, 4, &inventory).is_none()
        );
        inventory.set_stack(3, ItemStack::new(1, &Item::STONE));
        assert!(
            recipe_matches(GenericRecipe::Dynamic(&recipe), 2, 2, 0, 0, 4, &inventory).is_none()
        );
    }

    #[test]
    fn filtered_generated_recipe_cannot_be_crafted() {
        struct Filtered;
        impl RecipeProvider for Filtered {
            fn get_dynamic_recipes(&self) -> Arc<[DynamicRecipe]> {
                Arc::from([])
            }
            fn blocked_vanilla_recipes(&self) -> Option<Arc<HashSet<&'static str>>> {
                Some(Arc::new(HashSet::from(["minecraft:bookshelf"])))
            }
        }
        let inventory = CraftingInventory::new(3, 3);
        for slot in 0..9 {
            let item = if (3..6).contains(&slot) {
                &Item::BOOK
            } else {
                &Item::OAK_PLANKS
            };
            inventory.set_stack(slot, ItemStack::new(1, item));
        }
        assert!(match_crafting_recipe(&inventory, None).is_some());
        assert!(match_crafting_recipe(&inventory, Some(&Filtered)).is_none());
    }

    #[test]
    fn exclusion_recipes_filter_uniform_inputs_without_hiding_mixed_matches() {
        use pumpkin_data::recipes::RecipeCategoryTypes;
        use pumpkin_protocol::codec::recipe::{OwnedRecipeIngredient, OwnedRecipeResult};

        struct Shards(Vec<DynamicRecipe>);
        impl RecipeProvider for Shards {
            fn get_dynamic_recipes(&self) -> Arc<[DynamicRecipe]> {
                Arc::from(self.0.as_slice())
            }
        }
        let recipe = |id: &str,
                      ingredient: OwnedRecipeIngredient,
                      result: &str,
                      exclusions: Vec<Arc<str>>| {
            DynamicRecipe::Crafting(OwnedCraftingRecipe::Shaped {
                recipe_id: Some(id.into()),
                exclusions,
                category: RecipeCategoryTypes::Misc,
                group: None,
                show_notification: true,
                key: vec![('#', ingredient)],
                pattern: vec!["##".into(), "##".into()],
                result: OwnedRecipeResult {
                    item_id: result.into(),
                    count: 1,
                },
            })
        };
        let provider = Shards(vec![
            recipe(
                "test:mixed",
                OwnedRecipeIngredient::OneOf(vec![
                    "minecraft:flint".into(),
                    "minecraft:amethyst_shard".into(),
                ]),
                "minecraft:dirt",
                vec!["test:uniform".into()],
            ),
            recipe(
                "test:uniform",
                OwnedRecipeIngredient::Simple("minecraft:flint".into()),
                "minecraft:glass",
                vec![],
            ),
        ]);
        let inventory = CraftingInventory::new(2, 2);
        for slot in 0..4 {
            inventory.set_stack(slot, ItemStack::new(1, &Item::FLINT));
        }
        let matching = |provider: &Shards| {
            let mut ids = Vec::new();
            for_each_matching_crafting_recipe(&inventory, Some(provider), |recipe, _| {
                if let GenericRecipe::Dynamic(_) = recipe {
                    ids.push(crafting_recipe_identity(recipe).unwrap());
                }
                true
            });
            ids
        };
        assert_eq!(matching(&provider), ["test:uniform"]);
        inventory.set_stack(3, ItemStack::new(1, &Item::AMETHYST_SHARD));
        assert_eq!(matching(&provider), ["test:mixed"]);
        inventory.set_stack(3, ItemStack::new(1, &Item::FLINT));
        assert_eq!(
            matching(&Shards(vec![provider.0[0].clone()])),
            ["test:mixed"]
        );
        let cycle = Shards(vec![
            recipe(
                "test:a",
                OwnedRecipeIngredient::Simple("minecraft:flint".into()),
                "minecraft:dirt",
                vec!["test:b".into()],
            ),
            recipe(
                "test:b",
                OwnedRecipeIngredient::Simple("minecraft:flint".into()),
                "minecraft:glass",
                vec!["test:a".into()],
            ),
        ]);
        assert!(matching(&cycle).is_empty());
    }

    #[test]
    fn crafting_conflicts_enumerate_ordered_choices_without_changing_first_match() {
        use pumpkin_data::recipes::RecipeCategoryTypes;
        use pumpkin_protocol::codec::recipe::{OwnedRecipeIngredient, OwnedRecipeResult};

        struct Conflicts;
        impl RecipeProvider for Conflicts {
            fn get_dynamic_recipes(&self) -> Arc<[DynamicRecipe]> {
                ["minecraft:diamond", "minecraft:emerald"]
                    .into_iter()
                    .enumerate()
                    .map(|(index, id)| {
                        DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
                            recipe_id: Some(format!("test:conflict_{index}").into()),
                            exclusions: Vec::new(),
                            category: RecipeCategoryTypes::Misc,
                            group: None,
                            ingredients: vec![OwnedRecipeIngredient::Simple(
                                "minecraft:stone".into(),
                            )],
                            result: OwnedRecipeResult {
                                item_id: id.into(),
                                count: 1,
                            },
                        })
                    })
                    .collect()
            }
        }

        let inventory = CraftingInventory::new(2, 2);
        inventory.set_stack(0, ItemStack::new(3, &Item::STONE));
        let mut matches = Vec::new();
        let count =
            for_each_matching_crafting_recipe(&inventory, Some(&Conflicts), |recipe, result| {
                if let GenericRecipe::Dynamic(OwnedCraftingRecipe::Shapeless {
                    recipe_id, ..
                }) = recipe
                {
                    matches.push((recipe_id.as_deref().map(str::to_owned), result.item_id));
                }
                true
            });
        assert!(count >= 2);
        assert_eq!(
            matches,
            vec![
                (
                    Some("test:conflict_0".to_owned()),
                    "minecraft:diamond".to_owned()
                ),
                (
                    Some("test:conflict_1".to_owned()),
                    "minecraft:emerald".to_owned()
                ),
            ],
        );
        // Vanilla recipes precede datapack/provider recipes; stone also
        // matches vanilla stone_button. Enumerating alternatives must not
        // silently override that established first-match behavior.
        assert_eq!(
            match_crafting_recipe(&inventory, Some(&Conflicts)).map(|result| result.item_id),
            Some("minecraft:stone_button".to_owned()),
        );
        let mut bounded = 0;
        assert_eq!(
            for_each_matching_crafting_recipe(&inventory, Some(&Conflicts), |_, _| {
                bounded += 1;
                false
            }),
            1,
        );
        assert_eq!(bounded, 1);
    }

    #[test]
    fn selected_conflict_survives_shift_crafts_and_cannot_duplicate_ingredients() {
        use pumpkin_data::recipes::RecipeCategoryTypes;
        use pumpkin_protocol::codec::recipe::{OwnedRecipeIngredient, OwnedRecipeResult};

        #[derive(Default)]
        struct Conflicts(AtomicBool);
        impl RecipeProvider for Conflicts {
            fn get_dynamic_recipes(&self) -> Arc<[DynamicRecipe]> {
                let mut recipes: Vec<_> = ["minecraft:diamond", "minecraft:emerald"]
                    .into_iter()
                    .enumerate()
                    .map(|(ordinal, id)| {
                        DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
                            recipe_id: Some(format!("test:choice_{ordinal}").into()),
                            exclusions: Vec::new(),
                            category: RecipeCategoryTypes::Misc,
                            group: None,
                            ingredients: vec![OwnedRecipeIngredient::Simple(
                                "minecraft:stone".into(),
                            )],
                            result: OwnedRecipeResult {
                                item_id: id.into(),
                                count: 1,
                            },
                        })
                    })
                    .collect();
                if self.0.load(Ordering::Relaxed) {
                    recipes.reverse();
                }
                recipes.into()
            }
        }
        let inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(rustc_hash::FxHashMap::default()),
        ));
        let player = TestPlayer::new(inventory.clone());
        let mut menu =
            CraftingTableScreenHandler::new(1, &inventory, Some(Arc::new(Conflicts::default())));
        set_slot(&menu, 1, ItemStack::new(3, &Item::STONE));
        refresh_result(&menu);
        assert_eq!(grid_stack(&menu, 0).item.id, Item::STONE_BUTTON.id);
        assert!(!menu.select_crafting_recipe(3));
        assert_eq!(grid_stack(&menu, 0).item.id, Item::STONE_BUTTON.id);
        assert!(menu.result_slot.as_ref().unwrap().cycle_recipe());
        assert_eq!(grid_stack(&menu, 0).item.id, Item::DIAMOND.id);
        assert!(menu.result_slot.as_ref().unwrap().cycle_recipe());
        assert_eq!(grid_stack(&menu, 0).item.id, Item::EMERALD.id);
        assert!(!menu.select_crafting_recipe_by_id("test:missing"));
        assert_eq!(grid_stack(&menu, 0).item.id, Item::EMERALD.id);
        assert!(menu.select_crafting_recipe_by_id("test:choice_0"));
        assert_eq!(grid_stack(&menu, 0).item.id, Item::DIAMOND.id);
        assert!(menu.select_crafting_recipe_by_id("test:choice_1"));

        for remaining in [2, 1, 0] {
            let taken = menu.quick_move(&player, 0);
            assert_eq!(taken.item.id, Item::EMERALD.id);
            assert_eq!(taken.item_count, 1);
            assert_eq!(grid_stack(&menu, 1).item_count, remaining);
            if remaining != 0 {
                assert_eq!(grid_stack(&menu, 0).item.id, Item::EMERALD.id);
            }
        }
        assert!(grid_stack(&menu, 0).is_empty());
        assert_eq!(
            (0..inventory.size())
                .filter(|slot| inventory.get_stack(*slot).item.id == Item::EMERALD.id)
                .map(|slot| u32::from(inventory.get_stack(slot).item_count))
                .sum::<u32>(),
            3
        );
        assert!(player.drops.lock().unwrap().is_empty());

        let fresh_grid = Arc::new(CraftingInventory::new(2, 2));
        let source = Arc::new(Conflicts::default());
        let fresh_slot = ResultSlot::new(fresh_grid.clone(), Some(source.clone()))
            .with_recipe_owner(Some(&inventory));
        inventory.set_crafting_recipe_preference(Some("test:choice_1".to_owned()));
        assert!(fresh_slot.refill_output().is_empty());
        assert_eq!(
            inventory.crafting_recipe_preference().as_deref(),
            Some("test:choice_1")
        );
        fresh_grid.set_stack(0, ItemStack::new(1, &Item::STONE));
        assert_eq!(fresh_slot.refill_output().item.id, Item::EMERALD.id);
        source.0.store(true, Ordering::Relaxed);
        assert_eq!(fresh_slot.refill_output().item.id, Item::EMERALD.id);
        assert!(fresh_slot.cycle_recipe());
        assert_eq!(fresh_slot.refill_output().item.id, Item::DIAMOND.id);
        assert_ne!(
            inventory.crafting_recipe_preference().as_deref(),
            Some("test:choice_1")
        );

        // A genuinely different ingredient invalidates the previously chosen
        // recipe and the generated result, even when the old menu remains open.
        set_slot(&menu, 1, ItemStack::new(1, &Item::OAK_LOG));
        refresh_result(&menu);
        assert_eq!(grid_stack(&menu, 0).item.id, Item::OAK_PLANKS.id);
    }

    #[test]
    fn generated_vanilla_recipe_id_follows_definition_not_table_ordinal() {
        assert!(RECIPES_CRAFTING.len() > 1);
        let first = crafting_recipe_identity(GenericRecipe::Vanilla(&RECIPES_CRAFTING[0])).unwrap();
        let second =
            crafting_recipe_identity(GenericRecipe::Vanilla(&RECIPES_CRAFTING[1])).unwrap();
        assert!(first.starts_with("moddedmc:generated_crafting/v2/"));
        assert_eq!(first.len(), "moddedmc:generated_crafting/v2/".len() + 32);
        assert_ne!(first, second);
        // The definitions have moved to new indices and addresses, but their
        // durable identities have not changed.
        let reordered = [RECIPES_CRAFTING[1].clone(), RECIPES_CRAFTING[0].clone()];
        assert_eq!(
            first,
            crafting_recipe_identity(GenericRecipe::Vanilla(&reordered[1])).unwrap()
        );
        assert_eq!(
            second,
            crafting_recipe_identity(GenericRecipe::Vanilla(&reordered[0])).unwrap()
        );
        let mut altered = RECIPES_CRAFTING[0].clone();
        if let CraftingRecipeTypes::CraftingShaped {
            show_notification, ..
        } = &mut altered
        {
            *show_notification = !*show_notification;
        } else {
            panic!("first fixture should be a shaped crafting recipe");
        }
        assert_ne!(
            first,
            crafting_recipe_identity(GenericRecipe::Vanilla(&altered)).unwrap()
        );
    }

    #[test]
    fn selected_result_is_revalidated_before_take_after_datapack_reload() {
        use pumpkin_data::recipes::RecipeCategoryTypes;
        use pumpkin_protocol::codec::recipe::{OwnedRecipeIngredient, OwnedRecipeResult};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct ReloadableRecipes(AtomicBool);
        impl RecipeProvider for ReloadableRecipes {
            fn get_dynamic_recipes(&self) -> Arc<[DynamicRecipe]> {
                if self.0.load(Ordering::Acquire) {
                    return Arc::from([]);
                }
                ["minecraft:diamond", "minecraft:emerald"]
                    .into_iter()
                    .enumerate()
                    .map(|(ordinal, id)| {
                        DynamicRecipe::Crafting(OwnedCraftingRecipe::Shapeless {
                            recipe_id: Some(format!("test:reload_{ordinal}").into()),
                            exclusions: Vec::new(),
                            category: RecipeCategoryTypes::Misc,
                            group: None,
                            ingredients: vec![OwnedRecipeIngredient::Simple(
                                "minecraft:stone".into(),
                            )],
                            result: OwnedRecipeResult {
                                item_id: id.into(),
                                count: 1,
                            },
                        })
                    })
                    .collect()
            }
        }

        let inventory = Arc::new(PlayerInventory::new(
            Arc::new(Mutex::new(EntityEquipment::new())),
            Arc::new(rustc_hash::FxHashMap::default()),
        ));
        let player = TestPlayer::new(inventory.clone());
        let source = Arc::new(ReloadableRecipes(AtomicBool::new(false)));
        let mut menu = CraftingTableScreenHandler::new(1, &inventory, Some(source.clone()));
        set_slot(&menu, 1, ItemStack::new(1, &Item::STONE));
        refresh_result(&menu);
        assert!(menu.select_crafting_recipe(2));
        assert_eq!(grid_stack(&menu, 0).item.id, Item::EMERALD.id);

        // No ingredient packet/change is necessary when a datapack reload
        // removes the selected definition. Never grant the stale emerald on
        // the very next click: the immutable vanilla result is stone_button.
        source.0.store(true, Ordering::Release);
        assert_eq!(grid_stack(&menu, 0).item.id, Item::STONE_BUTTON.id);
        let taken = menu.quick_move(&player, 0);
        assert_eq!(taken.item.id, Item::STONE_BUTTON.id);
        assert_eq!(grid_stack(&menu, 1).item_count, 0);
        assert_eq!(
            (0..inventory.size())
                .filter(|index| inventory.get_stack(*index).item.id == Item::EMERALD.id)
                .count(),
            0,
        );
    }

    #[test]
    fn padded_shaped_recipe_matches_in_any_column() {
        for (grid_size, top_slot) in [(2, 0), (2, 1), (3, 0), (3, 1), (3, 5)] {
            assert_eq!(
                mace_result(grid_size, top_slot).as_deref(),
                Some("minecraft:mace"),
                "grid {grid_size}x{grid_size}, top slot {top_slot}"
            );
        }
    }

    #[test]
    fn mirrored_axe_matches_a_rectangular_grid() {
        let inventory = CraftingInventory::new(2, 3);
        for (slot, item) in [
            (0, &Item::IRON_INGOT),
            (1, &Item::IRON_INGOT),
            (2, &Item::STICK),
            (3, &Item::IRON_INGOT),
            (4, &Item::STICK),
        ] {
            inventory.set_stack(slot, ItemStack::new(1, item));
        }
        let result = match_crafting_recipe(&inventory, None);
        assert_eq!(
            result.as_ref().map(|result| result.item_id.as_str()),
            Some("minecraft:iron_axe")
        );
    }

    #[test]
    fn taking_cake_returns_empty_buckets_and_consumes_other_ingredients() {
        let (mut handler, _, player) = test_handler();
        place_cake(&handler);
        refresh_result(&handler);
        assert_eq!(grid_stack(&handler, 0).item.id, Item::CAKE.id);

        handler.on_slot_click(0, 0, SlotActionType::Pickup, &player);

        for slot in 1..=3 {
            assert_eq!(grid_stack(&handler, slot).item.id, Item::BUCKET.id);
        }
        for slot in 4..=9 {
            assert!(grid_stack(&handler, slot).is_empty());
        }
    }

    #[test]
    fn taking_honey_block_returns_glass_bottles() {
        let (mut handler, _, player) = test_handler();
        for slot in [1, 2, 4, 5] {
            set_slot(&handler, slot, ItemStack::new(1, &Item::HONEY_BOTTLE));
        }
        refresh_result(&handler);
        assert_eq!(grid_stack(&handler, 0).item.id, Item::HONEY_BLOCK.id);

        handler.on_slot_click(0, 0, SlotActionType::Pickup, &player);

        for slot in [1, 2, 4, 5] {
            assert_eq!(grid_stack(&handler, slot).item.id, Item::GLASS_BOTTLE.id);
        }
    }

    #[test]
    fn taking_sugar_returns_the_honey_bottle_remainder() {
        let (mut handler, _, player) = test_handler();
        set_slot(&handler, 1, ItemStack::new(1, &Item::HONEY_BOTTLE));
        refresh_result(&handler);
        assert_eq!(grid_stack(&handler, 0).item.id, Item::SUGAR.id);

        handler.on_slot_click(0, 0, SlotActionType::Pickup, &player);

        assert_eq!(grid_stack(&handler, 1).item.id, Item::GLASS_BOTTLE.id);
    }

    #[test]
    fn taking_a_recipe_without_remainders_still_consumes_the_grid() {
        let (mut handler, _, player) = test_handler();
        set_slot(&handler, 1, ItemStack::new(1, &Item::OAK_LOG));
        refresh_result(&handler);
        assert_eq!(grid_stack(&handler, 0).item.id, Item::OAK_PLANKS.id);

        handler.on_slot_click(0, 0, SlotActionType::Pickup, &player);

        assert!(grid_stack(&handler, 1).is_empty());
    }

    #[test]
    fn occupied_input_slot_drops_the_remainder() {
        let (mut handler, player_inventory, player) = test_handler();
        place_cake(&handler);
        set_slot(&handler, 1, ItemStack::new(2, &Item::MILK_BUCKET));
        for slot in 0..player_inventory.size() {
            player_inventory.set_stack(slot, ItemStack::new(64, &Item::DIRT));
        }
        refresh_result(&handler);

        handler.on_slot_click(0, 0, SlotActionType::Pickup, &player);

        let milk = grid_stack(&handler, 1);
        assert_eq!(milk.item.id, Item::MILK_BUCKET.id);
        assert_eq!(milk.item_count, 1);
        let drops = player
            .drops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(drops.len(), 1);
        assert_eq!(drops[0].item.id, Item::BUCKET.id);
    }

    #[test]
    fn shift_clicking_the_result_returns_remainders() {
        let (mut handler, _, player) = test_handler();
        place_cake(&handler);
        refresh_result(&handler);

        handler.on_slot_click(0, 0, SlotActionType::QuickMove, &player);

        for slot in 1..=3 {
            assert_eq!(grid_stack(&handler, slot).item.id, Item::BUCKET.id);
        }
    }

    #[test]
    fn transmute_recipes_preserve_components_and_clone_maps() {
        use pumpkin_data::data_component_impl::{ContainerImpl, CustomNameImpl};
        use pumpkin_util::text::TextComponent;

        let (handler, _, _) = test_handler();
        let mut shulker = ItemStack::new(1, &Item::SHULKER_BOX);
        shulker.set_data_component(CustomNameImpl {
            name: TextComponent::text("Loot Box"),
        });
        shulker.set_data_component(ContainerImpl {
            items: vec![(0, ItemStack::new(5, &Item::DIAMOND))],
        });
        set_slot(&handler, 1, shulker);
        set_slot(&handler, 2, ItemStack::new(1, &Item::RED_DYE));
        refresh_result(&handler);

        let dyed_shulker = grid_stack(&handler, 0);
        assert_eq!(dyed_shulker.item.id, Item::RED_SHULKER_BOX.id);
        assert_eq!(
            dyed_shulker
                .get_data_component::<CustomNameImpl>()
                .map(|c| c.name.clone().get_text()),
            Some("Loot Box".to_string())
        );
        let inside = dyed_shulker.get_data_component::<ContainerImpl>().unwrap();
        assert_eq!(inside.items.len(), 1);
        assert_eq!(inside.items[0].1.item.id, Item::DIAMOND.id);
        assert_eq!(inside.items[0].1.item_count, 5);

        let (handler, _, _) = test_handler();
        let mut filled_map = ItemStack::new(1, &Item::FILLED_MAP);
        filled_map.set_data_component(MapIdImpl { id: 42 });
        set_slot(&handler, 1, filled_map);
        set_slot(&handler, 2, ItemStack::new(1, &Item::MAP));
        set_slot(&handler, 3, ItemStack::new(1, &Item::MAP));
        set_slot(&handler, 4, ItemStack::new(1, &Item::MAP));
        refresh_result(&handler);

        let cloned_maps = grid_stack(&handler, 0);
        assert_eq!(cloned_maps.item.id, Item::FILLED_MAP.id);
        assert_eq!(cloned_maps.item_count, 4);
        assert_eq!(
            cloned_maps.get_data_component::<MapIdImpl>().map(|m| m.id),
            Some(42)
        );
    }

    #[test]
    fn special_crafting_dye_imbue_and_banner() {
        use pumpkin_data::data_component_impl::BannerPatternLayer;

        // 1. Dye leather armor
        let (handler, _, _) = test_handler();
        set_slot(&handler, 1, ItemStack::new(1, &Item::LEATHER_HELMET));
        set_slot(&handler, 2, ItemStack::new(1, &Item::RED_DYE));
        refresh_result(&handler);
        let helmet = grid_stack(&handler, 0);
        assert_eq!(helmet.item.id, Item::LEATHER_HELMET.id);
        assert!(helmet.get_data_component::<DyedColorImpl>().is_some());

        // 2. Imbue tipped arrows
        let (handler, _, _) = test_handler();
        for slot in [1, 2, 3, 4, 6, 7, 8, 9] {
            set_slot(&handler, slot, ItemStack::new(1, &Item::ARROW));
        }
        let mut lingering = ItemStack::new(1, &Item::LINGERING_POTION);
        lingering.set_data_component(PotionContentsImpl {
            potion_id: Some(7),
            custom_color: None,
            custom_effects: Vec::new(),
            custom_name: None,
        });
        set_slot(&handler, 5, lingering);
        refresh_result(&handler);
        let tipped = grid_stack(&handler, 0);
        assert_eq!(tipped.item.id, Item::TIPPED_ARROW.id);
        assert_eq!(tipped.item_count, 8);
        assert_eq!(
            tipped
                .get_data_component::<PotionContentsImpl>()
                .and_then(|p| p.potion_id),
            Some(7)
        );

        // 3. Shield decoration + Banner duplication with remainder
        let mut patterned_banner = ItemStack::new(1, &Item::ORANGE_BANNER);
        patterned_banner.set_data_component(BannerPatternsImpl {
            layers: vec![BannerPatternLayer {
                pattern: "minecraft:cross".to_string(),
                color: DyeColor::Black,
            }],
        });

        let (handler, _, _) = test_handler();
        set_slot(&handler, 1, ItemStack::new(1, &Item::SHIELD));
        set_slot(&handler, 2, patterned_banner.clone());
        refresh_result(&handler);
        let dec_shield = grid_stack(&handler, 0);
        assert_eq!(dec_shield.item.id, Item::SHIELD.id);
        assert_eq!(
            dec_shield
                .get_data_component::<BaseColorImpl>()
                .map(|c| c.color.as_str()),
            Some("orange")
        );
        assert_eq!(
            dec_shield
                .get_data_component::<BannerPatternsImpl>()
                .map(|p| p.layers.len()),
            Some(1)
        );

        let (mut handler, _, player) = test_handler();
        set_slot(&handler, 1, patterned_banner);
        set_slot(&handler, 2, ItemStack::new(1, &Item::ORANGE_BANNER));
        refresh_result(&handler);
        assert_eq!(grid_stack(&handler, 0).item.id, Item::ORANGE_BANNER.id);
        handler.on_slot_click(0, 0, SlotActionType::Pickup, &player);
        assert_eq!(grid_stack(&handler, 1).item.id, Item::ORANGE_BANNER.id);
        assert_eq!(
            grid_stack(&handler, 1)
                .get_data_component::<BannerPatternsImpl>()
                .map(|p| p.layers.len()),
            Some(1)
        );
        assert!(grid_stack(&handler, 2).is_empty());
    }

    #[test]
    fn special_crafting_book_cloning() {
        use pumpkin_util::text::TextComponent;

        // 4. Book cloning increments generation and leaves source remainder, rejecting gen >= 2
        let (mut handler, _, player) = test_handler();
        let mut book = ItemStack::new(1, &Item::WRITTEN_BOOK);
        book.set_data_component(WrittenBookContentImpl {
            title: "Guide".to_string(),
            author: "Alex".to_string(),
            generation: 0,
            pages: vec![TextComponent::text("Hello")],
            resolved: true,
        });
        set_slot(&handler, 1, book.clone());
        set_slot(&handler, 2, ItemStack::new(1, &Item::WRITABLE_BOOK));
        set_slot(&handler, 3, ItemStack::new(1, &Item::WRITABLE_BOOK));
        refresh_result(&handler);
        let cloned_book = grid_stack(&handler, 0);
        assert_eq!(cloned_book.item.id, Item::WRITTEN_BOOK.id);
        assert_eq!(cloned_book.item_count, 2);
        assert_eq!(
            cloned_book
                .get_data_component::<WrittenBookContentImpl>()
                .map(|b| b.generation),
            Some(1)
        );
        handler.on_slot_click(0, 0, SlotActionType::Pickup, &player);
        assert_eq!(grid_stack(&handler, 1).item.id, Item::WRITTEN_BOOK.id);

        let (handler, _, _) = test_handler();
        book.set_data_component(WrittenBookContentImpl {
            title: "Tattered".to_string(),
            author: "Alex".to_string(),
            generation: 2,
            pages: Vec::new(),
            resolved: true,
        });
        set_slot(&handler, 1, book);
        set_slot(&handler, 2, ItemStack::new(1, &Item::WRITABLE_BOOK));
        refresh_result(&handler);
        assert!(grid_stack(&handler, 0).is_empty());
    }

    #[test]
    fn special_crafting_fireworks_maps_and_repair() {
        use pumpkin_data::Enchantment;

        // 5. Firework star -> fade -> rocket
        let (handler, _, _) = test_handler();
        set_slot(&handler, 1, ItemStack::new(1, &Item::GUNPOWDER));
        set_slot(&handler, 2, ItemStack::new(1, &Item::RED_DYE));
        set_slot(&handler, 3, ItemStack::new(1, &Item::DIAMOND));
        refresh_result(&handler);
        let star = grid_stack(&handler, 0);
        assert_eq!(star.item.id, Item::FIREWORK_STAR.id);
        assert!(
            star.get_data_component::<FireworkExplosionImpl>()
                .is_some_and(|e| e.has_trail && e.colors.len() == 1)
        );

        let (handler, _, _) = test_handler();
        set_slot(&handler, 1, star);
        set_slot(&handler, 2, ItemStack::new(1, &Item::BLUE_DYE));
        refresh_result(&handler);
        let faded_star = grid_stack(&handler, 0);
        assert!(
            faded_star
                .get_data_component::<FireworkExplosionImpl>()
                .is_some_and(|e| e.fade_colors.len() == 1)
        );

        let (handler, _, _) = test_handler();
        set_slot(&handler, 1, ItemStack::new(1, &Item::PAPER));
        set_slot(&handler, 2, ItemStack::new(1, &Item::GUNPOWDER));
        set_slot(&handler, 3, ItemStack::new(1, &Item::GUNPOWDER));
        set_slot(&handler, 4, faded_star);
        refresh_result(&handler);
        let rocket = grid_stack(&handler, 0);
        assert_eq!(rocket.item.id, Item::FIREWORK_ROCKET.id);
        assert_eq!(rocket.item_count, 3);
        let fw = rocket.get_data_component::<FireworksImpl>().unwrap();
        assert_eq!(fw.flight_duration, 2);
        assert_eq!(fw.explosions.len(), 1);

        // 6. Map extending
        let (handler, _, _) = test_handler();
        for slot in [1, 2, 3, 4, 6, 7, 8, 9] {
            set_slot(&handler, slot, ItemStack::new(1, &Item::PAPER));
        }
        let mut map = ItemStack::new(1, &Item::FILLED_MAP);
        map.set_data_component(MapIdImpl { id: 9 });
        set_slot(&handler, 5, map);
        refresh_result(&handler);
        let ext_map = grid_stack(&handler, 0);
        assert_eq!(ext_map.item.id, Item::FILLED_MAP.id);
        assert_eq!(
            ext_map
                .get_data_component::<MapPostProcessingImpl>()
                .and_then(|m| m.processing),
            Some(MapPostProcessing::Scale)
        );

        // 7. RepairItem: 5% bonus durability, strips sharpness, retains binding_curse
        let (handler, _, _) = test_handler();
        let mut s1 = ItemStack::new(1, &Item::DIAMOND_SWORD);
        s1.set_damage(1000);
        let sharpness = Enchantment::from_name("minecraft:sharpness").unwrap();
        let binding_curse = Enchantment::from_name("minecraft:binding_curse").unwrap();
        s1.set_data_component(EnchantmentsImpl {
            enchantment: std::borrow::Cow::Owned(vec![(sharpness, 5), (binding_curse, 1)]),
        });
        let mut s2 = ItemStack::new(1, &Item::DIAMOND_SWORD);
        s2.set_damage(1000);
        set_slot(&handler, 1, s1);
        set_slot(&handler, 2, s2);
        refresh_result(&handler);
        let repaired = grid_stack(&handler, 0);
        assert_eq!(repaired.item.id, Item::DIAMOND_SWORD.id);
        let max_dmg = repaired.get_max_damage().unwrap();
        let rem = max_dmg - 1000;
        let expected_rem = (rem + rem + max_dmg * 5 / 100).min(max_dmg);
        assert_eq!(repaired.get_damage(), max_dmg - expected_rem);
        assert_eq!(repaired.get_enchantment_level(sharpness), 0);
        assert_eq!(repaired.get_enchantment_level(binding_curse), 1);
    }

    #[test]
    fn quick_move_partial_fit_writes_remainder_back() {
        let (mut handler, player_inventory, player) = test_handler();

        // The grid has room for one cobblestone and the hotbar (slots 37..46) is full.
        set_slot(&handler, 1, ItemStack::new(63, &Item::COBBLESTONE));
        for slot in 2..=9 {
            set_slot(&handler, slot, ItemStack::new(64, &Item::DIRT));
        }
        for i in 0..9 {
            player_inventory.set_stack(i, ItemStack::new(64, &Item::DIRT));
        }
        // Handler slot 10 is player inventory index 9, the first main inventory slot.
        player_inventory.set_stack(9, ItemStack::new(64, &Item::COBBLESTONE));

        handler.quick_move(&player, 10);

        let grid = grid_stack(&handler, 1).item_count;
        let source = player_inventory.get_stack(9).item_count;
        assert_eq!(grid, 64);
        assert_eq!(source, 63);
        assert_eq!(grid + source, 63 + 64);
    }
}
