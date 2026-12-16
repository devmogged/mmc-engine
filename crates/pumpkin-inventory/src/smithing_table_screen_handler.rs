use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};

use crate::crafting::{
    crafting_screen_handler::recipe_result_cycling_enabled,
    recipe_provider::{IngredientRef, RecipeProvider},
};
use crate::player::player_inventory::PlayerInventory;
use crate::screen_handler::{
    InventoryPlayer, ScreenHandler, ScreenHandlerBehaviour, ScreenProperty,
};
use crate::slot::Slot;
use crate::window_property::PropertyDelegate;

use crate::inventory::Inventory;
use crate::inventory::SimpleInventory;
use pumpkin_data::data_component_impl::{ProvidesTrimMaterialImpl, TrimImpl};
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::recipes::{
    RECIPES_SMITHING_TRANSFORM, RECIPES_SMITHING_TRIM, SmithingTransformRecipe, SmithingTrimRecipe,
};
use pumpkin_data::screen::WindowType;
use pumpkin_data::statistic::StatisticCategory;
use pumpkin_data::world::WorldEvent;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_protocol::codec::recipe::{
    DynamicRecipe, OwnedSmithingTransformRecipe, OwnedSmithingTrimRecipe,
};
use pumpkin_protocol::java::server::play::SlotActionType;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SmithingInputSlotKind {
    Template,
    Base,
    Addition,
}

#[must_use]
pub fn is_smithing_template_item(item: &Item, provider: Option<&dyn RecipeProvider>) -> bool {
    RECIPES_SMITHING_TRANSFORM
        .iter()
        .any(|r| r.template.match_item(item))
        || RECIPES_SMITHING_TRIM
            .iter()
            .any(|r| r.template.match_item(item))
        || provider.is_some_and(|p| {
            p.get_dynamic_recipes().iter().any(|d| match d {
                DynamicRecipe::SmithingTransform(r) => r.template.match_item(item),
                DynamicRecipe::SmithingTrim(r) => r.template.match_item(item),
                _ => false,
            })
        })
}

#[must_use]
pub fn is_smithing_base_item(item: &Item, provider: Option<&dyn RecipeProvider>) -> bool {
    RECIPES_SMITHING_TRANSFORM
        .iter()
        .any(|r| r.base.match_item(item))
        || RECIPES_SMITHING_TRIM
            .iter()
            .any(|r| r.base.match_item(item))
        || provider.is_some_and(|p| {
            p.get_dynamic_recipes().iter().any(|d| match d {
                DynamicRecipe::SmithingTransform(r) => r.base.match_item(item),
                DynamicRecipe::SmithingTrim(r) => r.base.match_item(item),
                _ => false,
            })
        })
}

#[must_use]
pub fn is_smithing_addition_item(item: &Item, provider: Option<&dyn RecipeProvider>) -> bool {
    RECIPES_SMITHING_TRANSFORM
        .iter()
        .any(|r| r.addition.match_item(item))
        || RECIPES_SMITHING_TRIM
            .iter()
            .any(|r| r.addition.match_item(item))
        || provider.is_some_and(|p| {
            p.get_dynamic_recipes().iter().any(|d| match d {
                DynamicRecipe::SmithingTransform(r) => r.addition.match_item(item),
                DynamicRecipe::SmithingTrim(r) => r.addition.match_item(item),
                _ => false,
            })
        })
}

