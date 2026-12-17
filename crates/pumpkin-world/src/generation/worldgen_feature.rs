use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use pumpkin_data::{
    configured_feature::ConfiguredFeature as ConfiguredId,
    placed_feature::PlacedFeature as PlacedId,
};

use pumpkin_data::Block;
use pumpkin_util::math::pool::Weighted;
use pumpkin_worldgen_model::feature_data::{
    BlockColumn, ConfiguredFeature as FeatureJson, codec_kind, probability,
};
use serde_json::Value;

use super::{
    block_state_provider::{
        BlockStateProvider, BlockStateRule, PillarBlockStateProvider,
        RandomizedIntBlockStateProvider, RuleBasedBlockStateProvider, SimpleStateProvider,
        WeightedBlockStateProvider,
    },
    feature::{
        configured_features::{
            CONFIGURED_FEATURES, ConfiguredFeature, VANILLA_BLOCK_STATE_PROVIDERS_JSON,
        },
        features::{
            bamboo::BambooFeature,
            block_column::{BlockColumnFeature, Layer},
            block_pile::BlockPileFeature,
            fill_layer::FillLayerFeature,
            netherrack_replace_blobs::ReplaceBlobsFeature,
            ore::{OreFeature, OreTarget},
            replace_single_block::ReplaceSingleBlockFeature,
            scattered_ore::ScatteredOreFeature,
            simple_block::SimpleBlockFeature,
        },
        placed_features::{PlacedFeature, PlacedFeatureWrapper},
    },
    rule::{
        RuleTest, block_match::BlockMatchRuleTest, block_state_match::BlockStateMatchRuleTest,
        random_block_match::RandomBlockMatchRuleTest,
        random_block_state_match::RandomBlockStateMatchRuleTest, tag_match::TagMatchRuleTest,
    },
    worldgen_feature_loader::FeatureLoader,
    worldgen_overrides::{WorldgenSource, read_json, resource_id},
    worldgen_placement::{BlockTags, block_tag, field, predicate, read, state},
};

#[derive(Default)]
pub(super) struct RuntimeFeatures {
    names: BTreeMap<String, PlacedId>,
    placed: BTreeMap<PlacedId, Option<Arc<PlacedFeature>>>,
    configured: BTreeMap<ConfiguredId, Option<Arc<ConfiguredFeature>>>,
    custom_configured: BTreeMap<String, Arc<ConfiguredFeature>>,
}

static RUNTIME_FEATURES: OnceLock<RuntimeFeatures> = OnceLock::new();

impl RuntimeFeatures {
    pub fn id(&self, name: &str) -> Option<PlacedId> {
        self.names.get(resource_id(name).as_ref()).copied()
    }

    pub fn placed(id: &PlacedId) -> Option<&'static Option<Arc<PlacedFeature>>> {
        RUNTIME_FEATURES.get()?.placed.get(id)
    }

    pub fn configured(id: ConfiguredId) -> Option<&'static Option<Arc<ConfiguredFeature>>> {
        RUNTIME_FEATURES.get()?.configured.get(&id)
    }

    pub fn install(self) -> Result<(), String> {
        if self.placed.is_empty() && self.configured.is_empty() && self.custom_configured.is_empty()
        {
            return Ok(());
        }
        RUNTIME_FEATURES
            .set(self)
            .map_err(|_| "could not install placed features".to_owned())
    }
}

/// Resolve a configured feature by registry name, including datapack overrides.
#[must_use]
pub fn configured_feature_by_name(name: &str) -> Option<&'static ConfiguredFeature> {
    if let Some(id) = ConfiguredId::from_name(name) {
        return RuntimeFeatures::configured(id)
            .map_or_else(|| CONFIGURED_FEATURES.get(&id), Option::as_deref);
    }
    RUNTIME_FEATURES
        .get()?
        .custom_configured
        .get(resource_id(name).as_ref())
        .map(Arc::as_ref)
}

pub(super) struct FeatureFiles<'a> {
    pub configured: &'a BTreeMap<String, WorldgenSource>,
    pub placed: &'a BTreeMap<String, WorldgenSource>,
    pub providers: &'a BTreeMap<String, WorldgenSource>,
    pub block_tags: &'a BlockTags,
}

