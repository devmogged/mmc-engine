//! Native callbacks for multi-noise biome selection.

use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};

use pumpkin_data::{
    BlockStateId,
    chunk::{Biome, TargetPoint},
};

use super::noise::router::multi_noise_sampler::MultiNoiseSampler;

static SELECTORS: OnceLock<Vec<Selector>> = OnceLock::new();
static BIOME_REGISTRY_READY: AtomicBool = AtomicBool::new(false);

/// Enable native biome rules once the server has installed the worldgen registry.
pub fn enable() {
    BIOME_REGISTRY_READY.store(true, Ordering::Release);
}

pub struct Selector {
    pub id: String,
    pub dimensions: Vec<String>,
    pub candidates: Vec<String>,
    pub handler: Box<dyn Handler>,
    resolved: OnceLock<Vec<Option<&'static Biome>>>,
}

pub trait Handler: Send + Sync {
    /// Return the index of a registered candidate, or leave the selection unchanged.
    fn select(&self, sample: &mut Sample<'_, '_>) -> Option<usize>;
}

pub struct Sample<'a, 'noise> {
    pub seed: u64,
    pub dimension: &'static str,
    pub quart: [i32; 3],
    pub climate: TargetPoint,
    pub original: &'static Biome,
    sampler: &'a mut MultiNoiseSampler<'noise>,
    samples_left: u8,
}

impl Sample<'_, '_> {
    /// Sample the same climate router at another quart position.
    pub fn climate_at(&mut self, [x, y, z]: [i32; 3]) -> Option<TargetPoint> {
        const MAX_HORIZONTAL_QUART: u32 = 7_500_000;
        const MAX_VERTICAL_QUART: u32 = 512;
        if x.unsigned_abs() > MAX_HORIZONTAL_QUART
            || y.unsigned_abs() > MAX_VERTICAL_QUART
            || z.unsigned_abs() > MAX_HORIZONTAL_QUART
        {
            return None;
        }
        self.samples_left = self.samples_left.checked_sub(1)?;
        Some(self.sampler.sample(x, y, z))
    }
}

impl Selector {
    #[must_use]
    pub const fn new(
        id: String,
        dimensions: Vec<String>,
        candidates: Vec<String>,
        handler: Box<dyn Handler>,
    ) -> Self {
        Self {
            id,
            dimensions,
            candidates,
            handler,
            resolved: OnceLock::new(),
        }
    }

    fn applies(&self, dimension: &str) -> bool {
        self.dimensions.is_empty() || self.dimensions.iter().any(|id| id == dimension)
    }

    fn candidates(&self) -> &[Option<&'static Biome>] {
        self.resolved.get_or_init(|| {
            self.candidates
                .iter()
                .map(|id| {
                    let biome = Biome::from_name(id.strip_prefix("minecraft:").unwrap_or(id));
                    if biome.is_none() {
                        tracing::warn!(
                            "Skipping unknown biome {id} in native selector {}",
                            self.id
                        );
                    }
                    biome
                })
                .collect()
        })
    }
}

/// Freeze native selectors before world generators are built.
pub fn install(mut selectors: Vec<Selector>) -> Result<(), &'static str> {
    selectors.sort_by(|a, b| a.id.cmp(&b.id));
    if selectors.windows(2).any(|pair| pair[0].id == pair[1].id) {
        return Err("duplicate native biome selector");
    }
    SELECTORS
        .set(selectors)
        .map_err(|_| "native biome selectors already installed")
}

#[derive(Clone, Copy)]
pub(crate) struct Selection {
    seed: u64,
    dimension: &'static str,
    selectors: &'static [Selector],
    /// Bitmask of selectors in `selectors` that apply to `dimension` and have at least one
    /// resolved candidate (used directly when `selectors.len() <= 64`).
    selector_mask: u64,
}

impl Selection {
    pub(crate) fn for_dimension(seed: u64, dimension: &'static str) -> Option<Self> {
        if !BIOME_REGISTRY_READY.load(Ordering::Acquire) {
            return None;
        }
        let selectors = SELECTORS.get()?;
        let mut selector_mask = 0u64;
        let mut any_matching = false;
        for (idx, selector) in selectors.iter().enumerate() {
            if selector.applies(dimension) && selector.candidates().iter().any(Option::is_some) {
                any_matching = true;
                if idx < u64::BITS as usize {
                    selector_mask |= 1u64 << idx;
                }
            }
        }
        any_matching.then_some(Self {
            seed,
            dimension,
            selectors,
            selector_mask,
        })
    }