#[derive(Clone, Copy)]
pub enum SmithingDefinition<'a> {
    VanillaTransform(&'a SmithingTransformRecipe),
    VanillaTrim(&'a SmithingTrimRecipe),
    Transform(&'a OwnedSmithingTransformRecipe),
    Trim(&'a OwnedSmithingTrimRecipe),
}

impl<'a> SmithingDefinition<'a> {
    #[must_use]
    pub fn id(self) -> std::borrow::Cow<'a, str> {
        use std::borrow::Cow;
        match self {
            Self::VanillaTransform(recipe) => Cow::Owned(format!("{}_smithing", recipe.result.id)),
            Self::VanillaTrim(recipe) => Cow::Owned(format!(
                "minecraft:{}_armor_trim_smithing_template_smithing_trim",
                recipe
                    .pattern
                    .strip_prefix("minecraft:")
                    .unwrap_or(recipe.pattern)
            )),
            Self::Transform(recipe) => Cow::Borrowed(&recipe.recipe_id),
            Self::Trim(recipe) => Cow::Borrowed(&recipe.recipe_id),
        }
    }

    #[must_use]
    pub const fn ingredients(self) -> [IngredientRef<'a>; 3] {
        use IngredientRef::{Dynamic, Vanilla};
        match self {
            Self::VanillaTransform(r) => {
                [Vanilla(&r.template), Vanilla(&r.base), Vanilla(&r.addition)]
            }
            Self::VanillaTrim(r) => [Vanilla(&r.template), Vanilla(&r.base), Vanilla(&r.addition)],
            Self::Transform(r) => [Dynamic(&r.template), Dynamic(&r.base), Dynamic(&r.addition)],
            Self::Trim(r) => [Dynamic(&r.template), Dynamic(&r.base), Dynamic(&r.addition)],
        }
    }

    #[must_use]
    pub const fn serializer(self) -> &'static str {
        match self {
            Self::VanillaTransform(_) | Self::Transform(_) => "minecraft:smithing_transform",
            Self::VanillaTrim(_) | Self::Trim(_) => "minecraft:smithing_trim",
        }
    }

    fn assemble(
        self,
        template: &ItemStack,
        base: &ItemStack,
        addition: &ItemStack,
    ) -> Option<ItemStack> {
        match self {
            Self::VanillaTransform(recipe) => {
                let target = Item::from_registry_key(recipe.result.id)?;
                let mut result = base.transmute_copy(target, recipe.result.count);
                for (component, value) in recipe.result.components {
                    let boxed = Some(value.clone_dyn());
                    if let Some((_, c)) = result.patch.iter_mut().find(|(id, _)| id == component) {
                        *c = boxed;
                    } else {
                        result.patch.push((*component, boxed));
                    }
                }
                Some(result)
            }
            Self::Transform(recipe) => {
                let target = Item::from_registry_key(&recipe.result.item_id)?;
                crate::crafting::crafting_screen_handler::finish_smithing(
                    &recipe.recipe_id,
                    &[template.clone(), base.clone(), addition.clone()],
                    base.transmute_copy(target, recipe.result.count),
                )
            }
            Self::VanillaTrim(recipe) => trim_result(base, addition, recipe.pattern),
            Self::Trim(recipe) => trim_result(base, addition, &recipe.pattern),
        }
    }
}

pub fn smithing_definitions(
    dynamic: &[DynamicRecipe],
) -> impl Iterator<Item = SmithingDefinition<'_>> {
    RECIPES_SMITHING_TRANSFORM
        .iter()
        .map(SmithingDefinition::VanillaTransform)
        .chain(dynamic.iter().filter_map(|entry| match entry {
            DynamicRecipe::SmithingTransform(recipe) => Some(SmithingDefinition::Transform(recipe)),
            _ => None,
        }))
        .chain(
            RECIPES_SMITHING_TRIM
                .iter()
                .map(SmithingDefinition::VanillaTrim),
        )
        .chain(dynamic.iter().filter_map(|entry| match entry {
            DynamicRecipe::SmithingTrim(recipe) => Some(SmithingDefinition::Trim(recipe)),
            _ => None,
        }))
}

pub struct SmithingChoice {
    pub id: String,
    pub serializer: &'static str,
    pub result: ItemStack,
}

