use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use pumpkin_data::chunk::Biome;
use pumpkin_data::placed_feature::PlacedFeature;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};

use crate::{biome::ActiveBiomeSupplier, world_info::BiomeSource};

const STACK_MASK_WORDS: usize = 8;

#[inline]
const fn set_biome_bit(mask: &mut [u64; 4], id: u8) {
    mask[(id >> 6) as usize] |= 1u64 << (id & 63);
}

#[inline]
const fn has_biome_bit(mask: &[u64; 4], id: u8) -> bool {
    (mask[(id >> 6) as usize] & (1u64 << (id & 63))) != 0
}

struct StepOrder {
    features: Box<[PlacedFeature]>,
    word_count: usize,
    biome_offsets: [u32; 256],
    biome_masks: Box<[u64]>,
}

impl StepOrder {
    fn build(step: usize, allowed_biomes: &[u64; 4], features: Vec<PlacedFeature>) -> Self {
        let features = features.into_boxed_slice();
        let word_count = features.len().div_ceil(64);
        let mut biome_offsets = [u32::MAX; 256];
        let mut biome_masks = Vec::new();

        if word_count > 0 {
            let mut index_map = FxHashMap::with_capacity_and_hasher(features.len(), FxBuildHasher);
            for (idx, &feature) in features.iter().enumerate() {
                index_map.insert(feature, idx);
            }

            for id in 0u8..=u8::MAX {
                if !has_biome_bit(allowed_biomes, id) {
                    continue;
                }
                let Some(step_features) =
                    Biome::from_id(id).and_then(|biome| biome.features.get(step))
                else {
                    continue;
                };
                if step_features.is_empty() {
                    continue;
                }

                let start = biome_masks.len();
                biome_masks.resize(start + word_count, 0);
                let mut any = false;
                for &feature in *step_features {
                    if let Some(&idx) = index_map.get(&feature) {
                        biome_masks[start + (idx >> 6)] |= 1u64 << (idx & 63);
                        any = true;
                    }
                }
                if any {
                    if let Ok(offset) = u32::try_from(start) {
                        biome_offsets[usize::from(id)] = offset;
                    } else {
                        biome_masks.truncate(start);
                    }
                } else {
                    biome_masks.truncate(start);
                }
            }
        }

        Self {
            features,
            word_count,
            biome_offsets,
            biome_masks: biome_masks.into_boxed_slice(),
        }
    }

    fn select_into(&self, biome_ids: &[u8], out: &mut Vec<(usize, PlacedFeature)>) {
        out.clear();
        let word_count = self.word_count;
        if word_count == 0 {
            return;
        }

        if word_count <= STACK_MASK_WORDS {
            let mut acc = [0u64; STACK_MASK_WORDS];
            for &biome_id in biome_ids {
                let offset = self.biome_offsets[usize::from(biome_id)];
                if offset == u32::MAX {
                    continue;
                }
                let base = offset as usize;
                for (dst, &src) in acc[..word_count]
                    .iter_mut()
                    .zip(&self.biome_masks[base..base + word_count])
                {
                    *dst |= src;
                }
            }

            for (w, &word) in acc[..word_count].iter().enumerate() {
                let mut bits = word;
                let base = w * 64;
                while bits != 0 {
                    let idx = base + bits.trailing_zeros() as usize;
                    out.push((idx, self.features[idx]));
                    bits &= bits - 1;
                }
            }
        } else {
            let mut acc = vec![0u64; word_count];
            for &biome_id in biome_ids {
                let offset = self.biome_offsets[usize::from(biome_id)];
                if offset == u32::MAX {
                    continue;
                }
                let base = offset as usize;
                for (dst, &src) in acc
                    .iter_mut()
                    .zip(&self.biome_masks[base..base + word_count])
                {
                    *dst |= src;
                }
            }

            for (w, &word) in acc.iter().enumerate() {
                let mut bits = word;
                let base = w * 64;
                while bits != 0 {
                    let idx = base + bits.trailing_zeros() as usize;
                    out.push((idx, self.features[idx]));
                    bits &= bits - 1;
                }
            }
        }
    }
}

struct DimensionFeatureOrder {
    allowed_biomes: [u64; 4],
    per_step: Box<[StepOrder]>,
}

impl DimensionFeatureOrder {
    fn from_sorted(allowed_biomes: [u64; 4], per_step: Vec<Vec<PlacedFeature>>) -> Self {
        let per_step = per_step
            .into_iter()
            .enumerate()
            .map(|(step, features)| StepOrder::build(step, &allowed_biomes, features))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            allowed_biomes,
            per_step,
        }
    }

    fn from_biomes(biomes: &[&Biome]) -> Self {
        let mut allowed_biomes = [0u64; 4];
        for biome in biomes {
            set_biome_bit(&mut allowed_biomes, biome.id);
        }
        let per_step = sort_features_per_step(biomes).unwrap_or_default();
        Self::from_sorted(allowed_biomes, per_step)
    }

    #[inline]
    fn contains_any(&self, biome_ids: &[u8]) -> bool {
        biome_ids
            .iter()
            .any(|&id| has_biome_bit(&self.allowed_biomes, id))
    }

    fn select_into(&self, biome_ids: &[u8], step: usize, out: &mut Vec<(usize, PlacedFeature)>) {
        if let Some(step_order) = self.per_step.get(step) {
            step_order.select_into(biome_ids, out);
        } else {
            out.clear();
        }
    }
}

