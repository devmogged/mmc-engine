use pumpkin_data::recipes::RecipeCategoryTypes;
use std::sync::Arc;

use pumpkin_protocol::codec::recipe::{
    DynamicRecipe, OwnedBrewingRecipe, OwnedCookingRecipe, OwnedCookingRecipeType,
    OwnedCraftingRecipe, OwnedRecipeIngredient, OwnedRecipeResult, OwnedSmithingTransformRecipe,
    OwnedSmithingTrimRecipe, OwnedSpecialCraftingRecipe, OwnedStonecutterRecipe, intern_recipe_str,
};
use serde_json::Value;

pub fn parse_recipe(namespace: &str, name: &str, json_str: &str) -> Option<DynamicRecipe> {
    let value: Value = serde_json::from_str(json_str).ok()?;
    let recipe_id = intern_recipe_str(&format!("{namespace}:{name}"));
    let raw_type = value.get("type")?.as_str()?;
    let recipe_type = raw_type.strip_prefix("minecraft:").unwrap_or(raw_type);

    match recipe_type {
        "quark:exclusion" | "moddedmc:exclusion" => {
            parse_exclusion(recipe_id, &value).map(DynamicRecipe::Crafting)
        }
        "crafting_shaped" => parse_shaped(recipe_id, &value).map(DynamicRecipe::Crafting),
        "crafting_shapeless" => parse_shapeless(recipe_id, &value).map(DynamicRecipe::Crafting),
        "crafting_transmute" => parse_transmute(recipe_id, &value).map(DynamicRecipe::Crafting),
        "crafting_dye" => parse_dye(recipe_id, &value).map(DynamicRecipe::Crafting),
        "crafting_decorated_pot" => {
            parse_decorated_pot(recipe_id, &value).map(DynamicRecipe::Crafting)
        }
        "crafting_imbue" => parse_imbue(recipe_id, &value).map(DynamicRecipe::Crafting),
        "stonecutting" => parse_stonecutting(recipe_id, &value).map(DynamicRecipe::Stonecutting),
        "smithing_transform" => {
            parse_smithing_transform(recipe_id, &value).map(DynamicRecipe::SmithingTransform)
        }
        "smithing_trim" => parse_smithing_trim(recipe_id, &value).map(DynamicRecipe::SmithingTrim),
        s if s.starts_with("crafting_special_") => {
            let category = parse_category(value.get("category"));
            Some(DynamicRecipe::SpecialCrafting(OwnedSpecialCraftingRecipe {
                recipe_id,
                category,
            }))
        }
        "smelting" => parse_cooking(recipe_id, &value, 200)
            .map(|c| DynamicRecipe::Cooking(OwnedCookingRecipeType::Smelting(c))),
        "blasting" => parse_cooking(recipe_id, &value, 100)
            .map(|c| DynamicRecipe::Cooking(OwnedCookingRecipeType::Blasting(c))),
        "smoking" => parse_cooking(recipe_id, &value, 100)
            .map(|c| DynamicRecipe::Cooking(OwnedCookingRecipeType::Smoking(c))),
        "campfire_cooking" => parse_cooking(recipe_id, &value, 600)
            .map(|c| DynamicRecipe::Cooking(OwnedCookingRecipeType::CampfireCooking(c))),
        "brewing" => parse_brewing(recipe_id, &value).map(DynamicRecipe::Brewing),
        serializer
            if pumpkin_inventory::crafting::crafting_screen_handler::native_crafting_serializer_registered(serializer) =>
        {
            Some(DynamicRecipe::Crafting(OwnedCraftingRecipe::Native {
                recipe_id,
                serializer: intern_recipe_str(serializer),
            }))
        }
        _ => None,
    }
}

fn parse_exclusion(recipe_id: Arc<str>, value: &Value) -> Option<OwnedCraftingRecipe> {
    let exclusions = value
        .get("exclusions")?
        .as_array()?
        .iter()
        .map(|id| {
            let id = id.as_str()?;
            pumpkin_util::identifier::Identifier::parse(id).ok()?;
            Some(normalize_id(id))
        })
        .collect::<Option<Vec<_>>>()?;
    if exclusions.contains(&recipe_id) {
        return None;
    }
    let parent = value.get("parent")?;
    let kind = parent.get("type")?.as_str()?;
    let mut recipe = match kind.strip_prefix("minecraft:").unwrap_or(kind) {
        "crafting_shaped" => parse_shaped(recipe_id, parent)?,
        "crafting_shapeless" => parse_shapeless(recipe_id, parent)?,
        _ => return None,
    };
    match &mut recipe {
        OwnedCraftingRecipe::Shaped {
            exclusions: field, ..
        }
        | OwnedCraftingRecipe::Shapeless {
            exclusions: field, ..
        } => *field = exclusions,
        OwnedCraftingRecipe::Dye { .. } | OwnedCraftingRecipe::Native { .. } => return None,
    }
    Some(recipe)
}

