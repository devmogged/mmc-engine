use crate::damage::DamageType;
use crate::data_component::DataComponent;
use crate::data_component_impl::{
    BlocksAttacksImpl, ConsumableImpl, CookingFuelImpl, CustomDataImpl, DamageImpl,
    DamageResistantImpl, DataComponentImpl, EnchantmentGlintOverrideImpl, EnchantmentsImpl, IDSet,
    MAX_ENCHANTMENT_LEVEL, MaxDamageImpl, MaxStackSizeImpl, Rarity, RarityImpl, SwingAnimationImpl,
    ToolImpl, UnbreakableImpl, UseCooldownImpl, get, get_mut, read_data,
};

use crate::item::Item;
use crate::recipes::RecipeResultStruct;
use crate::tag::Taggable;
use crate::{Block, Enchantment};
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_util::GameMode;
use rand;
use std::borrow::Cow;
use std::cmp::{max, min};
use std::collections::HashMap;
use std::num::NonZero;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{OnceLock, RwLock};

mod categories;

/// A single property override for a vanilla item.
#[derive(Clone, Copy)]
pub enum VanillaItemOverride {
    Compost(f32),
    Fuel(u16),
    Remainder(Option<&'static Item>),
}

#[derive(Clone, Copy, Default)]
struct VanillaItemOverrides {
    compost: Option<f32>,
    fuel: Option<u16>,
    remainder: RemainderOverride,
}

#[derive(Clone, Copy, Default)]
enum RemainderOverride {
    #[default]
    Unchanged,
    Set(Option<&'static Item>),
}

static VANILLA_OVERRIDES: OnceLock<RwLock<HashMap<u16, VanillaItemOverrides>>> = OnceLock::new();

type ContainerItemRule = fn(&Item) -> bool;
static NATIVE_CONTAINER_ITEM_RULE: OnceLock<ContainerItemRule> = OnceLock::new();

/// A content host can restrict newly inserted registered items in native
/// container items. Existing saved contents remain readable and extractable.
pub fn install_native_container_item_rule(rule: ContainerItemRule) -> bool {
    NATIVE_CONTAINER_ITEM_RULE.set(rule).is_ok()
}

/// Apply the shared admission rule used by a Bundle and a Shulker Box, not
/// ordinary block inventories. Ordinary vanilla contents keep their fast path.
#[must_use]
pub fn fits_inside_container_items(item: &Item) -> bool {
    !item.has_tag(&crate::tag::Item::MINECRAFT_SHULKER_BOXES)
        && (item.id < Item::VANILLA_COUNT
            || NATIVE_CONTAINER_ITEM_RULE
                .get()
                .is_none_or(|rule| rule(item)))
}

pub type ItemComponentPatch = Vec<(DataComponent, Option<Box<dyn DataComponentImpl>>)>;

static VANILLA_COMPONENT_OVERRIDES: OnceLock<Box<[ItemComponentPatch]>> = OnceLock::new();

/// Install pre-world vanilla defaults. Later registrations win per item and component.
pub fn install_vanilla_component_overrides(
    overrides: impl IntoIterator<Item = (&'static Item, ItemComponentPatch)>,
) -> bool {
    let mut defaults = Vec::<ItemComponentPatch>::new();
    for (item, patch) in overrides {
        if item.id == Item::AIR.id || item.id >= Item::VANILLA_COUNT || patch.is_empty() {
            continue;
        }
        if defaults.is_empty() {
            defaults.resize_with(usize::from(Item::VANILLA_COUNT), Vec::new);
        }
        let entry = &mut defaults[usize::from(item.id)];
        for (id, value) in patch {
            if let Some((_, current)) = entry.iter_mut().find(|(component, _)| *component == id) {
                *current = value;
            } else {
                entry.push((id, value));
            }
        }
    }
    defaults.is_empty() || VANILLA_COMPONENT_OVERRIDES.set(defaults.into()).is_ok()
}

static BLOCKING_USE_DURATIONS: OnceLock<RwLock<HashMap<String, i32>>> = OnceLock::new();

/// Register a custom item's maximum blocking duration before the world starts.
pub fn register_blocking_use_duration(item: String, ticks: i32) {
    if ticks < 0 || !item.contains(':') || item.starts_with("minecraft:") {
        return;
    }
    BLOCKING_USE_DURATIONS
        .get_or_init(RwLock::default)
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(item, ticks);
}

/// Install one pre-world override. The last registration for each property wins.
pub fn register_vanilla_item_override(item: &'static Item, value: VanillaItemOverride) {
    if item.id >= Item::VANILLA_COUNT || item.id == Item::AIR.id {
        return;
    }
    if matches!(value, VanillaItemOverride::Compost(chance) if !(0.0..=1.0).contains(&chance)) {
        return;
    }
    let mut overrides = VANILLA_OVERRIDES
        .get_or_init(RwLock::default)
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entry = overrides.entry(item.id).or_default();
    match value {
        VanillaItemOverride::Compost(chance) => entry.compost = Some(chance),
        VanillaItemOverride::Fuel(ticks) => entry.fuel = Some(ticks),
        VanillaItemOverride::Remainder(remainder) => {
            entry.remainder = RemainderOverride::Set(remainder)
        }
    }
}

fn vanilla_overrides(id: u16) -> VanillaItemOverrides {
    VANILLA_OVERRIDES
        .get()
        .and_then(|table| {
            table
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&id)
                .copied()
        })
        .unwrap_or_default()
}

/// The outcome of a [`ItemStack::damage_item`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DamageResult {
    /// No damage was applied (zero/negative amount, not damageable, unbreakable,
    /// or Unbreaking negated every point).
    Untouched,
    /// Damage was applied and the item is still alive.
    Damaged,
    /// The item broke: one item was consumed from the stack (durability reset to 0),
    /// or the stack is now empty if it had only one item. Callers should always
    /// broadcast the break status — the client handles both cases correctly.
    Broken,
}

impl Item {
    /// The item's registry id, `namespace:path`. Vanilla registry keys omit `minecraft:`;
    /// custom ones carry their namespace.
    #[must_use]
    pub fn identifier(&self) -> Cow<'static, str> {
        if self.registry_key.contains(':') {
            Cow::Borrowed(self.registry_key)
        } else {
            Cow::Owned(format!("minecraft:{}", self.registry_key))
        }
    }