pub struct FeatureOrder {
    inner: DimensionFeatureOrder,
}

impl FeatureOrder {
    pub fn for_source(
        supplier: &ActiveBiomeSupplier,
        source: Option<&BiomeSource>,
        possible_biomes: &FxHashSet<u16>,
    ) -> Option<Self> {
        let mut native = supplier.native_candidates().peekable();
        let mut biomes = match supplier.base() {
            ActiveBiomeSupplier::DirectMultiNoise(_) => {
                let Some(BiomeSource::WithBiomes { biomes, .. }) = source else {
                    return None;
                };
                biomes
                    .as_array()?
                    .iter()
                    .filter_map(|entry| {
                        let id = entry.get("biome")?.as_str()?;
                        Biome::from_name(id.strip_prefix("minecraft:").unwrap_or(id))
                    })
                    .collect()
            }
            ActiveBiomeSupplier::Checkerboard { biomes, .. } => biomes.to_vec(),
            ActiveBiomeSupplier::Fixed(supplier) => vec![supplier.biome],
            ActiveBiomeSupplier::End(_) => overridden_biomes(END_BIOMES)?,
            base @ ActiveBiomeSupplier::MultiNoise(_) => {
                let base_biomes;
                let possible_biomes = if native.peek().is_some() {
                    base_biomes = base.possible_biomes();
                    &base_biomes
                } else {
                    possible_biomes
                };
                let stock = if possible_biomes.contains(&u16::from(Biome::NETHER_WASTES.id)) {
                    NETHER_BIOMES
                } else {
                    OVERWORLD_BIOMES
                };
                if native.peek().is_some() {
                    stock
                        .iter()
                        .filter_map(|biome| Biome::from_id(biome.id))
                        .collect()
                } else {
                    overridden_biomes(stock)?
                }
            }
            ActiveBiomeSupplier::NativeMultiNoise(_) => return None,
        };
        biomes.extend(native);
        let mut allowed_biomes = [0u64; 4];
        biomes.retain(|biome| {
            let present = has_biome_bit(&allowed_biomes, biome.id);
            set_biome_bit(&mut allowed_biomes, biome.id);
            !present
        });
        let per_step = sort_features_per_step(&biomes).unwrap_or_else(|feature| {
            tracing::warn!(
                "Skipping feature generation after ordering cycle at {}",
                feature.to_name()
            );
            Vec::new()
        });
        Some(Self {
            inner: DimensionFeatureOrder::from_sorted(allowed_biomes, per_step),
        })
    }

    pub fn select_into(
        &self,
        biome_ids: &[u8],
        step: usize,
        out: &mut Vec<(usize, PlacedFeature)>,
    ) {
        self.inner.select_into(biome_ids, step, out);
    }
}

fn overridden_biomes(vanilla: &[&Biome]) -> Option<Vec<&'static Biome>> {
    let biomes = vanilla
        .iter()
        .filter_map(|biome| Biome::from_id(biome.id))
        .collect::<Vec<_>>();
    biomes
        .iter()
        .zip(vanilla)
        .any(|(actual, stock)| actual.features != stock.features)
        .then_some(biomes)
}

// The order of biomes in this array is used by FeatureSorter to break ties between otherwise independent features.
const OVERWORLD_BIOMES: &[&Biome] = &[
    &Biome::MUSHROOM_FIELDS,
    &Biome::DEEP_FROZEN_OCEAN,
    &Biome::FROZEN_OCEAN,
    &Biome::DEEP_COLD_OCEAN,
    &Biome::COLD_OCEAN,
    &Biome::DEEP_OCEAN,
    &Biome::OCEAN,
    &Biome::DEEP_LUKEWARM_OCEAN,
    &Biome::LUKEWARM_OCEAN,
    &Biome::WARM_OCEAN,
    &Biome::STONY_SHORE,
    &Biome::SWAMP,
    &Biome::MANGROVE_SWAMP,
    &Biome::SNOWY_SLOPES,
    &Biome::SNOWY_PLAINS,
    &Biome::SNOWY_BEACH,
    &Biome::WINDSWEPT_GRAVELLY_HILLS,
    &Biome::GROVE,
    &Biome::WINDSWEPT_HILLS,
    &Biome::SNOWY_TAIGA,
    &Biome::WINDSWEPT_FOREST,
    &Biome::TAIGA,
    &Biome::PLAINS,
    &Biome::MEADOW,
    &Biome::BEACH,
    &Biome::FOREST,
    &Biome::OLD_GROWTH_SPRUCE_TAIGA,
    &Biome::FLOWER_FOREST,
    &Biome::BIRCH_FOREST,
    &Biome::DARK_FOREST,
    &Biome::PALE_GARDEN,
    &Biome::SAVANNA_PLATEAU,
    &Biome::SAVANNA,
    &Biome::JUNGLE,
    &Biome::BADLANDS,
    &Biome::DESERT,
    &Biome::WOODED_BADLANDS,
    &Biome::JAGGED_PEAKS,
    &Biome::STONY_PEAKS,
    &Biome::FROZEN_RIVER,
    &Biome::RIVER,
    &Biome::ICE_SPIKES,
    &Biome::DAPPLED_FOREST,
    &Biome::OLD_GROWTH_PINE_TAIGA,
    &Biome::SUNFLOWER_PLAINS,
    &Biome::OLD_GROWTH_BIRCH_FOREST,
    &Biome::SPARSE_JUNGLE,
    &Biome::BAMBOO_JUNGLE,
    &Biome::ERODED_BADLANDS,
    &Biome::WINDSWEPT_SAVANNA,
    &Biome::CHERRY_GROVE,
    &Biome::FROZEN_PEAKS,
    &Biome::DRIPSTONE_CAVES,
    &Biome::LUSH_CAVES,
    &Biome::SULFUR_CAVES,
    &Biome::DEEP_DARK,
    &Biome::ICE_CAVES,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FeatureData {
    step: usize,
    encounter_index: usize,
    feature: PlacedFeature,
}

impl Ord for FeatureData {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.step, self.encounter_index, self.feature).cmp(&(
            other.step,
            other.encounter_index,
            other.feature,
        ))
    }
}

