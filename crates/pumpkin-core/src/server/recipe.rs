use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use pumpkin_data::{
    item::Item,
    packet::CURRENT_MC_VERSION,
    recipes::{
        CookingRecipeKind, CookingRecipeType, RECIPES_COOKING, get_cooking_recipe_with_ingredient,
        get_recipe_experience,
    },
};

use pumpkin_inventory::crafting::recipe_provider::RecipeProvider;
pub use pumpkin_protocol::codec::recipe::DynamicRecipe;
use pumpkin_protocol::codec::recipe::{OwnedCookingRecipe, OwnedCookingRecipeType};
use pumpkin_protocol::java::client::play::{
    CRecipeBookAdd, CRecipeBookAddChunk, JavaRecipeInputs, MAX_RECIPE_BOOK_CHUNK_BYTES,
};
use pumpkin_util::version::JavaMinecraftVersion;

use crate::{
    entity::player::Player,
    net::{ClientPlatform, java::JavaClient},
    world::World,
};

#[derive(Clone)]
pub struct CookingRecipe {
    pub id: Cow<'static, str>,
    pub result: &'static Item,
    pub count: u8,
    pub ticks: i32,
}

const fn cooking_definition(
    recipe: &DynamicRecipe,
) -> Option<(CookingRecipeKind, &OwnedCookingRecipe)> {
    let DynamicRecipe::Cooking(recipe) = recipe else {
        return None;
    };
    Some(match recipe {
        OwnedCookingRecipeType::Blasting(recipe) => (CookingRecipeKind::Blasting, recipe),
        OwnedCookingRecipeType::Smelting(recipe) => (CookingRecipeKind::Smelting, recipe),
        OwnedCookingRecipeType::Smoking(recipe) => (CookingRecipeKind::Smoking, recipe),
        OwnedCookingRecipeType::CampfireCooking(recipe) => {
            (CookingRecipeKind::CampfireCooking, recipe)
        }
    })
}

pub fn cooking_recipe(
    world: &World,
    item: &Item,
    kind: CookingRecipeKind,
) -> Option<CookingRecipe> {
    if *item == Item::AIR {
        return None;
    }
    if let Some(server) = world.server.upgrade() {
        return server.recipe_manager.cooking_for(item, &kind);
    }
    let recipe = get_cooking_recipe_with_ingredient(item, kind)?;
    Some(CookingRecipe {
        id: Cow::Borrowed(recipe.recipe_id),
        result: Item::from_registry_key(recipe.result.id)?,
        count: recipe.result.count,
        ticks: recipe.cookingtime,
    })
}

/// Opaque identity of a particular archive registration. The pack's id or
/// namespace is not an owner token, and a fresh immutable archive view retains
/// the same token supplied by the loader.
#[derive(Clone)]
pub struct RecipeOwner(Arc<()>);

impl RecipeOwner {
    pub(crate) fn new() -> Self {
        Self(Arc::new(()))
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

pub(crate) type RecipeOwners = HashMap<String, RecipeOwner>;

/// One consistent active recipe catalog, including the actual winner's
/// ownership. Later registry updates cannot change this receipt.
pub struct RecipeOriginSnapshot {
    pub(crate) recipes: Arc<[DynamicRecipe]>,
    pub(crate) blocked_vanilla: Option<Arc<HashSet<&'static str>>>,
    owners: Option<Arc<RecipeOwners>>,
    revision: u64,
}

impl RecipeOriginSnapshot {
    #[must_use]
    pub fn owned_by(&self, key: &str, owner: &RecipeOwner) -> bool {
        self.owners
            .as_ref()
            .and_then(|owners| owners.get(key))
            .is_some_and(|actual| actual.same(owner))
    }

    #[must_use]
    pub fn recipes(&self) -> &[DynamicRecipe] {
        &self.recipes
    }

    #[must_use]
    pub fn blocked_vanilla(&self) -> Option<&HashSet<&'static str>> {
        self.blocked_vanilla.as_deref()
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }
}

type EncodedRecipeBookCache = (u64, Vec<((bool, JavaMinecraftVersion), Arc<[Bytes]>)>);

pub struct RecipeManager {
    dynamic_recipes: RwLock<Option<Arc<[DynamicRecipe]>>>,
    blocked_vanilla_recipes: RwLock<Option<Arc<HashSet<&'static str>>>>,
    recipe_owners: RwLock<Option<Arc<RecipeOwners>>>,
    has_dynamic_brewing: AtomicBool,
    has_dynamic_cooking_recipes: AtomicBool,
    has_blocked_vanilla_recipes: AtomicBool,
    revision: AtomicU64,
    java_inputs: Mutex<Option<(u64, Arc<JavaRecipeInputs>)>>,
    encoded_recipe_book_packets: Mutex<Option<EncodedRecipeBookCache>>,
}

impl Default for RecipeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RecipeManager {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            dynamic_recipes: RwLock::new(None),
            blocked_vanilla_recipes: RwLock::new(None),
            recipe_owners: RwLock::new(None),
            has_dynamic_brewing: AtomicBool::new(false),
            has_dynamic_cooking_recipes: AtomicBool::new(false),
            has_blocked_vanilla_recipes: AtomicBool::new(false),
            revision: AtomicU64::new(1),
            java_inputs: Mutex::new(None),
            encoded_recipe_book_packets: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn has_dynamic_brewing_recipes(&self) -> bool {
        self.has_dynamic_brewing.load(Ordering::Acquire)
    }

