use crate::entity::player::advancement::predicate::CriterionConditions;
use pumpkin_data::Advancement;
use pumpkin_data::advancement_data::{
    AdvancementCondition, AdvancementCriterion, AdvancementDisplay, AdvancementReward,
    AdvancementRewardFull, FrameType,
};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_util::identifier::Identifier;
use pumpkin_util::text::{TextComponent, TextComponentBase, TextContent};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use tracing::warn;

/// A parsed dynamic advancement definition from a datapack with pre-parsed criteria.
#[derive(Clone, Debug)]
pub struct DynamicAdvancementDefinition {
    pub id: String,
    pub criteria: HashMap<String, (String, Arc<CriterionConditions>)>,
    /// Remaining advancement metadata (with `criteria` removed) retained only
    /// until [`register_datapack_advancements`] builds the advancement tree.
    pub(crate) tree_json: Option<Box<Value>>,
}

/// Parses a single advancement JSON payload into a [`DynamicAdvancementDefinition`].
#[must_use]
pub(crate) fn parse_advancement_definition(
    adv_id: String,
    content: &str,
) -> Option<DynamicAdvancementDefinition> {
    let mut val = serde_json::from_str::<Value>(content).ok()?;
    let mut criteria = HashMap::new();
    if let Some(Value::Object(crit_obj)) =
        val.as_object_mut().and_then(|obj| obj.remove("criteria"))
    {
        criteria.reserve(crit_obj.len());
        for (name, mut c_val) in crit_obj {
            let trigger = c_val
                .get("trigger")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let cond_val = c_val
                .as_object_mut()
                .and_then(|obj| obj.remove("conditions"))
                .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
            let parsed = Arc::new(CriterionConditions::parse_value(&trigger, cond_val));
            criteria.insert(name, (trigger, parsed));
        }
    }
    let tree_json = (!adv_id.starts_with("minecraft:")).then(|| Box::new(val));
    Some(DynamicAdvancementDefinition {
        id: adv_id,
        criteria,
        tree_json,
    })
}

/// Loads all advancement JSON files from a directory recursively into `registry`.
pub fn load_advancements_from_dir<S: std::hash::BuildHasher>(
    namespace: &str,
    dir: &Path,
    registry: &mut HashMap<String, DynamicAdvancementDefinition, S>,
) -> usize {
    if !dir.is_dir() {
        return 0;
    }
    let before = registry.len();
    load_advancements_recursive(namespace, dir, dir, registry);
    registry.len() - before
}

fn load_advancements_recursive<S: std::hash::BuildHasher>(
    namespace: &str,
    base_dir: &Path,
    current_dir: &Path,
    registry: &mut HashMap<String, DynamicAdvancementDefinition, S>,
) {
    let Ok(entries) = fs::read_dir(current_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if super::entry_is_dir(&entry) {
            load_advancements_recursive(namespace, base_dir, &path, registry);
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            && let Ok(rel_path) = path.strip_prefix(base_dir)
        {
            let mut stem_path = rel_path.to_string_lossy().to_string();
            if let Some(stem) = stem_path.strip_suffix(".json") {
                stem_path = stem.to_string();
            }
            let stem_path = stem_path.replace('\\', "/");
            let adv_id = format!("{namespace}:{stem_path}");

            if let Ok(content) = super::read_json_file(&path) {
                if let Some(def) = parse_advancement_definition(adv_id.clone(), &content) {
                    registry.insert(adv_id, def);
                } else {
                    warn!("Failed to parse advancement JSON at {}", path.display());
                }
            }
        }
    }
}

static DATAPACK_CONDITIONS: OnceLock<HashMap<(String, String), Arc<CriterionConditions>>> =
    OnceLock::new();

/// The parsed conditions of a datapack advancement's criterion.
#[must_use]
pub fn datapack_conditions(
    advancement: &Identifier,
    criterion: &str,
) -> Option<Arc<CriterionConditions>> {
    DATAPACK_CONDITIONS
        .get()?
        .get(&(advancement.to_string(), criterion.to_owned()))
        .cloned()
}

fn leak(text: &str) -> &'static str {
    Box::leak(text.to_owned().into_boxed_str())
}

/// String projection for the legacy fields; Java receives the complete component.
fn text_key(value: Option<&Value>) -> &'static str {
    let text = match value {
        Some(Value::String(text)) => text.as_str(),
        Some(Value::Object(object)) => object
            .get("translate")
            .or_else(|| object.get("text"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        _ => "",
    };
    leak(text)
}

/// Advancement labels are read-only. Carry their authored visual components, not
/// interactive chat actions, dynamic selectors or server-resolved content.
fn display_text(value: Option<&Value>) -> TextComponent {
    fn visual(node: &mut TextComponentBase) {
        match node.content.as_mut() {
            TextContent::Text { .. } => {}
            TextContent::Translate { with, .. } => with.iter_mut().for_each(visual),
            content => *content = TextContent::Text { text: "".into() },
        }
        node.style.insertion = None;
        node.style.click_event = None;
        node.style.hover_event = None;
        node.extra.iter_mut().for_each(visual);
    }

    let mut text = value
        .and_then(|v| TextComponent::deserialize(v).ok())
        .unwrap_or_else(|| TextComponent::text(""));
    visual(&mut text.0);
    text
}

fn place<'a>(
    id: &'a Identifier,
    depth: f32,
    children: &HashMap<&'a Identifier, Vec<&'a Identifier>>,
    row: &mut f32,
    positions: &mut HashMap<Identifier, (f32, f32)>,
) -> f32 {
    let y = match children.get(id) {
        Some(kids) if !kids.is_empty() => {
            let rows: Vec<f32> = kids
                .iter()
                .map(|kid| place(kid, depth + 1.0, children, row, positions))
                .collect();
            f32::midpoint(rows[0], rows[rows.len() - 1])
        }
        _ => {
            *row += 1.0;
            *row - 1.0
        }
    };
    positions.insert(id.clone(), (depth, y));
    y
}

