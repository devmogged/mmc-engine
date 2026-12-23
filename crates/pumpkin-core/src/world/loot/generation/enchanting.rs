//! EnchantmentHelper.selectEnchantment, driven by the ongoing loot roll.
use std::borrow::Cow;

use pumpkin_data::{
    Enchantment,
    data_component_impl::{EnchantableImpl, StoredEnchantmentsImpl},
    tag::{RegistryKey, get_tag_ids},
    tag_overlay,
};
use pumpkin_util::loot_table::LootEnchantments;

use super::{Item, ItemStack, RandomImpl, Stack, Xoroshiro};

type Choice = (&'static Enchantment, i32);

fn candidates(options: &LootEnchantments) -> Vec<&'static Enchantment> {
    match options {
        LootEnchantments::All => Enchantment::all().copied().collect(),
        LootEnchantments::Direct(ids) => ids
            .iter()
            .filter_map(|id| Enchantment::from_name(id))
            .collect(),
        LootEnchantments::Tag(name) => {
            let key = RegistryKey::Enchantment;
            // The order in the tag determines which enchantment a weighted roll selects.
            let base = get_tag_ids(key, name).unwrap_or_default();
            let added = tag_overlay::members(key, name);
            base.iter()
                .copied()
                .filter(|&id| !tag_overlay::is_removed(key, id, name))
                .chain(
                    added
                        .into_iter()
                        .filter(|id| !base.contains(id) || tag_overlay::is_removed(key, *id, name)),
                )
                .filter_map(Enchantment::from_id)
                .collect()
        }
    }
}

fn select(
    rng: &mut Xoroshiro,
    item: &ItemStack,
    level: i32,
    options: &LootEnchantments,
) -> Vec<Choice> {
    let Some(enchantable) = item.get_data_component::<EnchantableImpl>() else {
        return Vec::new();
    };
    let bound = 1 + enchantable.value / 4;
    let bonus = 1 + rng.next_bounded_i32(bound) + rng.next_bounded_i32(bound);
    let adjusted = level.wrapping_add(bonus) as f32;
    let spread = (rng.next_f32() + rng.next_f32() - 1.0) * 0.15;
    let mut power = ((adjusted + adjusted * spread).round() as i32).max(1);
    let mut available: Vec<Choice> = candidates(options)
        .into_iter()
        .filter(|enchantment| {
            if item.item == &Item::BOOK {
                tag_overlay::allows_book_acquisition(enchantment.id)
            } else {
                enchantment.is_primary_item(item.item)
            }
        })
        .filter_map(|e| {
            (1..=e.max_level)
                .rev()
                .find(|&n| (e.min_cost.calculate(n)..=e.max_cost.calculate(n)).contains(&power))
                .map(|n| (e, n))
        })
        .collect();

    let mut selected = Vec::new();
    while !available.is_empty() {
        let weight = available.iter().map(|(e, _)| e.weight).sum();
        let mut draw = rng.next_bounded_i32(weight);
        let Some(&choice) = available.iter().find(|(e, _)| {
            draw -= e.weight;
            draw < 0
        }) else {
            break;
        };
        selected.push(choice);
        if selected.len() > 1 {
            power /= 2;
        }
        if rng.next_bounded_i32(50) > power {
            break;
        }
        available.retain(|(other, _)| choice.0.are_compatible(other));
    }
    selected
}

pub(super) fn apply(
    stack: &mut Stack,
    rng: &mut Xoroshiro,
    level: i32,
    options: &LootEnchantments,
) {
    let mut item = ItemStack::new(1, stack.item);
    item.patch = std::mem::take(&mut stack.patch);
    let choices = select(rng, &item, level, options);
    if stack.item == &Item::BOOK {
        // Java creates a fresh book even when no enchantment was eligible.
        item = ItemStack::new(1, &Item::ENCHANTED_BOOK);
        stack.item = item.item;
        stack.count = 1;
        if !choices.is_empty() {
            item.set_data_component(StoredEnchantmentsImpl {
                enchantment: Cow::Owned(choices),
            });
        }
    } else {
        for (enchantment, strength) in choices {
            item.enchant(enchantment, strength);
        }
    }
    stack.patch = item.patch;
}

