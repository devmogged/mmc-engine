use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::Write,
    path::Path,
};

use flate2::{Compression, write::GzEncoder};
use proc_macro2::TokenStream;
use quote::quote;
use serde::Deserialize;

/// Deserialized recipe entry from `recipes.json`, tagged by the `"type"` field.
#[derive(Deserialize)]
#[serde(tag = "type")]
pub enum RecipeTypes {
    /// Blast furnace recipe.
    #[serde(rename = "minecraft:blasting")]
    Blasting(CookingRecipeStruct),
    /// Campfire cooking recipe.
    #[serde(rename = "minecraft:campfire_cooking")]
    CampfireCooking(CookingRecipeStruct),
    /// Shaped crafting table recipe.
    #[serde(rename = "minecraft:crafting_shaped")]
    CraftingShaped(CraftingShapedRecipeStruct),
    /// Shapeless crafting table recipe.
    #[serde(rename = "minecraft:crafting_shapeless")]
    CraftingShapeless(CraftingShapelessRecipeStruct),
    /// Transmute crafting recipe (preserves NBT/components from one slot to another).
    #[serde(rename = "minecraft:crafting_transmute")]
    CraftingTransmute(CraftingTransmuteRecipeStruct),
    /// Decorated-pot crafting recipe.
    #[serde(rename = "minecraft:crafting_decorated_pot")]
    CraftingDecoratedPot(CraftingDecoratedPotStruct),
    /// Furnace smelting recipe.
    #[serde(rename = "minecraft:smelting")]
    Smelting(CookingRecipeStruct),
    /// Smithing table transform recipe.
    #[serde(rename = "minecraft:smithing_transform")]
    SmithingTransform(SmithingTransformRecipeStruct),
    /// Smithing table armor-trim recipe.
    #[serde(rename = "minecraft:smithing_trim")]
    SmithingTrim(SmithingTrimRecipeStruct),
    /// Smoker cooking recipe.
    #[serde(rename = "minecraft:smoking")]
    Smoking(CookingRecipeStruct),
    /// Stonecutter recipe.
    #[serde(rename = "minecraft:stonecutting")]
    Stonecutting(StonecuttingRecipeStruct),
    /// Special crafting recipe types.
    #[serde(rename = "minecraft:crafting_special_bannerduplicate")]
    CraftingSpecialBannerDuplicate(CraftingBannerDuplicateStruct),
    #[serde(rename = "minecraft:crafting_special_bookcloning")]
    CraftingSpecialBookCloning(CraftingBookCloningStruct),
    #[serde(rename = "minecraft:crafting_special_firework_rocket")]
    CraftingSpecialFireworkRocket(CraftingFireworkRocketStruct),
    #[serde(rename = "minecraft:crafting_special_firework_star")]
    CraftingSpecialFireworkStar(CraftingFireworkStarStruct),
    #[serde(rename = "minecraft:crafting_special_firework_star_fade")]
    CraftingSpecialFireworkStarFade(CraftingFireworkStarFadeStruct),
    #[serde(rename = "minecraft:crafting_special_mapextending")]
    CraftingSpecialMapExtending(CraftingMapExtendingStruct),
    #[serde(rename = "minecraft:crafting_special_repairitem")]
    CraftingSpecialRepairItem,
    #[serde(rename = "minecraft:crafting_special_shielddecoration")]
    CraftingSpecialShieldDecoration(CraftingShieldDecorationStruct),
    #[serde(rename = "minecraft:crafting_dye")]
    CraftingDye(CraftingDyeStruct),
    #[serde(rename = "minecraft:crafting_imbue")]
    CraftingImbue(CraftingImbueStruct),
    /// Any other special crafting recipe type.
    #[serde(other)]
    #[serde(rename = "minecraft:crafting_special_*")]
    CraftingSpecial,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(untagged)]
pub enum IntBoundsStruct {
    Exact(i32),
    Range {
        #[serde(default)]
        min: Option<i32>,
        #[serde(default)]
        max: Option<i32>,
    },
}

impl IntBoundsStruct {
    const fn to_u8_range(self, default_min: u8, default_max: u8) -> (u8, u8) {
        match self {
            Self::Exact(v) => (v as u8, v as u8),
            Self::Range { min, max } => (
                match min {
                    Some(v) => v as u8,
                    None => default_min,
                },
                match max {
                    Some(v) => v as u8,
                    None => default_max,
                },
            ),
        }
    }

    const fn to_i32_range(self, default_min: i32, default_max: i32) -> (i32, i32) {
        match self {
            Self::Exact(v) => (v, v),
            Self::Range { min, max } => (
                match min {
                    Some(v) => v,
                    None => default_min,
                },
                match max {
                    Some(v) => v,
                    None => default_max,
                },
            ),
        }
    }
}

#[derive(Deserialize)]
pub struct CraftingDyeStruct {
    target: RecipeIngredientTypes,
    dye: RecipeIngredientTypes,
    result: RecipeResultStruct,
}

#[derive(Deserialize)]
pub struct CraftingImbueStruct {
    source: RecipeIngredientTypes,
    material: RecipeIngredientTypes,
    result: RecipeResultStruct,
}

#[derive(Deserialize)]
pub struct CraftingShieldDecorationStruct {
    banner: RecipeIngredientTypes,
    target: RecipeIngredientTypes,
    result: RecipeResultStruct,
}

#[derive(Deserialize)]
pub struct CraftingBannerDuplicateStruct {
    banner: RecipeIngredientTypes,
    result: RecipeResultStruct,
}

#[derive(Deserialize)]
pub struct CraftingBookCloningStruct {
    source: RecipeIngredientTypes,
    material: RecipeIngredientTypes,
    #[serde(default)]
    allowed_generations: Option<IntBoundsStruct>,
    result: RecipeResultStruct,
}

#[derive(Deserialize)]
pub struct CraftingFireworkStarStruct {
    shapes: BTreeMap<String, RecipeIngredientTypes>,
    trail: RecipeIngredientTypes,
    twinkle: RecipeIngredientTypes,
    fuel: RecipeIngredientTypes,
    dye: RecipeIngredientTypes,
    result: RecipeResultStruct,
}

#[derive(Deserialize)]
pub struct CraftingFireworkStarFadeStruct {
    target: RecipeIngredientTypes,
    dye: RecipeIngredientTypes,
    result: RecipeResultStruct,
}

#[derive(Deserialize)]
pub struct CraftingFireworkRocketStruct {
    shell: RecipeIngredientTypes,
    fuel: RecipeIngredientTypes,
    star: RecipeIngredientTypes,
    result: RecipeResultStruct,
}

#[derive(Deserialize)]
pub struct CraftingMapExtendingStruct {
    map: RecipeIngredientTypes,
    material: RecipeIngredientTypes,
    result: RecipeResultStruct,
}

/// Deserialized smithing table transform recipe.
#[derive(Deserialize)]
pub struct SmithingTransformRecipeStruct {
    template: RecipeIngredientTypes,
    base: RecipeIngredientTypes,
    addition: RecipeIngredientTypes,
    result: RecipeResultStruct,
}

/// Deserialized smithing table armor-trim recipe.
#[derive(Deserialize)]
pub struct SmithingTrimRecipeStruct {
    template: RecipeIngredientTypes,
    base: RecipeIngredientTypes,
    addition: RecipeIngredientTypes,
    pattern: String,
}

