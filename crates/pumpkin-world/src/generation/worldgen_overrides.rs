use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::{Path, PathBuf},
};

use pumpkin_data::{
    Block, BlockState,
    biome::{Biome, Parameter, ParameterPoint},
    carver::CarverConfig,
    chunk::DoublePerlinNoiseParameters,
    dimension::Dimension,
    material_rule::{MaterialRule, VANILLA_MATERIAL_CONDITIONS, VANILLA_MATERIAL_RULES},
    noise_router::{BaseNoiseRouters, VANILLA_DENSITY_JSON},
    noise_settings::{GenerationShapeConfig, NoiseSettings, VANILLA_SETTINGS_JSON},
    placed_feature::PlacedFeature,
    registry::RegistryEntryData,
};
use pumpkin_worldgen_model::{
    carver::CarverJson,
    material::{MaterialRegistry, resolve_rule},
    noise_parameter::NoiseParameterJson,
    noise_router::parse_noise_router,
    noise_settings::{
        BlockStateCodecStruct, NoiseSettingsFileStruct, NoiseSettingsStruct, ParameterStruct,
    },
    structure::{HolderSetJson, generation_step},
};
use serde_json::Value;

#[path = "worldgen_dimensions.rs"]
mod dimensions;

use super::{worldgen_feature::FeatureFiles, worldgen_placement::BlockTags};

/// Worldgen settings selected once when the level opens.
pub struct RuntimeNoiseSettings {
    pub(crate) settings: &'static NoiseSettings,
    pub(crate) router: BaseNoiseRouters,
    pub(crate) surface_rule: Option<&'static MaterialRule>,
}

/// A worldgen JSON source: either an on-disk file or in-memory bytes from a virtual datapack.
pub(super) enum WorldgenSource {
    Path(PathBuf),
    Bytes(String, Vec<u8>),
}

/// Merged worldgen resources from enabled datapacks in priority order.
#[derive(Default)]
pub struct WorldgenOverrides {
    dimensions: BTreeMap<String, WorldgenSource>,
    dimension_types: BTreeMap<String, WorldgenSource>,
    dimension_type_ids: BTreeMap<String, i32>,
    biomes: BTreeMap<String, WorldgenSource>,
    biome_modifiers: BTreeMap<String, WorldgenSource>,
    carvers: BTreeMap<String, WorldgenSource>,
    configured_features: BTreeMap<String, WorldgenSource>,
    placed_features: BTreeMap<String, WorldgenSource>,
    state_providers: BTreeMap<String, WorldgenSource>,
    structures: BTreeMap<String, WorldgenSource>,
    structure_sets: BTreeMap<String, WorldgenSource>,
    biome_tags: BTreeMap<String, Vec<u16>>,
    block_tags: BlockTags,
    settings: BTreeMap<String, WorldgenSource>,
    densities: BTreeMap<String, WorldgenSource>,
    noises: BTreeMap<String, WorldgenSource>,
    material_rules: BTreeMap<String, WorldgenSource>,
    material_conditions: BTreeMap<String, WorldgenSource>,
}

