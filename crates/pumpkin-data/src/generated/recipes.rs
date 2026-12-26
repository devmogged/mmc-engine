/* This file is generated. Do not edit manually. */
use crate::item::Item;
use crate::tag::Taggable;
use serde::Serialize;
use std::io::Read;
use std::sync::LazyLock;
#[doc = r" Zero-cost `Copy` view over a lazily decoded `&'static [T]` slice."]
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
    #[doc = r#" Vanilla-compatible recipe ID (e.g., "minecraft:iron_ingot_from_smelting_iron_ore")"#]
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
    &[],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:fire_resistance"),
                    duration: 60i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:blindness"),
                    duration: 220i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:saturation"),
                    duration: 7i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:nausea"),
                    duration: 140i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:jump_boost"),
                    duration: 100i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:saturation"),
                    duration: 7i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:saturation"),
                    duration: 7i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:poison"),
                    duration: 220i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:blindness"),
                    duration: 220i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:weakness"),
                    duration: 140i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:regeneration"),
                    duration: 140i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:weakness"),
                    duration: 140i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:night_vision"),
                    duration: 100i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:weakness"),
                    duration: 140i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:night_vision"),
                    duration: 100i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:weakness"),
                    duration: 140i32,
                },
            ]),
        },
    )],
    &[(
        crate::data_component::DataComponent::SuspiciousStewEffects,
        &crate::data_component_impl::SuspiciousStewEffectsImpl {
            effects: std::borrow::Cow::Borrowed(&[
                crate::data_component_impl::SuspiciousStewEffect {
                    effect: std::borrow::Cow::Borrowed("minecraft:wither"),
                    duration: 140i32,
                },
            ]),
        },
    )],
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
    let blob_str =
        std::str::from_utf8(cur.read_bytes(blob_len)).expect("invalid UTF-8 in recipes.bin.gz");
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
pub static RECIPES_COOKING: LazySlice<CookingRecipeType> = LazySlice(|| DECODED_RECIPES.cooking);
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
#[doc = r" Returns the trim material registry key for a given item, if it is a valid trim material."]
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
        return (idx != u16::MAX)
            .then(|| cooking_recipe_from_entry(&DECODED_RECIPES.cooking[usize::from(idx)]));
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
#[doc = r" Get the experience value for a recipe by its recipe ID."]
#[doc = r" Used for calculating XP when extracting from furnace."]
#[doc = r#" Recipe IDs are in vanilla format like `"minecraft:iron_ingot_from_smelting_iron_ore"`"#]
#[must_use]
pub fn get_recipe_experience(recipe_id: &str) -> Option<f32> {
    match recipe_id {
        "minecraft:baked_potato" => Some(0.35f32),
        "minecraft:baked_potato_from_campfire_cooking" => Some(0.35f32),
        "minecraft:baked_potato_from_smoking" => Some(0.35f32),
        "minecraft:black_glazed_terracotta" => Some(0.1f32),
        "minecraft:blue_glazed_terracotta" => Some(0.1f32),
        "minecraft:brick" => Some(0.3f32),
        "minecraft:brown_glazed_terracotta" => Some(0.1f32),
        "minecraft:charcoal" => Some(0.15f32),
        "minecraft:coal_from_blasting_coal_ore" => Some(0.1f32),
        "minecraft:coal_from_blasting_deepslate_coal_ore" => Some(0.1f32),
        "minecraft:coal_from_smelting_coal_ore" => Some(0.1f32),
        "minecraft:coal_from_smelting_deepslate_coal_ore" => Some(0.1f32),
        "minecraft:cooked_beef" => Some(0.35f32),
        "minecraft:cooked_beef_from_campfire_cooking" => Some(0.35f32),
        "minecraft:cooked_beef_from_smoking" => Some(0.35f32),
        "minecraft:cooked_chicken" => Some(0.35f32),
        "minecraft:cooked_chicken_from_campfire_cooking" => Some(0.35f32),
        "minecraft:cooked_chicken_from_smoking" => Some(0.35f32),
        "minecraft:cooked_cod" => Some(0.35f32),
        "minecraft:cooked_cod_from_campfire_cooking" => Some(0.35f32),
        "minecraft:cooked_cod_from_smoking" => Some(0.35f32),
        "minecraft:cooked_mutton" => Some(0.35f32),
        "minecraft:cooked_mutton_from_campfire_cooking" => Some(0.35f32),
        "minecraft:cooked_mutton_from_smoking" => Some(0.35f32),
        "minecraft:cooked_porkchop" => Some(0.35f32),
        "minecraft:cooked_porkchop_from_campfire_cooking" => Some(0.35f32),
        "minecraft:cooked_porkchop_from_smoking" => Some(0.35f32),
        "minecraft:cooked_rabbit" => Some(0.35f32),
        "minecraft:cooked_rabbit_from_campfire_cooking" => Some(0.35f32),
        "minecraft:cooked_rabbit_from_smoking" => Some(0.35f32),
        "minecraft:cooked_salmon" => Some(0.35f32),
        "minecraft:cooked_salmon_from_campfire_cooking" => Some(0.35f32),
        "minecraft:cooked_salmon_from_smoking" => Some(0.35f32),
        "minecraft:copper_ingot_from_blasting_copper_ore" => Some(0.7f32),
        "minecraft:copper_ingot_from_blasting_deepslate_copper_ore" => Some(0.7f32),
        "minecraft:copper_ingot_from_blasting_raw_copper" => Some(0.7f32),
        "minecraft:copper_ingot_from_smelting_copper_ore" => Some(0.7f32),
        "minecraft:copper_ingot_from_smelting_deepslate_copper_ore" => Some(0.7f32),
        "minecraft:copper_ingot_from_smelting_raw_copper" => Some(0.7f32),
        "minecraft:copper_nugget_from_blasting" => Some(0.1f32),
        "minecraft:copper_nugget_from_smelting" => Some(0.1f32),
        "minecraft:cracked_deepslate_bricks" => Some(0.1f32),
        "minecraft:cracked_deepslate_tiles" => Some(0.1f32),
        "minecraft:cracked_nether_bricks" => Some(0.1f32),
        "minecraft:cracked_polished_blackstone_bricks" => Some(0.1f32),
        "minecraft:cracked_stone_bricks" => Some(0.1f32),
        "minecraft:cyan_glazed_terracotta" => Some(0.1f32),
        "minecraft:deepslate" => Some(0.1f32),
        "minecraft:diamond_from_blasting_deepslate_diamond_ore" => Some(1f32),
        "minecraft:diamond_from_blasting_diamond_ore" => Some(1f32),
        "minecraft:diamond_from_smelting_deepslate_diamond_ore" => Some(1f32),
        "minecraft:diamond_from_smelting_diamond_ore" => Some(1f32),
        "minecraft:dried_kelp_from_campfire_cooking" => Some(0.1f32),
        "minecraft:dried_kelp_from_smelting" => Some(0.1f32),
        "minecraft:dried_kelp_from_smoking" => Some(0.1f32),
        "minecraft:emerald_from_blasting_deepslate_emerald_ore" => Some(1f32),
        "minecraft:emerald_from_blasting_emerald_ore" => Some(1f32),
        "minecraft:emerald_from_smelting_deepslate_emerald_ore" => Some(1f32),
        "minecraft:emerald_from_smelting_emerald_ore" => Some(1f32),
        "minecraft:glass" => Some(0.1f32),
        "minecraft:gold_ingot_from_blasting_deepslate_gold_ore" => Some(1f32),
        "minecraft:gold_ingot_from_blasting_gold_ore" => Some(1f32),
        "minecraft:gold_ingot_from_blasting_nether_gold_ore" => Some(1f32),
        "minecraft:gold_ingot_from_blasting_raw_gold" => Some(1f32),
        "minecraft:gold_ingot_from_smelting_deepslate_gold_ore" => Some(1f32),
        "minecraft:gold_ingot_from_smelting_gold_ore" => Some(1f32),
        "minecraft:gold_ingot_from_smelting_nether_gold_ore" => Some(1f32),
        "minecraft:gold_ingot_from_smelting_raw_gold" => Some(1f32),
        "minecraft:gold_nugget_from_blasting" => Some(0.1f32),
        "minecraft:gold_nugget_from_smelting" => Some(0.1f32),
        "minecraft:gray_glazed_terracotta" => Some(0.1f32),
        "minecraft:green_dye" => Some(1f32),
        "minecraft:green_glazed_terracotta" => Some(0.1f32),
        "minecraft:iron_ingot_from_blasting_deepslate_iron_ore" => Some(0.7f32),
        "minecraft:iron_ingot_from_blasting_iron_ore" => Some(0.7f32),
        "minecraft:iron_ingot_from_blasting_raw_iron" => Some(0.7f32),
        "minecraft:iron_ingot_from_smelting_deepslate_iron_ore" => Some(0.7f32),
        "minecraft:iron_ingot_from_smelting_iron_ore" => Some(0.7f32),
        "minecraft:iron_ingot_from_smelting_raw_iron" => Some(0.7f32),
        "minecraft:iron_nugget_from_blasting" => Some(0.1f32),
        "minecraft:iron_nugget_from_smelting" => Some(0.1f32),
        "minecraft:lapis_lazuli_from_blasting_deepslate_lapis_ore" => Some(0.2f32),
        "minecraft:lapis_lazuli_from_blasting_lapis_ore" => Some(0.2f32),
        "minecraft:lapis_lazuli_from_smelting_deepslate_lapis_ore" => Some(0.2f32),
        "minecraft:lapis_lazuli_from_smelting_lapis_ore" => Some(0.2f32),
        "minecraft:leaf_litter" => Some(0.1f32),
        "minecraft:light_blue_glazed_terracotta" => Some(0.1f32),
        "minecraft:light_gray_glazed_terracotta" => Some(0.1f32),
        "minecraft:lime_dye_from_smelting" => Some(0.1f32),
        "minecraft:lime_glazed_terracotta" => Some(0.1f32),
        "minecraft:magenta_glazed_terracotta" => Some(0.1f32),
        "minecraft:nether_brick" => Some(0.1f32),
        "minecraft:netherite_scrap" => Some(2f32),
        "minecraft:netherite_scrap_from_blasting" => Some(2f32),
        "minecraft:orange_glazed_terracotta" => Some(0.1f32),
        "minecraft:pink_glazed_terracotta" => Some(0.1f32),
        "minecraft:popped_chorus_fruit" => Some(0.1f32),
        "minecraft:purple_glazed_terracotta" => Some(0.1f32),
        "minecraft:quartz" => Some(0.2f32),
        "minecraft:quartz_from_blasting" => Some(0.2f32),
        "minecraft:red_glazed_terracotta" => Some(0.1f32),
        "minecraft:redstone_from_blasting_deepslate_redstone_ore" => Some(0.7f32),
        "minecraft:redstone_from_blasting_redstone_ore" => Some(0.7f32),
        "minecraft:redstone_from_smelting_deepslate_redstone_ore" => Some(0.7f32),
        "minecraft:redstone_from_smelting_redstone_ore" => Some(0.7f32),
        "minecraft:resin_brick" => Some(0.1f32),
        "minecraft:smooth_basalt" => Some(0.1f32),
        "minecraft:smooth_quartz" => Some(0.1f32),
        "minecraft:smooth_red_sandstone" => Some(0.1f32),
        "minecraft:smooth_sandstone" => Some(0.1f32),
        "minecraft:smooth_stone" => Some(0.1f32),
        "minecraft:sponge" => Some(0.15f32),
        "minecraft:stone" => Some(0.1f32),
        "minecraft:terracotta" => Some(0.35f32),
        "minecraft:white_glazed_terracotta" => Some(0.1f32),
        "minecraft:yellow_glazed_terracotta" => Some(0.1f32),
        _ => None,
    }
}
