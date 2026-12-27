use std::collections::{BTreeSet, HashSet};

use super::recipe_book_add::{
    IngredientView, dynamic_ingredient_requirement, ingredient_requirement, registry_item,
    write_holder_set, write_stack_display,
};
use crate::{
    ClientPacket, ServerPacket, VarInt,
    codec::recipe::{
        DynamicRecipe, OwnedCookingRecipeType, StonecuttingRecipe, stonecutting_recipes,
    },
    ser::{NetworkReadSliceExt, NetworkWriteExt, ReadingError, WritingError},
};
use pumpkin_data::{
    item::Item,
    item_stack::ItemStack,
    packet::clientbound::play::UPDATE_RECIPES,
    potion_brewing::BREWING_RECIPES,
    recipes::{
        CookingRecipeType, RECIPES_COOKING, RECIPES_SMITHING_TRANSFORM, RECIPES_SMITHING_TRIM,
    },
};
use pumpkin_macros::java_packet;
use pumpkin_util::version::JavaMinecraftVersion;

#[java_packet(UPDATE_RECIPES)]
pub struct CUpdateRecipes<'a> {
    pub raw_data: &'a [u8],
}

impl<'a> CUpdateRecipes<'a> {
    #[must_use]
    pub const fn new(raw_data: &'a [u8]) -> Self {
        Self { raw_data }
    }
}

impl ClientPacket for CUpdateRecipes<'_> {
    fn write_packet_data(
        &self,
        mut write: impl std::io::Write,
        _version: &JavaMinecraftVersion,
    ) -> Result<(), WritingError> {
        write.write_slice(self.raw_data)?;
        Ok(())
    }
}

impl<'a> ServerPacket<'a> for CUpdateRecipes<'a> {
    fn read(bytebuf: &mut &'a [u8], _version: &JavaMinecraftVersion) -> Result<Self, ReadingError> {
        let raw_data = bytebuf.read_remaining_slice_borrowed(usize::MAX)?;
        Ok(Self { raw_data })
    }
}

/// The client replaces both its station filters and all stonecutter choices on each update.
pub struct JavaRecipeInputs {
    data: Vec<u8>,
    properties_len: usize,
}

const VERSION: JavaMinecraftVersion = pumpkin_data::packet::CURRENT_MC_VERSION;

impl JavaRecipeInputs {
    pub fn prepare(
        dynamic: &[DynamicRecipe],
        blocked: Option<&HashSet<&'static str>>,
    ) -> Result<Self, WritingError> {
        let mut data = Vec::new();
        write_properties(&mut data, dynamic, blocked)?;
        let properties_len = data.len();
        let mut entries = Vec::new();
        let mut count = 0;
        for recipe in stonecutting_recipes(dynamic, blocked) {
            // A carrier is not an ingredient identity. A global paper entry, for example,
            // would also match every custom block represented by paper.
            let ids = match &recipe {
                StonecuttingRecipe::Vanilla(r) => {
                    ingredient_requirement(&r.ingredient, VERSION, IngredientView::VanillaOnly)
                }
                StonecuttingRecipe::Dynamic(r) => dynamic_ingredient_requirement(
                    &r.ingredient,
                    VERSION,
                    IngredientView::VanillaOnly,
                ),
            };
            if let Some(ids) = ids {
                write_holder_set(&mut entries, &ids)?;
                write_stack_display(&mut entries, recipe.result().assemble(), VERSION)?;
                count += 1;
            }
        }
        data.write_var_int(&VarInt(count))?;
        data.extend_from_slice(&entries);
        Ok(Self {
            data,
            properties_len,
        })
    }

    #[must_use]
    pub fn packet(&self) -> CUpdateRecipes<'_> {
        CUpdateRecipes::new(&self.data)
    }

    /// Expose exactly the current input's server choices while it occupies the menu.
    pub fn for_stonecutter(
        &self,
        input: &'static Item,
        results: impl ExactSizeIterator<Item = ItemStack>,
    ) -> Result<Vec<u8>, WritingError> {
        let mut data = self.data[..self.properties_len].to_vec();
        data.write_var_int(&VarInt(results.len() as i32))?;
        let id = i32::from(input.vanilla_view().id);
        for stack in results {
            write_holder_set(&mut data, &[id])?;
            write_stack_display(&mut data, stack, VERSION)?;
        }
        Ok(data)
    }
}