impl FeatureFiles<'_> {
    pub fn build(&self) -> RuntimeFeatures {
        let mut loader = FeatureLoader::new(self);
        for key in self.configured.keys() {
            let _ = loader.configured_holder(&Value::String(key.clone()));
        }
        for key in self.placed.keys() {
            let _ = loader.placed_holder(&Value::String(key.clone()));
        }
        let mut result = RuntimeFeatures::default();
        for (name, feature) in loader.configured {
            if let Some(id) = ConfiguredId::from_name(&name) {
                result.configured.insert(id, feature);
            } else if let Some(feature) = feature {
                result.custom_configured.insert(name, feature);
            }
        }
        for (name, feature) in loader.placed {
            let id = PlacedId::from_name(&name)
                .unwrap_or_else(|| PlacedId::Runtime(Box::leak(name.clone().into_boxed_str())));
            result.names.insert(name, id);
            result.placed.insert(id, feature);
        }
        result
    }

    pub fn configured(
        &self,
        json: &Value,
        placed: &mut impl FnMut(&Value) -> Result<PlacedFeatureWrapper, String>,
    ) -> Result<ConfiguredFeature, String> {
        let FeatureJson { kind, config } = FeatureJson::parse(json)?;
        if let Some(feature) =
            super::native_features::configured::ConfiguredFeature::lookup(kind, config)?
        {
            return Ok(ConfiguredFeature::Native(feature));
        }
        Ok(match kind {
            "no_op" => ConfiguredFeature::NoOp,
            "tree" => ConfiguredFeature::Tree(Box::new(super::worldgen_tree::compile(
                config,
                self.block_tags,
                &|value| self.provider(value),
            )?)),
            "simple_block" => ConfiguredFeature::SimpleBlock(SimpleBlockFeature {
                to_place: self.provider(&config["to_place"])?,
                schedule_tick: field(config, "schedule_tick")?,
            }),
            "fill_layer" => ConfiguredFeature::FillLayer(FillLayerFeature {
                height: field(config, "height")?,
                state: state(&config["state"])?,
            }),
            "bamboo" => ConfiguredFeature::Bamboo(BambooFeature {
                probability: probability(config, "probability")?,
            }),
            "block_column" => {
                let column: BlockColumn = read(config)?;
                ConfiguredFeature::BlockColumn(BlockColumnFeature {
                    layers: column
                        .layers
                        .into_iter()
                        .map(|layer| {
                            Ok(Layer {
                                height: layer.height,
                                provider: self.provider(&layer.provider)?,
                            })
                        })
                        .collect::<Result<_, String>>()?,
                    direction: read(&Value::String(column.direction))?,
                    allowed_placement: predicate(&column.allowed_placement, self.block_tags)?,
                    prioritize_tip: column.prioritize_tip,
                })
            }
            "block_pile" => ConfiguredFeature::BlockPile(BlockPileFeature {
                state_provider: self.provider(&config["state_provider"])?,
            }),
            "replace_single_block" => {
                ConfiguredFeature::ReplaceSingleBlock(ReplaceSingleBlockFeature {
                    targets: targets(config, self.block_tags)?,
                })
            }
            "netherrack_replace_blobs" => {
                ConfiguredFeature::NetherrackReplaceBlobs(ReplaceBlobsFeature {
                    target: state(&config["target"])?,
                    state: state(&config["state"])?,
                    radius: field(config, "radius")?,
                })
            }
            "ore" | "scattered_ore" => {
                let size = field::<i32>(config, "size")?;
                if !(0..=64).contains(&size) {
                    return Err("ore size must be in 0..=64".into());
                }
                let discard_chance_on_air_exposure =
                    field(config, "discard_chance_on_air_exposure")?;
                let targets = targets(config, self.block_tags)?;
                if kind == "ore" {
                    ConfiguredFeature::Ore(OreFeature {
                        size,
                        discard_chance_on_air_exposure,
                        targets,
                    })
                } else {
                    ConfiguredFeature::ScatteredOre(ScatteredOreFeature {
                        size,
                        discard_chance_on_air_exposure,
                        targets,
                    })
                }
            }
            _ => {
                return super::worldgen_composite_feature::compile(
                    kind,
                    config,
                    self.block_tags,
                    &|provider| self.provider(provider),
                    placed,
                );
            }
        })
    }

    fn provider(&self, value: &Value) -> Result<BlockStateProvider, String> {
        self.decode_provider(value, 0)
    }

    fn decode_provider(&self, value: &Value, depth: usize) -> Result<BlockStateProvider, String> {
        const MAX_PROVIDER_DEPTH: usize = 64;
        if depth >= MAX_PROVIDER_DEPTH {
            return Err("block-state provider nesting exceeds 64".into());
        }
        if let Some(name) = value.as_str() {
            let id = resource_id(name);
            if let Some(path) = self.providers.get(id.as_ref()) {
                return self.decode_provider(&read_json(path)?, depth + 1);
            }
            if let Ok(index) = VANILLA_BLOCK_STATE_PROVIDERS_JSON
                .binary_search_by_key(&id.as_ref(), |&(name, _)| name)
            {
                let json = serde_json::from_str(VANILLA_BLOCK_STATE_PROVIDERS_JSON[index].1)
                    .map_err(|error| format!("{id}: {error}"))?;
                return self.decode_provider(&json, depth + 1);
            }
        }
        if value.get("type").is_none() {
            return Ok(BlockStateProvider::Simple(SimpleStateProvider {
                state: state(value)?,
            }));
        }
        Ok(match codec_kind(value)? {
            "simple" | "simple_state_provider" => BlockStateProvider::Simple(SimpleStateProvider {
                state: state(&value["state"])?,
            }),
            "rotated" | "rotated_block_provider" => {
                BlockStateProvider::Pillar(PillarBlockStateProvider {
                    state: state(&value["state"])?,
                })
            }
            "weighted" | "weighted_state_provider" => {
                let mut total = 0i32;
                let entries = entries(value, "entries")?
                    .iter()
                    .map(|entry| {
                        let weight = field::<i32>(entry, "weight")?;
                        total = total
                            .checked_add(weight)
                            .filter(|_| weight > 0)
                            .ok_or("invalid weighted provider weight")?;
                        Ok(Weighted {
                            data: state(&entry["data"])?,
                            weight,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                if entries.is_empty() {
                    return Err("empty weighted block-state provider".into());
                }
                BlockStateProvider::Weighted(WeightedBlockStateProvider { entries })
            }
            "rule_based" | "rule_based_state_provider" => {
                let rules = entries(value, "rules")?
                    .iter()
                    .map(|rule| {
                        Ok(BlockStateRule {
                            if_true: predicate(&rule["if_true"], self.block_tags)?,
                            then: self.decode_provider(&rule["then"], depth + 1)?,
                        })
                    })
                    .collect::<Result<_, String>>()?;
                let fallback = value
                    .get("fallback")
                    .map(|value| self.decode_provider(value, depth + 1).map(Box::new))
                    .transpose()?;
                BlockStateProvider::Rule(RuleBasedBlockStateProvider { fallback, rules })
            }
            "randomized_int" | "randomized_int_state_provider" => {
                let property: String = field(value, "property")?;
                BlockStateProvider::RandomizedInt(RandomizedIntBlockStateProvider {
                    source: Box::new(self.decode_provider(&value["source"], depth + 1)?),
                    property: pumpkin_data::PropertyKey::from_str(&property)
                        .ok_or_else(|| format!("unknown block property {property}"))?,
                    values: field(value, "values")?,
                })
            }
            kind => return super::worldgen_noise_provider::compile(kind, value),
        })
    }
}

fn targets(config: &Value, tags: &BlockTags) -> Result<Vec<OreTarget>, String> {
    entries(config, "targets")?
        .iter()
        .map(|entry| {
            Ok(OreTarget {
                target: rule(&entry["target"], tags)?,
                state: state(&entry["state"])?,
            })
        })
        .collect()
}

fn entries<'a>(value: &'a Value, name: &str) -> Result<&'a [Value], String> {
    value[name]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| format!("missing or invalid {name}"))
}

