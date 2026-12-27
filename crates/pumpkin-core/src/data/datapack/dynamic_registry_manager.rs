use std::collections::HashMap;
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use pumpkin_data::data_component_impl::JukeboxPlayableImpl;
use pumpkin_data::item::Item;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_data::registry::{Registry, RegistryEntryData};
use pumpkin_nbt::{
    Nbt,
    deserializer::{NbtReadHelperJava, NbtStreamReader},
    tag::NbtTag,
};
use pumpkin_util::version::JavaMinecraftVersion;

const BIOME_REGISTRY: &str = "minecraft:worldgen/biome";
const DIMENSION_TYPE_REGISTRY: &str = "minecraft:dimension_type";

/// Represents a single dynamic registry holding all its entries in canonical network order.
#[derive(Clone, Debug, Default)]
pub struct DynamicRegistry {
    pub registry_id: String,
    pub entries: Vec<RegistryEntryData>,
    pub id_to_index: HashMap<String, usize>,
}

impl DynamicRegistry {
    #[must_use]
    pub fn new(registry_id: String, mut entries: Vec<RegistryEntryData>) -> Self {
        entries.shrink_to_fit();
        let mut id_to_index = HashMap::with_capacity(entries.len());
        for (i, entry) in entries.iter().enumerate() {
            id_to_index.insert(entry.entry_id.clone(), i);
        }
        id_to_index.shrink_to_fit();
        Self {
            registry_id,
            entries,
            id_to_index,
        }
    }

    #[must_use]
    pub fn get_raw_id(&self, entry_id: &str) -> Option<u32> {
        if let Some(&idx) = self.id_to_index.get(entry_id) {
            return u32::try_from(idx).ok();
        }
        if let Some(stripped) = entry_id.strip_prefix("minecraft:") {
            if let Some(&idx) = self.id_to_index.get(stripped) {
                return u32::try_from(idx).ok();
            }
        } else if let Some(&idx) = self.id_to_index.get(&format!("minecraft:{entry_id}")) {
            return u32::try_from(idx).ok();
        }
        None
    }

    #[must_use]
    pub fn get_entry_id(&self, raw_id: u32) -> Option<&str> {
        self.entries
            .get(raw_id as usize)
            .map(|e| e.entry_id.as_str())
    }

    #[must_use]
    pub fn get_entry_data(&self, entry_id: &str) -> Option<&[u8]> {
        let idx = self.get_raw_id(entry_id)? as usize;
        self.entries.get(idx).and_then(|e| e.data.as_deref())
    }

    #[must_use]
    pub fn get_entry_data_by_raw_id(&self, raw_id: u32) -> Option<&[u8]> {
        self.entries
            .get(raw_id as usize)
            .and_then(|e| e.data.as_deref())
    }

