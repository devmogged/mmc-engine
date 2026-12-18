use std::collections::HashMap;
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, Ordering},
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
            registries: RwLock::new(registries),
            synced_order: RwLock::new(synced_order),
        }
    }

    pub fn freeze_worldgen_registries(&self) {
        self.freeze_worldgen_registries
            .store(true, Ordering::Release);
    }

    /// Merges custom datapack entries into the dynamic registries.
    /// Existing entries update in-place preserving their network ID;
    /// new entries are appended sequentially; new registries are registered.
    pub fn apply_custom_registries<S1: std::hash::BuildHasher, S2: std::hash::BuildHasher>(
        &self,
        custom_registries: &HashMap<String, HashMap<String, RegistryEntryData, S1>, S2>,
    ) {
        let mut reg_guard = self
            .registries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        (*reg_guard).clone_from(&self.base_registries);
        (*order_guard).clone_from(&self.base_synced_order);

        for (raw_reg_id, custom_entries) in custom_registries {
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
            if let Some(existing) = reg_guard.get_mut(&reg_id) {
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
                reg_guard.insert(reg_id.clone(), dyn_reg);
                order_guard.push(reg_id);
            }
        }
        if let Some(registries) = frozen {
            for (key, registry) in registries {
                if let Some(registry) = registry {
                    reg_guard.insert(key.to_owned(), registry);
                }
            }
        }
        Self::publish_jukebox_songs(&reg_guard);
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

    #[must_use]
    pub fn get_synced_registries(&self) -> Vec<Registry> {
        self.get_synced_registries_for_known_packs(false)
    }

    #[must_use]
    pub fn get_synced_registries_for_known_packs(
        &self,
        client_knows_vanilla_core: bool,
    ) -> Vec<Registry> {
        let order_guard = self
            .synced_order
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let reg_guard = self
            .registries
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
                    // The generated base includes Pumpkin's synthetic raw chat type.
                    // Unlike real vanilla entries, the client's core pack cannot resolve it.
                    let synthetic_raw_chat = registry.registry_id == "minecraft:chat_type"
                        && matches!(entry.entry_id.as_str(), "minecraft:raw" | "raw");
                    if !synthetic_raw_chat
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
    fn known_core_omits_vanilla_but_not_synthetic_or_modified_chat() {
        const ID: &str = "minecraft:chat_type";
        fn entry(id: &str, bytes: &[u8]) -> RegistryEntryData {
            RegistryEntryData {
                entry_id: id.to_owned(),
                data: Some(bytes.to_vec().into_boxed_slice()),
            }
        }

        // This isolates the manager's payload selection; no client is simulated.
        let unchanged = [10, 0];
        let modified = [10, 1, 0, 1, b'x', 1, 0];
        for raw_id in ["raw", "minecraft:raw"] {
            let base_entries = vec![
                entry("minecraft:chat", &unchanged),
                entry(raw_id, &unchanged),
                entry("minecraft:say_command", &unchanged),
                entry("other:raw", &unchanged),
            ];
            let mut current_entries = base_entries.clone();
            current_entries[2] = entry("minecraft:say_command", &modified);
            let order = vec![ID.to_owned()];
            let manager = DynamicRegistryManager {
                registries: RwLock::new(HashMap::from([(
                    ID.to_owned(),
                    Arc::new(DynamicRegistry::new(ID.to_owned(), current_entries)),
                )])),
                synced_order: RwLock::new(order.clone()),
                base_registries: HashMap::from([(
                    ID.to_owned(),
                    Arc::new(DynamicRegistry::new(ID.to_owned(), base_entries)),
                )]),
                base_synced_order: order,
                freeze_worldgen_registries: AtomicBool::new(false),
            };
            for known_core in [true, false] {
                let result = manager.get_synced_registries_for_known_packs(known_core);
                let entries = &result[0].registry_entries;
                assert_eq!(
                    entries[0].data.as_deref(),
                    (!known_core).then_some(&unchanged[..])
                );
                assert_eq!(entries[1].entry_id, raw_id);
                assert_eq!(entries[1].data.as_deref(), Some(&unchanged[..]));
                assert_eq!(entries[2].data.as_deref(), Some(&modified[..]));
                assert_eq!(
                    entries[3].data.as_deref(),
                    (!known_core).then_some(&unchanged[..])
                );
            }
        }
    }
}
