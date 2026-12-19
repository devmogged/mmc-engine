use heck::ToPascalCase;
use std::{collections::BTreeMap, fs};

use heck::ToShoutySnakeCase;
use proc_macro2::{Span, TokenStream};
use pumpkin_worldgen_model::biome_data::{BiomeFile, Spawner, TemperatureModifier};
use quote::{format_ident, quote};
use serde::Deserialize;
use serde_json::Value;
use syn::LitInt;

#[derive(Deserialize)]
struct GeyserBiomeMapping {
    bedrock_id: u8,
}

/// An inclusive range used as one dimension in the multi-noise biome source tree.
#[derive(Deserialize)]
struct ParameterRange {
    /// Lower bound of the noise range (inclusive).
    min: i64,
    /// Upper bound of the noise range (inclusive).
    max: i64,
}

impl ParameterRange {
    /// Converts this parameter range into a `TokenStream` for use in generated code.
    fn into_token_stream(self) -> TokenStream {
        let min = self.min;
        let max = self.max;

        quote! {
            ParameterRange {
                min: #min,
                max: #max
            }
        }
    }
}

/// A node in the multi-noise biome source k-d tree, either a leaf (resolved biome)
/// or a branch (spatial partition with child nodes).
#[derive(Deserialize)]
#[serde(tag = "_type", rename_all = "lowercase")]
enum BiomeTree {
    /// A terminal node resolving to a specific biome.
    Leaf {
        /// The seven noise-parameter ranges defining this leaf's position in parameter space.
        parameters: [ParameterRange; 7],
        /// Namespaced biome resource location (e.g. `"minecraft:plains"`).
        biome: String,
    },
    /// An interior node that partitions parameter space and delegates to child nodes.
    Branch {
        /// The seven noise-parameter ranges bounding this branch's region.
        parameters: [ParameterRange; 7],
        /// Child nodes of this branch (leaves or further branches).
        #[serde(rename = "subTree")]
        nodes: Box<[Self]>,
    },
}

#[derive(Clone, Copy, Default)]
struct FlatNode {
    min: [i16; 7],
    max: [i16; 7],
    child_or_leaf: i16,
    len: u16,
}