    pub(crate) fn encode_recipe_book_chunks(
        &self,
        replace: bool,
        version: JavaMinecraftVersion,
    ) -> Option<Vec<CRecipeBookAddChunk>> {
        let dynamic = self.get_dynamic_recipes_internal();
        let blocked = self.blocked_vanilla_recipes();
        match CRecipeBookAdd::new(replace, &dynamic).encode_chunks(
            version,
            blocked.as_deref(),
            MAX_RECIPE_BOOK_CHUNK_BYTES,
        ) {
            Ok(chunks) => Some(chunks),
            Err(err) => {
                tracing::warn!("Failed to encode Java recipe book chunks: {err}");
                None
            }
        }
    }

    pub(crate) fn encoded_recipe_book_packets(
        &self,
        replace: bool,
        version: JavaMinecraftVersion,
    ) -> Option<Arc<[Bytes]>> {
        let key = (replace, version);
        let revision = self.revision.load(Ordering::Acquire);
        {
            let cache = self
                .encoded_recipe_book_packets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((stamp, entries)) = cache.as_ref()
                && *stamp == revision
                && let Some((_, packets)) = entries.iter().find(|(k, _)| *k == key)
            {
                return Some(Arc::clone(packets));
            }
        }

        let chunks = self.encode_recipe_book_chunks(replace, version)?;
        let mut encoded = Vec::with_capacity(chunks.len());
        for chunk in &chunks {
            if let Ok(data) = JavaClient::serialize_packet_for_version(chunk, CURRENT_MC_VERSION) {
                encoded.push(data);
            }
        }
        let encoded: Arc<[Bytes]> = Arc::from(encoded);

        let mut cache = self
            .encoded_recipe_book_packets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current_revision = self.revision.load(Ordering::Acquire);
        if current_revision == revision {
            if cache.as_ref().is_some_and(|(stamp, _)| *stamp != revision) {
                *cache = None;
            }
            let (_, entries) = cache.get_or_insert((revision, Vec::new()));
            if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| *k == key) {
                *existing = Arc::clone(&encoded);
            } else {
                entries.push((key, Arc::clone(&encoded)));
            }
        }
        Some(encoded)
    }