impl WorldgenOverrides {
    /// Indexes the enabled packs. Later packs replace earlier files with the same ID.
    #[must_use]
    pub fn from_packs<'a>(packs: impl IntoIterator<Item = &'a Path>) -> Self {
        let mut overrides = Self::default();
        for pack in packs {
            overrides.add_pack_dir(pack);
        }
        overrides
    }

    /// Indexes one on-disk datapack directory in priority order.
    pub fn add_pack_dir(&mut self, pack: &Path) {
        let Ok(namespaces) = std::fs::read_dir(pack.join("data")) else {
            return;
        };
        for namespace in namespaces.flatten() {
            let name = namespace.file_name();
            let Some(name) = name.to_str() else { continue };
            let worldgen = namespace.path().join("worldgen");
            let prefix = format!("{name}:");
            index_json(
                &namespace.path().join("dimension"),
                &prefix,
                &mut self.dimensions,
            );
            index_json(
                &namespace.path().join("dimension_type"),
                &prefix,
                &mut self.dimension_types,
            );
            index_json(
                &namespace.path().join("neoforge/biome_modifier"),
                &prefix,
                &mut self.biome_modifiers,
            );
            for (kind, registry) in [
                ("biome", &mut self.biomes),
                ("carver", &mut self.carvers),
                ("feature", &mut self.configured_features),
                ("placed_feature", &mut self.placed_features),
                ("block_state_provider", &mut self.state_providers),
                ("structure", &mut self.structures),
                ("structure_set", &mut self.structure_sets),
                ("noise_settings", &mut self.settings),
                ("density_function", &mut self.densities),
                ("noise", &mut self.noises),
                ("material_rule", &mut self.material_rules),
                ("material_condition", &mut self.material_conditions),
            ] {
                index_json(&worldgen.join(kind), &prefix, registry);
            }
        }
    }

    /// Returns whether a pack-relative path (using `/` separators) is consumed by worldgen overrides.
    #[must_use]
    pub fn is_worldgen_path(rel_path: &str) -> bool {
        parse_worldgen_rel_path(rel_path).is_some()
    }

    /// Indexes virtual/archive-backed worldgen JSON files in priority order.
    pub fn add_virtual_files(&mut self, files: impl IntoIterator<Item = (String, Vec<u8>)>) {
        for (rel_path, bytes) in files {
            let Some((kind, id)) = parse_worldgen_rel_path(&rel_path) else {
                continue;
            };
            let source = WorldgenSource::Bytes(rel_path, bytes);
            let target = match kind {
                WorldgenKind::Dimension => &mut self.dimensions,
                WorldgenKind::DimensionType => &mut self.dimension_types,
                WorldgenKind::BiomeModifier => &mut self.biome_modifiers,
                WorldgenKind::Biome => &mut self.biomes,
                WorldgenKind::Carver => &mut self.carvers,
                WorldgenKind::Feature => &mut self.configured_features,
                WorldgenKind::PlacedFeature => &mut self.placed_features,
                WorldgenKind::StateProvider => &mut self.state_providers,
                WorldgenKind::Structure => &mut self.structures,
                WorldgenKind::StructureSet => &mut self.structure_sets,
                WorldgenKind::NoiseSettings => &mut self.settings,
                WorldgenKind::DensityFunction => &mut self.densities,
                WorldgenKind::Noise => &mut self.noises,
                WorldgenKind::MaterialRule => &mut self.material_rules,
                WorldgenKind::MaterialCondition => &mut self.material_conditions,
            };
            target.insert(id, source);
        }
    }

    #[must_use]
    pub fn has_biome_generation_overrides(&self) -> bool {
        !self.biomes.is_empty()
            || !self.biome_modifiers.is_empty()
            || !self.carvers.is_empty()
            || !self.configured_features.is_empty()
            || !self.placed_features.is_empty()
    }

    /// Saves the merged tags at the biome IDs installed for this world generation run.
    pub fn set_biome_tags(&mut self, tags: BTreeMap<String, Vec<u16>>) {
        self.biome_tags = tags;
    }

    /// Keeps the resolved block tag membership used to compile generation rules.
    pub fn set_block_tags(&mut self, tags: BTreeMap<String, Vec<u16>>) {
        use super::feature::features::tree::trunk::{
            PRESERVED_TREE_SOIL_TAG, install_preserved_soils,
        };

        self.block_tags = tags
            .into_iter()
            .map(|(name, ids)| {
                let key: &'static str = Box::leak(name.clone().into_boxed_str());
                let ids: &'static [u16] = Box::leak(ids.into_boxed_slice());
                let tag: pumpkin_data::tag::Tag =
                    (pumpkin_data::tag::PackedStrSlice::EMPTY, ids, key);
                (name, tag)
            })
            .collect();
        if let Some(&(_, ids, _)) = self.block_tags.get(PRESERVED_TREE_SOIL_TAG)
            && !ids.is_empty()
        {
            install_preserved_soils(ids);
        }
    }

    /// Installs biome definitions at the same IDs as the server's synced registry.
    /// Installs the datapack structures and structure sets over the vanilla ones, with every
    /// structure's biomes resolved against the merged biome tags. Call after
    /// [`Self::set_biome_tags`] and before creating generators.
    pub fn install_structures(&self) -> Result<(), String> {
        use pumpkin_data::structures::{Structure, StructureKeys};
        use pumpkin_worldgen_model::structure::{StructureSetStruct, StructureStruct};

        let mut registry = pumpkin_data::structure_registry::StructureRegistry::vanilla();
        let biome_ids = |biomes: &HolderSetJson| -> Result<Vec<u16>, String> {
            let mut ids = Vec::new();
            for entry in biomes.entries() {
                if let Some(tag) = entry.strip_prefix('#') {
                    let tag = pumpkin_data::structure_registry::full_id(tag);
                    match self.biome_tags.get(&tag) {
                        Some(members) => ids.extend_from_slice(members),
                        None => ids.extend_from_slice(
                            pumpkin_data::tag::get_tag_ids(
                                pumpkin_data::tag::RegistryKey::WorldgenBiome,
                                &tag,
                            )
                            .ok_or_else(|| format!("unknown biome tag {tag}"))?,
                        ),
                    }
                } else {
                    let biome =
                        Biome::from_name(entry).ok_or_else(|| format!("unknown biome {entry}"))?;
                    ids.push(u16::from(biome.id));
                }
            }
            ids.sort_unstable();
            ids.dedup();
            Ok(ids)
        };

        // Vanilla structures keep their tags, whose members datapacks may have changed.
        for &name in StructureKeys::VANILLA_NAMES {
            let Some(key) = registry.key(name) else {
                continue;
            };
            let biomes = HolderSetJson::One(Structure::vanilla(&key).biomes.to_owned());
            registry.set_biomes(key, biome_ids(&biomes)?);
        }
        for (id, path) in &self.structures {
            use crate::generation::structure::structures::template_layout;

            let json = read_json(path)?;
            let layout = (json.get("type").and_then(serde_json::Value::as_str)
                == Some(template_layout::TYPE_ID))
            .then(|| template_layout::parse(&json))
            .transpose()
            .map_err(|error| format!("structure {id}: {error}"))?;
            let structure: StructureStruct =
                serde_json::from_value(json).map_err(|error| format!("structure {id}: {error}"))?;
            let key = registry
                .key(id)
                .ok_or_else(|| format!("structure {id}: too many structures"))?;
            if let Some(layout) = layout {
                if !matches!(key, StructureKeys::Custom(_)) {
                    return Err(format!(
                        "structure {id}: layouts require a new structure ID"
                    ));
                }
                registry.set_template_layout(key, layout);
            }
            registry.set_biomes(
                key,
                biome_ids(&structure.biomes).map_err(|error| format!("structure {id}: {error}"))?,
            );
            registry.set_structure(
                key,
                structure
                    .build()
                    .map_err(|error| format!("structure {id}: {error}"))?,
            );
        }
        for (id, path) in &self.structure_sets {
            let set: StructureSetStruct = serde_json::from_value(read_json(path)?)
                .map_err(|error| format!("structure set {id}: {error}"))?;
            let set = set
                .build(|structure| registry.key(structure))
                .map_err(|error| format!("structure set {id}: {error}"))?;
            registry.set_structure_set(id, set);
        }
        let undefined = registry.undefined();
        if !undefined.is_empty() {
            return Err(format!(
                "structure sets name undefined structures: {undefined:?}"
            ));
        }
        registry.validate_exclusions()?;
        registry.set_biome_tags(self.biome_tags.clone());
        pumpkin_data::structure_registry::install(registry);
        Ok(())
    }

    fn feature_additions(
        &self,
        registry: &[RegistryEntryData],
        feature: &mut impl FnMut(&str) -> Option<PlacedFeature>,
    ) -> BTreeMap<u8, BTreeMap<usize, Vec<PlacedFeature>>> {
        #[derive(serde::Deserialize)]
        #[serde(tag = "type")]
        enum Modifier {
            #[serde(rename = "neoforge:add_features")]
            AddFeatures {
                biomes: HolderSetJson,
                features: HolderSetJson,
                step: String,
            },
            #[serde(other)]
            Unsupported,
        }

        let mut additions = BTreeMap::<_, BTreeMap<_, Vec<_>>>::new();
        for (name, path) in &self.biome_modifiers {
            let modifier = read_json(path)
                .and_then(|json| serde_json::from_value(json).map_err(|error| error.to_string()));
            let (biomes, features, step) = match modifier {
                Ok(Modifier::AddFeatures {
                    biomes,
                    features,
                    step,
                }) => match generation_step(&step) {
                    Ok(step) => (biomes, features, step.ordinal()),
                    Err(error) => {
                        tracing::warn!("Skipping biome modifier {name}: {error}");
                        continue;
                    }
                },
                Ok(Modifier::Unsupported) => continue,
                Err(error) => {
                    tracing::warn!("Skipping biome modifier {name}: {error}");
                    continue;
                }
            };
            let features = features
                .entries()
                .into_iter()
                .filter_map(&mut *feature)
                .collect::<Vec<_>>();
            if features.is_empty() {
                continue;
            }
            let mut ids = BTreeSet::new();
            for entry in biomes.entries() {
                if let Some(tag) = entry.strip_prefix('#') {
                    let tag = resource_id(tag);
                    let members = self
                        .biome_tags
                        .get(tag.as_ref())
                        .map(Vec::as_slice)
                        .or_else(|| {
                            pumpkin_data::tag::get_tag_ids(
                                pumpkin_data::tag::RegistryKey::WorldgenBiome,
                                &tag,
                            )
                        });
                    ids.extend(
                        members
                            .unwrap_or_default()
                            .iter()
                            .filter_map(|id| u8::try_from(*id).ok()),
                    );
                } else {
                    let key = resource_id(entry);
                    if let Some(id) = registry
                        .iter()
                        .position(|biome| resource_id(&biome.entry_id) == key)
                    {
                        ids.insert(id as u8);
                    }
                }
            }
            for id in ids {
                additions
                    .entry(id)
                    .or_default()
                    .entry(step)
                    .or_default()
                    .extend_from_slice(&features);
            }
        }
        additions
    }

    pub fn install_biomes(&self, registry: &[RegistryEntryData]) -> Result<(), String> {
        if registry.len() > usize::from(u8::MAX) + 1 {
            return Err(format!(
                "{} biome entries exceed the engine's 256-entry limit",
                registry.len()
            ));
        }

        let carvers = self.build_carvers();
        let features = FeatureFiles {
            configured: &self.configured_features,
            placed: &self.placed_features,
            providers: &self.state_providers,
            block_tags: &self.block_tags,
        }
        .build();
        let mut unknown_features = BTreeSet::new();
        let mut feature = |name: &str| {
            let id = features.id(name).or_else(|| PlacedFeature::from_name(name));
            if id.is_none() && unknown_features.insert(name.to_owned()) {
                tracing::warn!("Skipping unknown placed feature {name}");
            }
            id
        };
        let mut unknown = BTreeSet::new();
        let mut carver = |name: &str| {
            let id = resource_id(name);
            if let Some(&loaded) = carvers.get(id.as_ref()) {
                return loaded;
            }
            let built_in = CarverConfig::from_name(&id);
            if built_in.is_none() && unknown.insert(id.into_owned()) {
                tracing::warn!("Skipping unknown carver {name}");
            }
            built_in
        };
        let additions = self.feature_additions(registry, &mut feature);
        let mut custom = Vec::with_capacity(self.biomes.len().max(additions.len()));
        for (id, entry) in registry.iter().enumerate() {
            let key = resource_id(&entry.entry_id);
            let vanilla = Biome::vanilla_from_id(id as u8);
            if let Some(vanilla) = vanilla
                && key != resource_id(vanilla.registry_id)
            {
                return Err(format!(
                    "biome sync ID {id} is {key}, expected {}",
                    vanilla.registry_id
                ));
            }

            let additional_features = additions.get(&(id as u8));
            let mut biome = if let Some(path) = self.biomes.get(key.as_ref()) {
                let name = vanilla.map_or(key.as_ref(), |biome| biome.registry_id);
                match read_json(path).and_then(|json| {
                    crate::biome::registry::build_biome(
                        id as u8,
                        name,
                        json,
                        &mut carver,
                        &mut feature,
                    )
                }) {
                    Ok(biome) => biome,
                    Err(error) => {
                        tracing::warn!("Skipping biome {key}: {error}");
                        continue;
                    }
                }
            } else {
                let Some(vanilla) = vanilla else { continue };
                let replace_carvers = vanilla
                    .carvers
                    .iter()
                    .any(|config| carvers.contains_key(config.registry_id));
                if !replace_carvers && additional_features.is_none() {
                    continue;
                }
                let mut biome = vanilla.clone();
                if replace_carvers {
                    biome.carvers = Box::leak(
                        vanilla
                            .carvers
                            .iter()
                            .filter_map(|config| carver(config.registry_id))
                            .collect::<Vec<_>>()
                            .into_boxed_slice(),
                    );
                }
                biome
            };
            if let Some(additional_features) = additional_features {
                append_biome_features(&mut biome, additional_features);
            }
            custom.push(biome);
        }

        if Biome::install_runtime_biomes(registry.len(), custom) {
            features.install()
        } else {
            Err("could not install synchronized biome IDs".into())
        }
    }

    fn build_carvers(&self) -> BTreeMap<String, Option<&'static CarverConfig>> {
        self.carvers
            .iter()
            .map(|(id, path)| {
                let config = match read_json(path).and_then(CarverJson::parse) {
                    Ok(carver) => Some(&*Box::leak(Box::new(
                        carver.build(Box::leak(id.clone().into_boxed_str())),
                    ))),
                    Err(error) => {
                        tracing::warn!("Skipping carver {id}: {error}");
                        None
                    }
                };
                (id.clone(), config)
            })
            .collect()
    }

    pub(crate) fn dimension_type_id(&self, name: &str) -> Option<i32> {
        self.dimension_type_ids.get(name).copied()
    }

    pub(crate) fn dimension(&self, id: &str) -> Option<crate::world_info::Dimension> {
        let path = self.dimensions.get(resource_id(id).as_ref())?;
        match read_json(path)
            .and_then(|json| serde_json::from_value(json).map_err(|error| error.to_string()))
        {
            Ok(dimension) => Some(dimension),
            Err(error) => {
                tracing::warn!("Skipping dimension {id}: {error}");
                None
            }
        }
    }

    pub(crate) fn settings(
        &self,
        name: Option<&str>,
        dimension: &Dimension,
    ) -> Option<RuntimeNoiseSettings> {
        let name = resource_id(name.unwrap_or_else(|| default_settings_id(dimension)));
        if !self.settings.contains_key(name.as_ref())
            && self.densities.is_empty()
            && self.noises.is_empty()
            && self.material_rules.is_empty()
            && self.material_conditions.is_empty()
        {
            return None;
        }
        match self.build(&name) {
            Ok(settings) => Some(settings),
            Err(error) => {
                tracing::warn!("Skipping worldgen settings {name}: {error}");
                None
            }
        }
    }

    pub(super) fn build(&self, name: &str) -> Result<RuntimeNoiseSettings, String> {
        let settings = if let Some(path) = self.settings.get(name) {
            read_json(path)?
        } else {
            let json = VANILLA_SETTINGS_JSON
                .iter()
                .find_map(|&(id, json)| (id == name).then_some(json))
                .ok_or_else(|| format!("unknown noise settings {name}"))?;
            serde_json::from_str(json).map_err(|error| error.to_string())?
        };

        let mut densities = BTreeMap::new();
        for &(id, json) in VANILLA_DENSITY_JSON {
            if !self.densities.contains_key(id) {
                densities.insert(
                    id.to_owned(),
                    serde_json::from_str(json).map_err(|error| format!("{id}: {error}"))?,
                );
            }
        }
        for (id, path) in &self.densities {
            match read_json(path) {
                Ok(value) => {
                    densities.insert(id.clone(), value);
                }
                Err(error) => tracing::warn!("Skipping density function {id}: {error}"),
            }
        }
        build_settings(name, settings, &densities, self)
    }

    fn material_json(&self, registry: MaterialRegistry, id: &str) -> Result<Value, String> {
        let (datapack, vanilla) = match registry {
            MaterialRegistry::Rule => (&self.material_rules, VANILLA_MATERIAL_RULES),
            MaterialRegistry::Condition => (&self.material_conditions, VANILLA_MATERIAL_CONDITIONS),
        };
        if let Some(path) = datapack.get(id) {
            return read_json(path);
        }
        let json = vanilla
            .binary_search_by_key(&id, |&(name, _)| name)
            .ok()
            .map(|index| vanilla[index].1)
            .ok_or_else(|| format!("unknown {} {id}", registry.directory()))?;
        serde_json::from_str(json).map_err(|error| format!("{id}: {error}"))
    }

    fn surface_rule(
        &self,
        settings: &str,
        json: Value,
        resolve_noise: &impl Fn(&str) -> Result<&'static DoublePerlinNoiseParameters, String>,
    ) -> Option<&'static MaterialRule> {
        let built =
            resolve_rule(json, |registry, id| self.material_json(registry, id)).and_then(|rule| {
                super::worldgen_surface::compile(rule, resolve_noise, &self.biome_tags)
            });
        match built {
            Ok(rule) => Some(Box::leak(Box::new(rule))),
            Err(error) => {
                tracing::warn!("Skipping material rule for {settings}: {error}");
                None
            }
        }
    }
}