fn write_properties(
    data: &mut Vec<u8>,
    dynamic: &[DynamicRecipe],
    blocked: Option<&HashSet<&'static str>>,
) -> Result<(), WritingError> {
    let mut template = BTreeSet::new();
    let mut base = BTreeSet::new();
    let mut addition = BTreeSet::new();
    let mut furnace = BTreeSet::new();
    let mut blast = BTreeSet::new();
    let mut smoker = BTreeSet::new();
    let mut campfire = BTreeSet::new();
    let mut brewing = BTreeSet::new();
    let mut reagents = BTreeSet::new();
    let vanilla =
        |i| ingredient_requirement(i, VERSION, IngredientView::Carrier).unwrap_or_default();
    let owned =
        |i| dynamic_ingredient_requirement(i, VERSION, IngredientView::Carrier).unwrap_or_default();

    for (t, b, a) in RECIPES_SMITHING_TRANSFORM
        .into_iter()
        .map(|r| (&r.template, &r.base, &r.addition))
        .chain(
            RECIPES_SMITHING_TRIM
                .into_iter()
                .map(|r| (&r.template, &r.base, &r.addition)),
        )
    {
        template.extend(vanilla(t));
        base.extend(vanilla(b));
        addition.extend(vanilla(a));
    }
    for recipe in RECIPES_COOKING {
        let (set, r) = match recipe {
            CookingRecipeType::Smelting(r) => (&mut furnace, r),
            CookingRecipeType::Blasting(r) => (&mut blast, r),
            CookingRecipeType::Smoking(r) => (&mut smoker, r),
            CookingRecipeType::CampfireCooking(r) => (&mut campfire, r),
        };
        if blocked.is_none_or(|ids| !ids.contains(r.recipe_id)) {
            set.extend(vanilla(&r.ingredient));
        }
    }
    for r in &BREWING_RECIPES {
        brewing.insert(i32::from(r.from_item().id));
        reagents.insert(i32::from(r.ingredient().id));
    }
    for recipe in dynamic {
        match recipe {
            DynamicRecipe::SmithingTransform(r) => {
                template.extend(owned(&r.template));
                base.extend(owned(&r.base));
                addition.extend(owned(&r.addition));
            }
            DynamicRecipe::SmithingTrim(r) => {
                template.extend(owned(&r.template));
                base.extend(owned(&r.base));
                addition.extend(owned(&r.addition));
            }
            DynamicRecipe::Cooking(recipe) => {
                let (set, r) = match recipe {
                    OwnedCookingRecipeType::Smelting(r) => (&mut furnace, r),
                    OwnedCookingRecipeType::Blasting(r) => (&mut blast, r),
                    OwnedCookingRecipeType::Smoking(r) => (&mut smoker, r),
                    OwnedCookingRecipeType::CampfireCooking(r) => (&mut campfire, r),
                };
                set.extend(owned(&r.ingredient));
            }
            DynamicRecipe::Brewing(r) => {
                for (set, name) in [(&mut brewing, &r.input_item), (&mut reagents, &r.reagent)] {
                    if let Some(item) = registry_item(name)
                        && item.vanilla_view().id != Item::AIR.id
                    {
                        set.insert(i32::from(item.vanilla_view().id));
                    }
                }
            }
            _ => {}
        }
    }
    let properties = [
        ("minecraft:smithing_template", template),
        ("minecraft:smithing_base", base),
        ("minecraft:smithing_addition", addition),
        ("minecraft:furnace_input", furnace),
        ("minecraft:blast_furnace_input", blast),
        ("minecraft:smoker_input", smoker),
        ("minecraft:campfire_input", campfire),
        ("minecraft:brewing_input", brewing),
        ("minecraft:brewing_reagent", reagents),
    ];
    data.write_var_int(&VarInt(properties.len() as i32))?;
    for (key, items) in properties {
        data.write_string(key)?;
        data.write_var_int(&VarInt(items.len() as i32))?;
        for id in items {
            data.write_var_int(&VarInt(id))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        codec::recipe::{OwnedRecipeIngredient, OwnedRecipeResult, OwnedStonecutterRecipe},
        ser::NetworkReadExt,
    };
    use pumpkin_data::recipes::RECIPES_STONECUTTING;

    #[test]
    fn stonecutter_wire_order_and_station_filters() -> Result<(), Box<dyn std::error::Error>> {
        let blocked = RECIPES_STONECUTTING
            .into_iter()
            .map(|r| r.recipe_id)
            .collect();
        let cut = |id: &str, ingredient, output: &str, count| {
            DynamicRecipe::Stonecutting(OwnedStonecutterRecipe {
                recipe_id: id.into(),
                show_notification: true,
                group: None,
                ingredient,
                result: OwnedRecipeResult {
                    item_id: output.into(),
                    count,
                },
            })
        };
        let dynamic = [
            cut(
                "test:second",
                OwnedRecipeIngredient::OneOf(vec![
                    "minecraft:stone".into(),
                    "minecraft:granite".into(),
                    "minecraft:stone".into(),
                ]),
                "minecraft:polished_granite",
                2,
            ),
            cut(
                "test:missing",
                OwnedRecipeIngredient::Simple("test:absent".into()),
                "minecraft:stone",
                1,
            ),
            cut(
                "test:first",
                OwnedRecipeIngredient::Simple("minecraft:stone".into()),
                "minecraft:diorite",
                1,
            ),
        ];
        let inputs = JavaRecipeInputs::prepare(&dynamic, Some(&blocked))?;
        let mut bytes = Vec::new();
        inputs.packet().write_packet_data(&mut bytes, &VERSION)?;
        let mut reader = bytes.as_slice();
        let mut choices = CUpdateRecipes::read(&mut reader, &VERSION)?.raw_data;
        assert!(reader.is_empty());
        assert_eq!(choices.get_var_int()?.0, 9);
        let mut furnace = false;
        for _ in 0..9 {
            let key = choices.get_str()?;
            let count = choices.get_var_int()?.0;
            assert!(count > 0, "{key}");
            for _ in 0..count {
                let item = choices.get_var_int()?.0;
                furnace |= key.as_ref() == "minecraft:furnace_input"
                    && item == i32::from(Item::IRON_ORE.id);
            }
        }
        assert!(furnace);
        // 26.3 SingleInputSet, direct holder counts use n + 1. Stack displays
        // carry item ID before count, then the two component counts.
        assert_eq!(choices, &[2, 3, 1, 2, 5, 3, 2, 0, 0, 2, 1, 5, 4, 1, 0, 0]);
        let selected = inputs.for_stonecutter(
            &Item::GRANITE,
            std::iter::once(ItemStack::new(3, &Item::STONE)),
        )?;
        let prefix = bytes.len() - choices.len();
        assert_eq!(&selected[..prefix], &bytes[..prefix]);
        assert_eq!(&selected[prefix..], &[1, 2, 2, 5, 1, 3, 0, 0]);
        Ok(())
    }
}