/// Deserialized stonecutter recipe.
#[derive(Deserialize)]
pub struct StonecuttingRecipeStruct {
    /// Optional recipe group used for advancement tracking.
    group: Option<String>,
    /// The single ingredient required by this recipe.
    ingredient: RecipeIngredientTypes,
    /// The item produced by this recipe.
    result: RecipeResultStruct,
}

/// Deserialized cooking recipe (furnace, blast furnace, smoker, or campfire).
#[derive(Deserialize)]
pub struct CookingRecipeStruct {
    /// UI category for this recipe.
    category: Option<RecipeCategoryTypes>,
    /// Optional recipe group used for advancement tracking.
    group: Option<String>,
    /// The single ingredient required by this recipe.
    ingredient: RecipeIngredientTypes,
    /// Number of ticks required to cook this recipe.
    cookingtime: Option<i32>,
    /// Experience points awarded when the result is extracted.
    experience: f32,
    /// The item produced by this recipe.
    result: RecipeResultStruct,
}

/// Vanilla `ShapedRecipePattern.shrink`.
fn shrink(pattern: &[String]) -> Vec<&str> {
    let is_filled = |c: char| c != ' ';
    let top = pattern
        .iter()
        .position(|row| row.contains(is_filled))
        .expect("shaped recipe pattern has no ingredients");
    let bottom = pattern
        .iter()
        .rposition(|row| row.contains(is_filled))
        .unwrap();
    let left = pattern
        .iter()
        .filter_map(|row| row.find(is_filled))
        .min()
        .unwrap();
    let right = pattern
        .iter()
        .filter_map(|row| row.rfind(is_filled))
        .max()
        .unwrap();
    pattern[top..=bottom]
        .iter()
        .map(|row| &row[left..=right])
        .collect()
}

/// Deserialized shaped crafting recipe.
#[derive(Deserialize)]
pub struct CraftingShapedRecipeStruct {
    /// UI category for this recipe.
    category: Option<RecipeCategoryTypes>,
    /// Optional recipe group used for advancement tracking.
    group: Option<String>,
    /// Whether to show a toast notification when unlocked.
    show_notification: Option<bool>,
    /// Map from pattern key characters to their ingredient types.
    key: BTreeMap<String, RecipeIngredientTypes>,
    /// Row strings defining the crafting grid layout.
    pattern: Vec<String>,
    /// The item produced by this recipe.
    result: RecipeResultStruct,
}

/// Deserialized shapeless crafting recipe.
#[derive(Deserialize)]
pub struct CraftingShapelessRecipeStruct {
    /// UI category for this recipe.
    category: Option<RecipeCategoryTypes>,
    /// Optional recipe group used for advancement tracking.
    group: Option<String>,
    /// The unordered list of ingredients required.
    ingredients: Vec<RecipeIngredientTypes>,
    /// The item produced by this recipe.
    result: RecipeResultStruct,
}

/// Deserialized transmute crafting recipe (copies components from input to result).
#[derive(Deserialize)]
pub struct CraftingTransmuteRecipeStruct {
    /// UI category for this recipe.
    category: Option<RecipeCategoryTypes>,
    /// Optional recipe group used for advancement tracking.
    group: Option<String>,
    /// The item whose data components are copied to the result.
    input: RecipeIngredientTypes,
    /// The material item consumed alongside `input`.
    material: RecipeIngredientTypes,
    /// Allowed number of material items (`1..=8`, defaults to `1..=1`).
    #[serde(default)]
    material_count: Option<IntBoundsStruct>,
    /// Whether `material_count` is added to `result.count`.
    #[serde(default)]
    add_material_count_to_result: bool,
    /// The base item type of the result (inherits components from `input`).
    result: RecipeResultStruct,
}

/// Deserialized decorated-pot crafting recipe.
#[derive(Deserialize)]
pub struct CraftingDecoratedPotStruct {
    /// UI category for this recipe.
    category: Option<RecipeCategoryTypes>,
}

