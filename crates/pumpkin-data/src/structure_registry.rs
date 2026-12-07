//! Structures and structure sets from datapacks, layered over the generated vanilla ones.
//!
//! Worldgen installs one registry before it creates generators. Until then every lookup answers
//! with vanilla data.

use std::collections::HashMap;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::structures::{Structure, StructureKeys, StructureSet};

/// The datapack view of the structure registries. Entries are leaked because generators and
/// structure starts keep `'static` references to them for the life of the server.
#[derive(Default)]
pub struct StructureRegistry {
    custom: Vec<(&'static str, &'static Structure)>,
    custom_ids: HashMap<&'static str, u16>,
    overrides: HashMap<StructureKeys, &'static Structure>,
    biomes: HashMap<StructureKeys, &'static [u16]>,
    biome_tags: HashMap<String, &'static [u16]>,
    template_layouts: HashMap<StructureKeys, TemplateLayout>,
    names: Vec<&'static str>,
    sets: Vec<&'static StructureSet>,
    set_names: Vec<&'static str>,
}

/// A fixed arrangement of templates rotated together around a chunk origin.
#[derive(serde::Deserialize)]
pub struct TemplateLayout {
    /// Absolute Y for a fixed layout, or signed offset from the sampled surface.
    pub y: i32,
    /// Optional X and Z offsets from the start chunk's northwest corner.
    pub origin: Option<[u8; 2]>,
    pub surface: Option<TemplateLayoutSurface>,
    /// Rotate each template around its local zero instead of its minimum corner.
    #[serde(default)]
    pub rotate_about_origin: bool,
    pub pieces: Vec<TemplateLayoutPiece>,
}

/// Samples the unmodified terrain at the layout origin or the chunk center.
#[derive(serde::Deserialize)]
pub struct TemplateLayoutSurface {
    #[serde(default)]
    pub require_dry: bool,
}

/// One template and its offset from the unrotated layout origin.
#[derive(serde::Deserialize)]
pub struct TemplateLayoutPiece {
    pub template: String,
    pub offset: [i32; 3],
    pub processors: Option<String>,
}

/// Adds `minecraft:` to an ID without a namespace.
#[must_use]
pub fn full_id(id: &str) -> String {
    if id.contains(':') {
        id.to_owned()
    } else {
        format!("minecraft:{id}")
    }
}

impl StructureRegistry {
    /// Starts from the vanilla structure sets and names.
    #[must_use]
    pub fn vanilla() -> Self {
        Self {
            names: StructureKeys::VANILLA_NAMES.to_vec(),
            sets: StructureSet::VANILLA.to_vec(),
            set_names: StructureSet::NAMES.to_vec(),
            ..Self::default()
        }
    }

    /// Reserves the key for a structure ID, giving IDs that vanilla lacks a custom key.
    pub fn key(&mut self, id: &str) -> Option<StructureKeys> {
        let id = full_id(id);
        if let Some(path) = id.strip_prefix("minecraft:")
            && let Some(key) = StructureKeys::vanilla(path)
        {
            return Some(key);
        }
        if let Some(&index) = self.custom_ids.get(id.as_str()) {
            return Some(StructureKeys::Custom(index));
        }
        let index = u16::try_from(self.custom.len()).ok()?;
        let id: &'static str = Box::leak(id.into_boxed_str());
        self.custom.push((id, &UNDEFINED));
        self.custom_ids.insert(id, index);
        self.names.push(id);
        Some(StructureKeys::Custom(index))
    }

    /// Defines or replaces the structure behind `key`.
    pub fn set_structure(&mut self, key: StructureKeys, structure: Structure) {
        let structure: &'static Structure = Box::leak(Box::new(structure));
        match key {
            StructureKeys::Custom(index) => {
                if let Some(entry) = self.custom.get_mut(usize::from(index)) {
                    entry.1 = structure;
                }
            }
            _ => {
                self.overrides.insert(key, structure);
            }
        }
    }

    /// Sets the biome IDs a structure may start in, resolved against the datapack biome tags.
    pub fn set_biomes(&mut self, key: StructureKeys, biomes: Vec<u16>) {
        self.biomes
            .insert(key, Box::leak(biomes.into_boxed_slice()));
    }

    /// Stores a layout for a datapack structure.
    pub fn set_template_layout(&mut self, key: StructureKeys, layout: TemplateLayout) {
        self.template_layouts.insert(key, layout);
    }

    /// Keeps the merged biome tags (`namespace:path` to biome IDs) for placement lookups.
    pub fn set_biome_tags(&mut self, tags: impl IntoIterator<Item = (String, Vec<u16>)>) {
        self.biome_tags = tags
            .into_iter()
            .map(|(name, ids)| (name, &*Box::leak(ids.into_boxed_slice())))
            .collect();
    }

    /// Defines or replaces a structure set. Vanilla sets keep their index.
    pub fn set_structure_set(&mut self, id: &str, set: StructureSet) {
        let id = full_id(id);
        let name = id.strip_prefix("minecraft:").unwrap_or(&id);
        let set: &'static StructureSet = Box::leak(Box::new(set));
        if let Some(index) = self.set_names.iter().position(|existing| *existing == name) {
            self.sets[index] = set;
        } else {
            self.set_names
                .push(Box::leak(name.to_owned().into_boxed_str()));
            self.sets.push(set);
        }
    }