/// Tab positions for the advancements with a display: depth across, one row per leaf.
fn layout(entries: &[(Identifier, &Value)]) -> HashMap<Identifier, (f32, f32)> {
    let shown: HashMap<&Identifier, Option<Identifier>> = entries
        .iter()
        .filter(|(_, json)| json.get("display").is_some())
        .map(|(id, json)| {
            let parent = json
                .get("parent")
                .and_then(Value::as_str)
                .and_then(|parent| Identifier::parse(parent).ok());
            (id, parent)
        })
        .collect();
    let mut children: HashMap<&Identifier, Vec<&Identifier>> = HashMap::new();
    let mut roots = Vec::new();
    for (&id, parent) in &shown {
        match parent
            .as_ref()
            .and_then(|parent| shown.get_key_value(parent))
        {
            Some((&parent, _)) => children.entry(parent).or_default().push(id),
            None => roots.push(id),
        }
    }
    roots.sort_by_key(ToString::to_string);
    for list in children.values_mut() {
        list.sort_by_key(ToString::to_string);
    }
    let mut positions = HashMap::new();
    for root in roots {
        let mut row = 0.0;
        place(root, 0.0, &children, &mut row, &mut positions);
    }
    positions
}

fn build_display(display: &Value, position: Option<(f32, f32)>) -> &'static AdvancementDisplay {
    let icon = display.get("icon").and_then(|icon| {
        let item = icon.get("id").or_else(|| icon.get("item"))?.as_str()?;
        let mut nbt = NbtCompound::new();
        nbt.put_string("id", item.to_owned());
        nbt.put_int("count", 1);
        ItemStack::read_item_stack(&nbt)
    });
    let flag = |name, default| {
        display
            .get(name)
            .and_then(Value::as_bool)
            .unwrap_or(default)
    };
    let frame = match display.get("frame").and_then(Value::as_str) {
        Some("challenge") => FrameType::Challenge,
        Some("goal") => FrameType::Goal,
        _ => FrameType::Task,
    };
    let (x, y) = position.unwrap_or_default();
    Box::leak(Box::new(
        AdvancementDisplay::new(
            text_key(display.get("title")),
            text_key(display.get("description")),
            icon.unwrap_or_else(|| ItemStack::new(1, &Item::PAPER)),
            frame,
            display.get("background").and_then(Value::as_str).map(leak),
            flag("show_toast", true),
            flag("hidden", false),
            flag("announce_to_chat", true),
            x,
            y,
        )
        .with_display_text(
            display_text(display.get("title")),
            display_text(display.get("description")),
        ),
    ))
}