    /// Whether `id` (`namespace:path`) names this item.
    #[must_use]
    pub fn has_id(&self, id: &str) -> bool {
        if self.registry_key.contains(':') {
            id == self.registry_key
        } else {
            id.strip_prefix("minecraft:") == Some(self.registry_key)
        }
    }
}

#[derive(Clone)]
pub struct ItemStack {
    pub item_count: u8,
    pub item: &'static Item,
    pub patch: ItemComponentPatch,

    // unique ID for Bedrock network; don't serialize
    // Should always be a positive value for non-empty stacks
    pub uid: NonZero<i32>,
}

// impl Hash for ItemStack {
//     fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
//         self.item_count.hash(state);
//         self.item.id.hash(state);
//         self.patch.hash(state);
//     }
// }

/*
impl PartialEq for ItemStack {
    fn eq(&self, other: &Self) -> bool {
        self.item.id == other.item.id
    }
} */

pub struct ItemStackIdGenerator {
    counter: AtomicU32,
}

impl ItemStackIdGenerator {
    pub const fn new() -> Self {
        Self {
            counter: AtomicU32::new(1),
        }
    }

    pub fn next_id(&self) -> NonZero<i32> {
        // Wraps on overflow, which is what we want.
        let value = self.counter.fetch_add(1, Ordering::Relaxed);

        // Negative values are invalid; cycle through the positives
        let masked = value & 0x7FFFFFFF;

        if let Some(id) = NonZero::new(masked as i32) {
            id
        } else {
            // If we fetched 0 or 0x80000000, that's masked out as 0
            // Zero is invalid, so we just ask for the next ID to keep things simple/correct.
            self.next_id()
        }
    }
}

impl Default for ItemStackIdGenerator {
    fn default() -> Self {
        Self::new()
    }
}

/// Vanilla `ItemStack.CODEC` count range `1..=99`.
pub const MAX_NBT_COUNT: u8 = 99;

static ITEM_STACK_ID_GEN: ItemStackIdGenerator = ItemStackIdGenerator::new();

impl ItemStack {
    #[must_use]
    pub fn new(item_count: u8, item: &'static Item) -> Self {
        Self {
            item_count,
            item,
            patch: Vec::new(),

            uid: ITEM_STACK_ID_GEN.next_id(),
        }
    }

    #[must_use]
    pub fn new_with_component(
        item_count: u8,
        item: &'static Item,
        component: Vec<(DataComponent, Option<Box<dyn DataComponentImpl>>)>,
    ) -> Self {
        Self {
            item_count,
            item,
            patch: component,

            uid: ITEM_STACK_ID_GEN.next_id(),
        }
    }

    /// Ignore the Bedrock UID for this `ItemStack`.
    /// This constructor is intended for Java-only item stacks, where the network UID
    /// is not required.
    #[must_use]
    pub const fn static_new_java(item_count: u8, item: &'static Item) -> Self {
        Self {
            item_count,
            item,
            patch: Vec::new(),

            uid: match NonZero::new(1) {
                Some(v) => v,
                None => panic!("1 is non-zero"),
            },
        }
    }