fn normalize_id(id: &str) -> Arc<str> {
    if id.contains(':') {
        intern_recipe_str(id)
    } else {
        intern_recipe_str(&format!("minecraft:{id}"))
    }
}

fn parse_ingredient(value: &Value) -> Option<OwnedRecipeIngredient> {
    match value {
        Value::String(s) => Some(s.strip_prefix('#').map_or_else(
            || OwnedRecipeIngredient::Simple(normalize_id(s)),
            |tag| OwnedRecipeIngredient::Tagged(normalize_id(tag)),
        )),
        Value::Object(map) => map
            .get("tag")
            .and_then(Value::as_str)
            .map(|tag| OwnedRecipeIngredient::Tagged(normalize_id(tag)))
            .or_else(|| {
                map.get("item")
                    .and_then(Value::as_str)
                    .map(|item| OwnedRecipeIngredient::Simple(normalize_id(item)))
            }),
        Value::Array(arr) => {
            let mut ids = Vec::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    ids.push(normalize_id(s));
                } else if let Some(obj_item) = item.get("item").and_then(Value::as_str) {
                    ids.push(normalize_id(obj_item));
                }
            }
            if ids.is_empty() {
                None
            } else {
                Some(OwnedRecipeIngredient::OneOf(ids))
            }
        }
        _ => None,
    }
}

fn parse_result(value: &Value) -> Option<OwnedRecipeResult> {
    match value {
        Value::String(s) => Some(OwnedRecipeResult {
            item_id: normalize_id(s),
            count: 1,
        }),
        Value::Object(map) => {
            let id = map
                .get("id")
                .or_else(|| map.get("item"))
                .and_then(Value::as_str)?;
            let count = map
                .get("count")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .min(99) as u8;
            Some(OwnedRecipeResult {
                item_id: normalize_id(id),
                count,
            })
        }
        _ => None,
    }
}

fn parse_category(value: Option<&Value>) -> RecipeCategoryTypes {
    let Some(val) = value.and_then(Value::as_str) else {
        return RecipeCategoryTypes::Misc;
    };
    match val.to_ascii_lowercase().as_str() {
        "equipment" => RecipeCategoryTypes::Equipment,
        "building" => RecipeCategoryTypes::Building,
        "redstone" | "restone" => RecipeCategoryTypes::Restone,
        "food" => RecipeCategoryTypes::Food,
        "blocks" => RecipeCategoryTypes::Blocks,
        _ => RecipeCategoryTypes::Misc,
    }
}

/// Vanilla `ShapedRecipePattern.MAX_SIZE`.
const MAX_SIZE: usize = 3;

/// Vanilla `ShapedRecipePattern.shrink`. Returns `None` for patterns vanilla rejects: more than
/// three rows or columns, rows of different widths, or no ingredients.
fn shrink(pattern: &[&str]) -> Option<Vec<Arc<str>>> {
    if pattern.len() > MAX_SIZE {
        return None;
    }
    let rows: Vec<Vec<char>> = pattern.iter().map(|row| row.chars().collect()).collect();
    let width = rows.first()?.len();
    if width > MAX_SIZE || rows.iter().any(|row| row.len() != width) {
        return None;
    }

    let is_filled = |c: &char| *c != ' ';
    let top = rows.iter().position(|row| row.iter().any(is_filled))?;
    let bottom = rows.iter().rposition(|row| row.iter().any(is_filled))?;
    let left = rows
        .iter()
        .filter_map(|row| row.iter().position(is_filled))
        .min()?;
    let right = rows
        .iter()
        .filter_map(|row| row.iter().rposition(is_filled))
        .max()?;
    Some(
        rows[top..=bottom]
            .iter()
            .map(|row| {
                let s: String = row[left..=right].iter().collect();
                intern_recipe_str(&s)
            })
            .collect(),
    )
}