fn append_biome_features(biome: &mut Biome, additions: &BTreeMap<usize, Vec<PlacedFeature>>) {
    let mut steps = biome.features.to_vec();
    for (&step, additions) in additions {
        if steps.len() <= step {
            steps.resize(step + 1, &[]);
        }
        let mut features = steps[step].to_vec();
        for &feature in additions {
            // A duplicate in the same step introduces a cycle in FeatureSorter.
            if !features.contains(&feature) {
                features.push(feature);
            }
        }
        steps[step] = Box::leak(features.into_boxed_slice());
    }
    biome.features = Box::leak(steps.into_boxed_slice());
}

pub(super) fn default_settings_id(dimension: &Dimension) -> &'static str {
    if dimension == &Dimension::OVERWORLD {
        "minecraft:overworld"
    } else if dimension == &Dimension::THE_NETHER {
        "minecraft:nether"
    } else {
        "minecraft:end"
    }
}

#[derive(Clone, Copy)]
enum WorldgenKind {
    Dimension,
    DimensionType,
    BiomeModifier,
    Biome,
    Carver,
    Feature,
    PlacedFeature,
    StateProvider,
    Structure,
    StructureSet,
    NoiseSettings,
    DensityFunction,
    Noise,
    MaterialRule,
    MaterialCondition,
}