fn leak_list(names: impl Iterator<Item = &'static str>) -> &'static [&'static str] {
    Box::leak(names.collect::<Vec<_>>().into_boxed_slice())
}

fn build(
    id: Identifier,
    json: &Value,
    definition: &DynamicAdvancementDefinition,
    position: Option<(f32, f32)>,
) -> &'static Advancement {
    let mut names: Vec<&String> = definition.criteria.keys().collect();
    names.sort();
    let criteria_definitions: &'static [AdvancementCriterion] = Box::leak(
        names
            .iter()
            .map(|name| {
                let leaked_name = leak(name);
                AdvancementCriterion {
                    name: leaked_name,
                    trigger: leak(&definition.criteria[leaked_name].0),
                    conditions: AdvancementCondition::Empty,
                }
            })
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    // Vanilla `AdvancementRequirements.allOf`: without a list, every criterion is required.
    let requirements: Vec<&'static [&'static str]> = match json.get("requirements") {
        Some(Value::Array(groups)) => groups
            .iter()
            .filter_map(Value::as_array)
            .map(|group| leak_list(group.iter().filter_map(Value::as_str).map(leak)))
            .collect(),
        _ => criteria_definitions
            .iter()
            .map(|crit| leak_list(std::iter::once(crit.name)))
            .collect(),
    };
    let experience = json
        .get("rewards")
        .and_then(|rewards| rewards.get("experience"))
        .and_then(Value::as_i64)
        .and_then(|xp| i32::try_from(xp).ok())
        .unwrap_or(0);
    let recipes = leak_list(
        json.get("rewards")
            .and_then(|rewards| rewards.get("recipes"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(leak),
    );
    let loot = match json.get("rewards").and_then(|rewards| rewards.get("loot")) {
        Some(Value::String(id)) => leak_list(std::iter::once(leak(id))),
        Some(Value::Array(ids)) => leak_list(ids.iter().filter_map(Value::as_str).map(leak)),
        _ => &[],
    };
    Box::leak(Box::new(Advancement {
        id,
        parent: json
            .get("parent")
            .and_then(Value::as_str)
            .and_then(|parent| Identifier::parse(parent).ok()),
        send_telemetry: false,
        display: json
            .get("display")
            .map(|display| build_display(display, position)),
        reward: if experience == 0 && recipes.is_empty() && loot.is_empty() {
            AdvancementReward::None
        } else if recipes.is_empty() && loot.is_empty() {
            AdvancementReward::Experience(experience)
        } else if experience == 0 && recipes.len() == 1 && loot.is_empty() {
            AdvancementReward::Recipe(recipes[0])
        } else {
            AdvancementReward::Full(Box::leak(Box::new(AdvancementRewardFull {
                experience,
                recipes,
                loot,
            })))
        },
        requirements: Box::leak(requirements.into_boxed_slice()),
        criteria_definitions,
    }))
}

/// Adds the non-vanilla datapack advancements to the advancement tree, with their parsed
/// criteria. Only the first load registers them; the tree is built once, before players join.
pub fn register_datapack_advancements<S: std::hash::BuildHasher>(
    definitions: &HashMap<String, DynamicAdvancementDefinition, S>,
) -> usize {
    let mut entries: Vec<(Identifier, &Value)> = definitions
        .values()
        .filter(|definition| !definition.id.starts_with("minecraft:"))
        .filter_map(|definition| {
            Some((
                Identifier::parse(&definition.id).ok()?,
                definition.tree_json.as_deref()?,
            ))
        })
        .collect();
    entries.sort_by_key(|(id, _)| id.to_string());
    let positions = layout(&entries);
    let mut conditions = HashMap::new();
    let advancements: Vec<&'static Advancement> = entries
        .iter()
        .map(|(id, json)| {
            let definition = &definitions[&id.to_string()];
            for (name, (_, parsed)) in &definition.criteria {
                conditions.insert((id.to_string(), name.clone()), parsed.clone());
            }
            build(id.clone(), json, definition, positions.get(id).copied())
        })
        .collect();
    let count = advancements.len();
    if count == 0 || !pumpkin_data::advancement_data::register_datapack_advancements(advancements) {
        return 0;
    }
    let _ = DATAPACK_CONDITIONS.set(conditions);
    count
}

#[cfg(test)]
mod display_tests {
    use super::*;
    use pumpkin_util::version::JavaMinecraftVersion;
    use serde_json::json;

    #[test]
    fn labels_preserve_literal_translation_fallback_and_nested_visuals() {
        let display = build_display(
            &json!({
                "title": {"translate": "example:unknown", "fallback": "%s in stone",
                    "with": [{"text": "Blue", "color": "blue", "insertion": "not a layout"}],
                    "extra": [{"text": "!", "bold": true, "click_event": {"action": "run_command", "command": "/unused"}}]},
                "description": "block.minecraft.stone"
            }),
            None,
        );
        let title = display.get_title();
        let expected = json!({"translate":"example:unknown", "fallback":"%s in stone",
            "with":[{"text":"Blue", "color":"blue"}], "extra":[{"text":"!", "bold":true}]});
        assert_eq!(
            title.to_json_value_for_version(&pumpkin_data::packet::CURRENT_MC_VERSION),
            expected
        );
        assert!(
            title
                .to_json_value_for_version(&JavaMinecraftVersion::V_1_19_3)
                .get("fallback")
                .is_none()
        );
        let nbt = title.0.to_nbt_compound();
        assert_eq!(nbt.get_string("translate"), Some("example:unknown"));
        assert_eq!(nbt.get_string("fallback"), Some("%s in stone"));
        assert_eq!(
            display
                .get_description()
                .0
                .to_nbt_compound()
                .get_string("text"),
            Some("block.minecraft.stone")
        );
        // A client with this translation must see its resource-pack value, not a
        // server-side replacement with the fallback.
        let known = build_display(
            &json!({"title":{"translate":"block.minecraft.stone","fallback":"not Stone"}}),
            None,
        );
        let present = known.get_title().0.to_nbt_compound();
        assert_eq!(
            present.get_string("translate"),
            Some("block.minecraft.stone")
        );
        assert_eq!(present.get_string("fallback"), Some("not Stone"));
        let stock = AdvancementDisplay::new(
            "advancements.story.root.title",
            "advancements.story.root.description",
            ItemStack::new(1, &Item::PAPER),
            FrameType::Task,
            None,
            true,
            false,
            true,
            0.,
            0.,
        );
        let stock = stock.get_title().0.to_nbt_compound();
        assert_eq!(
            stock.get_string("translate"),
            Some("advancements.story.root.title")
        );
        assert!(stock.get_string("fallback").is_none());
    }
}