fn rule(json: &Value, tags: &BlockTags) -> Result<RuleTest, String> {
    let kind = json["predicate_type"]
        .as_str()
        .ok_or("missing predicate_type")?;
    let kind = kind.strip_prefix("minecraft:").unwrap_or(kind);
    let rules = || {
        entries(json, "rules")?
            .iter()
            .map(|value| rule(value, tags))
            .collect::<Result<_, _>>()
    };
    let block = || {
        let name = json["block"].as_str().ok_or("missing block")?;
        Block::from_name(name)
            .map(|block| block.id)
            .ok_or_else(|| format!("unknown block {name}"))
    };
    Ok(match kind {
        "always_true" => RuleTest::AlwaysTrue,
        "block_match" => RuleTest::BlockMatch(BlockMatchRuleTest { block: block()? }),
        "tag_match" => RuleTest::TagMatch(TagMatchRuleTest {
            tag: block_tag(json["tag"].as_str().ok_or("missing tag")?, tags)?,
        }),
        "blockstate_match" => RuleTest::BlockStateMatch(BlockStateMatchRuleTest {
            block_state: state(&json["block_state"])?.id,
        }),
        "random_block_match" => RuleTest::RandomBlockMatch(RandomBlockMatchRuleTest {
            block: block()?,
            probability: field(json, "probability")?,
        }),
        "random_blockstate_match" => {
            RuleTest::RandomBlockStateMatch(RandomBlockStateMatchRuleTest {
                block_state: state(&json["block_state"])?.id,
                probability: field(json, "probability")?,
            })
        }
        "any_of" => RuleTest::AnyOf(rules()?),
        "all_of" => RuleTest::AllOf(rules()?),
        "not" => RuleTest::Not(Box::new(rule(&json["rule"], tags)?)),
        "height_match" => RuleTest::HeightMatch {
            min_inclusive: field::<Option<i32>>(json, "min_inclusive")?.unwrap_or(i32::MIN),
            max_inclusive: field::<Option<i32>>(json, "max_inclusive")?.unwrap_or(i32::MAX),
        },
        _ => return Err(format!("unsupported rule test {kind}")),
    })
}