fn parse_worldgen_rel_path(rel_path: &str) -> Option<(WorldgenKind, String)> {
    let after_data = rel_path.strip_prefix("data/")?;
    let (namespace, rest) = after_data.split_once('/')?;
    let stem = rest.strip_suffix(".json")?;
    let (kind, sub) = if let Some(sub) = stem.strip_prefix("dimension/") {
        (WorldgenKind::Dimension, sub)
    } else if let Some(sub) = stem.strip_prefix("dimension_type/") {
        (WorldgenKind::DimensionType, sub)
    } else if let Some(sub) = stem.strip_prefix("neoforge/biome_modifier/") {
        (WorldgenKind::BiomeModifier, sub)
    } else {
        let wg = stem.strip_prefix("worldgen/")?;
        let (cat, sub) = wg.split_once('/')?;
        let kind = match cat {
            "biome" => WorldgenKind::Biome,
            "carver" => WorldgenKind::Carver,
            "feature" => WorldgenKind::Feature,
            "placed_feature" => WorldgenKind::PlacedFeature,
            "block_state_provider" => WorldgenKind::StateProvider,
            "structure" => WorldgenKind::Structure,
            "structure_set" => WorldgenKind::StructureSet,
            "noise_settings" => WorldgenKind::NoiseSettings,
            "density_function" => WorldgenKind::DensityFunction,
            "noise" => WorldgenKind::Noise,
            "material_rule" => WorldgenKind::MaterialRule,
            "material_condition" => WorldgenKind::MaterialCondition,
            _ => return None,
        };
        (kind, sub)
    };
    Some((kind, format!("{namespace}:{sub}")))
}