fn parse_shaped(recipe_id: Arc<str>, value: &Value) -> Option<OwnedCraftingRecipe> {
    let pattern = value
        .get("pattern")?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    let pattern = shrink(&pattern)?;

    let key_map = value.get("key")?.as_object()?;
    let mut key = Vec::new();
    for (k, v) in key_map {
        let ch = k.chars().next()?;
        let ingredient = parse_ingredient(v)?;
        key.push((ch, ingredient));
    }

    let result = parse_result(value.get("result")?)?;
    let category = parse_category(value.get("category"));
    let group = value
        .get("group")
        .and_then(Value::as_str)
        .map(intern_recipe_str);
    let show_notification = value
        .get("show_notification")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    Some(OwnedCraftingRecipe::Shaped {
        recipe_id: Some(recipe_id),
        exclusions: Vec::new(),
        category,
        group,
        show_notification,
        key,
        pattern,
        result,
    })
}

fn parse_shapeless(recipe_id: Arc<str>, value: &Value) -> Option<OwnedCraftingRecipe> {
    let ingredients_arr = value.get("ingredients")?.as_array()?;
    let mut ingredients = Vec::new();
    for ing_val in ingredients_arr {
        ingredients.push(parse_ingredient(ing_val)?);
    }

    let result = parse_result(value.get("result")?)?;
    let category = parse_category(value.get("category"));
    let group = value
        .get("group")
        .and_then(Value::as_str)
        .map(intern_recipe_str);

    Some(OwnedCraftingRecipe::Shapeless {
        recipe_id: Some(recipe_id),
        exclusions: Vec::new(),
        category,
        group,
        ingredients,
        result,
    })
}

fn parse_cooking(
    recipe_id: Arc<str>,
    value: &Value,
    default_cooking_time: i32,
) -> Option<OwnedCookingRecipe> {
    let ingredient = parse_ingredient(value.get("ingredient")?)?;
    let result = parse_result(value.get("result")?)?;
    let category = parse_category(value.get("category"));
    let group = value
        .get("group")
        .and_then(Value::as_str)
        .map(intern_recipe_str);
    let cooking_time = value
        .get("cookingtime")
        .and_then(Value::as_i64)
        .map_or(default_cooking_time, |t| t as i32);
    let experience = value
        .get("experience")
        .and_then(Value::as_f64)
        .map_or(0.0, |e| e as f32);

    Some(OwnedCookingRecipe {
        recipe_id,
        category,
        group,
        ingredient,
        cooking_time,
        experience,
        result,
    })
}

fn parse_brewing(recipe_id: Arc<str>, value: &Value) -> Option<OwnedBrewingRecipe> {
    let input = value.get("input")?;
    let input_item = normalize_id(input.get("item")?.as_str()?);
    let input_potion = input
        .get("potion_contents")
        .and_then(|pc| pc.get("potions").or_else(|| pc.get("potion")))
        .and_then(Value::as_str)
        .map(normalize_id);

    let reagent = normalize_id(value.get("reagent")?.get("item")?.as_str()?);

    let output = value.get("output")?;
    let output_item = normalize_id(output.get("id").or_else(|| output.get("item"))?.as_str()?);
    let output_potion = output
        .get("components")
        .and_then(|c| c.get("minecraft:potion_contents"))
        .and_then(|pc| pc.get("potion"))
        .and_then(Value::as_str)
        .map(normalize_id);

    Some(OwnedBrewingRecipe {
        recipe_id,
        input_item,
        input_potion,
        reagent,
        output_item,
        output_potion,
    })
}

fn parse_transmute(recipe_id: Arc<str>, value: &Value) -> Option<OwnedCraftingRecipe> {
    let category = parse_category(value.get("category"));
    let group = value
        .get("group")
        .and_then(Value::as_str)
        .map(intern_recipe_str);
    let input = parse_ingredient(value.get("input")?)?;
    let material = parse_ingredient(value.get("material")?)?;
    let result = parse_result(value.get("result")?).unwrap_or(OwnedRecipeResult {
        item_id: intern_recipe_str("minecraft:filled_map"),
        count: 1,
    });
    Some(OwnedCraftingRecipe::Shapeless {
        recipe_id: Some(recipe_id),
        exclusions: Vec::new(),
        category,
        group,
        ingredients: vec![input, material],
        result,
    })
}