    pub(crate) fn enqueue_recipe_book_chunks<'a>(
        &self,
        replace: bool,
        players: impl IntoIterator<Item = &'a Arc<Player>>,
    ) {
        for player in players {
            let ClientPlatform::Java(java_client) = player.client.as_ref() else {
                continue;
            };
            let version = java_client.version.load();
            if let Some(packets) = self.encoded_recipe_book_packets(replace, version) {
                for data in packets.iter() {
                    java_client.try_enqueue_packet(data.clone());
                }
            }
        }
    }

    pub(crate) fn java_inputs(&self) -> Option<Arc<JavaRecipeInputs>> {
        let mut cached = self
            .java_inputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let revision = self.revision.load(Ordering::Acquire);
        if let Some((stamp, inputs)) = cached.as_ref()
            && *stamp == revision
        {
            return Some(Arc::clone(inputs));
        }
        let dynamic = self.get_dynamic_recipes_internal();
        let blocked = self.blocked_vanilla_recipes();
        match JavaRecipeInputs::prepare(&dynamic, blocked.as_deref()) {
            Ok(inputs) => {
                let inputs = Arc::new(inputs);
                *cached = Some((revision, Arc::clone(&inputs)));
                Some(inputs)
            }
            Err(err) => {
                tracing::warn!("Failed to encode Java recipe inputs: {err}");
                None
            }
        }
    }

    fn cooking_for(&self, item: &Item, kind: &CookingRecipeKind) -> Option<CookingRecipe> {
        if *item == Item::AIR {
            return None;
        }
        if let Some(dynamic) = self.find_dynamic_cooking(item, kind, |_| true) {
            return Some(dynamic);
        }
        if !self.has_blocked_vanilla_recipes.load(Ordering::Acquire) {
            let recipe = get_cooking_recipe_with_ingredient(item, kind.clone())?;
            return Some(CookingRecipe {
                id: Cow::Borrowed(recipe.recipe_id),
                result: Item::from_registry_key(recipe.result.id)?,
                count: recipe.result.count,
                ticks: recipe.cookingtime,
            });
        }
        self.find_vanilla_cooking(item, kind, |_| true)
    }

    pub fn cooking_choices(
        &self,
        item: &Item,
        kind: &CookingRecipeKind,
        limit: usize,
    ) -> Vec<CookingRecipe> {
        let mut choices = Vec::new();
        let _ = self.find_cooking(item, kind, |recipe| {
            choices.push(recipe.clone());
            choices.len() >= limit
        });
        choices
    }

    pub fn preferred_cooking(
        &self,
        item: &Item,
        kind: &CookingRecipeKind,
        preferred: &str,
    ) -> Option<CookingRecipe> {
        self.find_cooking(item, kind, |recipe| recipe.id == preferred)
    }

    fn find_dynamic_cooking(
        &self,
        item: &Item,
        kind: &CookingRecipeKind,
        accept: impl FnMut(&CookingRecipe) -> bool,
    ) -> Option<CookingRecipe> {
        if !self.has_dynamic_cooking_recipes.load(Ordering::Acquire) {
            return None;
        }
        let dynamic_guard = self
            .dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        dynamic_guard
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .filter_map(cooking_definition)
            .filter_map(|(candidate_kind, recipe)| {
                if std::mem::discriminant(kind) != std::mem::discriminant(&candidate_kind)
                    || !recipe.ingredient.match_item(item)
                    || !(1..=i32::from(u16::MAX)).contains(&recipe.cooking_time)
                    || recipe.result.count == 0
                {
                    return None;
                }
                let result = Item::from_registry_key(&recipe.result.item_id)?;
                Some(CookingRecipe {
                    id: Cow::Owned(recipe.recipe_id.to_string()),
                    result,
                    count: recipe.result.count,
                    ticks: recipe.cooking_time,
                })
            })
            .find(accept)
    }

    fn find_vanilla_cooking(
        &self,
        item: &Item,
        kind: &CookingRecipeKind,
        accept: impl FnMut(&CookingRecipe) -> bool,
    ) -> Option<CookingRecipe> {
        let blocked = self
            .has_blocked_vanilla_recipes
            .load(Ordering::Acquire)
            .then(|| self.blocked_vanilla_recipes())
            .flatten();
        RECIPES_COOKING
            .iter()
            .filter_map(|recipe| {
                let ((CookingRecipeType::Blasting(recipe), CookingRecipeKind::Blasting)
                | (CookingRecipeType::Smelting(recipe), CookingRecipeKind::Smelting)
                | (CookingRecipeType::Smoking(recipe), CookingRecipeKind::Smoking)
                | (
                    CookingRecipeType::CampfireCooking(recipe),
                    CookingRecipeKind::CampfireCooking,
                )) = (recipe, kind)
                else {
                    return None;
                };
                if blocked
                    .as_ref()
                    .is_some_and(|ids| ids.contains(recipe.recipe_id))
                    || !recipe.ingredient.match_item(item)
                {
                    return None;
                }
                Some(CookingRecipe {
                    id: Cow::Borrowed(recipe.recipe_id),
                    result: Item::from_registry_key(recipe.result.id)?,
                    count: recipe.result.count,
                    ticks: recipe.cookingtime,
                })
            })
            .find(accept)
    }

    fn find_cooking(
        &self,
        item: &Item,
        kind: &CookingRecipeKind,
        mut accept: impl FnMut(&CookingRecipe) -> bool,
    ) -> Option<CookingRecipe> {
        if *item == Item::AIR {
            return None;
        }
        self.find_dynamic_cooking(item, kind, &mut accept)
            .or_else(|| self.find_vanilla_cooking(item, kind, accept))
    }

    #[must_use]
    pub fn cooking_experience(&self, id: &str) -> Option<f32> {
        if self.has_dynamic_cooking_recipes.load(Ordering::Acquire) {
            let dynamic_guard = self
                .dynamic_recipes
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(xp) = dynamic_guard
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter_map(cooking_definition)
                .find(|(_, recipe)| recipe.recipe_id.as_ref() == id)
                .map(|(_, recipe)| recipe.experience)
            {
                return Some(xp);
            }
        }
        if self.has_blocked_vanilla_recipes.load(Ordering::Acquire)
            && self
                .blocked_vanilla_recipes()
                .as_ref()
                .is_some_and(|ids| ids.contains(id))
        {
            return None;
        }
        get_recipe_experience(id)
    }

    fn empty_dynamic_recipes() -> Arc<[DynamicRecipe]> {
        static EMPTY: std::sync::OnceLock<Arc<[DynamicRecipe]>> = std::sync::OnceLock::new();
        Arc::clone(EMPTY.get_or_init(|| Arc::from([])))
    }

    pub fn add_recipe(&self, recipe: DynamicRecipe) {
        let is_brewing = matches!(recipe, DynamicRecipe::Brewing(_));
        let is_cooking = matches!(recipe, DynamicRecipe::Cooking(_));
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = recipes.as_deref().map_or_else(Vec::new, ToOwned::to_owned);
        Self::invalidate_recipe_owner(
            &mut self
                .recipe_owners
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            &recipe,
        );
        next.push(recipe);
        *recipes = Some(Arc::from(next));
        if is_brewing {
            self.has_dynamic_brewing.store(true, Ordering::Release);
        }
        if is_cooking {
            self.has_dynamic_cooking_recipes
                .store(true, Ordering::Release);
        }
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub fn add_recipes(&self, new_recipes: impl IntoIterator<Item = DynamicRecipe>) {
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut next = recipes.as_deref().map_or_else(Vec::new, ToOwned::to_owned);
        let mut owners = self
            .recipe_owners
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut added_brewing = false;
        let mut added_cooking = false;
        for recipe in new_recipes {
            if matches!(recipe, DynamicRecipe::Brewing(_)) {
                added_brewing = true;
            }
            if matches!(recipe, DynamicRecipe::Cooking(_)) {
                added_cooking = true;
            }
            Self::invalidate_recipe_owner(&mut owners, &recipe);
            next.push(recipe);
        }
        *recipes = (!next.is_empty()).then(|| Arc::from(next));
        if added_brewing {
            self.has_dynamic_brewing.store(true, Ordering::Release);
        }
        if added_cooking {
            self.has_dynamic_cooking_recipes
                .store(true, Ordering::Release);
        }
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub fn set_recipes(&self, new_recipes: Vec<DynamicRecipe>) {
        self.set_datapack_recipes(new_recipes, HashSet::new());
    }

    pub fn set_datapack_recipes(
        &self,
        new_recipes: Vec<DynamicRecipe>,
        blocked: HashSet<&'static str>,
    ) {
        self.set_datapack_recipes_with_owners(new_recipes, blocked, HashMap::new());
    }

    pub(crate) fn set_datapack_recipes_with_owners(
        &self,
        new_recipes: Vec<DynamicRecipe>,
        mut blocked: HashSet<&'static str>,
        owners: RecipeOwners,
    ) {
        blocked.shrink_to_fit();
        let has_brewing = new_recipes
            .iter()
            .any(|recipe| matches!(recipe, DynamicRecipe::Brewing(_)));
        let has_cooking = new_recipes
            .iter()
            .any(|recipe| matches!(recipe, DynamicRecipe::Cooking(_)));
        let has_blocked = !blocked.is_empty();
        let mut recipes = self
            .dynamic_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *recipes = (!new_recipes.is_empty()).then(|| Arc::from(new_recipes));
        *self
            .blocked_vanilla_recipes
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            has_blocked.then(|| Arc::new(blocked));
        *self
            .recipe_owners
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            (!owners.is_empty()).then(|| Arc::new(owners));
        self.has_dynamic_brewing
            .store(has_brewing, Ordering::Release);
        self.has_dynamic_cooking_recipes
            .store(has_cooking, Ordering::Release);
        self.has_blocked_vanilla_recipes
            .store(has_blocked, Ordering::Release);
        self.revision.fetch_add(1, Ordering::Release);
    }

    fn invalidate_recipe_owner(owners: &mut Option<Arc<RecipeOwners>>, recipe: &DynamicRecipe) {
        let (Some(map), Some(id)) = (owners.as_mut(), recipe.recipe_id()) else {
            return;
        };
        // Direct plugin additions have no archive identity. A duplicate
        // makes the prior owned key ambiguous, even if its bytes happen to match.
        // The existing book-key matcher strips one literal minecraft: prefix.
        // Consider that same alias, including a malformed prefixed mod key,
        // without making unrelated nested prefixes equivalent.
        let alias: Option<Cow<'_, str>> = match id.strip_prefix("minecraft:") {
            Some(rest) if !rest.starts_with("minecraft:") => Some(Cow::Borrowed(rest)),
            Some(_) => None,
            None => Some(Cow::Owned(format!("minecraft:{id}"))),
        };
        if !map.contains_key(id)
            && !alias
                .as_ref()
                .is_some_and(|key| map.contains_key(key.as_ref()))
        {
            return;
        }
        let map = Arc::make_mut(map);
        map.remove(id);
        if let Some(key) = alias {
            map.remove(key.as_ref());
        }
        if map.is_empty() {
            *owners = None;
        }
    }

    /// Read recipes, blocked vanilla and provenance under the same outer
    /// catalog lock. Every mutation obtains that lock first. Consumers
    /// must resolve both recipe and ownership against this one snapshot.
    #[must_use]
    pub fn recipe_origin_snapshot(&self) -> RecipeOriginSnapshot {
        let recipes = self
            .dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = RecipeOriginSnapshot {
            recipes: recipes.clone().unwrap_or_else(Self::empty_dynamic_recipes),
            blocked_vanilla: self.blocked_vanilla_recipes(),
            owners: self
                .recipe_owners
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            revision: self.revision.load(Ordering::Acquire),
        };
        drop(recipes);
        snapshot
    }

    pub fn clear(&self) {
        self.set_recipes(Vec::new());
    }

    #[must_use]
    pub fn blocked_vanilla_recipes(&self) -> Option<Arc<HashSet<&'static str>>> {
        self.blocked_vanilla_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn get_dynamic_recipes_internal(&self) -> Arc<[DynamicRecipe]> {
        self.dynamic_recipes
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(Self::empty_dynamic_recipes)
    }
}