fn index_json(dir: &Path, prefix: &str, outputs: &mut BTreeMap<String, WorldgenSource>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let path = entry.path();
        if kind.is_dir() {
            index_json(&path, &format!("{prefix}{name}/"), outputs);
        } else if kind.is_file()
            && let Some(name) = name.strip_suffix(".json")
        {
            outputs.insert(format!("{prefix}{name}"), WorldgenSource::Path(path));
        }
    }
}

pub(super) fn read_json(source: &WorldgenSource) -> Result<Value, String> {
    const MAX_WORLDGEN_JSON_SIZE: u64 = 8 * 1024 * 1024;
    match source {
        WorldgenSource::Path(path) => {
            let mut text = String::new();
            std::fs::File::open(path)
                .and_then(|file| {
                    file.take(MAX_WORLDGEN_JSON_SIZE + 1)
                        .read_to_string(&mut text)
                })
                .map_err(|error| format!("{}: {error}", path.display()))?;
            if text.len() as u64 > MAX_WORLDGEN_JSON_SIZE {
                return Err(format!(
                    "{}: worldgen JSON exceeds the size limit",
                    path.display()
                ));
            }
            serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))
        }
        WorldgenSource::Bytes(label, bytes) => {
            if bytes.len() as u64 > MAX_WORLDGEN_JSON_SIZE {
                return Err(format!("{label}: worldgen JSON exceeds the size limit"));
            }
            let text = std::str::from_utf8(bytes).map_err(|error| format!("{label}: {error}"))?;
            let text = text.strip_prefix('\u{feff}').unwrap_or(text);
            serde_json::from_str(text).map_err(|error| format!("{label}: {error}"))
        }
    }
}