/// The independent, uniform enchantment used by random loot rewards.
pub(super) fn apply_randomly(
    stack: &mut Stack,
    rng: &mut Xoroshiro,
    options: &LootEnchantments,
    only_compatible: bool,
) {
    let plain_book = stack.item == &Item::BOOK;
    let mut available = candidates(options);
    available.retain(|enchantment| {
        if plain_book {
            tag_overlay::allows_book_acquisition(enchantment.id)
        } else {
            !only_compatible || enchantment.can_enchant(stack.item)
        }
    });
    let Ok(count) = i32::try_from(available.len()) else {
        return;
    };
    if count == 0 || stack.count <= 0 {
        return;
    }
    let enchantment = available[rng.next_bounded_i32(count) as usize];
    let level = if enchantment.max_level > 1 {
        1 + rng.next_bounded_i32(enchantment.max_level)
    } else {
        1
    };
    let mut item = if plain_book {
        stack.item = &Item::ENCHANTED_BOOK;
        stack.count = 1;
        ItemStack::new(1, stack.item)
    } else {
        let mut item = ItemStack::new(1, stack.item);
        item.patch = std::mem::take(&mut stack.patch);
        item
    };
    if stack.item == &Item::ENCHANTED_BOOK {
        if let Some(stored) = item.get_data_component_mut::<StoredEnchantmentsImpl>() {
            let stored = stored.enchantment.to_mut();
            if let Some((_, previous)) = stored.iter_mut().find(|(key, _)| *key == enchantment) {
                *previous = (*previous).max(level);
            } else {
                stored.push((enchantment, level));
            }
        } else {
            item.set_data_component(StoredEnchantmentsImpl {
                enchantment: Cow::Owned(vec![(enchantment, level)]),
            });
        }
    } else {
        item.enchant(enchantment, level);
    }
    stack.patch = item.patch;
}

#[cfg(test)]
mod tests {
    use pumpkin_data::data_component_impl::StoredEnchantmentsImpl;
    use pumpkin_util::loot_table::parser::parse_loot_table;

    use super::Item;
    use crate::world::loot::{LootContextParameters, generate_dynamic_loot_with_context};

    #[test]
    fn explicit_options_store_book_enchantments_and_filter_gear() -> Result<(), &'static str> {
        let table = parse_loot_table(
            r#"{
            "pools": [
                {"entries":[{"type":"minecraft:item","name":"minecraft:book"}]},
                {"entries":[{"type":"minecraft:item","name":"minecraft:diamond_boots"}]},
                {"entries":[{"type":"minecraft:item","name":"minecraft:diamond_sword"}]}
            ],
            "functions":[{"type":"minecraft:enchant_with_levels","levels":15,
                "options":["minecraft:feather_falling"]}]
        }"#,
        )
        .ok_or("could not parse enchantment table")?;
        let items =
            generate_dynamic_loot_with_context(&table, 714, &LootContextParameters::default());
        let [book, boots, sword] = items.as_slice() else {
            return Err("expected three stacks");
        };
        assert_eq!(book.item, &Item::ENCHANTED_BOOK);
        let stored = book
            .get_data_component::<StoredEnchantmentsImpl>()
            .ok_or("missing stored enchantments")?;
        let [(enchantment, level)] = stored.enchantment.as_ref() else {
            return Err("expected one stored enchantment");
        };
        assert_eq!(enchantment.name, "minecraft:feather_falling");
        assert!(*level > 0);
        assert!(boots.get_enchantment_level(enchantment) > 0);
        assert_eq!(sword.get_enchantment_level(enchantment), 0);
        Ok(())
    }
}