fn matching_smithing(
    input: [&ItemStack; 3],
    provider: Option<&dyn RecipeProvider>,
    keep: impl Fn(&str) -> bool,
    limit: usize,
) -> Vec<SmithingChoice> {
    if input.iter().any(|stack| stack.is_empty()) {
        return Vec::new();
    }
    let dynamic = provider.map(RecipeProvider::get_dynamic_recipes);
    let blocked = provider.and_then(RecipeProvider::blocked_vanilla_recipes);
    smithing_definitions(dynamic.as_deref().unwrap_or(&[]))
        .filter_map(|definition| {
            if !definition
                .ingredients()
                .iter()
                .zip(input)
                .all(|(ingredient, stack)| ingredient.match_item(stack.item))
            {
                return None;
            }
            let id = definition.id();
            if !keep(&id)
                || (matches!(
                    definition,
                    SmithingDefinition::VanillaTransform(_) | SmithingDefinition::VanillaTrim(_)
                ) && blocked
                    .as_ref()
                    .is_some_and(|blocked| blocked.contains(id.as_ref())))
            {
                return None;
            }
            let [template, base, addition] = input;
            let result = definition
                .assemble(template, base, addition)
                .filter(|stack| !stack.is_empty())?;
            Some(SmithingChoice {
                id: id.into_owned(),
                serializer: definition.serializer(),
                result,
            })
        })
        .take(limit)
        .collect()
}

/// The first result matching the table's active recipe catalog.
#[must_use]
pub fn smithing_result(
    template: &ItemStack,
    base: &ItemStack,
    addition: &ItemStack,
    provider: Option<&dyn RecipeProvider>,
) -> Option<ItemStack> {
    matching_smithing([template, base, addition], provider, |_| true, 1)
        .pop()
        .map(|choice| choice.result)
}

fn trim_result(base: &ItemStack, addition: &ItemStack, pattern: &str) -> Option<ItemStack> {
    let provides = addition.get_data_component::<ProvidesTrimMaterialImpl>()?;
    let material = provides.material.as_ref();
    let norm_mat = material.strip_prefix("minecraft:").unwrap_or(material);
    let norm_pat = pattern.strip_prefix("minecraft:").unwrap_or(pattern);
    if let Some(trim) = base.get_data_component::<TrimImpl>() {
        let curr_mat = match &trim.material {
            NbtTag::String(s) => s.strip_prefix("minecraft:").unwrap_or(s.as_ref()),
            _ => "",
        };
        let curr_pat = match &trim.pattern {
            NbtTag::String(s) => s.strip_prefix("minecraft:").unwrap_or(s.as_ref()),
            _ => "",
        };
        if curr_mat == norm_mat && curr_pat == norm_pat {
            return None;
        }
    }

    let mut result = base.copy_with_count(1);
    result.set_data_component(TrimImpl {
        material: NbtTag::String(material.to_string().into()),
        pattern: NbtTag::String(pattern.into()),
    });

    Some(result)
}

pub struct SmithingErrorDelegate(Arc<AtomicI32>);

impl PropertyDelegate for SmithingErrorDelegate {
    fn get_property(&self, index: i32) -> i32 {
        if index == 0 {
            self.0.load(Ordering::Relaxed)
        } else {
            0
        }
    }

    fn set_property(&self, index: i32, value: i32) {
        if index == 0 {
            self.0.store(value, Ordering::Relaxed);
        }
    }

    fn get_properties_size(&self) -> i32 {
        1
    }
}

pub struct SmithingInputSlot {
    pub inventory: Arc<dyn Inventory>,
    pub index: usize,
    pub id: AtomicU8,
    pub kind: SmithingInputSlotKind,
    pub recipe_provider: Option<Arc<dyn RecipeProvider>>,
}

impl SmithingInputSlot {
    pub fn new(
        inventory: Arc<dyn Inventory>,
        index: usize,
        kind: SmithingInputSlotKind,
        recipe_provider: Option<Arc<dyn RecipeProvider>>,
    ) -> Self {
        Self {
            inventory,
            index,
            id: AtomicU8::new(0),
            kind,
            recipe_provider,
        }
    }
}