impl PartialOrd for FeatureData {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

const NETHER_BIOMES: &[&Biome] = &[
    &Biome::NETHER_WASTES,
    &Biome::SOUL_SAND_VALLEY,
    &Biome::CRIMSON_FOREST,
    &Biome::WARPED_FOREST,
    &Biome::BASALT_DELTAS,
];

const END_BIOMES: &[&Biome] = &[
    &Biome::THE_END,
    &Biome::END_HIGHLANDS,
    &Biome::END_MIDLANDS,
    &Biome::SMALL_END_ISLANDS,
    &Biome::END_BARRENS,
];

static OVERWORLD_ORDER: LazyLock<DimensionFeatureOrder> =
    LazyLock::new(|| DimensionFeatureOrder::from_biomes(OVERWORLD_BIOMES));
static NETHER_ORDER: LazyLock<DimensionFeatureOrder> =
    LazyLock::new(|| DimensionFeatureOrder::from_biomes(NETHER_BIOMES));
static END_ORDER: LazyLock<DimensionFeatureOrder> =
    LazyLock::new(|| DimensionFeatureOrder::from_biomes(END_BIOMES));

pub fn select_features_into(biome_ids: &[u8], step: usize, out: &mut Vec<(usize, PlacedFeature)>) {
    if NETHER_ORDER.contains_any(biome_ids) {
        NETHER_ORDER.select_into(biome_ids, step, out);
    } else if END_ORDER.contains_any(biome_ids) {
        END_ORDER.select_into(biome_ids, step, out);
    } else {
        OVERWORLD_ORDER.select_into(biome_ids, step, out);
    }
}

fn sort_features_per_step(biomes: &[&Biome]) -> Result<Vec<Vec<PlacedFeature>>, PlacedFeature> {
    let mut feature_indices = HashMap::new();
    let mut edges: BTreeMap<FeatureData, BTreeSet<FeatureData>> = BTreeMap::new();
    let mut max_steps = 0;

    for biome in biomes {
        max_steps = max_steps.max(biome.features.len());
        let mut biome_features = Vec::new();

        for (step, features) in biome.features.iter().enumerate() {
            for &feature in *features {
                let next_index = feature_indices.len();
                let encounter_index = *feature_indices.entry(feature).or_insert(next_index);
                let data = FeatureData {
                    step,
                    encounter_index,
                    feature,
                };
                edges.entry(data).or_default();
                biome_features.push(data);
            }
        }

        for pair in biome_features.windows(2) {
            edges.entry(pair[0]).or_default().insert(pair[1]);
        }
    }

    let mut discovered = BTreeSet::new();
    let mut visiting = BTreeSet::new();
    let mut sorted = Vec::with_capacity(edges.len());
    for &feature in edges.keys() {
        visit_feature(feature, &edges, &mut discovered, &mut visiting, &mut sorted)?;
    }
    sorted.reverse();

    let mut per_step = vec![Vec::new(); max_steps];
    for feature in sorted {
        per_step[feature.step].push(feature.feature);
    }
    Ok(per_step)
}

fn visit_feature(
    feature: FeatureData,
    edges: &BTreeMap<FeatureData, BTreeSet<FeatureData>>,
    discovered: &mut BTreeSet<FeatureData>,
    visiting: &mut BTreeSet<FeatureData>,
    sorted: &mut Vec<FeatureData>,
) -> Result<(), PlacedFeature> {
    if discovered.contains(&feature) {
        return Ok(());
    }
    if !visiting.insert(feature) {
        return Err(feature.feature);
    }
    if let Some(next_features) = edges.get(&feature) {
        for &next in next_features {
            visit_feature(next, edges, discovered, visiting, sorted)?;
        }
    }
    visiting.remove(&feature);
    discovered.insert(feature);
    sorted.push(feature);
    Ok(())
}