impl FlatNode {
    fn into_token_stream(self) -> TokenStream {
        let min = self.min;
        let max = self.max;
        let child_or_leaf = self.child_or_leaf;
        let len = self.len;
        quote! {
            FlatBiomeNode {
                min: [#(#min),*],
                max: [#(#max),*],
                child_or_leaf: #child_or_leaf,
                len: #len,
            }
        }
    }
}

impl BiomeTree {
    /// Flattens this biome tree into a compact, 32-byte-per-node `i16` array for `.rodata`.
    fn flatten(&self, biome_ids: &BTreeMap<String, u8>) -> (Vec<FlatNode>, usize) {
        fn flatten_children(
            children: &[BiomeTree],
            biome_ids: &BTreeMap<String, u8>,
            out: &mut Vec<FlatNode>,
        ) -> usize {
            let start = out.len();
            out.resize(start + children.len(), FlatNode::default());
            for (i, child) in children.iter().enumerate() {
                let params = match child {
                    BiomeTree::Leaf { parameters, .. } | BiomeTree::Branch { parameters, .. } => {
                        parameters
                    }
                };
                let min = std::array::from_fn(|d| {
                    i16::try_from(params[d].min).expect("biome parameter min out of i16 range")
                });
                let max = std::array::from_fn(|d| {
                    i16::try_from(params[d].max).expect("biome parameter max out of i16 range")
                });
                match child {
                    BiomeTree::Leaf { biome, .. } => {
                        let stem = biome.strip_prefix("minecraft:").unwrap_or(biome);
                        let biome_id = *biome_ids
                            .get(stem)
                            .unwrap_or_else(|| panic!("Unknown biome in biome tree: {biome}"));
                        out[start + i] = FlatNode {
                            min,
                            max,
                            child_or_leaf: !i16::from(biome_id),
                            len: 0,
                        };
                    }
                    BiomeTree::Branch {
                        nodes: grand_children,
                        ..
                    } => {
                        let child_start = flatten_children(grand_children, biome_ids, out);
                        out[start + i] = FlatNode {
                            min,
                            max,
                            child_or_leaf: i16::try_from(child_start)
                                .expect("flat biome node index out of i16 range"),
                            len: u16::try_from(grand_children.len())
                                .expect("flat biome branch len out of u16 range"),
                        };
                    }
                }
            }
            start
        }

        let Self::Branch {
            nodes: root_children,
            ..
        } = self
        else {
            panic!("BiomeTree root must be a Branch");
        };
        let mut out = Vec::new();
        flatten_children(root_children, biome_ids, &mut out);
        (out, root_children.len())
    }

    /// Converts this biome tree node into a `TokenStream` for use in generated code.
    fn into_token_stream(self) -> TokenStream {
        match self {
            Self::Leaf { parameters, biome } => {
                let biome = format_ident!(
                    "{}",
                    biome
                        .strip_prefix("minecraft:")
                        .unwrap()
                        .to_shouty_snake_case()
                );
                let parameters = parameters.map(ParameterRange::into_token_stream);
                quote! {
                    BiomeTree::Leaf {
                        parameters: [#(#parameters),*],
                        biome: &Biome::#biome
                    }
                }
            }
            Self::Branch { parameters, nodes } => {
                let nodes = nodes
                    .into_iter()
                    .map(Self::into_token_stream)
                    .collect::<Vec<_>>();
                let parameters = parameters.map(ParameterRange::into_token_stream);
                quote! {
                    BiomeTree::Branch {
                        parameters: [#(#parameters),*],
                        nodes: &[#(#nodes),*]
                    }
                }
            }
        }
    }
}

/// Root container holding the overworld and nether multi-noise biome source trees.
#[derive(Deserialize)]
struct MultiNoiseBiomeSuppliers {
    /// Multi-noise k-d tree used to resolve biomes in the overworld dimension.
    overworld: BiomeTree,
    /// Multi-noise k-d tree used to resolve biomes in the nether dimension.
    nether: BiomeTree,
}

/// Generates the `TokenStream` for the `Biome` struct, its constants, lookup methods,
/// the multi-noise biome source trees, and the `BiomeTree` search implementation.
pub fn build() -> TokenStream {
    let dir = std::path::Path::new("../../assets/datapack/data/minecraft/worldgen/biome");
    let mut biomes: BTreeMap<String, BiomeFile> = BTreeMap::new();
    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("Missing worldgen/biome directory")
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    entries.sort_by_key(|e| e.path());

    for (i, entry) in entries.iter().enumerate() {
        let stem = entry
            .path()
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let content = fs::read_to_string(entry.path()).expect("Failed to read biome file");
        let mut biome: BiomeFile =
            serde_json::from_str(&content).expect("Failed to parse biome JSON");
        biome.apply_natural_mob_spawns();
        biome.id = i as u8;
        biomes.insert(stem, biome);
    }

    let biome_trees: MultiNoiseBiomeSuppliers = serde_json::from_str(
        &fs::read_to_string("../../assets/multi_noise_biome_tree.json").unwrap(),
    )
    .expect("Failed to parse multi_noise_biome_tree.json");
    let bedrock_biomes: BTreeMap<String, GeyserBiomeMapping> =
        serde_json::from_str(&fs::read_to_string("../../assets/bedrock/biomes.json").unwrap())
            .expect("Failed to parse biomes.json");

    let mut variants = TokenStream::new();
    let mut all_variants = TokenStream::new();
    let biome_count = biomes.len();
    let mut biome_by_id: Vec<Option<u8>> = vec![None; biome_count];

    let charged_entities: std::collections::BTreeSet<_> = biomes
        .values()
        .flat_map(|biome| biome.spawn_costs.keys())
        .map(|name| name.strip_prefix("minecraft:").unwrap().to_owned())
        .collect();

    let biome_ids: BTreeMap<String, u8> = biomes.iter().map(|(k, v)| (k.clone(), v.id)).collect();

    for (all_idx, (name, biome)) in biomes.into_iter().enumerate() {
        let full_name = format!("minecraft:{name}");
        let be_network_id = bedrock_biomes
            .get(&full_name)
            .map(|mapping| mapping.bedrock_id)
            .unwrap_or(1);

        // let full_name = format!("minecraft:{name}");
        let format_name = format_ident!("{}", name.to_shouty_snake_case());
        let has_precipitation = biome.has_precipitation;
        let temperature = biome.temperature;
        let boolean_attributes: Vec<_> = biome.attributes.iter().filter_map(|(name, value)| {
            let value = value.as_bool().or_else(|| value.get("argument").and_then(Value::as_bool))?;
            let name = name.strip_prefix("minecraft:").unwrap_or(name);
            let variant = format_ident!("{}", name.replace('/', "_").to_pascal_case());
            Some(quote! { (crate::environment_attribute::EnvironmentAttribute::#variant, #value) })
        }).collect();
        let downfall = biome.downfall;
        let water_color = biome
            .effects
            .water_color
            .map_or_else(|| quote! { None }, |rgb| quote! { Some(#rgb) });
        let carvers: Vec<TokenStream> = biome
            .carvers
            .iter()
            .map(|c| {
                let name = c.strip_prefix("minecraft:").unwrap_or(c);
                let variant_name = format_ident!("{}", name.to_uppercase());
                quote! { &crate::carver::#variant_name }
            })
            .collect();
        let features: Vec<TokenStream> = biome
            .features
            .iter()
            .map(|step| {
                let step_features: Vec<TokenStream> = step
                    .iter()
                    .map(|f| {
                        let name = f.strip_prefix("minecraft:").unwrap_or(f);
                        let variant_name = format_ident!("{}", name.to_pascal_case());
                        quote! { crate::placed_feature::PlacedFeature::#variant_name }
                    })
                    .collect();
                quote! { &[#(#step_features),*] }
            })
            .collect();

        let creature_spawn_probability = &biome.creature_spawn_probability.unwrap_or(0.1);
        let temperature_modifier = biome
            .temperature_modifier
            .unwrap_or(TemperatureModifier::None);

        let monster: Vec<_> = biome
            .spawners
            .monster
            .iter()
            .map(Spawner::to_tokens)
            .collect();
        let ambient: Vec<_> = biome
            .spawners
            .ambient
            .iter()
            .map(Spawner::to_tokens)
            .collect();
        let axolotls: Vec<_> = biome
            .spawners
            .axolotls
            .iter()
            .map(Spawner::to_tokens)
            .collect();
        let creature: Vec<_> = biome
            .spawners
            .creature
            .iter()
            .map(Spawner::to_tokens)
            .collect();
        let misc: Vec<_> = biome.spawners.misc.iter().map(Spawner::to_tokens).collect();
        let underground_water_creature: Vec<_> = biome
            .spawners
            .underground_water_creature
            .iter()
            .map(Spawner::to_tokens)
            .collect();
        let water_ambient: Vec<_> = biome
            .spawners
            .water_ambient
            .iter()
            .map(Spawner::to_tokens)
            .collect();
        let water_creature: Vec<_> = biome
            .spawners
            .water_creature
            .iter()
            .map(Spawner::to_tokens)
            .collect();

        let spawners = quote! {
            SpawnGroups {
                monster: &[#(#monster),*],
                ambient: &[#(#ambient),*],
                axolotls: &[#(#axolotls),*],
                creature: &[#(#creature),*],
                misc: &[#(#misc),*],
                underground_water_creature: &[#(#underground_water_creature),*],
                water_ambient: &[#(#water_ambient),*],
                water_creature: &[#(#water_creature),*],
            }
        };

        let mut spawn_costs: Vec<_> = biome
            .spawn_costs
            .iter()
            .map(|(name, cost)| {
                let cost_token = cost.to_tokens();
                let entity_type = name.strip_prefix("minecraft:").unwrap();
                (entity_type, cost_token)
            })
            .collect();
        spawn_costs.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let spawn_costs_tokens = spawn_costs
            .into_iter()
            .map(|(entity_type, cost_token)| quote! { (#entity_type, #cost_token) });

        let spawn_costs_expr = quote! {
            SpawnCostsLookup::Vanilla(&[#(#spawn_costs_tokens),*])
        };

        let temperature_modifier = match temperature_modifier {
            TemperatureModifier::Frozen => quote! { TemperatureModifier::Frozen },
            TemperatureModifier::None => quote! { TemperatureModifier::None },
        };
        let index = LitInt::new(&biome.id.to_string(), Span::call_site());

        variants.extend([quote! {
            pub const #format_name: Biome = Biome {
                id: #index,
                registry_id: #name,
                be_network_id: #be_network_id,
                water_color: #water_color,
                boolean_attributes: &[#(#boolean_attributes),*],
                weather: Weather::new(
                     #has_precipitation,
                     #temperature,
                     #temperature_modifier,
                     #downfall
                ),
                features: &[#(#features),*],
                carvers: &[#(#carvers),*],
                creature_spawn_probability: #creature_spawn_probability,
                spawners: #spawners,
                spawn_costs: #spawn_costs_expr,
            };
        }]);

        assert!(
            usize::from(biome.id) < biome_count && biome_by_id[usize::from(biome.id)].is_none(),
            "Biome IDs must be dense 0..biomes.len()"
        );
        biome_by_id[usize::from(biome.id)] = Some(all_idx as u8);
        all_variants.extend(quote! { &Self::#format_name, });
    }
    let biome_by_id_tokens: Vec<LitInt> = biome_by_id
        .into_iter()
        .map(|slot| {
            LitInt::new(
                &slot.expect("dense biome id").to_string(),
                Span::call_site(),
            )
        })
        .collect();

    let (overworld_flat_nodes, overworld_root_len) = biome_trees.overworld.flatten(&biome_ids);
    let overworld_node_count = overworld_flat_nodes.len();
    let overworld_flat_tokens: Vec<_> = overworld_flat_nodes
        .into_iter()
        .map(FlatNode::into_token_stream)
        .collect();
    let (nether_flat_nodes, nether_root_len) = biome_trees.nether.flatten(&biome_ids);
    let nether_node_count = nether_flat_nodes.len();
    let nether_flat_tokens: Vec<_> = nether_flat_nodes
        .into_iter()
        .map(FlatNode::into_token_stream)
        .collect();
    let nether_tree = biome_trees.nether.into_token_stream();
    quote! {
        use crate::biome::de::Deserialize;
        use crate::entity_type::EntityType;
        use crate::tag::Taggable;
        use crate::tag::RegistryKey;
        use pumpkin_util::biome::{TemperatureModifier, Weather};
        use serde::{Deserializer, de};
        use std::{
            collections::{BTreeMap, HashMap},
            fmt,
            hash::{Hasher, Hash},
            sync::OnceLock,
        };

        #[derive(Clone, Debug)]
        pub struct Biome {
            pub id: u8,
            pub registry_id: &'static str,
            pub be_network_id: u8,
            pub water_color: Option<u32>,
            pub boolean_attributes: &'static [(crate::environment_attribute::EnvironmentAttribute, bool)],
            pub weather: Weather,
            pub carvers: &'static [&'static crate::carver::CarverConfig],
            pub features: &'static [&'static [crate::placed_feature::PlacedFeature]],
            pub creature_spawn_probability: f32,
            pub spawners: SpawnGroups,
            pub spawn_costs: SpawnCostsLookup,
        }

        impl PartialEq<u8> for Biome {
            fn eq(&self, other: &u8) -> bool {
                self.id == *other
            }
        }

        impl PartialEq<Biome> for u8 {
            fn eq(&self, other: &Biome) -> bool {
                *self == other.id
            }
        }

        #[derive(Clone, Debug)]
        pub struct SpawnGroups {
            pub monster: &'static [Spawner],
            pub ambient: &'static [Spawner],
            pub axolotls: &'static [Spawner],
            pub creature: &'static [Spawner],
            pub misc: &'static [Spawner],
            pub underground_water_creature: &'static [Spawner],
            pub water_ambient: &'static [Spawner],
            pub water_creature: &'static [Spawner],
        }

        #[derive(Debug)]
        pub struct Spawner {
            pub r#type: &'static str,
            pub min_count: i32,
            pub max_count: i32,
            pub weight: i32,
        }

        impl PartialEq for Biome {
            fn eq(&self, other: &Biome) -> bool {
                self.id == other.id
            }
        }

        impl Eq for Biome {}

        impl Hash for Biome {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.id.hash(state);
            }
        }

        #[derive(Clone, Debug)]
        pub struct SpawnCosts {
            pub energy_budget: f64,
            pub charge: f64,
        }

        #[derive(Clone, Debug)]
        pub enum SpawnCostsLookup {
            Vanilla(&'static [(&'static str, SpawnCosts)]),
            Runtime(BTreeMap<String, SpawnCosts>),
        }

        impl SpawnCostsLookup {
            pub fn get(&self, entity_id: &str) -> Option<&SpawnCosts> {
                match self {
                    Self::Vanilla(costs) => costs
                        .binary_search_by_key(&entity_id, |&(id, _)| id)
                        .ok()
                        .map(|idx| &costs[idx].1),
                    Self::Runtime(costs) => costs.get(entity_id),
                }
            }
        }

        struct RuntimeBiomeRegistry {
            by_id: Box<[Option<Biome>]>,
            by_name: HashMap<&'static str, u8>,
        }

        static RUNTIME_BIOMES: OnceLock<RuntimeBiomeRegistry> = OnceLock::new();

        impl<'de> Deserialize<'de> for &'static Biome {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct BiomeVisitor;

                impl de::Visitor<'_> for BiomeVisitor {
                    type Value = &'static Biome;

                    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                        formatter.write_str("a biome name as a string")
                    }

                    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                        self.visit_str(&v)
                    }

                    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                        let biome = Biome::from_name(value.strip_prefix("minecraft:").unwrap_or(value));
                        biome.ok_or_else(|| E::unknown_variant(value, &["unknown biome"]))
                    }
                }

                deserializer.deserialize_str(BiomeVisitor)
            }
        }

        impl SpawnCosts {
            pub fn applies_to(entity_type: &EntityType) -> bool {
                matches!(entity_type.resource_name, #(#charged_entities)|*)
            }
        }

        impl Biome {
            #variants

            pub const ALL: &'static [&'static Self] = &[#all_variants];

            pub fn install_runtime_biomes(count: usize, biomes: Vec<Self>) -> bool {
                if !(Self::ALL.len()..=256).contains(&count) {
                    return false;
                }
                let mut by_id: Box<[_]> = std::iter::repeat_with(|| None).take(count).collect();
                let mut by_name = HashMap::with_capacity(biomes.len());
                for biome in biomes {
                    let Some(slot) = by_id.get_mut(usize::from(biome.id)) else {
                        return false;
                    };
                    let name = biome.registry_id.strip_prefix("minecraft:").unwrap_or(biome.registry_id);
                    if slot.is_some() || by_name.insert(name, biome.id).is_some() {
                        return false;
                    }
                    *slot = Some(biome);
                }
                RUNTIME_BIOMES.set(RuntimeBiomeRegistry { by_id, by_name }).is_ok()
            }

            pub fn registry_size() -> usize {
                RUNTIME_BIOMES.get().map_or(Self::ALL.len(), |registry| registry.by_id.len())
            }

            pub fn from_name(name: &str) -> Option<&'static Self> {
                let name = name.strip_prefix("minecraft:").unwrap_or(name);
                if let Some(id) = RUNTIME_BIOMES.get().and_then(|registry| registry.by_name.get(name)) {
                    return Self::from_id(*id);
                }
                Self::ALL
                    .binary_search_by_key(&name, |biome| biome.registry_id)
                    .ok()
                    .map(|idx| Self::ALL[idx])
            }

            pub fn from_id(id: u8) -> Option<&'static Self> {
                RUNTIME_BIOMES.get()
                    .and_then(|registry| registry.by_id.get(usize::from(id)))
                    .and_then(Option::as_ref)
                    .or_else(|| Self::vanilla_from_id(id))
            }

            pub const fn vanilla_from_id(id: u8) -> Option<&'static Self> {
                if (id as usize) < BIOME_BY_ID.len() {
                    Some(Self::ALL[BIOME_BY_ID[id as usize] as usize])
                } else {
                    None
                }
            }
        }

        const BIOME_BY_ID: [u8; #biome_count] = [#(#biome_by_id_tokens),*];

        impl Taggable for Biome {
            #[inline]
            fn registry_id(&self) -> u16 {
                self.id as u16
            }
            #[inline]
            fn tag_key() -> RegistryKey {
                RegistryKey::WorldgenBiome
            }
            #[inline]
            fn registry_key(&self) -> &str {
                self.registry_id
            }
        }

        pub const QUANTIZATION_FACTOR: f32 = 10000.0;

        #[inline]
        #[must_use]
        pub const fn quantize_coord(coord: f32) -> i64 {
            (coord * QUANTIZATION_FACTOR) as i64
        }

        #[inline]
        #[must_use]
        pub const fn unquantize_coord(coord: i64) -> f32 {
            coord as f32 / QUANTIZATION_FACTOR
        }

        #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        pub struct Parameter {
            pub min: i64,
            pub max: i64,
        }

        pub type ParameterRange = Parameter;

        impl Parameter {
            #[must_use]
            pub const fn new(min: i64, max: i64) -> Self {
                Self { min, max }
            }

            #[must_use]
            pub const fn point(min: f32) -> Self {
                Self::span(min, min)
            }

            #[must_use]
            pub const fn span(min: f32, max: f32) -> Self {
                assert!(min <= max, "min > max");
                Self {
                    min: quantize_coord(min),
                    max: quantize_coord(max),
                }
            }

            #[must_use]
            pub const fn span_quantized(min: i64, max: i64) -> Self {
                assert!(min <= max, "min > max");
                Self { min, max }
            }

            #[inline]
            #[must_use]
            pub const fn calc_distance(&self, noise: i64) -> i64 {
                self.distance(noise)
            }

            #[inline]
            #[must_use]
            pub const fn distance(&self, target: i64) -> i64 {
                let above = target - self.max + 1;
                let below = self.min - target;
                if above > 0 {
                    above
                } else if below > 0 {
                    below
                } else {
                    0
                }
            }

            #[inline]
            #[must_use]
            pub const fn distance_parameter(&self, target: &Self) -> i64 {
                let above = target.min - self.max;
                let below = self.min - target.max;
                if above > 0 {
                    above
                } else if below > 0 {
                    below
                } else {
                    0
                }
            }

            #[inline]
            #[must_use]
            pub const fn span_with(&self, other: Option<&Self>) -> Self {
                match other {
                    None => *self,
                    Some(other) => Self {
                        min: if self.min < other.min { self.min } else { other.min },
                        max: if self.max > other.max { self.max } else { other.max },
                    },
                }
            }
        }

        impl fmt::Display for Parameter {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                if self.min == self.max {
                    write!(f, "{}", self.min)
                } else {
                    write!(f, "[{}-{}]", self.min, self.max)
                }
            }
        }

        #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        pub struct TargetPoint {
            pub temperature: i64,
            pub humidity: i64,
            pub continentalness: i64,
            pub erosion: i64,
            pub depth: i64,
            pub weirdness: i64,
        }

        impl TargetPoint {
            #[must_use]
            pub const fn new(
                temperature: i64,
                humidity: i64,
                continentalness: i64,
                erosion: i64,
                depth: i64,
                weirdness: i64,
            ) -> Self {
                Self {
                    temperature,
                    humidity,
                    continentalness,
                    erosion,
                    depth,
                    weirdness,
                }
            }

            #[must_use]
            pub const fn to_parameter_array(&self) -> [i64; 7] {
                [
                    self.temperature,
                    self.humidity,
                    self.continentalness,
                    self.erosion,
                    self.depth,
                    self.weirdness,
                    0,
                ]
            }

            #[must_use]
            pub const fn convert_to_list(&self) -> [i64; 7] {
                self.to_parameter_array()
            }
        }

        #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        pub struct ParameterPoint {
            pub temperature: Parameter,
            pub humidity: Parameter,
            pub continentalness: Parameter,
            pub erosion: Parameter,
            pub depth: Parameter,
            pub weirdness: Parameter,
            pub offset: i64,
        }

        impl ParameterPoint {
            #[must_use]
            pub const fn new(
                temperature: Parameter,
                humidity: Parameter,
                continentalness: Parameter,
                erosion: Parameter,
                depth: Parameter,
                weirdness: Parameter,
                offset: i64,
            ) -> Self {
                Self {
                    temperature,
                    humidity,
                    continentalness,
                    erosion,
                    depth,
                    weirdness,
                    offset,
                }
            }

            #[inline]
            #[must_use]
            pub const fn fitness(&self, target: &TargetPoint) -> i64 {
                let temp_dist = self.temperature.distance(target.temperature);
                let hum_dist = self.humidity.distance(target.humidity);
                let cont_dist = self.continentalness.distance(target.continentalness);
                let ero_dist = self.erosion.distance(target.erosion);
                let dep_dist = self.depth.distance(target.depth);
                let wei_dist = self.weirdness.distance(target.weirdness);

                temp_dist * temp_dist
                    + hum_dist * hum_dist
                    + cont_dist * cont_dist
                    + ero_dist * ero_dist
                    + dep_dist * dep_dist
                    + wei_dist * wei_dist
                    + self.offset * self.offset
            }

            #[must_use]
            pub const fn parameter_space(&self) -> [Parameter; 7] {
                [
                    self.temperature,
                    self.humidity,
                    self.continentalness,
                    self.erosion,
                    self.depth,
                    self.weirdness,
                    Parameter::new(self.offset, self.offset),
                ]
            }
        }

        #[must_use]
        pub const fn target(
            temperature: f32,
            humidity: f32,
            continentalness: f32,
            erosion: f32,
            depth: f32,
            weirdness: f32,
        ) -> TargetPoint {
            TargetPoint::new(
                quantize_coord(temperature),
                quantize_coord(humidity),
                quantize_coord(continentalness),
                quantize_coord(erosion),
                quantize_coord(depth),
                quantize_coord(weirdness),
            )
        }

        #[must_use]
        pub const fn parameters(
            temperature: f32,
            humidity: f32,
            continentalness: f32,
            erosion: f32,
            depth: f32,
            weirdness: f32,
            offset: f32,
        ) -> ParameterPoint {
            ParameterPoint::new(
                Parameter::point(temperature),
                Parameter::point(humidity),
                Parameter::point(continentalness),
                Parameter::point(erosion),
                Parameter::point(depth),
                Parameter::point(weirdness),
                quantize_coord(offset),
            )
        }

        #[derive(PartialEq)]
        pub enum BiomeTree {
            Leaf {
                parameters: [ParameterRange; 7],
                biome: &'static Biome,
            },
            Branch {
                parameters: [ParameterRange; 7],
                nodes: &'static [BiomeTree],
            },
        }


        impl BiomeTree {
           pub fn get(
                &'static self,
                point_list: &[i64; 7],
                previous_result_node: &mut Option<&'static BiomeTree>,
            ) -> &'static Biome {
                // Initialize best distance from the previous result for spatial coherence
                let mut best_dist = previous_result_node
                    .map(|node| node.get_squared_distance(point_list))
                    .unwrap_or(i64::MAX);

                let mut best_node = previous_result_node.unwrap_or(self);

                self.search(point_list, &mut best_dist, &mut best_node);

                match best_node {
                    BiomeTree::Leaf { biome, .. } => {
                        *previous_result_node = Some(best_node);
                        biome
                    }
                    // Should not happen with valid tree data
                    _ => unreachable!("Biome search failed to find a leaf"),
                }
            }

            fn search(
                &'static self,
                point: &[i64; 7],
                best_dist: &mut i64,
                best_node: &mut &'static BiomeTree,
            ) {
                let Some(dist) = self.get_squared_distance_below(point, *best_dist) else {
                    return;
                };

                match self {
                    Self::Leaf { .. } => {
                        *best_dist = dist;
                        *best_node = self;
                    }
                    Self::Branch { nodes, .. } => {
                        for node in *nodes {
                            node.search(point, best_dist, best_node);
                        }
                    }
                }
            }

            #[inline(always)]
            fn get_squared_distance(&self, p: &[i64; 7]) -> i64 {
                self.get_squared_distance_below(p, i64::MAX).unwrap_or(i64::MAX)
            }

            #[inline(always)]
            fn get_squared_distance_below(&self, p: &[i64; 7], upper_bound: i64) -> Option<i64> {
                let params = match self {
                    Self::Leaf { parameters, .. } => parameters,
                    Self::Branch { parameters, .. } => parameters,
                };

                let mut squared_distance = 0;
                for (parameter, value) in params.iter().zip(p) {
                    let distance = parameter.calc_distance(*value);
                    squared_distance += distance * distance;
                    if squared_distance >= upper_bound {
                        return None;
                    }
                }
                Some(squared_distance)
            }
        }

        #[repr(C, align(32))]
        #[derive(Clone, Copy, Debug)]
        pub struct FlatBiomeNode {
            pub min: [i16; 7],
            pub max: [i16; 7],
            /// `< 0` for a leaf (`biome_id = (!child_or_leaf) as u8`); `>= 0` for a branch's first child index.
            pub child_or_leaf: i16,
            pub len: u16,
        }

        const _: () = assert!(std::mem::size_of::<FlatBiomeNode>() == 32);

        #[derive(Clone, Copy, Debug)]
        pub struct StaticFlatBiomeTree {
            pub nodes: &'static [FlatBiomeNode],
            pub root_len: usize,
        }

        static OVERWORLD_FLAT_BIOME_NODES: [FlatBiomeNode; #overworld_node_count] =
            [#(#overworld_flat_tokens),*];
        pub const OVERWORLD_FLAT_BIOME_TREE: StaticFlatBiomeTree = StaticFlatBiomeTree {
            nodes: &OVERWORLD_FLAT_BIOME_NODES,
            root_len: #overworld_root_len,
        };

        static NETHER_FLAT_BIOME_NODES: [FlatBiomeNode; #nether_node_count] =
            [#(#nether_flat_tokens),*];
        pub const NETHER_FLAT_BIOME_TREE: StaticFlatBiomeTree = StaticFlatBiomeTree {
            nodes: &NETHER_FLAT_BIOME_NODES,
            root_len: #nether_root_len,
        };

        pub const NETHER_BIOME_SOURCE: BiomeTree = #nether_tree;
    }
}