impl Slot for SmithingInputSlot {
    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.inventory.clone()
    }

    fn get_index(&self) -> usize {
        self.index
    }

    fn set_id(&self, id: usize) {
        self.id.store(id as u8, Ordering::Relaxed);
    }

    fn can_insert(&self, stack: &ItemStack) -> bool {
        let provider = self.recipe_provider.as_deref();
        match self.kind {
            SmithingInputSlotKind::Template => is_smithing_template_item(stack.item, provider),
            SmithingInputSlotKind::Base => is_smithing_base_item(stack.item, provider),
            SmithingInputSlotKind::Addition => is_smithing_addition_item(stack.item, provider),
        }
    }

    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
}

pub struct SmithingTableScreenHandler {
    behaviour: ScreenHandlerBehaviour,
    pub input_inventory: Arc<SimpleInventory>,
    pub output_inventory: Arc<SimpleInventory>,
    pub has_recipe_error: Arc<AtomicI32>,
    pub recipe_provider: Option<Arc<dyn RecipeProvider>>,
    owner: Arc<PlayerInventory>,
}

impl SmithingTableScreenHandler {
    pub fn new(
        sync_id: u8,
        player_inventory: &Arc<PlayerInventory>,
        recipe_provider: Option<Arc<dyn RecipeProvider>>,
    ) -> Self {
        let behaviour = ScreenHandlerBehaviour::new(sync_id, Some(WindowType::Smithing));
        let input_inventory = Arc::new(SimpleInventory::new(3));
        let output_inventory = Arc::new(SimpleInventory::new(1));
        let has_recipe_error = Arc::new(AtomicI32::new(0));

        let mut handler = Self {
            behaviour,
            input_inventory,
            output_inventory,
            has_recipe_error: has_recipe_error.clone(),
            recipe_provider: recipe_provider.clone(),
            owner: player_inventory.clone(),
        };

        handler.add_slot(Arc::new(SmithingInputSlot::new(
            handler.input_inventory.clone(),
            0,
            SmithingInputSlotKind::Template,
            recipe_provider.clone(),
        )));
        handler.add_slot(Arc::new(SmithingInputSlot::new(
            handler.input_inventory.clone(),
            1,
            SmithingInputSlotKind::Base,
            recipe_provider.clone(),
        )));
        handler.add_slot(Arc::new(SmithingInputSlot::new(
            handler.input_inventory.clone(),
            2,
            SmithingInputSlotKind::Addition,
            recipe_provider,
        )));
        handler.add_slot(Arc::new(SmithingOutputSlot::new(
            handler.output_inventory.clone(),
            handler.input_inventory.clone(),
            0,
        )));

        let player_inventory: Arc<dyn Inventory> = player_inventory.clone();
        handler.add_player_slots(&player_inventory);
        handler.add_property(ScreenProperty::new(
            Arc::new(SmithingErrorDelegate(has_recipe_error)),
            0,
        ));

        handler
    }

    fn can_move_into_input_slots(&self, stack: &ItemStack) -> bool {
        let provider = self.recipe_provider.as_deref();
        (is_smithing_template_item(stack.item, provider)
            && self.input_inventory.get_stack(0).is_empty())
            || (is_smithing_base_item(stack.item, provider)
                && self.input_inventory.get_stack(1).is_empty())
            || (is_smithing_addition_item(stack.item, provider)
                && self.input_inventory.get_stack(2).is_empty())
    }

    fn inputs(&self) -> [ItemStack; 3] {
        std::array::from_fn(|slot| self.input_inventory.get_stack(slot))
    }

    pub fn recipe_choices(&self, limit: usize) -> Vec<SmithingChoice> {
        let inputs = self.inputs();
        matching_smithing(
            inputs.each_ref(),
            self.recipe_provider.as_deref(),
            |_| true,
            limit,
        )
    }

    fn resolved_choice(&self, inputs: &[ItemStack; 3]) -> Option<SmithingChoice> {
        let provider = self.recipe_provider.as_deref();
        let preferred = if recipe_result_cycling_enabled() {
            self.owner
                .smithing_recipe_preference()
                .and_then(|preferred| {
                    matching_smithing(inputs.each_ref(), provider, |id| id == preferred, 1).pop()
                })
        } else {
            None
        };
        preferred.or_else(|| matching_smithing(inputs.each_ref(), provider, |_| true, 1).pop())
    }