pub(super) fn resource_id(id: &str) -> std::borrow::Cow<'_, str> {
    if id.contains(':') {
        id.into()
    } else {
        format!("minecraft:{id}").into()
    }
}

pub(super) fn block_state(codec: BlockStateCodecStruct) -> Result<&'static BlockState, String> {
    let (name, properties) = match codec {
        BlockStateCodecStruct::Name(name) => (name, None),
        BlockStateCodecStruct::Structured { name, properties } => (name, properties),
    };
    let block = Block::from_name(&name).ok_or_else(|| format!("unknown block {name}"))?;
    let Some(properties) = properties else {
        return Ok(block.default_state);
    };
    let mut state = block
        .properties(block.default_state.id)
        .map_or_else(Vec::new, |props| props.to_props());
    for (key, value) in properties {
        let property = block
            .parse_property(&key, &value)
            .map_err(|error| format!("{name}[{key}={value}]: {error:?}"))?;
        if let Some(default) = state
            .iter_mut()
            .find(|default| default.key() == property.key())
        {
            *default = property;
        }
    }
    block
        .state_from_properties(&state)
        .ok_or_else(|| format!("invalid state for {name}"))
}

fn build_settings(
    name: &str,
    json: Value,
    densities: &BTreeMap<String, Value>,
    overrides: &WorldgenOverrides,
) -> Result<RuntimeNoiseSettings, String> {
    let parsed = parse_noise_router(
        name.strip_prefix("minecraft:").unwrap_or(name),
        &json,
        densities,
    )?;
    let mut source: NoiseSettingsFileStruct =
        serde_json::from_value(json).map_err(|error| error.to_string())?;
    let surface_rule_json = source.material_rule.clone().or(source.surface_rule.take());
    let data = NoiseSettingsStruct::from_json(name, source, |id| {
        overrides.material_json(MaterialRegistry::Rule, id).ok()
    })?;
    let default_block = block_state(data.default_block)?;
    let default_fluid = block_state(data.default_fluid)?;
    let shape = GenerationShapeConfig {
        min_y: data.shape.min_y,
        height: data.shape.height,
        size_horizontal: data.shape.size_horizontal,
        size_vertical: data.shape.size_vertical,
    };
    if !(1..=4).contains(&shape.size_horizontal)
        || !(1..=4).contains(&shape.size_vertical)
        || shape.height == 0
        || shape.height > 4064
        || !shape.height.is_multiple_of(16)
        || shape.min_y % 16 != 0
        || i32::from(shape.height) + i32::from(shape.min_y) < 0
    {
        return Err("unsupported terrain shape".into());
    }

    let resolved_noises = std::cell::RefCell::new(BTreeMap::new());
    let resolve_noise = |id: &str| {
        let full = resource_id(id);
        let vanilla = DoublePerlinNoiseParameters::id_to_parameters(id);
        let Some(path) = overrides.noises.get(full.as_ref()) else {
            return vanilla.ok_or_else(|| format!("unknown noise {full}"));
        };
        if let Some(&parameters) = resolved_noises.borrow().get(full.as_ref()) {
            return Ok(parameters);
        }
        let data: NoiseParameterJson =
            serde_json::from_value(read_json(path)?).map_err(|error| format!("{full}: {error}"))?;
        let (octave, amplitudes, normalization) = data
            .into_runtime_parameters()
            .map_err(|error| format!("{full}: {error}"))?;
        let digest = md5::compute(full.as_bytes()).0;
        let [lo, hi] = [0, 8].map(|i| u64::from_be_bytes(std::array::from_fn(|j| digest[i + j])));
        let id = vanilla.map_or_else(
            || DoublePerlinNoiseParameters::COUNT + resolved_noises.borrow().len(),
            |parameters| parameters.id,
        );
        let parameters = DoublePerlinNoiseParameters::new(
            id,
            octave,
            Box::leak(amplitudes.into_boxed_slice()),
            lo,
            hi,
            pumpkin_util::math::java_string_hash(&full),
        )
        .with_normalization(normalization);
        let parameters: &'static DoublePerlinNoiseParameters = Box::leak(Box::new(parameters));
        resolved_noises
            .borrow_mut()
            .insert(full.into_owned(), parameters);
        Ok(parameters)
    };
    let router = parsed.build_runtime(|id| resolve_noise(id).copied())?;
    let surface_rule =
        surface_rule_json.and_then(|json| overrides.surface_rule(name, json, &resolve_noise));
    let parameter = |raw: ParameterStruct| {
        let (min, max) = raw.quantized();
        Parameter::new(min, max)
    };
    let spawn_target = data
        .spawn_target
        .into_iter()
        .map(|point| ParameterPoint {
            temperature: parameter(point.temperature),
            humidity: parameter(point.humidity),
            continentalness: parameter(point.continentalness),
            erosion: parameter(point.erosion),
            depth: parameter(point.depth),
            weirdness: parameter(point.weirdness),
            offset: point.offset.quantized().0,
        })
        .collect::<Vec<_>>();
    let settings = Box::leak(Box::new(NoiseSettings {
        aquifers_enabled: data.aquifers_enabled,
        ore_veins_enabled: data.ore_veins_enabled,
        legacy_random_source: data.legacy_random_source,
        sea_level: data.sea_level,
        default_block,
        default_fluid,
        shape,
        spawn_target: Box::leak(spawn_target.into_boxed_slice()),
    }));
    Ok(RuntimeNoiseSettings {
        settings,
        router,
        surface_rule,
    })
}