/// Deserialized recipe result specifying the output item and count.
#[derive(Deserialize)]
pub struct RecipeResultStruct {
    /// Registry key of the result item.
    id: Option<String>,
    /// Number of result items produced (defaults to 1).
    count: Option<u8>,
    /// Data components set on the result item.
    components: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Deserialized `minecraft:suspicious_stew_effects` entry.
#[derive(Deserialize)]
struct SuspiciousStewEffectEntry {
    id: String,
    #[serde(default = "default_stew_effect_duration")]
    duration: i32,
}

/// Vanilla `SuspiciousStewEffects.Entry` duration default.
const fn default_stew_effect_duration() -> i32 {
    160
}

fn result_component_tokens(name: &str, value: &serde_json::Value) -> TokenStream {
    match name {
        "minecraft:suspicious_stew_effects" => {
            let entries: Vec<SuspiciousStewEffectEntry> =
                serde_json::from_value(value.clone()).expect("Invalid suspicious_stew_effects");
            let entries = entries.iter().map(|entry| {
                let id = &entry.id;
                let duration = entry.duration;
                quote! {
                    crate::data_component_impl::SuspiciousStewEffect {
                        effect: std::borrow::Cow::Borrowed(#id),
                        duration: #duration,
                    }
                }
            });
            quote! {
                (
                    crate::data_component::DataComponent::SuspiciousStewEffects,
                    &crate::data_component_impl::SuspiciousStewEffectsImpl {
                        effects: std::borrow::Cow::Borrowed(&[#(#entries),*]),
                    },
                )
            }
        }
        _ => panic!("Unsupported recipe result component {name}"),
    }
}

/// Deserialized recipe ingredient, which is either a single item/tag or a list of alternatives.
#[derive(Deserialize)]
#[serde(untagged)]
pub enum RecipeIngredientTypes {
    /// A single item registry key or tag (prefixed with `#`).
    Simple(String),
    /// A list of acceptable alternative item registry keys.
    OneOf(Vec<String>),
}

/// Deserialized recipe UI category used to group recipes in the recipe book.
#[derive(Deserialize, Clone, Copy)]
pub enum RecipeCategoryTypes {
    /// Equipment recipes (tools, weapons, armor).
    #[serde(rename = "equipment")]
    Equipment,
    /// Building block recipes.
    #[serde(rename = "building")]
    Building,
    /// Redstone component recipes.
    #[serde(rename = "redstone")]
    Restone,
    /// Miscellaneous recipes that don't fit other categories.
    #[serde(rename = "misc")]
    Misc,
    /// Food item recipes.
    #[serde(rename = "food")]
    Food,
    /// Block recipes.
    #[serde(rename = "blocks")]
    Blocks,
}

impl RecipeCategoryTypes {
    const fn to_u8(self) -> u8 {
        match self {
            Self::Equipment => 0,
            Self::Building => 1,
            Self::Restone => 2,
            Self::Misc => 3,
            Self::Food => 4,
            Self::Blocks => 5,
        }
    }
}

struct StringPool {
    strings: Vec<String>,
    index: HashMap<String, u16>,
}

impl StringPool {
    fn new() -> Self {
        Self {
            strings: Vec::new(),
            index: HashMap::new(),
        }
    }

    fn intern(&mut self, s: &str) -> u16 {
        if let Some(&id) = self.index.get(s) {
            return id;
        }
        let id = u16::try_from(self.strings.len()).expect("recipe string pool overflow");
        assert!(id != u16::MAX, "recipe string pool hit sentinel u16::MAX");
        self.strings.push(s.to_owned());
        self.index.insert(s.to_owned(), id);
        id
    }
}

fn push_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_i32(buf: &mut Vec<u8>, v: i32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_f32(buf: &mut Vec<u8>, v: f32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_opt_str(buf: &mut Vec<u8>, pool: &mut StringPool, s: Option<&str>) {
    match s {
        Some(val) => push_u16(buf, pool.intern(val)),
        None => push_u16(buf, u16::MAX),
    }
}

fn push_ingredient(buf: &mut Vec<u8>, pool: &mut StringPool, ing: &RecipeIngredientTypes) {
    match ing {
        RecipeIngredientTypes::Simple(s) => {
            if s.starts_with('#') {
                buf.push(1);
            } else {
                buf.push(0);
            }
            push_u16(buf, pool.intern(s));
        }
        RecipeIngredientTypes::OneOf(items) => {
            buf.push(2);
            let len = u16::try_from(items.len()).expect("OneOf ingredient list too long");
            push_u16(buf, len);
            for item in items {
                push_u16(buf, pool.intern(item));
            }
        }
    }
}

fn push_result(
    buf: &mut Vec<u8>,
    pool: &mut StringPool,
    component_entries: &mut Vec<TokenStream>,
    result: &RecipeResultStruct,
) {
    let id = result.id.as_deref().unwrap_or("minecraft:air");
    let count = result.count.unwrap_or(1);
    let comp_idx = match &result.components {
        Some(map) if !map.is_empty() => {
            let comps: Vec<TokenStream> = map
                .iter()
                .map(|(name, value)| result_component_tokens(name, value))
                .collect();
            let idx = u16::try_from(component_entries.len()).expect("too many recipe components");
            component_entries.push(quote! { &[#(#comps),*] });
            idx
        }
        _ => 0,
    };
    push_u16(buf, pool.intern(id));
    buf.push(count);
    push_u16(buf, comp_idx);
}

fn push_cooking(
    buf: &mut Vec<u8>,
    pool: &mut StringPool,
    component_entries: &mut Vec<TokenStream>,
    kind: u8,
    recipe_id: &str,
    recipe: &CookingRecipeStruct,
    default_cookingtime: i32,
) {
    buf.push(kind);
    push_u16(buf, pool.intern(recipe_id));
    buf.push(recipe.category.unwrap_or(RecipeCategoryTypes::Misc).to_u8());
    push_opt_str(buf, pool, recipe.group.as_deref());
    push_ingredient(buf, pool, &recipe.ingredient);
    push_i32(buf, recipe.cookingtime.unwrap_or(default_cookingtime));
    push_f32(buf, recipe.experience);
    push_result(buf, pool, component_entries, &recipe.result);
}

/// Reads recipe JSON files from the 26.2 datapack, writes a deduplicated gzipped binary archive,
/// and emits the lazy-decoded recipe statics and helpers `TokenStream`.
#[expect(clippy::too_many_lines)]
pub fn build() -> TokenStream {
    let dir = crate::asset_path("datapack/data/minecraft/recipe");
    let mut recipes_assets: BTreeMap<String, RecipeTypes> = BTreeMap::new();
    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("Missing recipe directory")
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    entries.sort_by_key(|e| e.path());

    for entry in entries {
        let path = entry.path();
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let key = format!("minecraft:{stem}");
        let content = fs::read_to_string(&path).expect("Failed to read recipe file");
        let recipe = serde_json::from_str::<RecipeTypes>(&content)
            .unwrap_or_else(|e| panic!("Failed to parse recipe {}: {e}", path.display()));
        recipes_assets.insert(key, recipe);
    }

    let mut pool = StringPool::new();
    // Index 0 is always empty `&[]`.
    let mut component_entries: Vec<TokenStream> = vec![quote! { &[] }];

    let mut crafting_buf = Vec::new();
    let mut crafting_count: u32 = 0;
    let mut crafting_ids_buf = Vec::new();
    let mut cooking_buf = Vec::new();
    let mut cooking_count: u32 = 0;
    let mut experience_arms = Vec::new();
    let mut seen_experience_ids = HashSet::new();
    let mut stonecutting_buf = Vec::new();
    let mut stonecutting_count: u32 = 0;
    let mut smithing_trim_buf = Vec::new();
    let mut smithing_trim_count: u32 = 0;
    let mut smithing_transform_buf = Vec::new();
    let mut smithing_transform_count: u32 = 0;

    for (recipe_id, recipe) in &recipes_assets {
        let prev_crafting = crafting_count;
        match recipe {
            RecipeTypes::Blasting(r) => {
                if seen_experience_ids.insert(recipe_id.as_str()) {
                    let experience = r.experience;
                    experience_arms.push(quote! { #recipe_id => Some(#experience) });
                }
                push_cooking(
                    &mut cooking_buf,
                    &mut pool,
                    &mut component_entries,
                    0,
                    recipe_id,
                    r,
                    100,
                );
                cooking_count += 1;
            }
            RecipeTypes::Smelting(r) => {
                if seen_experience_ids.insert(recipe_id.as_str()) {
                    let experience = r.experience;
                    experience_arms.push(quote! { #recipe_id => Some(#experience) });
                }
                push_cooking(
                    &mut cooking_buf,
                    &mut pool,
                    &mut component_entries,
                    1,
                    recipe_id,
                    r,
                    200,
                );
                cooking_count += 1;
            }
            RecipeTypes::Smoking(r) => {
                if seen_experience_ids.insert(recipe_id.as_str()) {
                    let experience = r.experience;
                    experience_arms.push(quote! { #recipe_id => Some(#experience) });
                }
                push_cooking(
                    &mut cooking_buf,
                    &mut pool,
                    &mut component_entries,
                    2,
                    recipe_id,
                    r,
                    100,
                );
                cooking_count += 1;
            }
            RecipeTypes::CampfireCooking(r) => {
                if seen_experience_ids.insert(recipe_id.as_str()) {
                    let experience = r.experience;
                    experience_arms.push(quote! { #recipe_id => Some(#experience) });
                }
                push_cooking(
                    &mut cooking_buf,
                    &mut pool,
                    &mut component_entries,
                    3,
                    recipe_id,
                    r,
                    100,
                );
                cooking_count += 1;
            }
            RecipeTypes::CraftingShaped(r) => {
                crafting_buf.push(0);
                crafting_buf.push(r.category.unwrap_or(RecipeCategoryTypes::Misc).to_u8());
                push_opt_str(&mut crafting_buf, &mut pool, r.group.as_deref());
                crafting_buf.push(u8::from(r.show_notification.unwrap_or(true)));
                let key_len = u8::try_from(r.key.len()).expect("shaped key too large");
                crafting_buf.push(key_len);
                for (k, ing) in &r.key {
                    let ch = k.chars().next().expect("empty recipe key");
                    push_u32(&mut crafting_buf, ch as u32);
                    push_ingredient(&mut crafting_buf, &mut pool, ing);
                }
                let pat = shrink(&r.pattern);
                let pat_len = u8::try_from(pat.len()).expect("pattern too tall");
                crafting_buf.push(pat_len);
                for row in pat {
                    push_u16(&mut crafting_buf, pool.intern(row));
                }
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingShapeless(r) => {
                crafting_buf.push(1);
                crafting_buf.push(r.category.unwrap_or(RecipeCategoryTypes::Misc).to_u8());
                push_opt_str(&mut crafting_buf, &mut pool, r.group.as_deref());
                let ing_len = u8::try_from(r.ingredients.len()).expect("too many ingredients");
                crafting_buf.push(ing_len);
                for ing in &r.ingredients {
                    push_ingredient(&mut crafting_buf, &mut pool, ing);
                }
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingTransmute(r) => {
                crafting_buf.push(2);
                crafting_buf.push(r.category.unwrap_or(RecipeCategoryTypes::Misc).to_u8());
                push_opt_str(&mut crafting_buf, &mut pool, r.group.as_deref());
                push_ingredient(&mut crafting_buf, &mut pool, &r.input);
                push_ingredient(&mut crafting_buf, &mut pool, &r.material);
                let (min_mat, max_mat) =
                    r.material_count.map_or((1u8, 1u8), |b| b.to_u8_range(1, 8));
                crafting_buf.push(min_mat);
                crafting_buf.push(max_mat);
                crafting_buf.push(u8::from(r.add_material_count_to_result));
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingDecoratedPot(r) => {
                crafting_buf.push(3);
                crafting_buf.push(r.category.unwrap_or(RecipeCategoryTypes::Misc).to_u8());
                crafting_count += 1;
            }
            RecipeTypes::CraftingDye(r) => {
                crafting_buf.push(4);
                crafting_buf.push(0);
                push_ingredient(&mut crafting_buf, &mut pool, &r.target);
                push_ingredient(&mut crafting_buf, &mut pool, &r.dye);
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingImbue(r) => {
                crafting_buf.push(4);
                crafting_buf.push(1);
                push_ingredient(&mut crafting_buf, &mut pool, &r.source);
                push_ingredient(&mut crafting_buf, &mut pool, &r.material);
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingSpecialShieldDecoration(r) => {
                crafting_buf.push(4);
                crafting_buf.push(2);
                push_ingredient(&mut crafting_buf, &mut pool, &r.banner);
                push_ingredient(&mut crafting_buf, &mut pool, &r.target);
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingSpecialBannerDuplicate(r) => {
                crafting_buf.push(4);
                crafting_buf.push(3);
                push_ingredient(&mut crafting_buf, &mut pool, &r.banner);
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingSpecialBookCloning(r) => {
                crafting_buf.push(4);
                crafting_buf.push(4);
                push_ingredient(&mut crafting_buf, &mut pool, &r.source);
                push_ingredient(&mut crafting_buf, &mut pool, &r.material);
                let (min_gen, max_gen) = r
                    .allowed_generations
                    .map_or((0i32, 1i32), |b| b.to_i32_range(0, 2));
                push_i32(&mut crafting_buf, min_gen);
                push_i32(&mut crafting_buf, max_gen);
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingSpecialFireworkStar(r) => {
                crafting_buf.push(4);
                crafting_buf.push(5);
                let shapes_len = u8::try_from(r.shapes.len()).expect("too many firework shapes");
                crafting_buf.push(shapes_len);
                for (shape, ing) in &r.shapes {
                    push_u16(&mut crafting_buf, pool.intern(shape));
                    push_ingredient(&mut crafting_buf, &mut pool, ing);
                }
                push_ingredient(&mut crafting_buf, &mut pool, &r.trail);
                push_ingredient(&mut crafting_buf, &mut pool, &r.twinkle);
                push_ingredient(&mut crafting_buf, &mut pool, &r.fuel);
                push_ingredient(&mut crafting_buf, &mut pool, &r.dye);
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingSpecialFireworkStarFade(r) => {
                crafting_buf.push(4);
                crafting_buf.push(6);
                push_ingredient(&mut crafting_buf, &mut pool, &r.target);
                push_ingredient(&mut crafting_buf, &mut pool, &r.dye);
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingSpecialFireworkRocket(r) => {
                crafting_buf.push(4);
                crafting_buf.push(7);
                push_ingredient(&mut crafting_buf, &mut pool, &r.shell);
                push_ingredient(&mut crafting_buf, &mut pool, &r.fuel);
                push_ingredient(&mut crafting_buf, &mut pool, &r.star);
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingSpecialMapExtending(r) => {
                crafting_buf.push(4);
                crafting_buf.push(8);
                push_ingredient(&mut crafting_buf, &mut pool, &r.map);
                push_ingredient(&mut crafting_buf, &mut pool, &r.material);
                push_result(
                    &mut crafting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                crafting_count += 1;
            }
            RecipeTypes::CraftingSpecialRepairItem => {
                crafting_buf.push(4);
                crafting_buf.push(9);
                crafting_count += 1;
            }
            RecipeTypes::CraftingSpecial => {}
            RecipeTypes::Stonecutting(r) => {
                push_u16(&mut stonecutting_buf, pool.intern(recipe_id));
                push_opt_str(&mut stonecutting_buf, &mut pool, r.group.as_deref());
                push_ingredient(&mut stonecutting_buf, &mut pool, &r.ingredient);
                push_result(
                    &mut stonecutting_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                stonecutting_count += 1;
            }
            RecipeTypes::SmithingTrim(r) => {
                push_ingredient(&mut smithing_trim_buf, &mut pool, &r.template);
                push_ingredient(&mut smithing_trim_buf, &mut pool, &r.base);
                push_ingredient(&mut smithing_trim_buf, &mut pool, &r.addition);
                push_u16(&mut smithing_trim_buf, pool.intern(&r.pattern));
                smithing_trim_count += 1;
            }
            RecipeTypes::SmithingTransform(r) => {
                push_ingredient(&mut smithing_transform_buf, &mut pool, &r.template);
                push_ingredient(&mut smithing_transform_buf, &mut pool, &r.base);
                push_ingredient(&mut smithing_transform_buf, &mut pool, &r.addition);
                push_result(
                    &mut smithing_transform_buf,
                    &mut pool,
                    &mut component_entries,
                    &r.result,
                );
                smithing_transform_count += 1;
            }
        }
        if crafting_count != prev_crafting {
            push_u16(&mut crafting_ids_buf, pool.intern(recipe_id));
        }
    }

    let mut raw = Vec::new();
    // 1. String table (single contiguous UTF-8 blob + lengths).
    push_u32(
        &mut raw,
        u32::try_from(pool.strings.len()).expect("string count overflow"),
    );
    let total_str_bytes: usize = pool.strings.iter().map(String::len).sum();
    push_u32(
        &mut raw,
        u32::try_from(total_str_bytes).expect("string blob overflow"),
    );
    for s in &pool.strings {
        push_u16(&mut raw, u16::try_from(s.len()).expect("string too long"));
    }
    for s in &pool.strings {
        raw.extend_from_slice(s.as_bytes());
    }
    // 2. Six recipe sections.
    push_u32(&mut raw, crafting_count);
    raw.extend_from_slice(&crafting_buf);
    raw.extend_from_slice(&crafting_ids_buf);
    push_u32(&mut raw, cooking_count);
    raw.extend_from_slice(&cooking_buf);
    push_u32(&mut raw, stonecutting_count);
    raw.extend_from_slice(&stonecutting_buf);
    push_u32(&mut raw, smithing_trim_count);
    raw.extend_from_slice(&smithing_trim_buf);
    push_u32(&mut raw, smithing_transform_count);
    raw.extend_from_slice(&smithing_transform_buf);

    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&raw).expect("gzip recipes failed");
    let compressed = encoder.finish().expect("gzip recipes finish failed");

    let archive_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../crates/pumpkin-data/src/generated/recipes.bin.gz");
    fs::write(&archive_path, &compressed).unwrap_or_else(|e| {
        panic!("failed to write {}: {e}", archive_path.display());
    });

    quote! {
        use crate::item::Item;
        use crate::tag::Taggable;
        use serde::Serialize;
        use std::io::Read;
        use std::sync::LazyLock;

        /// Zero-cost `Copy` view over a lazily decoded `&'static [T]` slice.
        pub struct LazySlice<T: 'static>(fn() -> &'static [T]);

        impl<T: 'static> Clone for LazySlice<T> {
            #[inline]
            fn clone(&self) -> Self {
                *self
            }
        }

        impl<T: 'static> Copy for LazySlice<T> {}

        impl<T: 'static> std::ops::Deref for LazySlice<T> {
            type Target = [T];

            #[inline]
            fn deref(&self) -> &[T] {
                (self.0)()
            }
        }

        impl<T: 'static> IntoIterator for LazySlice<T> {
            type Item = &'static T;
            type IntoIter = std::slice::Iter<'static, T>;

            #[inline]
            fn into_iter(self) -> Self::IntoIter {
                (self.0)().iter()
            }
        }

        impl<T: 'static> IntoIterator for &LazySlice<T> {
            type Item = &'static T;
            type IntoIter = std::slice::Iter<'static, T>;

            #[inline]
            fn into_iter(self) -> Self::IntoIter {
                (self.0)().iter()
            }
        }

        #[derive(Clone, Debug, Serialize)]
        pub enum SpecialCraftingRecipe {
            Dye {
                target: RecipeIngredientTypes,
                dye: RecipeIngredientTypes,
                result: RecipeResultStruct,
            },
            Imbue {
                source: RecipeIngredientTypes,
                material: RecipeIngredientTypes,
                result: RecipeResultStruct,
            },
            ShieldDecoration {
                banner: RecipeIngredientTypes,
                target: RecipeIngredientTypes,
                result: RecipeResultStruct,
            },
            BannerDuplicate {
                banner: RecipeIngredientTypes,
                result: RecipeResultStruct,
            },
            BookCloning {
                source: RecipeIngredientTypes,
                material: RecipeIngredientTypes,
                allowed_generations: (i32, i32),
                result: RecipeResultStruct,
            },
            FireworkStar {
                shapes: &'static [(&'static str, RecipeIngredientTypes)],
                trail: RecipeIngredientTypes,
                twinkle: RecipeIngredientTypes,
                fuel: RecipeIngredientTypes,
                dye: RecipeIngredientTypes,
                result: RecipeResultStruct,
            },
            FireworkStarFade {
                target: RecipeIngredientTypes,
                dye: RecipeIngredientTypes,
                result: RecipeResultStruct,
            },
            FireworkRocket {
                shell: RecipeIngredientTypes,
                fuel: RecipeIngredientTypes,
                star: RecipeIngredientTypes,
                result: RecipeResultStruct,
            },
            MapExtending {
                map: RecipeIngredientTypes,
                material: RecipeIngredientTypes,
                result: RecipeResultStruct,
            },
            RepairItem,
        }

        #[derive(Clone, Debug, Serialize)]
        pub enum CraftingRecipeTypes {
            CraftingShaped {
                category: RecipeCategoryTypes,
                group: Option<&'static str>,
                show_notification: bool,
                key: &'static [(char, RecipeIngredientTypes)],
                pattern: &'static [&'static str],
                result: RecipeResultStruct,
            },
            CraftingShapeless {
                category: RecipeCategoryTypes,
                group: Option<&'static str>,
                ingredients: &'static [RecipeIngredientTypes],
                result: RecipeResultStruct,
            },
            CraftingTransmute {
                category: RecipeCategoryTypes,
                group: Option<&'static str>,
                input: RecipeIngredientTypes,
                material: RecipeIngredientTypes,
                material_count: (u8, u8),
                add_material_count_to_result: bool,
                result: RecipeResultStruct,
            },
            CraftingDecoratedPot {
                category: RecipeCategoryTypes,
            },
            CraftingSpecial(&'static SpecialCraftingRecipe),
        }

        #[allow(dead_code)]
        #[derive(Clone, Debug, Serialize)]
        pub struct CookingRecipe {
            /// Vanilla-compatible recipe ID (e.g., "minecraft:iron_ingot_from_smelting_iron_ore")
            pub recipe_id: &'static str,
            pub category: RecipeCategoryTypes,
            pub group: Option<&'static str>,
            pub ingredient: RecipeIngredientTypes,
            pub cookingtime: i32,
            pub experience: f32,
            pub result: RecipeResultStruct,
        }

        #[derive(Clone, Debug, Serialize)]
        pub enum CookingRecipeType {
            Blasting(CookingRecipe),
            Smelting(CookingRecipe),
            Smoking(CookingRecipe),
            CampfireCooking(CookingRecipe),
        }

        #[derive(Clone, Debug, Serialize)]
        pub enum CookingRecipeKind {
            Blasting,
            Smelting,
            Smoking,
            CampfireCooking,
        }

        impl From<&CookingRecipeType> for CookingRecipeKind {
            fn from(recipe_type: &CookingRecipeType) -> Self {
                match recipe_type {
                    CookingRecipeType::Blasting(_) => Self::Blasting,
                    CookingRecipeType::Smelting(_) => Self::Smelting,
                    CookingRecipeType::Smoking(_) => Self::Smoking,
                    CookingRecipeType::CampfireCooking(_) => Self::CampfireCooking,
                }
            }
        }

        impl From<CookingRecipeType> for CookingRecipeKind {
            fn from(recipe_type: CookingRecipeType) -> Self {
                match recipe_type {
                    CookingRecipeType::Blasting(_) => Self::Blasting,
                    CookingRecipeType::Smelting(_) => Self::Smelting,
                    CookingRecipeType::Smoking(_) => Self::Smoking,
                    CookingRecipeType::CampfireCooking(_) => Self::CampfireCooking,
                }
            }
        }

        impl CookingRecipeKind {
            #[must_use]
            pub const fn to_type(self, recipe: CookingRecipe) -> CookingRecipeType {
                match self {
                    Self::Blasting => CookingRecipeType::Blasting(recipe),
                    Self::Smelting => CookingRecipeType::Smelting(recipe),
                    Self::Smoking => CookingRecipeType::Smoking(recipe),
                    Self::CampfireCooking => CookingRecipeType::CampfireCooking(recipe),
                }
            }
        }

        #[derive(Clone, Debug, Serialize)]
        pub struct StonecutterRecipe {
            pub recipe_id: &'static str,
            pub group: Option<&'static str>,
            pub ingredient: RecipeIngredientTypes,
            pub result: RecipeResultStruct,
        }

        #[derive(Clone, Serialize)]
        pub struct RecipeResultStruct {
            pub id: &'static str,
            pub count: u8,
            #[serde(skip)]
            pub components: &'static [(
                crate::data_component::DataComponent,
                &'static dyn crate::data_component_impl::DataComponentImpl,
            )],
        }

        impl std::fmt::Debug for RecipeResultStruct {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct("RecipeResultStruct")
                    .field("id", &self.id)
                    .field("count", &self.count)
                    .finish_non_exhaustive()
            }
        }

        #[derive(Clone, Debug, Serialize)]
        pub enum RecipeIngredientTypes {
            Simple(&'static str),
            Tagged(&'static str),
            OneOf(&'static [&'static str]),
        }

        impl RecipeIngredientTypes {
            #[must_use]
            pub fn match_item(&self, item: &Item) -> bool {
                match self {
                    Self::Simple(ingredient) => item.has_id(ingredient),
                    Self::Tagged(tag) => item
                        .is_tagged_with(tag)
                        .expect("Crafting recipe used invalid tag"),
                    Self::OneOf(ingredients) => ingredients.iter().any(|id| item.has_id(id)),
                }
            }
        }

        #[derive(Clone, Debug, Serialize)]
        pub enum RecipeCategoryTypes {
            Equipment,
            Building,
            Restone,
            Misc,
            Food,
            Blocks,
        }

        #[derive(Clone, Debug, Serialize)]
        pub struct SmithingTrimRecipe {
            pub template: RecipeIngredientTypes,
            pub base: RecipeIngredientTypes,
            pub addition: RecipeIngredientTypes,
            pub pattern: &'static str,
        }

        impl SmithingTrimRecipe {
            #[must_use]
            pub fn matches(&self, template: &Item, base: &Item, addition: &Item) -> bool {
                self.template.match_item(template)
                    && self.base.match_item(base)
                    && self.addition.match_item(addition)
            }
        }

        #[derive(Clone, Debug, Serialize)]
        pub struct SmithingTransformRecipe {
            pub template: RecipeIngredientTypes,
            pub base: RecipeIngredientTypes,
            pub addition: RecipeIngredientTypes,
            pub result: RecipeResultStruct,
        }

        impl SmithingTransformRecipe {
            #[must_use]
            pub fn matches(&self, template: &Item, base: &Item, addition: &Item) -> bool {
                self.template.match_item(template)
                    && self.base.match_item(base)
                    && self.addition.match_item(addition)
            }
        }

        type ResultComponents = &'static [(
            crate::data_component::DataComponent,
            &'static dyn crate::data_component_impl::DataComponentImpl,
        )];

        static RESULT_COMPONENTS: &[ResultComponents] = &[
            #(#component_entries),*
        ];

        static RECIPES_BIN_GZ: &[u8] = include_bytes!("recipes.bin.gz");

        struct DecodedRecipes {
            crafting: &'static [CraftingRecipeTypes],
            crafting_ids: &'static [&'static str],
            cooking: &'static [CookingRecipeType],
            stonecutting: &'static [StonecutterRecipe],
            smithing_trim: &'static [SmithingTrimRecipe],
            smithing_transform: &'static [SmithingTransformRecipe],
        }

        struct RecipeCursor<'a> {
            buf: &'a [u8],
            pos: usize,
        }

        impl<'a> RecipeCursor<'a> {
            const fn new(buf: &'a [u8]) -> Self {
                Self { buf, pos: 0 }
            }

            fn read_u8(&mut self) -> u8 {
                let v = self.buf[self.pos];
                self.pos += 1;
                v
            }

            fn read_u16(&mut self) -> u16 {
                let v = u16::from_le_bytes([self.buf[self.pos], self.buf[self.pos + 1]]);
                self.pos += 2;
                v
            }

            fn read_u32(&mut self) -> u32 {
                let v = u32::from_le_bytes([
                    self.buf[self.pos],
                    self.buf[self.pos + 1],
                    self.buf[self.pos + 2],
                    self.buf[self.pos + 3],
                ]);
                self.pos += 4;
                v
            }

            fn read_i32(&mut self) -> i32 {
                let v = i32::from_le_bytes([
                    self.buf[self.pos],
                    self.buf[self.pos + 1],
                    self.buf[self.pos + 2],
                    self.buf[self.pos + 3],
                ]);
                self.pos += 4;
                v
            }

            fn read_f32(&mut self) -> f32 {
                let v = f32::from_le_bytes([
                    self.buf[self.pos],
                    self.buf[self.pos + 1],
                    self.buf[self.pos + 2],
                    self.buf[self.pos + 3],
                ]);
                self.pos += 4;
                v
            }

            fn read_bytes(&mut self, len: usize) -> &'a [u8] {
                let out = &self.buf[self.pos..self.pos + len];
                self.pos += len;
                out
            }

            fn read_category(&mut self) -> RecipeCategoryTypes {
                match self.read_u8() {
                    0 => RecipeCategoryTypes::Equipment,
                    1 => RecipeCategoryTypes::Building,
                    2 => RecipeCategoryTypes::Restone,
                    4 => RecipeCategoryTypes::Food,
                    5 => RecipeCategoryTypes::Blocks,
                    _ => RecipeCategoryTypes::Misc,
                }
            }

            fn read_str(&mut self, strings: &[&'static str]) -> &'static str {
                strings[usize::from(self.read_u16())]
            }

            fn read_opt_str(&mut self, strings: &[&'static str]) -> Option<&'static str> {
                let idx = self.read_u16();
                if idx == u16::MAX {
                    None
                } else {
                    Some(strings[usize::from(idx)])
                }
            }

            fn read_ingredient(&mut self, strings: &[&'static str]) -> RecipeIngredientTypes {
                match self.read_u8() {
                    0 => RecipeIngredientTypes::Simple(self.read_str(strings)),
                    1 => RecipeIngredientTypes::Tagged(self.read_str(strings)),
                    _ => {
                        let len = usize::from(self.read_u16());
                        let mut items = Vec::with_capacity(len);
                        for _ in 0..len {
                            items.push(self.read_str(strings));
                        }
                        RecipeIngredientTypes::OneOf(Box::leak(items.into_boxed_slice()))
                    }
                }
            }

            fn read_result(&mut self, strings: &[&'static str]) -> RecipeResultStruct {
                let id = self.read_str(strings);
                let count = self.read_u8();
                let comp_idx = usize::from(self.read_u16());
                RecipeResultStruct {
                    id,
                    count,
                    components: RESULT_COMPONENTS[comp_idx],
                }
            }

            fn read_special(&mut self, strings: &[&'static str]) -> &'static SpecialCraftingRecipe {
                let special = match self.read_u8() {
                    0 => SpecialCraftingRecipe::Dye {
                        target: self.read_ingredient(strings),
                        dye: self.read_ingredient(strings),
                        result: self.read_result(strings),
                    },
                    1 => SpecialCraftingRecipe::Imbue {
                        source: self.read_ingredient(strings),
                        material: self.read_ingredient(strings),
                        result: self.read_result(strings),
                    },
                    2 => SpecialCraftingRecipe::ShieldDecoration {
                        banner: self.read_ingredient(strings),
                        target: self.read_ingredient(strings),
                        result: self.read_result(strings),
                    },
                    3 => SpecialCraftingRecipe::BannerDuplicate {
                        banner: self.read_ingredient(strings),
                        result: self.read_result(strings),
                    },
                    4 => SpecialCraftingRecipe::BookCloning {
                        source: self.read_ingredient(strings),
                        material: self.read_ingredient(strings),
                        allowed_generations: (self.read_i32(), self.read_i32()),
                        result: self.read_result(strings),
                    },
                    5 => {
                        let len = usize::from(self.read_u8());
                        let mut shapes = Vec::with_capacity(len);
                        for _ in 0..len {
                            let shape = self.read_str(strings);
                            let ing = self.read_ingredient(strings);
                            shapes.push((shape, ing));
                        }
                        SpecialCraftingRecipe::FireworkStar {
                            shapes: Box::leak(shapes.into_boxed_slice()),
                            trail: self.read_ingredient(strings),
                            twinkle: self.read_ingredient(strings),
                            fuel: self.read_ingredient(strings),
                            dye: self.read_ingredient(strings),
                            result: self.read_result(strings),
                        }
                    }
                    6 => SpecialCraftingRecipe::FireworkStarFade {
                        target: self.read_ingredient(strings),
                        dye: self.read_ingredient(strings),
                        result: self.read_result(strings),
                    },
                    7 => SpecialCraftingRecipe::FireworkRocket {
                        shell: self.read_ingredient(strings),
                        fuel: self.read_ingredient(strings),
                        star: self.read_ingredient(strings),
                        result: self.read_result(strings),
                    },
                    8 => SpecialCraftingRecipe::MapExtending {
                        map: self.read_ingredient(strings),
                        material: self.read_ingredient(strings),
                        result: self.read_result(strings),
                    },
                    _ => SpecialCraftingRecipe::RepairItem,
                };
                Box::leak(Box::new(special))
            }
        }

        static DECODED_RECIPES: LazyLock<DecodedRecipes> = LazyLock::new(|| {
            let mut decoder = flate2::read::GzDecoder::new(RECIPES_BIN_GZ);
            let mut raw = Vec::new();
            decoder
                .read_to_end(&mut raw)
                .expect("corrupt embedded recipes.bin.gz");

            let mut cur = RecipeCursor::new(&raw);
            let str_count = cur.read_u32() as usize;
            let blob_len = cur.read_u32() as usize;
            let mut str_lens = Vec::with_capacity(str_count);
            for _ in 0..str_count {
                str_lens.push(usize::from(cur.read_u16()));
            }
            let blob_str = std::str::from_utf8(cur.read_bytes(blob_len))
                .expect("invalid UTF-8 in recipes.bin.gz");
            let leaked_blob: &'static str = Box::leak(blob_str.to_owned().into_boxed_str());
            let mut strings = Vec::with_capacity(str_count);
            let mut offset = 0usize;
            for len in str_lens {
                strings.push(&leaked_blob[offset..offset + len]);
                offset += len;
            }

            let crafting_count = cur.read_u32() as usize;
            let mut crafting = Vec::with_capacity(crafting_count);
            for _ in 0..crafting_count {
                let entry = match cur.read_u8() {
                    0 => {
                        let category = cur.read_category();
                        let group = cur.read_opt_str(&strings);
                        let show_notification = cur.read_u8() != 0;
                        let key_len = usize::from(cur.read_u8());
                        let mut key = Vec::with_capacity(key_len);
                        for _ in 0..key_len {
                            let ch = char::from_u32(cur.read_u32()).expect("invalid key char");
                            let ing = cur.read_ingredient(&strings);
                            key.push((ch, ing));
                        }
                        let pat_len = usize::from(cur.read_u8());
                        let mut pattern = Vec::with_capacity(pat_len);
                        for _ in 0..pat_len {
                            pattern.push(cur.read_str(&strings));
                        }
                        let result = cur.read_result(&strings);
                        CraftingRecipeTypes::CraftingShaped {
                            category,
                            group,
                            show_notification,
                            key: Box::leak(key.into_boxed_slice()),
                            pattern: Box::leak(pattern.into_boxed_slice()),
                            result,
                        }
                    }
                    1 => {
                        let category = cur.read_category();
                        let group = cur.read_opt_str(&strings);
                        let ing_len = usize::from(cur.read_u8());
                        let mut ingredients = Vec::with_capacity(ing_len);
                        for _ in 0..ing_len {
                            ingredients.push(cur.read_ingredient(&strings));
                        }
                        let result = cur.read_result(&strings);
                        CraftingRecipeTypes::CraftingShapeless {
                            category,
                            group,
                            ingredients: Box::leak(ingredients.into_boxed_slice()),
                            result,
                        }
                    }
                    2 => {
                        let category = cur.read_category();
                        let group = cur.read_opt_str(&strings);
                        let input = cur.read_ingredient(&strings);
                        let material = cur.read_ingredient(&strings);
                        let min_mat = cur.read_u8();
                        let max_mat = cur.read_u8();
                        let add_material_count_to_result = cur.read_u8() != 0;
                        let result = cur.read_result(&strings);
                        CraftingRecipeTypes::CraftingTransmute {
                            category,
                            group,
                            input,
                            material,
                            material_count: (min_mat, max_mat),
                            add_material_count_to_result,
                            result,
                        }
                    }
                    3 => CraftingRecipeTypes::CraftingDecoratedPot {
                        category: cur.read_category(),
                    },
                    _ => CraftingRecipeTypes::CraftingSpecial(cur.read_special(&strings)),
                };
                crafting.push(entry);
            }

            let mut crafting_ids = Vec::with_capacity(crafting_count);
            for _ in 0..crafting_count {
                crafting_ids.push(cur.read_str(&strings));
            }

            let cooking_count = cur.read_u32() as usize;
            let mut cooking = Vec::with_capacity(cooking_count);
            for _ in 0..cooking_count {
                let kind = cur.read_u8();
                let recipe = CookingRecipe {
                    recipe_id: cur.read_str(&strings),
                    category: cur.read_category(),
                    group: cur.read_opt_str(&strings),
                    ingredient: cur.read_ingredient(&strings),
                    cookingtime: cur.read_i32(),
                    experience: cur.read_f32(),
                    result: cur.read_result(&strings),
                };
                cooking.push(match kind {
                    0 => CookingRecipeType::Blasting(recipe),
                    1 => CookingRecipeType::Smelting(recipe),
                    2 => CookingRecipeType::Smoking(recipe),
                    _ => CookingRecipeType::CampfireCooking(recipe),
                });
            }

            let stonecutting_count = cur.read_u32() as usize;
            let mut stonecutting = Vec::with_capacity(stonecutting_count);
            for _ in 0..stonecutting_count {
                stonecutting.push(StonecutterRecipe {
                    recipe_id: cur.read_str(&strings),
                    group: cur.read_opt_str(&strings),
                    ingredient: cur.read_ingredient(&strings),
                    result: cur.read_result(&strings),
                });
            }

            let smithing_trim_count = cur.read_u32() as usize;
            let mut smithing_trim = Vec::with_capacity(smithing_trim_count);
            for _ in 0..smithing_trim_count {
                smithing_trim.push(SmithingTrimRecipe {
                    template: cur.read_ingredient(&strings),
                    base: cur.read_ingredient(&strings),
                    addition: cur.read_ingredient(&strings),
                    pattern: cur.read_str(&strings),
                });
            }

            let smithing_transform_count = cur.read_u32() as usize;
            let mut smithing_transform = Vec::with_capacity(smithing_transform_count);
            for _ in 0..smithing_transform_count {
                smithing_transform.push(SmithingTransformRecipe {
                    template: cur.read_ingredient(&strings),
                    base: cur.read_ingredient(&strings),
                    addition: cur.read_ingredient(&strings),
                    result: cur.read_result(&strings),
                });
            }

            DecodedRecipes {
                crafting: Box::leak(crafting.into_boxed_slice()),
                crafting_ids: Box::leak(crafting_ids.into_boxed_slice()),
                cooking: Box::leak(cooking.into_boxed_slice()),
                stonecutting: Box::leak(stonecutting.into_boxed_slice()),
                smithing_trim: Box::leak(smithing_trim.into_boxed_slice()),
                smithing_transform: Box::leak(smithing_transform.into_boxed_slice()),
            }
        });

        pub static RECIPES_CRAFTING: LazySlice<CraftingRecipeTypes> =
            LazySlice(|| DECODED_RECIPES.crafting);
        pub static CRAFTING_RECIPE_IDS: LazySlice<&'static str> =
            LazySlice(|| DECODED_RECIPES.crafting_ids);
        pub static RECIPES_COOKING: LazySlice<CookingRecipeType> =
            LazySlice(|| DECODED_RECIPES.cooking);
        pub static RECIPES_STONECUTTING: LazySlice<StonecutterRecipe> =
            LazySlice(|| DECODED_RECIPES.stonecutting);
        pub static RECIPES_SMITHING_TRIM: LazySlice<SmithingTrimRecipe> =
            LazySlice(|| DECODED_RECIPES.smithing_trim);
        pub static RECIPES_SMITHING_TRANSFORM: LazySlice<SmithingTransformRecipe> =
            LazySlice(|| DECODED_RECIPES.smithing_transform);

        #[must_use]
        pub fn get_smithing_trim_recipe(
            template: &Item,
            base: &Item,
            addition: &Item,
        ) -> Option<&'static SmithingTrimRecipe> {
            RECIPES_SMITHING_TRIM
                .iter()
                .find(|recipe| recipe.matches(template, base, addition))
        }

        #[must_use]
        pub fn get_smithing_transform_recipe(
            template: &Item,
            base: &Item,
            addition: &Item,
        ) -> Option<&'static SmithingTransformRecipe> {
            RECIPES_SMITHING_TRANSFORM
                .iter()
                .find(|recipe| recipe.matches(template, base, addition))
        }

        /// Returns the trim material registry key for a given item, if it is a valid trim material.
        #[must_use]
        pub fn get_trim_material_for_item(item: &Item) -> Option<&'static str> {
            match item.registry_key {
                "amethyst_shard" => Some("minecraft:amethyst"),
                "copper_ingot" => Some("minecraft:copper"),
                "diamond" => Some("minecraft:diamond"),
                "emerald" => Some("minecraft:emerald"),
                "gold_ingot" => Some("minecraft:gold"),
                "iron_ingot" => Some("minecraft:iron"),
                "lapis_lazuli" => Some("minecraft:lapis"),
                "netherite_ingot" => Some("minecraft:netherite"),
                "quartz" => Some("minecraft:quartz"),
                "redstone" => Some("minecraft:redstone"),
                "resin_brick" | "resin_clump" => Some("minecraft:resin"),
                _ => None,
            }
        }

        const fn cooking_kind_index(kind: &CookingRecipeKind) -> usize {
            match kind {
                CookingRecipeKind::Blasting => 0,
                CookingRecipeKind::Smelting => 1,
                CookingRecipeKind::Smoking => 2,
                CookingRecipeKind::CampfireCooking => 3,
            }
        }

        const fn cooking_recipe_from_entry(entry: &CookingRecipeType) -> &CookingRecipe {
            match entry {
                CookingRecipeType::Blasting(r)
                | CookingRecipeType::Smelting(r)
                | CookingRecipeType::Smoking(r)
                | CookingRecipeType::CampfireCooking(r) => r,
            }
        }

        fn build_cooking_recipe_index() -> [Box<[u16]>; 4] {
            let count = usize::from(Item::VANILLA_COUNT);
            let mut tables: [Box<[u16]>; 4] =
                std::array::from_fn(|_| vec![u16::MAX; count].into_boxed_slice());
            for (recipe_idx, entry) in DECODED_RECIPES.cooking.iter().enumerate() {
                let (kind_idx, cooking) = match entry {
                    CookingRecipeType::Blasting(r) => (0, r),
                    CookingRecipeType::Smelting(r) => (1, r),
                    CookingRecipeType::Smoking(r) => (2, r),
                    CookingRecipeType::CampfireCooking(r) => (3, r),
                };
                let idx = u16::try_from(recipe_idx).expect("cooking recipe index overflow");
                let table = &mut tables[kind_idx];
                match &cooking.ingredient {
                    RecipeIngredientTypes::Simple(name) => {
                        if let Some(item) = Item::from_registry_key(name)
                            && cooking.ingredient.match_item(item)
                            && let Some(slot) = table.get_mut(usize::from(item.id))
                            && *slot == u16::MAX
                        {
                            *slot = idx;
                        }
                    }
                    RecipeIngredientTypes::OneOf(names) => {
                        for &name in *names {
                            if let Some(item) = Item::from_registry_key(name)
                                && cooking.ingredient.match_item(item)
                                && let Some(slot) = table.get_mut(usize::from(item.id))
                                && *slot == u16::MAX
                            {
                                *slot = idx;
                            }
                        }
                    }
                    RecipeIngredientTypes::Tagged(_) => {
                        for (item_idx, slot) in table.iter_mut().enumerate() {
                            if *slot == u16::MAX
                                && let Some(item) = Item::from_vanilla_id(item_idx as u16)
                                && cooking.ingredient.match_item(item)
                            {
                                *slot = idx;
                            }
                        }
                    }
                }
            }
            tables
        }

        static COOKING_RECIPE_BY_ITEM: LazyLock<[Box<[u16]>; 4]> =
            LazyLock::new(build_cooking_recipe_index);

        struct OverlayCookingRecipeIndex {
            epoch: u64,
            tables: [Box<[u16]>; 4],
        }

        static OVERLAY_COOKING_RECIPE_BY_ITEM: LazyLock<
            arc_swap::ArcSwapOption<OverlayCookingRecipeIndex>,
        > = LazyLock::new(arc_swap::ArcSwapOption::empty);

        #[must_use]
        pub fn get_cooking_recipe_with_ingredient(
            ingredient: &Item,
            recipe_type: CookingRecipeKind,
        ) -> Option<&'static CookingRecipe> {
            let kind_idx = cooking_kind_index(&recipe_type);
            let item_idx = usize::from(ingredient.id);
            if item_idx < usize::from(Item::VANILLA_COUNT) {
                let epoch = crate::tag_overlay::epoch();
                let idx = if epoch == 0 {
                    COOKING_RECIPE_BY_ITEM[kind_idx][item_idx]
                } else {
                    let cached = OVERLAY_COOKING_RECIPE_BY_ITEM.load();
                    if let Some(index) = cached.as_deref()
                        && index.epoch == epoch
                    {
                        index.tables[kind_idx][item_idx]
                    } else {
                        let tables = build_cooking_recipe_index();
                        let idx = tables[kind_idx][item_idx];
                        OVERLAY_COOKING_RECIPE_BY_ITEM.store(Some(std::sync::Arc::new(
                            OverlayCookingRecipeIndex { epoch, tables },
                        )));
                        idx
                    }
                };
                return (idx != u16::MAX).then(|| {
                    cooking_recipe_from_entry(&DECODED_RECIPES.cooking[usize::from(idx)])
                });
            }
            DECODED_RECIPES
                .cooking
                .iter()
                .find_map(|recipe| match (recipe, &recipe_type) {
                    (CookingRecipeType::Blasting(cooking_recipe), CookingRecipeKind::Blasting)
                    | (CookingRecipeType::Smelting(cooking_recipe), CookingRecipeKind::Smelting)
                    | (CookingRecipeType::Smoking(cooking_recipe), CookingRecipeKind::Smoking)
                    | (
                        CookingRecipeType::CampfireCooking(cooking_recipe),
                        CookingRecipeKind::CampfireCooking,
                    ) => cooking_recipe
                        .ingredient
                        .match_item(ingredient)
                        .then_some(cooking_recipe),
                    _ => None,
                })
        }

        /// Get the experience value for a recipe by its recipe ID.
        /// Used for calculating XP when extracting from furnace.
        /// Recipe IDs are in vanilla format like `"minecraft:iron_ingot_from_smelting_iron_ore"`
        #[must_use]
        pub fn get_recipe_experience(recipe_id: &str) -> Option<f32> {
            match recipe_id {
                #(#experience_arms,)*
                _ => None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_recipes() {
        let _ = build();
    }
}