    #[must_use]
    pub fn selected_recipe_id(&self) -> Option<String> {
        self.resolved_choice(&self.inputs()).map(|choice| choice.id)
    }

    pub fn select_recipe(&self, ordinal: usize) -> bool {
        if ordinal >= 64 {
            return false;
        }
        let Some(choice) = self.recipe_choices(ordinal + 1).into_iter().nth(ordinal) else {
            return false;
        };
        self.apply_choice(choice);
        true
    }

    /// Resolve the transferred ID against the current inputs, never a cached result index.
    pub fn select_recipe_by_id(&self, id: &str) -> bool {
        let inputs = self.inputs();
        let provider = self.recipe_provider.as_deref();
        let revision = provider.and_then(RecipeProvider::recipe_revision);
        let Some(choice) = matching_smithing(inputs.each_ref(), provider, |key| key == id, 1).pop()
        else {
            return false;
        };
        if revision != provider.and_then(RecipeProvider::recipe_revision)
            || self.inputs().iter().zip(&inputs).any(|(now, before)| {
                now.item_count != before.item_count || !now.are_items_and_components_equal(before)
            })
        {
            return false;
        }
        self.apply_choice(choice);
        true
    }

    fn apply_choice(&self, choice: SmithingChoice) {
        self.owner.set_smithing_recipe_preference(Some(choice.id));
        self.output_inventory.set_stack(0, choice.result);
        self.has_recipe_error.store(0, Ordering::Relaxed);
    }

    fn cycle_recipe(&self) -> bool {
        let mut choices = self.recipe_choices(64);
        if choices.len() < 2 {
            return false;
        }
        let preferred = self.owner.smithing_recipe_preference();
        let current = choices
            .iter()
            .position(|choice| Some(choice.id.as_str()) == preferred.as_deref())
            .unwrap_or(0);
        let next = (current + 1) % choices.len();
        self.apply_choice(choices.swap_remove(next));
        true
    }

    pub fn update_output(&self) {
        let inputs = self.inputs();
        let present = inputs.iter().all(|stack| !stack.is_empty());
        let result = self.resolved_choice(&inputs).map(|choice| choice.result);
        self.has_recipe_error
            .store(i32::from(present && result.is_none()), Ordering::Relaxed);
        self.output_inventory
            .set_stack(0, result.unwrap_or_else(|| ItemStack::EMPTY.clone()));
    }
}

impl ScreenHandler for SmithingTableScreenHandler {
    fn get_behaviour(&self) -> &ScreenHandlerBehaviour {
        &self.behaviour
    }

