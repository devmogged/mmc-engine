use std::{borrow::Cow, collections::HashMap, io::Cursor, sync::OnceLock};

use pumpkin_nbt::{
    Nbt,
    compound::NbtCompound,
    deserializer::{NbtReadHelperJava, NbtStreamReader},
    tag::NbtTag,
};
use pumpkin_util::text::TextComponent;

use crate::{
    Enchantment,
    data_component_impl::MAX_ENCHANTMENT_LEVEL,
    enchantment::{AttributeModifierSlot, Cost, EnchantmentEffects},
    item::Item,
    registry::RegistryEntryData,
    tag::{RegistryKey, Tag, get_tag_ids},
};

const MAX_DEFINITION_BYTES: usize = 64 * 1024;

struct Registry {
    ordered: Vec<&'static Enchantment>,
    by_id: Vec<Option<&'static Enchantment>>,
    by_name: HashMap<&'static str, &'static Enchantment>,
    descriptions: HashMap<u16, TextComponent>,
}

static REGISTRY: OnceLock<Registry> = OnceLock::new();

fn canonical(name: &str) -> Cow<'_, str> {
    if name.contains(':') {
        name.into()
    } else {
        format!("minecraft:{name}").into()
    }
}

/// Installs custom enchantments at their synced registry IDs for this server run.
pub fn install(entries: &[RegistryEntryData]) {
    REGISTRY.get_or_init(|| {
        let ordered = entries.iter().take(usize::from(u16::MAX) + 1).enumerate();
        let by_wire_name = ordered
            .clone()
            .map(|(id, entry)| (canonical(&entry.entry_id), id as u16))
            .collect::<HashMap<_, _>>();
        let mut registry = Registry {
            ordered: Vec::with_capacity(by_wire_name.len()),
            by_id: vec![None; ordered.len()],
            by_name: HashMap::new(),
            descriptions: HashMap::new(),
        };
        for (id, entry) in ordered {
            let name = canonical(&entry.entry_id);
            let enchantment = if let Some(vanilla) = Enchantment::vanilla_from_name(&name) {
                if usize::from(vanilla.id) != id {
                    tracing::error!(%name, id, "Vanilla enchantment has a different synced ID");
                    continue;
                }
                vanilla
            } else {
                let Some((enchantment, description)) = entry
                    .data
                    .as_deref()
                    .and_then(|bytes| decode(bytes, &name, id as u16, &by_wire_name))
                else {
                    tracing::warn!(%name, "Unsupported or invalid custom enchantment definition");
                    continue;
                };
                registry.descriptions.insert(enchantment.id, description);
                Box::leak(Box::new(enchantment))
            };
            registry.ordered.push(enchantment);
            registry.by_id[id] = Some(enchantment);
            registry.by_name.insert(enchantment.name, enchantment);
        }
        registry
    });
}

pub(crate) fn all() -> &'static [&'static Enchantment] {
    REGISTRY
        .get()
        .map_or(Enchantment::ALL, |registry| &registry.ordered)
}

pub(crate) fn from_name(name: &str) -> Option<&'static Enchantment> {
    match REGISTRY.get() {
        Some(registry) => registry.by_name.get(canonical(name).as_ref()).copied(),
        None => Enchantment::vanilla_from_name(name),
    }
}

pub(crate) fn from_id(id: u16) -> Option<&'static Enchantment> {
    match REGISTRY.get() {
        Some(registry) => registry.by_id.get(usize::from(id)).copied().flatten(),
        None => Enchantment::vanilla_from_id(id),
    }
}

pub(crate) fn description(id: u16) -> Option<TextComponent> {
    REGISTRY.get()?.descriptions.get(&id).cloned()
}

pub(crate) fn item_in(items: &Tag, id: u16) -> bool {
    if items.2.is_empty() {
        items.1.contains(&id)
    } else {
        crate::tag_overlay::item_tag_contains(items.2, id)
    }
}

fn holder_set(
    value: &NbtTag,
    category: RegistryKey,
    lookup: impl Fn(&str) -> Option<u16>,
) -> Option<&'static Tag> {
    if let Some(tag) = value
        .extract_string()
        .and_then(|name| name.strip_prefix('#'))
    {
        let name: &'static str = Box::leak(canonical(tag).into_owned().into_boxed_str());
        let ids = get_tag_ids(category, name).unwrap_or_default();
        return Some(Box::leak(Box::<Tag>::new((
            crate::tag::PackedStrSlice::EMPTY,
            ids,
            name,
        ))));
    }
    let mut ids = match value {
        NbtTag::String(name) => vec![lookup(name)?],
        NbtTag::List(names) => names
            .iter()
            .map(|name| lookup(name.extract_string()?))
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    // Native tag membership binary-searches the IDs, not the authored order.
    ids.sort_unstable();
    ids.dedup();
    Some(Box::leak(Box::<Tag>::new((
        crate::tag::PackedStrSlice::EMPTY,
        ids.leak(),
        "",
    ))))
}