    #[must_use]
    pub fn get_data_component<T: DataComponentImpl + 'static>(&self) -> Option<&T> {
        self.get_data_component_by_id(T::get_enum()).map(get::<T>)
    }

    #[must_use]
    pub fn get_data_component_by_id(
        &self,
        to_get_id: DataComponent,
    ) -> Option<&dyn DataComponentImpl> {
        for (id, component) in &self.patch {
            if *id == to_get_id {
                return component.as_deref();
            }
        }
        self.default_component(to_get_id)
    }

    /// Startup default changes for this vanilla item, independent of its saved stack patch.
    #[must_use]
    pub fn vanilla_component_overrides(
        &self,
    ) -> &'static [(DataComponent, Option<Box<dyn DataComponentImpl>>)] {
        VANILLA_COMPONENT_OVERRIDES
            .get()
            .and_then(|table| table.get(usize::from(self.item.id)))
            .map_or(&[], Vec::as_slice)
    }

    fn default_component(
        &self,
        to_get_id: DataComponent,
    ) -> Option<&'static dyn DataComponentImpl> {
        for (id, component) in self.vanilla_component_overrides() {
            if *id == to_get_id {
                return component.as_deref();
            }
        }
        self.item.get_component(to_get_id)
    }

    /// Vanilla `ItemStack.transmuteCopy(ItemLike, count)`: creates a new stack of `target_item`
    /// with `count`, preserving `self.patch` (all explicit component overrides and removals).
    #[must_use]
    pub fn transmute_copy(&self, target_item: &'static Item, count: u8) -> Self {
        if self.is_empty() {
            return Self::EMPTY.clone();
        }
        Self {
            item_count: count,
            item: target_item,
            patch: self.patch.clone(),
            uid: ITEM_STACK_ID_GEN.next_id(),
        }
    }
    #[must_use]
    pub fn get_data_component_mut<T: DataComponentImpl + 'static>(&mut self) -> Option<&mut T> {
        let to_get_id = T::get_enum();
        if let Some(index) = self.patch.iter().position(|(id, _)| *id == to_get_id) {
            return self.patch[index]
                .1
                .as_mut()
                .map(|component| get_mut::<T>(component.as_mut()));
        }

        let component = self.default_component(to_get_id)?.clone_dyn();
        self.patch.push((to_get_id, Some(component)));
        self.patch
            .last_mut()?
            .1
            .as_mut()
            .map(|c| get_mut::<T>(c.as_mut()))
    }

    #[must_use]
    pub fn has_data_component(&self, to_get_id: DataComponent) -> bool {
        self.get_data_component_by_id(to_get_id).is_some()
    }

    #[must_use]
    pub fn has_enchantments(&self) -> bool {
        self.get_data_component::<EnchantmentsImpl>()
            .is_some_and(|e| !e.enchantment.is_empty())
    }

    /// Vanilla `ItemStack.hasFoil`.
    #[must_use]
    pub fn has_foil(&self) -> bool {
        self.get_data_component::<EnchantmentGlintOverrideImpl>()
            .map_or_else(
                || self.has_enchantments(),
                |override_glint| override_glint.glint,
            )
    }

    pub fn add_enchantment(&mut self, enchantment: &'static Enchantment, level: u16) {
        if let Some(enchantments) = self.get_data_component_mut::<EnchantmentsImpl>() {
            let mut new_vec = enchantments.enchantment.to_vec();
            new_vec.push((enchantment, level as i32));
            enchantments.enchantment = Cow::Owned(new_vec);
        } else {
            self.set_data_component(EnchantmentsImpl {
                enchantment: Cow::Owned(vec![(enchantment, level as i32)]),
            });
        }
    }

    pub fn set_lore(&mut self, lines: Vec<pumpkin_util::text::TextComponent>) {
        let lore = Some(Box::new(crate::data_component_impl::LoreImpl { lines }) as _);
        if let Some((_, component)) = self
            .patch
            .iter_mut()
            .find(|(id, _)| *id == DataComponent::Lore)
        {
            *component = lore;
        } else {
            self.patch.push((DataComponent::Lore, lore));
        }
    }

    pub fn set_data_component<T: DataComponentImpl + 'static>(&mut self, component: T) {
        let to_set_id = T::get_enum();
        if self
            .item
            .get_component(to_set_id)
            .is_some_and(|default_val| component.equal(default_val))
        {
            self.patch.retain(|(id, _)| *id != to_set_id);
            return;
        }
        let boxed = Some(Box::new(component) as _);
        if let Some((_, c)) = self.patch.iter_mut().find(|(id, _)| *id == to_set_id) {
            *c = boxed;
        } else {
            self.patch.push((to_set_id, boxed));
        }
    }

    pub fn remove_data_component(&mut self, to_remove_id: DataComponent) {
        if let Some((_, c)) = self.patch.iter_mut().find(|(id, _)| *id == to_remove_id) {
            *c = None;
        } else {
            self.patch.push((to_remove_id, None));
        }
    }

    pub fn add_lore(&mut self, line: pumpkin_util::text::TextComponent) {
        let mut lines = self
            .get_data_component::<crate::data_component_impl::LoreImpl>()
            .map_or_else(Vec::new, |lore| lore.lines.clone());
        lines.push(line);
        self.set_lore(lines);
    }

    pub const EMPTY: &'static Self = &Self {
        item_count: 0,
        item: &Item::AIR,
        patch: Vec::new(),

        uid: NonZero::<i32>::MIN, // white lie - Bedrock `uid` is never sent if the stack is empty
    };

    #[must_use]
    pub fn split_off(&mut self, amount: u8) -> Self {
        let count = amount.min(self.item_count);
        let result = self.copy_with_count(count);
        self.decrement(count);
        result
    }

    #[must_use]
    pub fn get_max_stack_size(&self) -> u8 {
        self.get_data_component::<MaxStackSizeImpl>()
            .map_or(1, |value| value.size)
    }

    /// The stack returned to the crafting input after one item is consumed.
    #[must_use]
    pub fn crafting_remainder(&self) -> Option<Self> {
        self.crafting_remainder_or_else(|| None)
    }

    /// A registered override also takes precedence over recipe-specific fallback remainders.
    #[must_use]
    pub fn crafting_remainder_or_else(
        &self,
        fallback: impl FnOnce() -> Option<Self>,
    ) -> Option<Self> {
        if let RemainderOverride::Set(remainder) = vanilla_overrides(self.item.id).remainder {
            return remainder.map(|item| Self::new(1, item));
        }
        let remainder = if self.item.id < Item::VANILLA_COUNT {
            self.item.crafting_remainder
        } else {
            crate::content::crafting_remainder(self.item.id)
        };
        remainder.map(|item| Self::new(1, item)).or_else(fallback)
    }

    #[must_use]
    pub fn compost_chance_override(&self) -> Option<f32> {
        vanilla_overrides(self.item.id).compost
    }

    /// Effective cooking duration, or None if the item is not a fuel.
    #[must_use]
    pub fn cooking_fuel_ticks(&self, is_fast: bool) -> Option<u32> {
        if let Some(ticks) = vanilla_overrides(self.item.id).fuel {
            return (ticks != 0).then_some(u32::from(if is_fast { ticks / 2 } else { ticks }));
        }
        self.get_data_component::<CookingFuelImpl>()
            .map(|fuel| fuel.get_burn_ticks(is_fast))
    }

    #[must_use]
    pub fn is_cooking_fuel(&self) -> bool {
        vanilla_overrides(self.item.id).fuel.map_or_else(
            || self.get_data_component::<CookingFuelImpl>().is_some(),
            |ticks| ticks != 0,
        )
    }

    #[must_use]
    pub fn get_max_damage(&self) -> Option<i32> {
        self.get_data_component::<MaxDamageImpl>()
            .map(|value| value.max_damage)
    }

    #[must_use]
    pub fn get_use_cooldown(&self) -> Option<&UseCooldownImpl> {
        self.get_data_component::<UseCooldownImpl>()
    }

    #[must_use]
    pub fn get_damage(&self) -> i32 {
        self.get_data_component::<DamageImpl>()
            .map_or(0, |value| value.damage)
    }

    #[must_use]
    pub fn get_enchantment_level(&self, enchantment: &'static Enchantment) -> i32 {
        let Some(data) = self.get_data_component::<EnchantmentsImpl>() else {
            return 0;
        };
        for (enc, level) in data.enchantment.iter() {
            if *enc == enchantment {
                return *level;
            }
        }
        0
    }

    /// Gameplay level, distinct from the physically saved enchantment map.
    /// A registered fixed intrinsic level overrides even a historical saved
    /// level without mutating, enchanting or applying glint to the stack.
    #[must_use]
    pub fn effective_enchantment_level(&self, enchantment: &'static Enchantment) -> i32 {
        if !self.is_empty()
            && let Some(level) =
                crate::tag_overlay::intrinsic_enchantment_level(self.item, enchantment)
        {
            return level;
        }
        self.get_enchantment_level(enchantment)
    }

    /// Gameplay-only iteration. Preserve every ordinary saved enchantment
    /// except replacing a matching fixed intrinsic entry exactly once.
    pub fn visit_effective_enchantments(&self, mut visitor: impl FnMut(&'static Enchantment, i32)) {
        let aqua = &Enchantment::AQUA_AFFINITY;
        let intrinsic = if self.is_empty() {
            None
        } else {
            crate::tag_overlay::intrinsic_enchantment_level(self.item, aqua)
        };
        if let Some(saved) = self.get_data_component::<EnchantmentsImpl>() {
            for (enchantment, level) in saved.enchantment.iter() {
                if intrinsic.is_some() && enchantment.id == aqua.id {
                    continue;
                }
                visitor(enchantment, *level);
            }
        }
        if let Some(level) = intrinsic {
            visitor(aqua, level);
        }
    }

    #[must_use]
    pub fn has_enchantment_tag(&self, tag: &'static crate::tag::Tag) -> bool {
        let Some(data) = self.get_data_component::<EnchantmentsImpl>() else {
            return false;
        };
        data.enchantment
            .iter()
            .any(|(enc, level)| *level > 0 && enc.has_tag(tag))
    }

    /// Vanilla `EnchantmentHelper.has(stack, EnchantmentEffectComponents.PREVENT_ARMOR_CHANGE)`.
    #[must_use]
    pub fn has_prevent_armor_change(&self) -> bool {
        let Some(data) = self.get_data_component::<EnchantmentsImpl>() else {
            return false;
        };
        data.enchantment
            .iter()
            .any(|(enc, level)| *level > 0 && enc.effects.prevent_armor_change)
    }

    #[must_use]
    pub fn is_unbreakable(&self) -> bool {
        self.get_data_component::<UnbreakableImpl>().is_some()
    }

    pub fn set_damage(&mut self, damage: i32) {
        let damage = damage.max(0);
        if damage == 0 {
            self.patch.retain(|(id, _)| *id != DataComponent::Damage);
            return;
        }

        for (id, component) in &mut self.patch {
            if *id == DataComponent::Damage {
                *component = Some(DamageImpl { damage }.to_dyn());
                return;
            }
        }

        self.patch
            .push((DataComponent::Damage, Some(DamageImpl { damage }.to_dyn())));
    }

    #[must_use]
    pub fn is_damageable(&self) -> bool {
        self.get_max_damage().unwrap_or(0) > 0
    }

    /// Vanilla `nextDamageWillBreak`
    #[must_use]
    pub fn next_damage_will_break(&self) -> bool {
        self.is_damageable()
            && !self.is_unbreakable()
            && self.get_damage() >= self.get_max_damage().unwrap_or(0) - 1
    }

    #[must_use]
    pub fn can_be_hurt_by(&self, damage_type: DamageType) -> bool {
        self.get_data_component::<DamageResistantImpl>()
            .is_none_or(|res| !res.types.contains(&damage_type))
    }

    pub fn repair_item(&mut self, amount: i32) -> i32 {
        if amount <= 0 {
            return 0;
        }
        let damage = self.get_damage();
        if damage <= 0 {
            return 0;
        }
        let repaired = amount.min(damage);
        self.set_damage(damage - repaired);
        repaired
    }

    /// Core logic: apply Unbreaking chance with precomputed armor category and level.
    /// Extracted for use in damage_item where these values are hoisted outside the loop.
    /// Private to prevent incorrect usage; only call through damage_item.
    fn should_apply_durability_damage_with(is_armor: bool, unbreaking_level: i32) -> bool {
        if unbreaking_level <= 0 {
            return true;
        }

        let mut damage = 1.0f32;
        Enchantment::UNBREAKING.modify_durability_damage(unbreaking_level, is_armor, &mut damage);
        damage > 0.0
    }

    fn compute_durability_damage_applied(&self, amount: i32) -> Option<(i32, i32)> {
        if amount <= 0 || !self.is_damageable() || self.is_unbreakable() {
            return None;
        }

        let max_damage = self.get_max_damage().unwrap_or(0);
        if max_damage <= 0 {
            return None;
        }

        // Hoist armor check and enchantment level outside loop to avoid repeated lookups.
        let is_armor = self.is_armor();
        let unbreaking_level = self.get_enchantment_level(&Enchantment::UNBREAKING);
        let mut applied = 0;
        // TODO: Short-circuit once applied >= (max_damage - current_damage) to avoid
        // iterating the full amount for high-damage hits on high-durability items.
        for _ in 0..amount {
            if Self::should_apply_durability_damage_with(is_armor, unbreaking_level) {
                applied += 1;
            }
        }

        (applied > 0).then_some((applied, max_damage))
    }

    /// Apply durability damage to this item and return the outcome.
    /// Callers must check the return value to handle break broadcasts and item stack updates.
    /// TODO: Restore `#[must_use]` once all callsites (esp. tool/mob block-hit/damage sites)
    /// implement proper `DamageResult::Broken` handling instead of suppressing with `let _ =`.
    /// Without this enforcement, the fix is incomplete vs vanilla break behavior.
    #[must_use]
    pub fn damage_item(&mut self, amount: i32) -> DamageResult {
        let Some((applied, max_damage)) = self.compute_durability_damage_applied(amount) else {
            return DamageResult::Untouched;
        };

        let new_damage = self.get_damage().saturating_add(applied);
        if new_damage >= max_damage {
            // Vanilla behavior: breaking consumes one item from the stack and resets
            // durability to 0. A single damage call never breaks more than one item,
            // regardless of the damage amount. This matches vanilla item stack behavior.
            if self.item_count > 1 {
                self.item_count = self.item_count.saturating_sub(1);
                self.set_damage(0);
            } else {
                *self = Self::EMPTY.clone();
            }
            return DamageResult::Broken;
        }

        self.set_damage(new_damage);
        DamageResult::Damaged
    }

    /// Vanilla `ItemStack.hurtWithoutBreaking`: applies durability damage after Unbreaking,
    /// clamping at `max_damage - 1` so the item never breaks from this call.
    #[must_use]
    pub fn damage_item_without_breaking(&mut self, amount: i32) -> DamageResult {
        let Some((applied, max_damage)) = self.compute_durability_damage_applied(amount) else {
            return DamageResult::Untouched;
        };

        let old_damage = self.get_damage();
        let new_damage = old_damage
            .saturating_add(applied)
            .min((max_damage - 1).max(0));
        if new_damage == old_damage {
            return DamageResult::Untouched;
        }
        self.set_damage(new_damage);
        DamageResult::Damaged
    }

    #[must_use]
    pub fn get_max_use_time(&self) -> i32 {
        if let Some(value) = self.get_data_component::<ConsumableImpl>() {
            return value.consume_ticks();
        }
        if self.get_data_component::<BlocksAttacksImpl>().is_some() {
            return BLOCKING_USE_DURATIONS
                .get()
                .and_then(|durations| {
                    durations
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(self.item.registry_key)
                        .copied()
                })
                .unwrap_or(72000);
        }
        if self
            .get_data_component::<crate::data_component_impl::KineticWeaponImpl>()
            .is_some()
        {
            return 72000;
        }
        if let Some(inst) = self.get_data_component::<crate::data_component_impl::InstrumentImpl>()
            && let Some(instrument) = crate::instrument::Instrument::from_name(&inst.instrument)
        {
            return i32::try_from(instrument.use_duration_ticks()).unwrap_or(i32::MAX);
        }
        0
    }

    #[must_use]
    pub const fn get_item(&self) -> &'static Item {
        if self.is_empty() {
            &Item::AIR
        } else {
            self.item
        }
    }

    #[must_use]
    pub fn is_stackable(&self) -> bool {
        self.get_max_stack_size() > 1 // TODO: && (!this.isDamageable() || !this.isDamaged());
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.item_count == 0 || self.item.id == Item::AIR.id
    }

    pub fn set_custom_name(&mut self, name: String) {
        use crate::data_component_impl::CustomNameImpl;
        let component = Some(
            CustomNameImpl {
                name: pumpkin_util::text::TextComponent::text(name),
            }
            .to_dyn(),
        );
        if let Some(pos) = self
            .patch
            .iter()
            .position(|(id, _)| *id == DataComponent::CustomName)
        {
            self.patch[pos].1 = component;
        } else {
            self.patch.push((DataComponent::CustomName, component));
        }
    }

    #[must_use]
    pub fn has_custom_name(&self) -> bool {
        self.get_data_component::<crate::data_component_impl::CustomNameImpl>()
            .is_some()
    }

    #[must_use]
    pub fn get_custom_name(&self) -> Option<&pumpkin_util::text::TextComponent> {
        self.get_data_component::<crate::data_component_impl::CustomNameImpl>()
            .map(|c| &c.name)
    }

    pub fn remove_custom_name(&mut self) {
        self.patch
            .retain(|(id, _)| *id != DataComponent::CustomName);
    }

    #[must_use]
    pub fn get_hover_name(&self) -> String {
        if let Some(custom_name) =
            self.get_data_component::<crate::data_component_impl::CustomNameImpl>()
        {
            return custom_name.name.clone().get_text();
        }
        if let Some(item_name) =
            self.get_data_component::<crate::data_component_impl::ItemNameImpl>()
        {
            return item_name.name.to_string();
        }
        self.item.registry_key.to_string()
    }

    #[must_use]
    pub fn get_repair_cost(&self) -> i32 {
        self.get_data_component::<crate::data_component_impl::RepairCostImpl>()
            .map_or(0, |value| value.cost)
    }

    pub fn set_repair_cost(&mut self, cost: i32) {
        if cost <= 0 {
            self.patch
                .retain(|(id, _)| *id != DataComponent::RepairCost);
            return;
        }
        self.set_data_component(crate::data_component_impl::RepairCostImpl { cost });
    }

    #[must_use]
    pub fn is_valid_repair_item(&self, repair_item: &ItemStack) -> bool {
        let repairable = self.get_data_component::<crate::data_component_impl::RepairableImpl>();
        repairable.is_some_and(|r| r.is_valid_repair_item(repair_item))
    }

    #[must_use]
    pub fn get_swing_animation(&self) -> SwingAnimationImpl {
        self.get_data_component::<SwingAnimationImpl>()
            .copied()
            .unwrap_or(SwingAnimationImpl::DEFAULT)
    }

    #[must_use]
    pub fn get_rarity(&self) -> Rarity {
        let base = self
            .get_data_component::<RarityImpl>()
            .map_or(Rarity::Common, |r| r.rarity);
        if !self.has_enchantments() {
            return base;
        }
        match base {
            Rarity::Common | Rarity::Uncommon => Rarity::Rare,
            Rarity::Rare => Rarity::Epic,
            Rarity::Epic => Rarity::Epic,
        }
    }

    #[must_use]
    pub fn custom_data_compound(&self) -> Option<&NbtCompound> {
        self.get_data_component::<CustomDataImpl>()
            .map(|custom_data| &custom_data.data)
    }

    pub fn set_custom_data(&mut self, namespace: &str, key: &str, value: NbtTag) {
        let mut custom_data = self
            .get_data_component::<CustomDataImpl>()
            .map_or_else(NbtCompound::new, |custom_data| custom_data.data.clone());

        let mut namespace_data = custom_data
            .child_tags
            .remove(namespace)
            .and_then(|tag| match tag {
                NbtTag::Compound(compound) => Some(compound),
                _ => None,
            })
            .unwrap_or_default();

        namespace_data.child_tags.insert(key.into(), value);
        custom_data
            .child_tags
            .insert(namespace.into(), NbtTag::Compound(namespace_data));

        self.set_custom_data_component(custom_data);
    }

    fn set_custom_data_component(&mut self, custom_data: NbtCompound) {
        let component = Some(CustomDataImpl { data: custom_data }.to_dyn());
        if let Some((_, data)) = self
            .patch
            .iter_mut()
            .find(|(id, _)| *id == DataComponent::CustomData)
        {
            *data = component;
        } else {
            self.patch.push((DataComponent::CustomData, component));
        }
    }

    pub fn get_custom_data(&self, namespace: &str, key: &str) -> Option<NbtTag> {
        self.custom_data_compound()?
            .get(namespace)?
            .extract_compound()?
            .get(key)
            .cloned()
    }

    pub fn remove_custom_data(&mut self, namespace: &str, key: &str) {
        let Some(mut custom_data) = self
            .get_data_component::<CustomDataImpl>()
            .map(|custom_data| custom_data.data.clone())
        else {
            return;
        };

        let Some(NbtTag::Compound(mut namespace_data)) = custom_data.child_tags.remove(namespace)
        else {
            return;
        };

        namespace_data.child_tags.remove(key);
        if !namespace_data.is_empty() {
            custom_data
                .child_tags
                .insert(namespace.into(), NbtTag::Compound(namespace_data));
        }

        if custom_data.is_empty() {
            self.patch
                .retain(|(id, _)| *id != DataComponent::CustomData);
        } else {
            self.set_custom_data_component(custom_data);
        }
    }

    #[must_use]
    pub fn has_custom_data(&self, namespace: &str, key: &str) -> bool {
        self.get_custom_data(namespace, key).is_some()
    }

    #[must_use]
    pub fn split(&mut self, amount: u8) -> Self {
        let min = amount.min(self.item_count);
        let stack = self.copy_with_count(min);
        self.decrement(min);
        stack
    }

    #[must_use]
    pub fn split_unless_creative(&mut self, gamemode: GameMode, amount: u8) -> Self {
        let min = amount.min(self.item_count);
        let stack = self.copy_with_count(min);
        if gamemode != GameMode::Creative {
            self.decrement(min);
        }
        stack
    }

    #[must_use]
    pub fn copy_with_count(&self, count: u8) -> Self {
        let mut stack = self.clone();
        stack.uid = ITEM_STACK_ID_GEN.next_id();
        stack.item_count = count;
        stack
    }

    pub const fn set_count(&mut self, count: u8) {
        self.item_count = count;
    }

    pub fn decrement_unless_creative(&mut self, gamemode: GameMode, amount: u8) {
        if gamemode != GameMode::Creative {
            self.item_count = self.item_count.saturating_sub(amount);
            if self.item_count == 0 {
                self.clear();
            }
        }
    }

    pub const fn decrement(&mut self, amount: u8) {
        self.item_count = self.item_count.saturating_sub(amount);
    }

    pub const fn increment(&mut self, amount: u8) {
        self.item_count = self.item_count.saturating_add(amount);
    }

    /// Completely resets the stack to air
    pub fn clear(&mut self) {
        *self = Self::EMPTY.clone();
    }

    pub fn enchant(&mut self, enchantment: &'static Enchantment, level: i32) {
        if level <= 0 {
            return;
        }
        let level = min(level, MAX_ENCHANTMENT_LEVEL);
        if let Some(data) = self.get_data_component_mut::<EnchantmentsImpl>() {
            for (enc, old_level) in data.enchantment.to_mut() {
                if *enc == enchantment {
                    *old_level = max(*old_level, level);
                    return;
                }
            }
            data.enchantment.to_mut().push((enchantment, level));
        } else {
            self.set_data_component(EnchantmentsImpl {
                enchantment: Cow::Owned(vec![(enchantment, level)]),
            });
        }
    }

    /// Vanilla `ItemStack.isSameItemSameComponents`: an empty stack reads as air, whatever id is left on it.
    #[must_use]
    pub fn are_items_and_components_equal(&self, other: &Self) -> bool {
        if self.is_empty() || other.is_empty() {
            return self.is_empty() && other.is_empty();
        }
        if self.item != other.item {
            return false;
        }

        if self.patch.len() != other.patch.len() {
            return false;
        }

        for (id, data) in &self.patch {
            let mut not_found = true;
            'out: for (other_id, other_data) in &other.patch {
                if id == other_id {
                    if let (Some(data), Some(other_data)) = (data, other_data) {
                        if !data.equal(other_data.as_ref()) {
                            return false;
                        }
                        not_found = false;
                        break 'out;
                    } else if data.is_none() && other_data.is_none() {
                        not_found = false;
                        break 'out;
                    }
                    return false;
                }
            }
            if not_found {
                return false;
            }
        }

        true
    }

    #[must_use]
    pub fn are_equal(&self, other: &Self) -> bool {
        self.item_count == other.item_count && self.are_items_and_components_equal(other)
    }

    /// Determines the mining speed for a block based on tool rules.
    /// Direct matches return immediately, tagged blocks are checked separately.
    /// If no match is found, returns the tool's default mining speed or `1.0`.
    #[must_use]
    pub fn get_speed(&self, block: &'static Block) -> f32 {
        // No tool? Use default speed
        if let Some(tool) = self.get_data_component::<ToolImpl>() {
            for rule in tool.rules.iter() {
                // Skip if speed is not set
                let Some(speed) = rule.speed else {
                    continue;
                };
                match &rule.blocks {
                    IDSet::Tag(tag) => {
                        if block.is_tagged_with(tag).unwrap_or(false) {
                            return speed;
                        }
                    }
                    IDSet::IDs(blocks) => {
                        if blocks.contains(&block) {
                            return speed;
                        }
                    }
                }
            }
            tool.default_mining_speed
        } else {
            1.0
        }
    }

    /// Determines if a tool is valid for block drops based on tool rules.
    /// Direct matches return immediately, while tagged blocks are checked separately.
    #[must_use]
    pub fn is_correct_for_drops(&self, block: &'static Block) -> bool {
        if let Some(tool) = self.get_data_component::<ToolImpl>() {
            for rule in tool.rules.iter() {
                // Skip if speed is not set
                let Some(correct) = rule.correct_for_drops else {
                    continue;
                };
                match &rule.blocks {
                    IDSet::Tag(tag) => {
                        if block.is_tagged_with(tag).unwrap_or(false) {
                            return correct;
                        }
                    }
                    IDSet::IDs(blocks) => {
                        if blocks.contains(&block) {
                            return correct;
                        }
                    }
                }
            }
        }
        false
    }

    /// Vanilla `ItemStack.CODEC`. `None` for an empty stack or a count outside `1..=99`.
    #[must_use]
    pub fn to_nbt(&self) -> Option<NbtCompound> {
        if self.is_empty() {
            return None;
        }
        if self.item_count > MAX_NBT_COUNT {
            // Vanilla: encode error logged, stack not saved.
            tracing::error!(
                "Not saving {} x{}: count outside 1..={MAX_NBT_COUNT}",
                self.item.registry_key,
                self.item_count
            );
            return None;
        }
        let mut compound = NbtCompound::new();
        compound.put_string("id", self.item.identifier().into_owned());
        compound.put_int("count", i32::from(self.item_count));

        let mut tag = NbtCompound::new();
        for (id, data) in &self.patch {
            if !id.is_persistent() {
                continue;
            }
            if let Some(data) = data {
                tag.put(id.to_name(), data.write_data());
            } else {
                let name = '!'.to_string() + id.to_name();
                tag.put(name.as_str(), NbtCompound::new());
            }
        }
        compound.put_compound("components", tag);
        Some(compound)
    }

    #[must_use]
    pub fn read_item_stack(compound: &NbtCompound) -> Option<Self> {
        // Get ID, which is a string like "minecraft:diamond_sword"
        let full_id = compound.get_string("id")?;

        // Remove the "minecraft:" prefix if present
        let registry_key = full_id.strip_prefix("minecraft:").unwrap_or(full_id);

        // Try to get item by registry key
        let item = Item::from_registry_key(registry_key)?;

        // Vanilla `ItemStack.CODEC`: `count` defaults to 1 and must be within 1..=99.
        let count = u8::try_from(compound.get_numeric_int("count").unwrap_or(1))
            .ok()
            .filter(|count| (1..=MAX_NBT_COUNT).contains(count))?;

        // Create the item stack
        let mut item_stack = Self::new(count, item);

        // Process any additional data in the components compound
        if let Some(tag) = compound.get_compound("components") {
            for (name, data) in &tag.child_tags {
                if let Some(name) = name.strip_prefix("!") {
                    let id = DataComponent::try_from_name(name)?;
                    if id.is_persistent() {
                        item_stack.patch.push((id, None));
                    }
                } else {
                    let id = DataComponent::try_from_name(name)?;
                    if id.is_persistent() {
                        item_stack.patch.push((id, Some(read_data(id, data)?)));
                    }
                }
            }
        }

        Some(item_stack)
    }

    /// Encodes a non-empty stack as vanilla `ItemStackTemplate.MAP_CODEC`.
    #[must_use]
    pub fn write_item_stack_template(&self) -> NbtTag {
        let mut compound = NbtCompound::new();
        compound.put_string("id", self.item.identifier().into_owned());
        if self.item_count != 1 {
            compound.put_int("count", i32::from(self.item_count));
        }

        let mut tag = NbtCompound::new();
        for (id, data) in &self.patch {
            if !id.is_persistent() {
                continue;
            }
            if let Some(data) = data {
                tag.put(id.to_name(), data.write_data());
            } else {
                let name = '!'.to_string() + id.to_name();
                tag.put(name.as_str(), NbtCompound::new());
            }
        }
        if !tag.child_tags.is_empty() {
            compound.put_compound("components", tag);
        }

        NbtTag::Compound(compound)
    }

    /// Decodes a non-empty stack from vanilla `ItemStackTemplate.CODEC` (compound or item string).
    #[must_use]
    pub fn read_item_stack_template(tag: &NbtTag) -> Option<Self> {
        match tag {
            NbtTag::String(full_id) => {
                let registry_key = full_id.strip_prefix("minecraft:").unwrap_or(full_id);
                let item = Item::from_registry_key(registry_key)?;
                if item == &Item::AIR {
                    return None;
                }
                Some(Self::new(1, item))
            }
            NbtTag::Compound(compound) => {
                let stack = Self::read_item_stack(compound)?;
                if stack.is_empty() || stack.item_count > 99 {
                    return None;
                }
                Some(stack)
            }
            _ => None,
        }
    }
}

impl From<&RecipeResultStruct> for ItemStack {
    fn from(value: &RecipeResultStruct) -> Self {
        Self::new(
            value.count,
            Item::from_registry_key(value.id.strip_prefix("minecraft:").unwrap_or(value.id))
                .unwrap_or(&Item::AIR),
        )
    }
}