    fn get_behaviour_mut(&mut self) -> &mut ScreenHandlerBehaviour {
        &mut self.behaviour
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn on_slot_click(
        &mut self,
        slot_index: i32,
        button: i32,
        action_type: SlotActionType,
        player: &dyn InventoryPlayer,
    ) {
        self.update_output();
        if recipe_result_cycling_enabled()
            && slot_index == 3
            && button == 1
            && action_type == SlotActionType::Pickup
            && self
                .behaviour
                .cursor_stack
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
            && self.cycle_recipe()
        {
            self.sync_state();
            return;
        }
        self.internal_on_slot_click(slot_index, button, action_type, player);
        self.update_output();
    }

    fn quick_move(&mut self, player: &dyn InventoryPlayer, slot_index: i32) -> ItemStack {
        self.update_output();
        let Some(slot) = self.get_behaviour().slots.get(slot_index as usize).cloned() else {
            return ItemStack::EMPTY.clone();
        };
        if !slot.has_stack() || !slot.can_take_items(player) {
            return ItemStack::EMPTY.clone();
        }

        let mut stack = slot.get_cloned_stack();
        let clicked = stack.clone();
        match slot_index.cmp(&3) {
            std::cmp::Ordering::Equal => {
                if !self.insert_item(&mut stack, 4, 40, true) {
                    return ItemStack::EMPTY.clone();
                }
                slot.on_quick_move_crafted(stack.clone(), clicked.clone());
            }
            std::cmp::Ordering::Less => {
                if !self.insert_item(&mut stack, 4, 40, false) {
                    return ItemStack::EMPTY.clone();
                }
            }
            std::cmp::Ordering::Greater => {
                if self.can_move_into_input_slots(&stack) && (4..40).contains(&slot_index) {
                    if !self.insert_item(&mut stack, 0, 3, false) {
                        return ItemStack::EMPTY.clone();
                    }
                } else if (4..31).contains(&slot_index) {
                    if !self.insert_item(&mut stack, 31, 40, false) {
                        return ItemStack::EMPTY.clone();
                    }
                } else if (31..40).contains(&slot_index)
                    && !self.insert_item(&mut stack, 4, 31, false)
                {
                    return ItemStack::EMPTY.clone();
                }
            }
        }

        slot.set_stack(if stack.is_empty() {
            ItemStack::EMPTY.clone()
        } else {
            stack.clone()
        });
        slot.mark_dirty();
        self.update_output();

        if stack.item_count == clicked.item_count {
            return ItemStack::EMPTY.clone();
        }

        let mut taken = clicked.clone();
        taken.set_count(clicked.item_count - stack.item_count);
        slot.on_take_item(player, &taken);
        self.update_output();

        clicked
    }

    fn on_closed(&mut self, player: &dyn InventoryPlayer) {
        self.default_on_closed(player);
        self.drop_inventory(player, self.input_inventory.clone());
    }
}

pub struct SmithingOutputSlot {
    pub inventory: Arc<dyn Inventory>,
    pub input_inventory: Arc<dyn Inventory>,
    pub index: usize,
    pub id: AtomicU8,
}

impl SmithingOutputSlot {
    pub fn new(
        inventory: Arc<dyn Inventory>,
        input_inventory: Arc<dyn Inventory>,
        index: usize,
    ) -> Self {
        Self {
            inventory,
            input_inventory,
            index,
            id: AtomicU8::new(0),
        }
    }
}

impl Slot for SmithingOutputSlot {
    fn is_recipe_result(&self) -> bool {
        true
    }

    fn can_take_items(&self, player: &dyn InventoryPlayer) -> bool {
        let inputs: Vec<_> = (0..self.input_inventory.size())
            .map(|i| self.input_inventory.get_stack(i))
            .collect();
        player.can_take_recipe_result(&inputs, &self.get_stack())
    }

    fn get_inventory(&self) -> Arc<dyn Inventory> {
        self.inventory.clone()
    }

    fn get_index(&self) -> usize {
        self.index
    }

    fn set_id(&self, id: usize) {
        self.id.store(id as u8, Ordering::Relaxed);
    }

    fn on_take_item(&self, player: &dyn InventoryPlayer, stack: &ItemStack) {
        player.increment_stat(
            StatisticCategory::Crafted,
            stack.item.id as i32,
            stack.item_count as i32,
        );
        player.on_recipe_crafted(stack);
        self.input_inventory.remove_stack_specific(0, 1);
        self.input_inventory.remove_stack_specific(1, 1);
        self.input_inventory.remove_stack_specific(2, 1);
        player.sync_container_world_event(WorldEvent::SoundSmithingTableUsed);
        self.mark_dirty();
    }

    fn can_insert(&self, _stack: &ItemStack) -> bool {
        false
    }

    fn get_stack(&self) -> ItemStack {
        self.inventory.get_stack(self.index)
    }

    fn get_cloned_stack(&self) -> ItemStack {
        self.inventory.get_stack(self.index)
    }

    fn has_stack(&self) -> bool {
        !self.inventory.get_stack(self.index).is_empty()
    }

    fn set_stack(&self, stack: ItemStack) {
        self.inventory.set_stack(self.index, stack);
    }

    fn set_stack_prev(&self, _stack: ItemStack, _previous_stack: ItemStack) {}

    fn mark_dirty(&self) {
        self.inventory.mark_dirty();
    }
}