    pub(crate) fn candidates(self) -> impl Iterator<Item = &'static Biome> {
        self.selectors
            .iter()
            .enumerate()
            .filter(move |(idx, selector)| {
                if self.selectors.len() <= u64::BITS as usize {
                    (self.selector_mask & (1u64 << idx)) != 0
                } else {
                    selector.applies(self.dimension)
                }
            })
            .flat_map(|(_, selector)| selector.candidates().iter().copied().flatten())
    }

    pub(crate) fn select(
        self,
        quart: [i32; 3],
        climate: TargetPoint,
        original: &'static Biome,
        sampler: &mut MultiNoiseSampler<'_>,
    ) -> &'static Biome {
        if self.selectors.len() <= u64::BITS as usize {
            let mut mask = self.selector_mask;
            while mask != 0 {
                let idx = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let selector = &self.selectors[idx];
                let mut sample = Sample {
                    seed: self.seed,
                    dimension: self.dimension,
                    quart,
                    climate,
                    original,
                    sampler,
                    samples_left: 8,
                };
                if let Some(choice) = selector.handler.select(&mut sample)
                    && let Some(biome) = selector.candidates().get(choice).copied().flatten()
                {
                    return biome;
                }
            }
            return original;
        }
        self.selectors
            .iter()
            .filter(|selector| selector.applies(self.dimension))
            .find_map(|selector| {
                let mut sample = Sample {
                    seed: self.seed,
                    dimension: self.dimension,
                    quart,
                    climate,
                    original,
                    sampler,
                    samples_left: 8,
                };
                selector
                    .candidates()
                    .get(selector.handler.select(&mut sample)?)
                    .copied()
                    .flatten()
            })
            .unwrap_or(original)
    }
}

static SURFACES: OnceLock<Vec<SurfaceRule>> = OnceLock::new();

pub struct SurfaceRule {
    pub id: String,
    pub dimensions: Vec<String>,
    pub biomes: Vec<String>,
    pub handler: Box<dyn SurfaceHandler>,
}

pub trait SurfaceHandler: Send + Sync {
    /// Override the stock surface result at this default-terrain block.
    fn replace(&self, sample: SurfaceSample) -> Option<BlockStateId>;
}

#[derive(Clone, Copy)]
pub struct SurfaceSample {
    pub seed: u64,
    pub dimension: &'static str,
    pub biome: &'static Biome,
    pub position: [i32; 3],
    pub original: BlockStateId,
    pub minimum_y: i32,
    pub maximum_y_exclusive: i32,
    pub sea_level: i32,
    pub stone_depth_above: i32,
    pub stone_depth_below: i32,
    pub surface_depth: i32,
    pub fluid_height: Option<i32>,
    pub preliminary_surface: i32,
}

/// Freeze native surface rules before world generators are built.
pub fn install_surfaces(mut rules: Vec<SurfaceRule>) -> Result<(), &'static str> {
    rules.sort_by(|a, b| a.id.cmp(&b.id));
    if rules.windows(2).any(|pair| pair[0].id == pair[1].id) {
        return Err("duplicate native surface rule");
    }
    SURFACES
        .set(rules)
        .map_err(|_| "native surface rules already installed")
}

pub(crate) struct SurfaceRules {
    dimension: &'static str,
    /// Per-rule biome bitmask (`None` = wildcard rule applying to every biome).
    rules: Vec<(&'static SurfaceRule, Option<[u64; 4]>)>,
    biome_mask: [u64; 4],
    has_wildcard: bool,
}

impl SurfaceRules {
    pub(crate) fn for_dimension(dimension: &'static str) -> Option<Self> {
        if !BIOME_REGISTRY_READY.load(Ordering::Acquire) {
            return None;
        }
        let rules = SURFACES
            .get()?
            .iter()
            .filter(|rule| {
                rule.dimensions.is_empty() || rule.dimensions.iter().any(|id| id == dimension)
            })
            .filter_map(|rule| {
                let biomes: Vec<_> = rule
                    .biomes
                    .iter()
                    .filter_map(|id| {
                        let biome = Biome::from_name(id.strip_prefix("minecraft:").unwrap_or(id));
                        if biome.is_none() {
                            tracing::warn!(
                                "Skipping unknown biome {id} in native surface rule {}",
                                rule.id
                            );
                        }
                        biome.map(|biome| biome.id)
                    })
                    .collect();
                (rule.biomes.is_empty() || !biomes.is_empty()).then_some((rule, biomes))
            })
            .collect::<Vec<_>>();
        (!rules.is_empty()).then(|| Self::from_resolved(dimension, rules))
    }

    fn from_resolved(dimension: &'static str, rules: Vec<(&'static SurfaceRule, Vec<u8>)>) -> Self {
        let mut biome_mask = [0u64; 4];
        let mut has_wildcard = false;
        let mut resolved = Vec::with_capacity(rules.len());
        for (rule, ids) in rules {
            if ids.is_empty() {
                has_wildcard = true;
                resolved.push((rule, None));
            } else {
                let mut rule_mask = [0u64; 4];
                for id in ids {
                    let word = (id >> 6) as usize;
                    let bit = 1u64 << (id & 63);
                    rule_mask[word] |= bit;
                    biome_mask[word] |= bit;
                }
                resolved.push((rule, Some(rule_mask)));
            }
        }
        Self {
            dimension,
            rules: resolved,
            biome_mask,
            has_wildcard,
        }
    }