    /// Custom structures that a set references but no file defines.
    #[must_use]
    pub fn undefined(&self) -> Vec<&'static str> {
        self.custom
            .iter()
            .filter(|(_, structure)| std::ptr::eq(*structure, &UNDEFINED))
            .map(|(id, _)| *id)
            .collect()
    }

    /// Checks that recursive placement checks cannot revisit a set.
    pub fn validate_exclusions(&self) -> Result<(), String> {
        let by_name: HashMap<_, _> = self
            .set_names
            .iter()
            .copied()
            .enumerate()
            .map(|(index, name)| (name, index))
            .collect();
        let mut indegree = vec![0; self.sets.len()];
        let mut dependencies = vec![Vec::new(); self.sets.len()];
        for (index, set) in self.sets.iter().enumerate() {
            let Some(zone) = &set.placement.exclusion_zone else {
                continue;
            };
            for name in zone.other_sets {
                let name = name.strip_prefix("minecraft:").unwrap_or(name);
                if let Some(&other) = by_name.get(name) {
                    dependencies[index].push(other);
                    indegree[other] += 1;
                }
            }
        }
        let mut ready: Vec<_> = indegree
            .iter()
            .enumerate()
            .filter_map(|(index, &count)| (count == 0).then_some(index))
            .collect();
        let mut visited = 0;
        while let Some(index) = ready.pop() {
            visited += 1;
            for &other in &dependencies[index] {
                indegree[other] -= 1;
                if indegree[other] == 0 {
                    ready.push(other);
                }
            }
        }
        if visited != self.sets.len() {
            return Err("cyclic structure set exclusion".to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::structures::{
        ExclusionZone, RandomSpreadStructurePlacement, StructurePlacement, StructurePlacementType,
    };

    #[test]
    fn detects_cycle_through_second_excluded_set() {
        let with_exclusions = |other_sets| StructureSet {
            placement: StructurePlacement {
                locate_offset: [0; 3],
                frequency_reduction_method: None,
                frequency: None,
                salt: 0,
                exclusion_zone: Some(ExclusionZone {
                    other_sets,
                    chunk_count: 8,
                }),
                placement_type: StructurePlacementType::RandomSpread(
                    RandomSpreadStructurePlacement {
                        spacing: 40,
                        separation: 12,
                        spread_type: None,
                    },
                ),
            },
            structures: &[],
        };
        let mut registry = StructureRegistry::vanilla();
        registry.set_structure_set(
            "test:first",
            with_exclusions(&["minecraft:villages", "test:next"]),
        );
        assert!(registry.validate_exclusions().is_ok());
        registry.set_structure_set("test:next", with_exclusions(&["test:first"]));
        assert!(registry.validate_exclusions().is_err());
    }
}

/// The placeholder behind a custom key until its structure file is read.
static UNDEFINED: Structure = Structure::UNDEFINED;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static CURRENT: RwLock<Option<&'static StructureRegistry>> = RwLock::new(None);

/// Replaces the active registry.
pub fn install(mut registry: StructureRegistry) {
    // Java's ResourceManagerRegistryLoadTask sorts the winning resource files
    // by Identifier (path, then namespace) before assigning registry indices.
    // Decoration uses this order; custom key identities stay unchanged.
    registry.names.sort_by_cached_key(|&name| {
        let (namespace, path) = name.split_once(':').unwrap_or(("minecraft", name));
        (format!("{path}.json"), namespace)
    });
    let registry: &'static StructureRegistry = Box::leak(Box::new(registry));
    *CURRENT
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(registry);
    ACTIVE.store(true, Ordering::Release);
}

fn current() -> Option<&'static StructureRegistry> {
    if !ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    *CURRENT
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Returns the configured fixed layout for this structure, if any.
#[must_use]
pub fn template_layout(key: StructureKeys) -> Option<&'static TemplateLayout> {
    current()?.template_layouts.get(&key)
}

pub(crate) fn custom_key(id: &str) -> Option<StructureKeys> {
    let registry = current()?;
    registry
        .custom_ids
        .get(full_id(id).as_str())
        .map(|&index| StructureKeys::Custom(index))
}

pub(crate) fn custom_name(index: u16) -> &'static str {
    current()
        .and_then(|registry| registry.custom.get(usize::from(index)))
        .map_or("unknown", |(id, _)| id)
}

pub(crate) fn structure(key: StructureKeys) -> Option<&'static Structure> {
    let registry = current()?;
    match key {
        StructureKeys::Custom(index) => registry
            .custom
            .get(usize::from(index))
            .map(|(_, structure)| *structure),
        _ => registry.overrides.get(&key).copied(),
    }
}

/// Biome IDs installed for a structure, when a datapack registry is active.
#[must_use]
pub fn biomes(key: StructureKeys) -> Option<&'static [u16]> {
    current()?.biomes.get(&key).copied()
}

/// A merged biome tag (`namespace:path`, `minecraft:` optional), when a datapack registry is
/// active and has the tag.
#[must_use]
pub fn biome_tag(tag: &str) -> Option<&'static [u16]> {
    current()?.biome_tags.get(full_id(tag).as_str()).copied()
}

pub(crate) fn names() -> Option<&'static [&'static str]> {
    current().map(|registry| registry.names.as_slice())
}

pub(crate) fn sets() -> Option<(&'static [&'static StructureSet], &'static [&'static str])> {
    current().map(|registry| (registry.sets.as_slice(), registry.set_names.as_slice()))
}