fn parse_dye(recipe_id: Arc<str>, value: &Value) -> Option<OwnedCraftingRecipe> {
    let category = parse_category(value.get("category"));
    let group = value
        .get("group")
        .and_then(Value::as_str)
        .map(intern_recipe_str);
    let target = parse_ingredient(value.get("target")?)?;
    let dye = parse_ingredient(value.get("dye")?)?;
    let result = parse_result(value.get("result")?)?;
    Some(OwnedCraftingRecipe::Dye {
        recipe_id: Some(recipe_id),
        category,
        group,
        target,
        dye,
        result,
    })
}

fn parse_decorated_pot(recipe_id: Arc<str>, value: &Value) -> Option<OwnedCraftingRecipe> {
    let category = parse_category(value.get("category"));
    let group = value
        .get("group")
        .and_then(Value::as_str)
        .map(intern_recipe_str);
    let back = parse_ingredient(value.get("back")?)?;
    let left = parse_ingredient(value.get("left")?)?;
    let right = parse_ingredient(value.get("right")?)?;
    let front = parse_ingredient(value.get("front")?)?;
    let result = parse_result(value.get("result")?)?;
    Some(OwnedCraftingRecipe::Shaped {
        recipe_id: Some(recipe_id),
        exclusions: Vec::new(),
        category,
        group,
        show_notification: true,
        key: vec![('B', back), ('L', left), ('R', right), ('F', front)],
        pattern: vec![
            intern_recipe_str(" B "),
            intern_recipe_str("L R"),
            intern_recipe_str(" F "),
        ],
        result,
    })
}

fn parse_imbue(recipe_id: Arc<str>, value: &Value) -> Option<OwnedCraftingRecipe> {
    let category = parse_category(value.get("category"));
    let group = value
        .get("group")
        .and_then(Value::as_str)
        .map(intern_recipe_str);
    let material = parse_ingredient(value.get("material")?)?;
    let source = parse_ingredient(value.get("source")?)?;
    let result = parse_result(value.get("result")?)?;
    Some(OwnedCraftingRecipe::Shaped {
        recipe_id: Some(recipe_id),
        exclusions: Vec::new(),
        category,
        group,
        show_notification: true,
        key: vec![('#', material), ('X', source)],
        pattern: vec![
            intern_recipe_str("###"),
            intern_recipe_str("#X#"),
            intern_recipe_str("###"),
        ],
        result,
    })
}

fn parse_stonecutting(recipe_id: Arc<str>, value: &Value) -> Option<OwnedStonecutterRecipe> {
    let group = value
        .get("group")
        .and_then(Value::as_str)
        .map(intern_recipe_str);
    let ingredient = parse_ingredient(value.get("ingredient")?)?;
    let result = parse_result(value.get("result")?)?;
    Some(OwnedStonecutterRecipe {
        recipe_id,
        show_notification: match value.get("show_notification") {
            Some(flag) => flag.as_bool()?,
            None => true,
        },
        group,
        ingredient,
        result,
    })
}

fn parse_smithing_transform(
    recipe_id: Arc<str>,
    value: &Value,
) -> Option<OwnedSmithingTransformRecipe> {
    let template = parse_ingredient(value.get("template")?)?;
    let base = parse_ingredient(value.get("base")?)?;
    let addition = parse_ingredient(value.get("addition")?)?;
    let result = parse_result(value.get("result")?)?;
    Some(OwnedSmithingTransformRecipe {
        recipe_id,
        template,
        base,
        addition,
        result,
    })
}

fn parse_smithing_trim(recipe_id: Arc<str>, value: &Value) -> Option<OwnedSmithingTrimRecipe> {
    let template = parse_ingredient(value.get("template")?)?;
    let base = parse_ingredient(value.get("base")?)?;
    let addition = parse_ingredient(value.get("addition")?)?;
    let pattern = value.get("pattern")?.as_str()?;
    Some(OwnedSmithingTrimRecipe {
        recipe_id,
        template,
        base,
        addition,
        pattern: normalize_id(pattern),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_stonecutting_preserves_notification_flag() {
        let mut data = serde_json::json!({
            "type": "minecraft:stonecutting",
            "ingredient": "minecraft:stone",
            "result": {"id": "minecraft:diorite", "count": 2}
        });
        let parse = |value: &Value| match parse_recipe("test", "cut", &value.to_string())? {
            DynamicRecipe::Stonecutting(cut) => Some((cut.show_notification, cut.result.count)),
            _ => None,
        };
        assert_eq!(parse(&data), Some((true, 2)));
        data["show_notification"] = Value::Bool(false);
        assert_eq!(parse(&data), Some((false, 2)));
        data["show_notification"] = Value::from("false");
        assert_eq!(parse(&data), None);
    }
}