    #[inline]
    pub(crate) const fn may_apply_in_neighborhood(&self, present_biomes: [u64; 4]) -> bool {
        self.has_wildcard
            || ((self.biome_mask[0] & present_biomes[0])
                | (self.biome_mask[1] & present_biomes[1])
                | (self.biome_mask[2] & present_biomes[2])
                | (self.biome_mask[3] & present_biomes[3]))
                != 0
    }

    #[inline]
    pub(crate) const fn replaces_biome(&self, biome: &Biome) -> bool {
        self.has_wildcard
            || (self.biome_mask[(biome.id >> 6) as usize] & (1u64 << (biome.id & 63))) != 0
    }

    pub(crate) fn replace(&self, sample: SurfaceSample) -> Option<BlockStateId> {
        let sample = SurfaceSample {
            dimension: self.dimension,
            ..sample
        };
        let word = (sample.biome.id >> 6) as usize;
        let bit = 1u64 << (sample.biome.id & 63);
        self.rules
            .iter()
            .filter(|(_, mask)| mask.is_none_or(|bits| (bits[word] & bit) != 0))
            .find_map(|(rule, _)| rule.handler.replace(sample))
    }
}

#[cfg(test)]
mod surface_rule_mask_tests {
    use super::*;

    struct NoopSurface;
    impl SurfaceHandler for NoopSurface {
        fn replace(&self, _sample: SurfaceSample) -> Option<BlockStateId> {
            None
        }
    }

    #[test]
    fn biome_mask_filters_non_matching_neighborhoods() {
        let rule: &'static SurfaceRule = Box::leak(Box::new(SurfaceRule {
            id: "test:cave".to_owned(),
            dimensions: vec!["minecraft:overworld".to_owned()],
            biomes: vec!["minecraft:plains".to_owned()],
            handler: Box::new(NoopSurface),
        }));
        let plains = &Biome::PLAINS;
        let desert = &Biome::DESERT;
        let rules =
            SurfaceRules::from_resolved("minecraft:overworld", vec![(rule, vec![plains.id])]);
        assert!(rules.replaces_biome(plains));
        assert!(!rules.replaces_biome(desert));

        let mut desert_only = [0u64; 4];
        desert_only[(desert.id >> 6) as usize] |= 1u64 << (desert.id & 63);
        assert!(!rules.may_apply_in_neighborhood(desert_only));

        let mut with_plains = desert_only;
        with_plains[(plains.id >> 6) as usize] |= 1u64 << (plains.id & 63);
        assert!(rules.may_apply_in_neighborhood(with_plains));

        let wild = SurfaceRules::from_resolved("minecraft:overworld", vec![(rule, Vec::new())]);
        assert!(wild.replaces_biome(desert));
        assert!(wild.may_apply_in_neighborhood(desert_only));
    }

    #[test]
    fn surface_rule_replace_dispatches_only_matching_biome_rules() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingSurface(&'static AtomicUsize, BlockStateId);
        impl SurfaceHandler for CountingSurface {
            fn replace(&self, _sample: SurfaceSample) -> Option<BlockStateId> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Some(self.1)
            }
        }

        let desert_calls: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
        let plains_calls: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
        let desert_rule: &'static SurfaceRule = Box::leak(Box::new(SurfaceRule {
            id: "test:desert".to_owned(),
            dimensions: vec!["minecraft:overworld".to_owned()],
            biomes: vec!["minecraft:desert".to_owned()],
            handler: Box::new(CountingSurface(desert_calls, BlockStateId::new_or_air(2))),
        }));
        let plains_rule: &'static SurfaceRule = Box::leak(Box::new(SurfaceRule {
            id: "test:plains".to_owned(),
            dimensions: vec!["minecraft:overworld".to_owned()],
            biomes: vec!["minecraft:plains".to_owned()],
            handler: Box::new(CountingSurface(plains_calls, BlockStateId::new_or_air(3))),
        }));
        let rules = SurfaceRules::from_resolved(
            "minecraft:overworld",
            vec![
                (desert_rule, vec![Biome::DESERT.id]),
                (plains_rule, vec![Biome::PLAINS.id]),
            ],
        );
        let sample = SurfaceSample {
            seed: 1,
            dimension: "minecraft:overworld",
            biome: &Biome::PLAINS,
            position: [0, 64, 0],
            original: BlockStateId::new_or_air(1),
            minimum_y: -64,
            maximum_y_exclusive: 320,
            sea_level: 63,
            stone_depth_above: 1,
            stone_depth_below: 1,
            surface_depth: 3,
            fluid_height: None,
            preliminary_surface: 64,
        };
        assert_eq!(rules.replace(sample), Some(BlockStateId::new_or_air(3)));
        assert_eq!(desert_calls.load(Ordering::Relaxed), 0);
        assert_eq!(plains_calls.load(Ordering::Relaxed), 1);
    }
}
