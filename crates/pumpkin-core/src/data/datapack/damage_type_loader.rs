use std::collections::HashMap;
use std::fs;
use std::path::Path;

use pumpkin_data::damage::{DamageEffects, DamageScaling, DamageType, DeathMessageType};
use pumpkin_data::registry::RegistryEntryData;
use pumpkin_nbt::{Nbt, NbtCompound};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DamageScalingWrapper {
    Never,
    WhenCausedByLivingNonPlayer,
    Always,
}

impl From<DamageScalingWrapper> for DamageScaling {
    fn from(wrapper: DamageScalingWrapper) -> Self {
        match wrapper {
            DamageScalingWrapper::Never => Self::Never,
            DamageScalingWrapper::WhenCausedByLivingNonPlayer => Self::WhenCausedByLivingNonPlayer,
            DamageScalingWrapper::Always => Self::Always,
        }
    }
}

impl DamageScalingWrapper {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::WhenCausedByLivingNonPlayer => "when_caused_by_living_non_player",
            Self::Always => "always",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DamageEffectsWrapper {
    Hurt,
    Thorns,
    Drowning,
    Burning,
    Poking,
    Freezing,
}

impl From<DamageEffectsWrapper> for DamageEffects {
    fn from(wrapper: DamageEffectsWrapper) -> Self {
        match wrapper {
            DamageEffectsWrapper::Hurt => Self::Hurt,
            DamageEffectsWrapper::Thorns => Self::Thorns,
            DamageEffectsWrapper::Drowning => Self::Drowning,
            DamageEffectsWrapper::Burning => Self::Burning,
            DamageEffectsWrapper::Poking => Self::Poking,
            DamageEffectsWrapper::Freezing => Self::Freezing,
        }
    }
}

impl DamageEffectsWrapper {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Hurt => "hurt",
            Self::Thorns => "thorns",
            Self::Drowning => "drowning",
            Self::Burning => "burning",
            Self::Poking => "poking",
            Self::Freezing => "freezing",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeathMessageTypeWrapper {
    Default,
    FallVariants,
    IntentionalGameDesign,
}

impl From<DeathMessageTypeWrapper> for DeathMessageType {
    fn from(wrapper: DeathMessageTypeWrapper) -> Self {
        match wrapper {
            DeathMessageTypeWrapper::Default => Self::Default,
            DeathMessageTypeWrapper::FallVariants => Self::FallVariants,
            DeathMessageTypeWrapper::IntentionalGameDesign => Self::IntentionalGameDesign,
        }
    }
}

impl DeathMessageTypeWrapper {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::FallVariants => "fall_variants",
            Self::IntentionalGameDesign => "intentional_game_design",
        }
    }
}

/// A parsed damage type definition from a datapack JSON file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DamageTypeDefinition {
    pub message_id: String,
    pub scaling: DamageScalingWrapper,
    #[serde(default)]
    pub exhaustion: f32,
    #[serde(default)]
    pub effects: Option<DamageEffectsWrapper>,
    #[serde(default)]
    pub death_message_type: Option<DeathMessageTypeWrapper>,
}

/// A registered damage type in the runtime registry.
#[derive(Clone, Debug)]
pub struct DamageTypeEntry {
    pub id: String,
    pub numeric_id: u8,
    pub definition: DamageTypeDefinition,
    pub damage_type: DamageType,
    pub nbt_data: Box<[u8]>,
}

impl DamageTypeEntry {
    #[must_use]
    pub fn to_registry_entry(&self) -> RegistryEntryData {
        RegistryEntryData {
            entry_id: self.id.clone(),
            data: Some(self.nbt_data.clone()),
        }
    }
}

pub type DamageTypeRegistry = HashMap<String, DamageTypeEntry>;

pub(super) fn registry_id(registry: &DamageTypeRegistry, name: &str) -> Option<u16> {
    let id = if name.contains(':') {
        registry.get(name)
    } else {
        registry.get(&format!("minecraft:{name}"))
    };
    id.map(|entry| u16::from(entry.numeric_id)).or_else(|| {
        DamageType::from_name(name.strip_prefix("minecraft:").unwrap_or(name))
            .map(|damage| u16::from(damage.id))
    })
}

/// Encodes a `DamageTypeDefinition` into a `pumpkin_data::damage::DamageType`.
#[must_use]
pub fn to_damage_type(numeric_id: u8, def: &DamageTypeDefinition) -> DamageType {
    DamageType {
        death_message_type: def
            .death_message_type
            .map_or(DeathMessageType::Default, Into::into),
        exhaustion: def.exhaustion,
        effects: def.effects.map(Into::into),
        message_id: Box::leak(def.message_id.clone().into_boxed_str()),
        scaling: def.scaling.into(),
        id: numeric_id,
    }
}

/// Encodes the damage type definition into binary NBT payload.
#[must_use]
pub fn to_registry_nbt_bytes(def: &DamageTypeDefinition) -> Box<[u8]> {
    let mut nbt = NbtCompound::new();
    nbt.put_string("message_id", def.message_id.clone());
    nbt.put_string("scaling", def.scaling.as_str().to_string());
    nbt.put_double("exhaustion", f64::from(def.exhaustion));

    if let Some(effects) = def.effects {
        nbt.put_string("effects", effects.as_str().to_string());
    }

    if let Some(dmt) = def.death_message_type
        && dmt != DeathMessageTypeWrapper::Default
    {
        nbt.put_string("death_message_type", dmt.as_str().to_string());
    }

    Nbt::from(nbt).write_unnamed().to_vec().into_boxed_slice()
}

/// Encodes the damage type definition into a `RegistryEntryData` with binary NBT payload.
#[must_use]
pub fn to_registry_entry(entry_id: String, def: &DamageTypeDefinition) -> RegistryEntryData {
    RegistryEntryData {
        entry_id,
        data: Some(to_registry_nbt_bytes(def)),
    }
}

/// Loads all damage type JSON definitions from a directory into the definition registry.
pub fn load_damage_types_from_dir<S: std::hash::BuildHasher>(
    namespace: &str,
    dir: &Path,
    registry: &mut HashMap<String, DamageTypeDefinition, S>,
) -> usize {
    if !dir.is_dir() {
        return 0;
    }
    let before = registry.len();
    load_damage_types_recursive(namespace, dir, dir, registry);
    registry.len() - before
}

fn load_damage_types_recursive<S: std::hash::BuildHasher>(
    namespace: &str,
    base_dir: &Path,
    current_dir: &Path,
    registry: &mut HashMap<String, DamageTypeDefinition, S>,
) {
    let Ok(entries) = fs::read_dir(current_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if super::entry_is_dir(&entry) {
            load_damage_types_recursive(namespace, base_dir, &path, registry);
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
            let damage_type_id = format!("{namespace}:{stem_path}");

            if let Ok(content) = super::read_json_file(&path)
                && let Ok(definition) = serde_json::from_str::<DamageTypeDefinition>(&content)
            {
                registry.insert(damage_type_id, definition);
            }
        }
    }
}