    #[must_use]
    pub fn contains(&self, entry_id: &str) -> bool {
        if self.id_to_index.contains_key(entry_id) {
            return true;
        }
        entry_id.strip_prefix("minecraft:").map_or_else(
            || {
                self.id_to_index
                    .contains_key(&format!("minecraft:{entry_id}"))
            },
            |stripped| self.id_to_index.contains_key(stripped),
        )
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Manages all dynamic registries (vanilla base registries and datapack additions/overrides).
/// Provides fast bidirectional lookup between resource IDs and raw network IDs.
#[derive(Debug)]
pub struct DynamicRegistryManager {
    registries: RwLock<HashMap<String, Arc<DynamicRegistry>>>,
    synced_order: RwLock<Vec<String>>,
    base_registries: HashMap<String, Arc<DynamicRegistry>>,
    base_synced_order: Vec<String>,
    freeze_worldgen_registries: AtomicBool,
    revision: AtomicU64,
    /// Set on the first runtime registration, under the registry write lock.
    has_runtime_entries: AtomicBool,
    /// Set once any client received the registries. A client only gets them during
    /// configuration, so it would never learn about entries added later.
    sent_to_client: AtomicBool,
}

/// Why [`DynamicRegistryManager::register_entry`] refused an entry.
#[derive(Debug, PartialEq, Eq)]
pub enum RegisterEntryError {
    /// A client already received the registries.
    SentToClient,
    /// A new entry would get a raw ID above the limit.
    RawIdLimit,
}

impl Default for DynamicRegistryManager {
    fn default() -> Self {
        Self::new(CURRENT_MC_VERSION)
    }
}

impl DynamicRegistryManager {
    #[must_use]
    pub fn new(version: JavaMinecraftVersion) -> Self {
        let mut registries = HashMap::new();
        let mut synced_order = Vec::new();

        let base_regs = pumpkin_data::registry::Registry::get_synced(version);
        for reg in base_regs {
            let reg_id = if reg.registry_id.contains(':') {
                reg.registry_id.clone()
            } else {
                format!("minecraft:{}", reg.registry_id)
            };
            let dyn_reg = Arc::new(DynamicRegistry::new(reg_id.clone(), reg.registry_entries));
            registries.insert(reg_id.clone(), dyn_reg);
            synced_order.push(reg_id);
        }

        Self {
            base_registries: registries.clone(),
            base_synced_order: synced_order.clone(),
            freeze_worldgen_registries: AtomicBool::new(false),
            revision: AtomicU64::new(0),
            registries: RwLock::new(registries),
            synced_order: RwLock::new(synced_order),
            has_runtime_entries: AtomicBool::new(false),
            sent_to_client: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn freeze_worldgen_registries(&self) {
        self.freeze_worldgen_registries
            .store(true, Ordering::Release);
    }

    /// Merges custom datapack entries into the dynamic registries.
    /// Existing entries update in-place preserving their network ID;
    /// new entries are appended sequentially; new registries are registered.
    pub(super) fn apply_custom_registries(
        &self,
        custom_registries: HashMap<String, HashMap<String, RegistryEntryData>>,
        publish: impl FnOnce(HashMap<String, HashMap<String, RegistryEntryData>>, &[&str]),
    ) -> Result<(), RegisterEntryError> {
        let mut reg_guard = self
            .registries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.sent_to_client.load(Ordering::SeqCst)
            || self.has_runtime_entries.load(Ordering::Relaxed)
        {
            return Ok(());
        }

        let mut order_guard = self
            .synced_order
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let frozen = self
            .freeze_worldgen_registries
            .load(Ordering::Acquire)
            .then(|| {
                [
                    BIOME_REGISTRY,
                    DIMENSION_TYPE_REGISTRY,
                    "minecraft:enchantment",
                ]
                .map(|key| (key, reg_guard.get(key).cloned()))
            });
        let mut merged_registries = self.base_registries.clone();
        let mut order = self.base_synced_order.clone();

        for (raw_reg_id, custom_entries) in &custom_registries {
            let reg_id = if raw_reg_id.contains(':') {
                raw_reg_id.clone()
            } else {
                format!("minecraft:{raw_reg_id}")
            };

            if frozen.as_ref().is_some_and(|registries| {
                registries
                    .iter()
                    .any(|(id, entry)| *id == reg_id && entry.is_some())
            }) {
                continue;
            }
            if let Some(existing) = merged_registries.get_mut(&reg_id) {
                let merged = super::dynamic_registry_loader::merge_dynamic_registry_entries(
                    &existing.entries,
                    custom_entries,
                );
                *existing = Arc::new(DynamicRegistry::new(reg_id.clone(), merged));
            } else {
                let mut entries: Vec<RegistryEntryData> = custom_entries
                    .values()
                    .map(|e| RegistryEntryData {
                        entry_id: e.entry_id.clone(),
                        data: e.data.clone(),
                    })
                    .collect();
                entries.sort_by(|a, b| a.entry_id.cmp(&b.entry_id));
                let dyn_reg = Arc::new(DynamicRegistry::new(reg_id.clone(), entries));
                merged_registries.insert(reg_id.clone(), dyn_reg);
                order.push(reg_id);
            }
        }
        let mut preserved = Vec::new();
        if let Some(registries) = frozen {
            for (key, registry) in registries {
                if let Some(registry) = registry {
                    preserved.push(key);
                    merged_registries.insert(key.to_owned(), registry);
                }
            }
        }
        if let Some(biomes) = merged_registries.get("minecraft:worldgen/biome") {
            if biomes.len() > usize::from(u8::MAX) + 1 {
                return Err(RegisterEntryError::RawIdLimit);
            }
            pumpkin_world::biome::custom::replace(biomes.entries.iter().enumerate().filter_map(
                |(index, entry)| {
                    let id = u8::try_from(index).ok()?;
                    pumpkin_data::biome::Biome::from_id(id)
                        .is_none()
                        .then_some((id, entry.entry_id.as_str()))
                },
            ));
        }
        *reg_guard = merged_registries;
        *order_guard = order;
        Self::publish_jukebox_songs(&reg_guard);
        // Keep the datapack view and the wire IDs in the same transaction. A
        // rejected reload must not expose definitions clients never received.
        publish(custom_registries, &preserved);
        self.revision.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Registers or updates a single entry in a synced dynamic registry (e.g.
    /// `"minecraft:worldgen/biome"`) and returns its assigned network raw ID.
    ///
    /// Fails without changing the registry once a client received the registries, or if a new
    /// entry would get a raw ID above `max_raw_id`.
    pub fn register_entry(
        &self,
        registry_id: &str,
        entry_id: String,
        data: Box<[u8]>,
        max_raw_id: u32,
    ) -> Result<u32, RegisterEntryError> {
        let reg_id = if registry_id.contains(':') {
            registry_id.to_string()
        } else {
            format!("minecraft:{registry_id}")
        };
        let normalized_entry = if entry_id.contains(':') {
            entry_id
        } else {
            format!("minecraft:{entry_id}")
        };

        let mut reg_guard = self
            .registries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut order_guard = self
            .synced_order
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.sent_to_client.load(Ordering::SeqCst) {
            return Err(RegisterEntryError::SentToClient);
        }

        let raw_id = Self::insert_entry(
            &mut reg_guard,
            &mut order_guard,
            &reg_id,
            &normalized_entry,
            data,
            max_raw_id,
        )
        .ok_or(RegisterEntryError::RawIdLimit)?;

        if reg_id == "minecraft:worldgen/biome"
            && let Ok(id) = u8::try_from(raw_id)
        {
            pumpkin_world::biome::custom::register(id, &normalized_entry);
        }
        if reg_id == "minecraft:jukebox_song" {
            Self::publish_jukebox_songs(&reg_guard);
        }
        self.has_runtime_entries.store(true, Ordering::Relaxed);
        self.revision.fetch_add(1, Ordering::Release);
        Ok(raw_id)
    }

    fn insert_entry(
        reg_guard: &mut HashMap<String, Arc<DynamicRegistry>>,
        order_guard: &mut Vec<String>,
        reg_id: &str,
        normalized_entry: &str,
        data: Box<[u8]>,
        max_raw_id: u32,
    ) -> Option<u32> {
        let reg = reg_guard.entry(reg_id.to_string()).or_insert_with(|| {
            order_guard.push(reg_id.to_string());
            Arc::new(DynamicRegistry::new(reg_id.to_string(), Vec::new()))
        });

        if let Some(existing_id) = reg.get_raw_id(normalized_entry) {
            if existing_id > max_raw_id {
                return None;
            }
            if let Some(slot) = Arc::make_mut(reg).entries.get_mut(existing_id as usize) {
                slot.data = Some(data);
            }
            return Some(existing_id);
        }

        let new_idx = reg.entries.len();
        if u32::try_from(new_idx).map_or(true, |id| id > max_raw_id) {
            return None;
        }
        let reg = Arc::make_mut(reg);
        reg.entries.push(RegistryEntryData {
            entry_id: normalized_entry.to_string(),
            data: Some(data),
        });
        reg.id_to_index
            .insert(normalized_entry.to_string(), new_idx);
        if let Some(stripped) = normalized_entry.strip_prefix("minecraft:") {
            reg.id_to_index.insert(stripped.to_string(), new_idx);
        }
        Some(new_idx as u32)
    }

    fn publish_jukebox_songs(registries: &HashMap<String, Arc<DynamicRegistry>>) {
        let songs = registries
            .get("minecraft:jukebox_song")
            .into_iter()
            .flat_map(|registry| registry.entries.iter().enumerate())
            .filter_map(|(id, entry)| {
                let id = u32::try_from(id).ok()?;
                let key = if entry.entry_id.contains(':') {
                    entry.entry_id.clone()
                } else {
                    format!("minecraft:{}", entry.entry_id)
                };
                let song = entry.data.as_deref().and_then(|data| {
                    let nbt = Nbt::read_unnamed(&mut NbtReadHelperJava::new(NbtStreamReader(
                        &mut std::io::Cursor::new(data),
                    )))
                    .ok()?;
                    JukeboxPlayableImpl::read_data(&NbtTag::Compound(nbt.root_tag))
                });
                Some((id, key, song))
            })
            .collect();
        JukeboxPlayableImpl::replace_song_registry(songs);
    }

    fn find_registry<'a>(
        reg_guard: &'a HashMap<String, Arc<DynamicRegistry>>,
        registry_id: &str,
    ) -> Option<&'a DynamicRegistry> {
        if let Some(reg) = reg_guard.get(registry_id) {
            return Some(reg.as_ref());
        }
        registry_id
            .strip_prefix("minecraft:")
            .map_or_else(
                || reg_guard.get(&format!("minecraft:{registry_id}")),
                |stripped| reg_guard.get(stripped),
            )
            .map(Arc::as_ref)
    }

    #[must_use]
    pub fn get_raw_id(&self, registry_id: &str, entry_id: &str) -> Option<u32> {
        let reg_guard = self
            .registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let reg = Self::find_registry(&reg_guard, registry_id)?;
        reg.get_raw_id(entry_id)
    }

    #[must_use]
    pub fn get_entry_id(&self, registry_id: &str, raw_id: u32) -> Option<String> {
        let reg_guard = self
            .registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let reg = Self::find_registry(&reg_guard, registry_id)?;
        reg.get_entry_id(raw_id).map(str::to_string)
    }

    #[must_use]
    pub fn get_entry_data(&self, registry_id: &str, entry_id: &str) -> Option<Box<[u8]>> {
        let reg_guard = self
            .registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let reg = Self::find_registry(&reg_guard, registry_id)?;
        reg.get_entry_data(entry_id)
            .map(|b| b.to_vec().into_boxed_slice())
    }

    #[must_use]
    pub fn contains_entry(&self, registry_id: &str, entry_id: &str) -> bool {
        let reg_guard = self
            .registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::find_registry(&reg_guard, registry_id).is_some_and(|r| r.contains(entry_id))
    }

    #[must_use]
    pub fn get_registry_entries(&self, registry_id: &str) -> Vec<RegistryEntryData> {
        let reg_guard = self
            .registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::find_registry(&reg_guard, registry_id).map_or_else(Vec::new, |r| r.entries.clone())
    }

    #[must_use]
    pub fn get_all_entry_ids(&self, registry_id: &str) -> Vec<String> {
        let reg_guard = self
            .registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::find_registry(&reg_guard, registry_id).map_or_else(Vec::new, |r| {
            r.entries.iter().map(|e| e.entry_id.clone()).collect()
        })
    }

    /// The synced registries as sent to a client. No entries can be registered after this.
    #[must_use]
    pub fn get_synced_registries_for_client(&self, knows_core: bool) -> Vec<Registry> {
        // A registration that saw the flag unset still holds the write lock, so the snapshot
        // below waits for it and includes its entry.
        self.sent_to_client.store(true, Ordering::SeqCst);
        self.get_synced_registries_for_known_packs(knows_core)
    }

    #[must_use]
    pub fn get_synced_registries(&self) -> Vec<Registry> {
        self.get_synced_registries_for_known_packs(false)
    }

    #[must_use]
    pub fn get_synced_registries_for_known_packs(
        &self,
        client_knows_vanilla_core: bool,
    ) -> Vec<Registry> {
        // Use the same lock order as reload and runtime registration.
        let reg_guard = self
            .registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let order_guard = self
            .synced_order
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut result = Vec::with_capacity(order_guard.len());
        for id in order_guard.iter() {
            if let Some(dyn_reg) = reg_guard.get(id) {
                result.push(Registry {
                    registry_id: dyn_reg.registry_id.clone(),
                    registry_entries: dyn_reg.entries.clone(),
                });
            }
        }
        drop(reg_guard);
        drop(order_guard);
        if let Some(enchantments) = result
            .iter_mut()
            .find(|registry| registry.registry_id == "minecraft:enchantment")
        {
            for entry in &mut enchantments.registry_entries {
                omit_native_enchantment_items(entry, |id| {
                    Item::from_registry_key(id).is_some_and(|item| item.id >= Item::VANILLA_COUNT)
                });
            }
        }
        if client_knows_vanilla_core {
            for registry in &mut result {
                let Some(base_reg) = self.base_registries.get(&registry.registry_id) else {
                    continue;
                };
                for entry in &mut registry.registry_entries {
                    // Pumpkin's raw chat entry is in our base registry, not the
                    // client's minecraft:core resources. Preserve its wire payload.
                    let server_raw_chat = registry.registry_id == "minecraft:chat_type"
                        && matches!(entry.entry_id.as_str(), "raw" | "minecraft:raw");
                    if !server_raw_chat
                        && entry.data.is_some()
                        && base_reg.get_entry_data(&entry.entry_id) == entry.data.as_deref()
                    {
                        entry.data = None;
                    }
                }
            }
        }
        for registry in &mut result {
            strip_network_server_fields(&registry.registry_id, &mut registry.registry_entries);
        }
        result
    }
}

/// Returns `true` for vanilla `EnvironmentAttributes` not marked `.syncable()` in
/// `net.minecraft.world.attribute.EnvironmentAttributes` (excluded by
/// `EnvironmentAttributeMap.NETWORK_CODEC`).
fn is_server_only_environment_attribute(key: &str) -> bool {
    let bare = key.strip_prefix("minecraft:").unwrap_or(key);
    matches!(
        bare,
        "gameplay/can_start_raid"
            | "gameplay/bed_rule"
            | "gameplay/straw_bed_rule"
            | "gameplay/respawn_anchor_works"
            | "gameplay/nether_portal_spawns_piglin"
            | "gameplay/increased_fire_burnout"
            | "gameplay/eyeblossom_open"
            | "gameplay/turtle_egg_hatch_chance"
            | "gameplay/snow_golem_melts"
            | "gameplay/surface_slime_spawn_chance"
            | "gameplay/cat_waking_up_gift_chance"
            | "gameplay/bees_stay_in_hive"
            | "gameplay/monsters_burn"
            | "gameplay/can_pillager_patrol_spawn"
            | "gameplay/natural_mob_spawns"
            | "gameplay/creature_world_gen_spawn_probability"
            | "gameplay/villager_activity"
            | "gameplay/baby_villager_activity"
    )
}

/// Strips server-only fields and non-syncable `EnvironmentAttributes` from network-synced
/// `worldgen/biome`, `dimension_type`, and `timeline` entries, matching vanilla's
/// `NETWORK_CODEC` while leaving server-side registry entries untouched.
fn strip_network_server_fields(registry_id: &str, entries: &mut [RegistryEntryData]) {
    const BIOME_SERVER_ONLY_FIELDS: [&str; 4] = ["carvers", "features", "spawners", "spawn_costs"];
    const TIMELINE_REGISTRY: &str = "minecraft:timeline";

    let (strip_biome_top, attr_compound_key) = match registry_id {
        BIOME_REGISTRY => (true, "attributes"),
        DIMENSION_TYPE_REGISTRY => (false, "attributes"),
        TIMELINE_REGISTRY => (false, "tracks"),
        _ => return,
    };

    for entry in entries {
        let Some(data) = &entry.data else {
            continue;
        };
        let Ok(mut nbt) = Nbt::read_unnamed(&mut NbtReadHelperJava::new(NbtStreamReader(
            &mut std::io::Cursor::new(data.as_ref()),
        ))) else {
            continue;
        };
        let mut changed = false;
        if strip_biome_top {
            for field in BIOME_SERVER_ONLY_FIELDS {
                if nbt.root_tag.child_tags.remove(field).is_some() {
                    changed = true;
                }
            }
        }
        let mut remove_empty_attrs = false;
        if let Some(NbtTag::Compound(attrs)) = nbt.root_tag.child_tags.get_mut(attr_compound_key) {
            let before = attrs.child_tags.len();
            attrs
                .child_tags
                .retain(|k, _| !is_server_only_environment_attribute(k));
            if attrs.child_tags.len() != before {
                changed = true;
                if attrs.child_tags.is_empty() {
                    remove_empty_attrs = true;
                }
            }
        }
        if remove_empty_attrs {
            nbt.root_tag.child_tags.remove(attr_compound_key);
        }
        if changed {
            entry.data = Some(nbt.write_unnamed().to_vec().into_boxed_slice());
        }
    }
}

// Native items use vanilla carriers on the wire. Their authoritative holders stay server-side.
fn omit_native_enchantment_items(entry: &mut RegistryEntryData, is_native: impl Fn(&str) -> bool) {
    let Some(data) = &entry.data else {
        return;
    };
    let Ok(mut definition) = Nbt::read_unnamed(&mut NbtReadHelperJava::new(NbtStreamReader(
        &mut std::io::Cursor::new(data),
    ))) else {
        return;
    };
    let mut changed = false;
    for field in ["supported_items", "primary_items"] {
        let Some(tag) = definition.root_tag.child_tags.get_mut(field) else {
            continue;
        };
        match tag {
            NbtTag::String(id) if is_native(id) => {
                *tag = NbtTag::List(Vec::new());
                changed = true;
            }
            NbtTag::List(items) => {
                let len = items.len();
                items.retain(|tag| !matches!(tag, NbtTag::String(id) if is_native(id)));
                changed |= items.len() != len;
            }
            _ => {}
        }
    }
    if changed {
        entry.data = Some(definition.write_unnamed().to_vec().into_boxed_slice());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_registry_manager_initializes_with_vanilla() {
        let manager = DynamicRegistryManager::new(CURRENT_MC_VERSION);
        let synced = manager.get_synced_registries();
        assert!(synced.len() >= 30);

        // Verify painting_variant has alban at raw_id 0
        let alban_id = manager.get_raw_id("minecraft:painting_variant", "alban");
        assert_eq!(alban_id, Some(0));
        let alban_full = manager.get_raw_id("minecraft:painting_variant", "minecraft:alban");
        assert_eq!(alban_full, Some(0));

        let name = manager.get_entry_id("minecraft:painting_variant", 0);
        assert_eq!(name, Some("minecraft:alban".to_string()));

        // Verify wolf_variant has ashen at raw_id 0 and pale at raw_id 3
        let ashen_id = manager.get_raw_id("minecraft:wolf_variant", "ashen");
        assert_eq!(ashen_id, Some(0));
        let pale_id = manager.get_raw_id("minecraft:wolf_variant", "pale");
        assert_eq!(pale_id, Some(3));
    }

    #[test]
    fn register_entry_stops_at_max_raw_id_and_updates_existing() {
        let manager = DynamicRegistryManager::new(CURRENT_MC_VERSION);
        let registry = "minecraft:worldgen/biome";
        let next_id = manager.get_registry_entries(registry).len() as u32;

        let first = manager.register_entry(registry, "test:first".into(), Box::new([1]), next_id);
        assert_eq!(first, Ok(next_id));

        let over_limit =
            manager.register_entry(registry, "test:second".into(), Box::new([2]), next_id);
        assert_eq!(over_limit, Err(RegisterEntryError::RawIdLimit));
        assert_eq!(manager.get_raw_id(registry, "test:second"), None);

        let updated = manager.register_entry(registry, "test:first".into(), Box::new([3]), next_id);
        assert_eq!(updated, Ok(next_id));
        assert_eq!(
            manager.get_registry_entries(registry)[next_id as usize]
                .data
                .as_deref(),
            Some(&[3][..])
        );

        let below_existing =
            manager.register_entry(registry, "test:first".into(), Box::new([4]), next_id - 1);
        assert_eq!(below_existing, Err(RegisterEntryError::RawIdLimit));
        assert_eq!(
            manager.get_registry_entries(registry)[next_id as usize]
                .data
                .as_deref(),
            Some(&[3][..])
        );
    }

    #[test]
    fn oversized_biome_datapack_leaves_the_current_registry_intact() {
        let manager = DynamicRegistryManager::new(CURRENT_MC_VERSION);
        let registry = "minecraft:worldgen/biome";
        let initial = manager.get_registry_entries(registry).len();
        let entries = (initial..=256)
            .map(|i| {
                let entry_id = format!("test:biome_{i}");
                (
                    entry_id.clone(),
                    RegistryEntryData {
                        entry_id,
                        data: None,
                    },
                )
            })
            .collect();
        let mut published = false;
        let result =
            manager.apply_custom_registries(HashMap::from([(registry.into(), entries)]), |_, _| {
                published = true;
            });
        assert_eq!(result, Err(RegisterEntryError::RawIdLimit));
        assert!(!published);
        assert_eq!(manager.get_registry_entries(registry).len(), initial);
    }

    #[test]
    fn runtime_registration_freezes_datapack_raw_ids() {
        let manager = DynamicRegistryManager::new(CURRENT_MC_VERSION);
        let registry = "minecraft:worldgen/biome";
        let id = manager.register_entry(registry, "test:kept".into(), Box::new([1]), u32::MAX);

        let mut published = false;
        let custom = HashMap::from([(
            registry.to_string(),
            HashMap::from([(
                "test:datapack".to_string(),
                RegistryEntryData {
                    entry_id: "test:datapack".to_string(),
                    data: None,
                },
            )]),
        )]);
        assert_eq!(
            manager.apply_custom_registries(custom, |_, _| published = true),
            Ok(())
        );

        assert!(!published);
        assert!(!manager.contains_entry(registry, "test:datapack"));
        assert_eq!(manager.get_raw_id(registry, "test:kept"), id.ok());
    }

    #[test]
    fn register_entry_refuses_after_clients_got_registries() {
        let manager = DynamicRegistryManager::new(CURRENT_MC_VERSION);
        let _ = manager.get_synced_registries_for_client(false);

        let result = manager.register_entry(
            "minecraft:worldgen/biome",
            "test:late".into(),
            Box::new([1]),
            u32::MAX,
        );

        assert_eq!(result, Err(RegisterEntryError::SentToClient));
    }

    #[test]
    fn dynamic_registry_manager_applies_custom_entries() {
        let manager = DynamicRegistryManager::new(CURRENT_MC_VERSION);
        let base_count = manager
            .get_registry_entries("minecraft:painting_variant")
            .len();

        let mut custom = HashMap::new();
        let mut custom_paintings = HashMap::new();
        custom_paintings.insert(
            "custom:mona_lisa".to_string(),
            RegistryEntryData {
                entry_id: "custom:mona_lisa".to_string(),
                data: Some(vec![1, 2, 3].into_boxed_slice()),
            },
        );
        custom.insert("minecraft:painting_variant".to_string(), custom_paintings);

        assert_eq!(manager.apply_custom_registries(custom, |_, _| {}), Ok(()));

        let new_entries = manager.get_registry_entries("minecraft:painting_variant");
        assert_eq!(new_entries.len(), base_count + 1);

        let custom_id = manager.get_raw_id("minecraft:painting_variant", "custom:mona_lisa");
        assert_eq!(custom_id, Some(base_count as u32));

        let custom_name = manager.get_entry_id("minecraft:painting_variant", base_count as u32);
        assert_eq!(custom_name, Some("custom:mona_lisa".to_string()));

        let custom_data = manager.get_entry_data("minecraft:painting_variant", "custom:mona_lisa");
        assert_eq!(custom_data, Some(vec![1, 2, 3].into_boxed_slice()));
    }

    #[test]
    fn dynamic_registry_manager_creates_new_custom_registry() {
        let manager = DynamicRegistryManager::new(CURRENT_MC_VERSION);

        let mut custom = HashMap::new();
        let mut custom_magic = HashMap::new();
        custom_magic.insert(
            "custom:fire_spell".to_string(),
            RegistryEntryData {
                entry_id: "custom:fire_spell".to_string(),
                data: None,
            },
        );
        custom.insert("custom:spells".to_string(), custom_magic);

        assert_eq!(manager.apply_custom_registries(custom, |_, _| {}), Ok(()));

        let spell_id = manager.get_raw_id("custom:spells", "custom:fire_spell");
        assert_eq!(spell_id, Some(0));

        let synced = manager.get_synced_registries();
        assert!(synced.iter().any(|r| r.registry_id == "custom:spells"));
    }

    #[test]
    fn known_core_keeps_raw_chat_definition_and_registry_order() {
        let manager = DynamicRegistryManager::new(CURRENT_MC_VERSION);
        let find_chat = |registries: Vec<Registry>| {
            registries
                .into_iter()
                .find(|registry| registry.registry_id == "minecraft:chat_type")
                .expect("chat registry is synced")
                .registry_entries
        };
        let full = find_chat(manager.get_synced_registries_for_known_packs(false));
        let known = find_chat(manager.get_synced_registries_for_known_packs(true));
        assert_eq!(full.len(), known.len());
        let mut saw_raw = false;
        let mut saw_core = false;
        for (full, known) in full.iter().zip(&known) {
            assert_eq!(full.entry_id, known.entry_id);
            match full.entry_id.as_str() {
                "raw" | "minecraft:raw" => {
                    assert!(full.data.as_ref().is_some_and(|bytes| !bytes.is_empty()));
                    assert_eq!(known.data, full.data);
                    saw_raw = true;
                }
                "chat" | "minecraft:chat" => {
                    assert!(full.data.is_some());
                    assert!(known.data.is_none());
                    saw_core = true;
                }
                _ => {}
            }
        }
        assert!(saw_raw && saw_core);
    }

    #[test]
    fn known_core_keeps_raw_chat_override_without_fabricating_missing_data() {
        let manager = DynamicRegistryManager::new(CURRENT_MC_VERSION);
        let id = "minecraft:chat_type";
        let base = &manager.base_registries[id];
        let raw_id = base.get_raw_id("raw").expect("raw entry exists") as usize;
        let override_bytes = base.get_entry_data("chat").expect("chat entry exists");
        assert_ne!(base.get_entry_data("raw"), Some(override_bytes));
        for data in [Some(override_bytes.to_vec().into_boxed_slice()), None] {
            let mut entries = base.entries.clone();
            entries[raw_id].data.clone_from(&data);
            manager.registries.write().unwrap().insert(
                id.to_owned(),
                Arc::new(DynamicRegistry::new(id.to_owned(), entries)),
            );
            for knows_core in [false, true] {
                let registries = manager.get_synced_registries_for_known_packs(knows_core);
                let chat = registries.iter().find(|reg| reg.registry_id == id).unwrap();
                assert_eq!(
                    chat.registry_entries[raw_id].entry_id,
                    base.entries[raw_id].entry_id
                );
                assert_eq!(chat.registry_entries[raw_id].data, data);
            }
        }
    }

    #[test]
    fn known_core_keeps_changed_chat_and_checks_the_whole_raw_id() {
        const CHAT: &str = "minecraft:chat_type";
        let mut manager = DynamicRegistryManager::new(CURRENT_MC_VERSION);
        let base = &manager.base_registries[CHAT];
        let chat_index = base.get_raw_id("chat").expect("vanilla chat") as usize;
        let ordinary = base.entries[chat_index].data.clone().expect("chat data");
        let changed = base.get_entry_data("say_command").expect("say data");
        assert_ne!(ordinary.as_ref(), changed);
        let mut entries = base.entries.clone();
        // A synthetic baseline control with the same path but a different namespace.
        // Unlike actual datapack additions below, its bytes are known to the fixture.
        entries.push(RegistryEntryData {
            entry_id: "other:raw".to_owned(),
            data: Some(ordinary.clone()),
        });
        let changed = Some(changed.to_vec().into_boxed_slice());
        manager.base_registries.insert(
            CHAT.to_owned(),
            Arc::new(DynamicRegistry::new(CHAT.to_owned(), entries.clone())),
        );
        entries[chat_index].data.clone_from(&changed);
        // Identical bytes do not make a new resource ID part of the client pack.
        entries.push(RegistryEntryData {
            entry_id: "added:raw".to_owned(),
            data: Some(ordinary.clone()),
        });
        manager.registries.get_mut().unwrap().insert(
            CHAT.to_owned(),
            Arc::new(DynamicRegistry::new(CHAT.to_owned(), entries)),
        );
        for knows_core in [false, true] {
            let registries = manager.get_synced_registries_for_known_packs(knows_core);
            let wire = registries
                .iter()
                .find(|reg| reg.registry_id == CHAT)
                .unwrap();
            let data = |id: &str| {
                wire.registry_entries
                    .iter()
                    .find(|entry| entry.entry_id == id)
                    .expect("entry retained")
                    .data
                    .as_deref()
            };
            assert_eq!(wire.registry_entries[chat_index].data, changed);
            assert_eq!(
                data("other:raw"),
                (!knows_core).then_some(ordinary.as_ref())
            );
            assert_eq!(data("added:raw"), Some(ordinary.as_ref()));
        }
    }
}