fn cost(definition: &NbtCompound, field: &str, max_level: i32) -> Option<Cost> {
    let raw = definition.get_compound(field)?;
    let base = raw.get_int("base")?;
    let per_level_above_first = raw.get_int("per_level_above_first")?;
    base.checked_add(per_level_above_first.checked_mul(max_level - 1)?)?;
    Some(Cost {
        base,
        per_level_above_first,
    })
}

fn slot(value: &NbtTag) -> Option<AttributeModifierSlot> {
    use AttributeModifierSlot as Slot;
    match value.extract_string()? {
        "any" => Some(Slot::Any),
        "mainhand" => Some(Slot::MainHand),
        "offhand" => Some(Slot::OffHand),
        "hand" => Some(Slot::Hand),
        "feet" => Some(Slot::Feet),
        "legs" => Some(Slot::Legs),
        "chest" => Some(Slot::Chest),
        "head" => Some(Slot::Head),
        "armor" => Some(Slot::Armor),
        "body" => Some(Slot::Body),
        "saddle" => Some(Slot::Saddle),
        _ => None,
    }
}

fn decode(
    bytes: &[u8],
    name: &str,
    id: u16,
    ids: &HashMap<Cow<'_, str>, u16>,
) -> Option<(Enchantment, TextComponent)> {
    if bytes.len() > MAX_DEFINITION_BYTES {
        return None;
    }
    let mut input = Cursor::new(bytes);
    let mut reader = NbtReadHelperJava::new(NbtStreamReader(&mut input));
    let definition = Nbt::read_unnamed(&mut reader).ok()?.root_tag;
    let description = TextComponent::from_nbt(definition.get("description")?);
    let max_level = definition.get_int("max_level")?;
    let anvil_cost = u32::try_from(definition.get_int("anvil_cost")?).ok()?;
    let weight = definition.get_int("weight")?;
    if !(1..=MAX_ENCHANTMENT_LEVEL).contains(&max_level)
        || !(1..=1024).contains(&weight)
        || anvil_cost > i32::MAX as u32 / MAX_ENCHANTMENT_LEVEL as u32
        || definition
            .get_compound("effects")
            .is_some_and(|effects| !effects.child_tags.is_empty())
    {
        return None;
    }
    let min_cost = cost(&definition, "min_cost", max_level)?;
    let max_cost = cost(&definition, "max_cost", max_level)?;
    let slots = definition
        .get_list("slots")?
        .iter()
        .map(slot)
        .collect::<Option<Vec<_>>>()?;
    let item_id =
        |name: &str| Item::from_registry_key(canonical(name).as_ref()).map(|item| item.id);
    let supported_items = holder_set(
        definition.get("supported_items")?,
        RegistryKey::Item,
        item_id,
    )?;
    let primary_items = match definition.get("primary_items") {
        Some(value) => Some(holder_set(value, RegistryKey::Item, item_id)?),
        None => None,
    };
    let exclusive_set = match definition.get("exclusive_set") {
        Some(value) => Some(holder_set(value, RegistryKey::Enchantment, |name| {
            ids.get(canonical(name).as_ref()).copied()
        })?),
        None => None,
    };
    let name: &'static str = Box::leak(name.to_owned().into_boxed_str());

    Some((
        Enchantment {
            id,
            name,
            registry_key: name,
            description: name,
            anvil_cost,
            supported_items,
            primary_items,
            exclusive_set,
            max_level,
            slots: slots.leak(),
            weight,
            min_cost,
            max_cost,
            effects: EnchantmentEffects::default(),
        },
        description,
    ))
}

#[cfg(test)]
mod tests {
    use super::{Enchantment, NbtTag, RegistryKey, holder_set};
    use crate::tag::Taggable;

    #[test]
    fn explicit_enchantment_holders_match_in_descending_wire_order() {
        let listed = NbtTag::List(vec![
            NbtTag::String("minecraft:unbreaking".into()),
            NbtTag::String("minecraft:mending".into()),
        ]);
        let exclusive = holder_set(&listed, RegistryKey::Enchantment, |name| {
            Enchantment::vanilla_from_name(name).map(|enchantment| enchantment.id)
        })
        .expect("valid native enchantment holder list");

        assert!(
            Enchantment::UNBREAKING.has_tag(exclusive),
            "the authored Unbreaking exclusion disappeared"
        );
        assert!(Enchantment::MENDING.has_tag(exclusive));
        assert!(!Enchantment::EFFICIENCY.has_tag(exclusive));
    }
}