impl RecipeProvider for RecipeManager {
    fn blocked_vanilla_recipes(&self) -> Option<Arc<HashSet<&'static str>>> {
        self.blocked_vanilla_recipes()
    }

    fn get_dynamic_recipes(&self) -> Arc<[DynamicRecipe]> {
        self.get_dynamic_recipes_internal()
    }

    fn recipe_revision(&self) -> Option<u64> {
        Some(self.revision.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_data::recipes::RecipeCategoryTypes;
    use pumpkin_protocol::codec::recipe::{
        OwnedBrewingRecipe, OwnedRecipeIngredient, OwnedRecipeResult,
    };

    #[test]
    fn cooking_fast_paths_track_dynamic_and_blocked_recipes() {
        const IRON_SMELT_ID: &str = "minecraft:iron_ingot_from_smelting_iron_ore";

        let manager = RecipeManager::new();
        assert!(!manager.has_dynamic_cooking_recipes.load(Ordering::Acquire));
        assert!(!manager.has_blocked_vanilla_recipes.load(Ordering::Acquire));

        let vanilla = manager
            .cooking_for(&Item::IRON_ORE, &CookingRecipeKind::Smelting)
            .expect("vanilla iron ore smelting recipe");
        assert_eq!(vanilla.id, IRON_SMELT_ID);
        assert_eq!(vanilla.result.id, Item::IRON_INGOT.id);
        assert_eq!(manager.cooking_experience(IRON_SMELT_ID), Some(0.7));

        manager.add_recipe(DynamicRecipe::Brewing(OwnedBrewingRecipe {
            recipe_id: Arc::from("test:brew_only"),
            input_item: Arc::from("minecraft:potion"),
            input_potion: None,
            reagent: Arc::from("minecraft:sugar"),
            output_item: Arc::from("minecraft:potion"),
            output_potion: None,
        }));
        assert!(!manager.has_dynamic_cooking_recipes.load(Ordering::Acquire));
        assert_eq!(
            manager
                .cooking_for(&Item::IRON_ORE, &CookingRecipeKind::Smelting)
                .map(|r| r.result.id),
            Some(Item::IRON_INGOT.id)
        );

        manager.add_recipe(DynamicRecipe::Cooking(OwnedCookingRecipeType::Smelting(
            OwnedCookingRecipe {
                recipe_id: Arc::from("test:custom_iron"),
                category: RecipeCategoryTypes::Misc,
                group: None,
                ingredient: OwnedRecipeIngredient::Simple(Arc::from("minecraft:iron_ore")),
                cooking_time: 40,
                experience: 2.5,
                result: OwnedRecipeResult {
                    item_id: Arc::from("minecraft:gold_ingot"),
                    count: 2,
                },
            },
        )));
        assert!(manager.has_dynamic_cooking_recipes.load(Ordering::Acquire));

        let custom = manager
            .cooking_for(&Item::IRON_ORE, &CookingRecipeKind::Smelting)
            .expect("dynamic smelting override");
        assert_eq!(custom.id, "test:custom_iron");
        assert_eq!(custom.result.id, Item::GOLD_INGOT.id);
        assert_eq!(custom.count, 2);
        assert_eq!(custom.ticks, 40);
        assert_eq!(manager.cooking_experience("test:custom_iron"), Some(2.5));
        assert_eq!(
            manager
                .cooking_for(&Item::COBBLESTONE, &CookingRecipeKind::Smelting)
                .map(|r| r.result.id),
            Some(Item::STONE.id)
        );

        manager.clear();
        assert!(!manager.has_dynamic_cooking_recipes.load(Ordering::Acquire));
        assert!(!manager.has_blocked_vanilla_recipes.load(Ordering::Acquire));
        assert_eq!(manager.cooking_experience("test:custom_iron"), None);
        assert_eq!(
            manager
                .cooking_for(&Item::IRON_ORE, &CookingRecipeKind::Smelting)
                .map(|r| r.result.id),
            Some(Item::IRON_INGOT.id)
        );

        manager.set_datapack_recipes(Vec::new(), HashSet::from([IRON_SMELT_ID]));
        assert!(manager.has_blocked_vanilla_recipes.load(Ordering::Acquire));
        assert!(
            manager
                .cooking_for(&Item::IRON_ORE, &CookingRecipeKind::Smelting)
                .is_none()
        );
        assert_eq!(manager.cooking_experience(IRON_SMELT_ID), None);
        assert_eq!(
            manager
                .cooking_for(&Item::COBBLESTONE, &CookingRecipeKind::Smelting)
                .map(|r| r.result.id),
            Some(Item::STONE.id)
        );

        manager.clear();
        assert!(!manager.has_blocked_vanilla_recipes.load(Ordering::Acquire));
        assert_eq!(
            manager
                .cooking_for(&Item::IRON_ORE, &CookingRecipeKind::Smelting)
                .map(|r| r.result.id),
            Some(Item::IRON_INGOT.id)
        );
    }
}
