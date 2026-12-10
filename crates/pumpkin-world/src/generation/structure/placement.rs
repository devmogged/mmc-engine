use pumpkin_data::structures::{
    ConcentricRingsStructurePlacement, FrequencyReductionMethod, RandomSpreadStructurePlacement,
    SpreadType, StructurePlacement, StructurePlacementCalculator, StructurePlacementType,
    StructureSet,
};
use pumpkin_util::{
    math::floor_div,
    random::{
        RandomGenerator, RandomImpl, get_large_feature_seed, get_large_feature_with_salt,
        get_region_seed, legacy_rand::LegacyRand,
    },
};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::f64::consts::PI;
use std::sync::{Arc, Once, OnceLock, RwLock};

use crate::biome::{ActiveBiomeSupplier, BiomeSupplier, MultiNoiseBiomeSupplier};
use crate::generation::noise::router::{
    multi_noise_sampler::MultiNoiseSampler, proto_noise_router::ProtoMultiNoiseRouter,
};
use dashmap::DashMap;
use pumpkin_data::structures::StructureKeys;

use super::structures::StructurePosition;

type StrongholdChunks = Option<Vec<(i32, i32)>>;
type CachedStructureStart = Arc<OnceLock<Option<StructurePosition>>>;
type StructureStartKey = (StructureKeys, i32, i32);

/// Maximum structure starts per generation in the 2-generation swap cache (up to 2x live).
/// Structure starts are deterministic from `(seed, cx, cz)`, so cold entries can be evicted.
const MAX_HOT_STRUCTURE_STARTS: usize = 4_096;

#[derive(Default)]
struct BoundedStructureStartCache {
    hot: FxHashMap<StructureStartKey, CachedStructureStart>,
    warm: FxHashMap<StructureStartKey, CachedStructureStart>,
}

impl BoundedStructureStartCache {
    fn get_or_insert(&mut self, key: StructureStartKey) -> CachedStructureStart {
        if let Some(cached) = self.hot.get(&key) {
            return Arc::clone(cached);
        }
        if let Some(cached) = self.warm.remove(&key) {
            if self.hot.len() >= MAX_HOT_STRUCTURE_STARTS {
                self.warm = std::mem::take(&mut self.hot);
            }
            self.hot.insert(key, Arc::clone(&cached));
            return cached;
        }
        if self.hot.len() >= MAX_HOT_STRUCTURE_STARTS {
            self.warm = std::mem::take(&mut self.hot);
        }
        let start = Arc::new(OnceLock::new());
        self.hot.insert(key, Arc::clone(&start));
        start
    }
}

/// stronghold lookup.
pub enum StrongholdLayout<'a> {
    Pending,
    Ready(&'a [(i32, i32)]),
    Failed,
}

pub enum RingLayout {
    Pending,
    Ready(Vec<(i32, i32)>),
    Failed,
}

/// A thread-safe global cache for structures that require world-wide placement calculations
/// rather than localized chunk-based math (e.g., Strongholds using Concentric Rings).
///
/// This prevents chunk generation deadlocks by allowing chunks to query a pre-calculated
/// mathematical layout in `O(1)` time instead of triggering cascading chunk loads.
pub struct GlobalStructureCache {
    /// A cached list of mathematically predicted (`chunk_x`, `chunk_z`) coordinates.
    /// Set even when the search panics, so waiting readers wake up and fail.
    stronghold_chunks: Arc<OnceLock<StrongholdChunks>>,
    /// The ring search that fills `stronghold_chunks`, started once by
    /// [`Self::ensure_strongholds_generated`]; readers then wait for it.
    stronghold_job: Option<StrongholdJob>,
    stronghold_job_started: Once,
    stronghold_bounds: OnceLock<StrongholdRingBounds>,
    /// Other concentric placements must not reuse the default stronghold layout.
    ring_source: Option<(Arc<ProtoMultiNoiseRouter>, ActiveBiomeSupplier)>,
    ring_variants: DashMap<(i64, RingKey), Arc<Self>>,
    /// Memoized structure starts, keyed by (structure, start chunk x, start chunk z).
    ///
    /// A jigsaw structure's placement is fully determined by its start chunk and the
    /// world seed, so it is computed once here instead of being recomputed for every
    /// surrounding chunk whose structure references overlap it.
    structure_starts: OnceLock<RwLock<BoundedStructureStartCache>>,
}

struct StrongholdJob {
    seed: i64,
    placement: RingKey,
    multi_noise: Arc<ProtoMultiNoiseRouter>,
    biome_supplier: ActiveBiomeSupplier,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RingKey {
    spread: i32,
    distance: i32,
    count: i32,
    preferred_biomes: &'static str,
}

impl From<&ConcentricRingsStructurePlacement> for RingKey {
    fn from(p: &ConcentricRingsStructurePlacement) -> Self {
        Self {
            spread: p.spread,
            distance: p.distance,
            count: p.count,
            preferred_biomes: p.preferred_biomes,
        }
    }
}

impl RingKey {
    const fn placement(self) -> ConcentricRingsStructurePlacement {
        ConcentricRingsStructurePlacement {
            spread: self.spread,
            distance: self.distance,
            count: self.count,
            preferred_biomes: self.preferred_biomes,
        }
    }

    fn valid(self) -> bool {
        (1..=1023).contains(&self.spread)
            && (0..=1023).contains(&self.distance)
            && (0..=4095).contains(&self.count)
    }
}

struct StrongholdRingBounds {
    min_radius_sq: i64,
    max_radius_sq: i64,
    tasks: Box<[RingTask]>,
    preferred_biomes: &'static [u16],
    resolved: Box<[OnceLock<(i32, i32)>]>,
    fallback_router: OnceLock<Arc<ProtoMultiNoiseRouter>>,
}

#[derive(Clone, Copy)]
struct RingTask {
    initial_x: i32,
    initial_z: i32,
    fork_seed: u64,
}

impl GlobalStructureCache {
    /// Creates a new, empty global structure cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            stronghold_chunks: Arc::new(OnceLock::new()),
            stronghold_job: None,
            stronghold_job_started: Once::new(),
            stronghold_bounds: OnceLock::new(),
            ring_source: None,
            ring_variants: DashMap::new(),
            structure_starts: OnceLock::new(),
        }
    }

    /// Creates a cache whose stronghold ring positions are computed on a background thread
    /// once [`Self::ensure_strongholds_generated`] is first called.
    #[must_use]
    pub fn with_background_strongholds(
        seed: i64,
        placement: &'static ConcentricRingsStructurePlacement,
        multi_noise: &Arc<ProtoMultiNoiseRouter>,
    ) -> Self {
        Self::for_generator(
            seed,
            Some(placement),
            multi_noise,
            ActiveBiomeSupplier::MultiNoise(MultiNoiseBiomeSupplier::OVERWORLD),
        )
    }

    /// Bind all ring searches to this dimension's actual biome source and router.
    #[must_use]
    pub fn for_generator(
        seed: i64,
        default: Option<&ConcentricRingsStructurePlacement>,
        multi_noise: &Arc<ProtoMultiNoiseRouter>,
        biome_supplier: ActiveBiomeSupplier,
    ) -> Self {
        Self {
            stronghold_job: default.map(|placement| StrongholdJob {
                seed,
                placement: placement.into(),
                multi_noise: multi_noise.clone(),
                biome_supplier,
            }),
            ring_source: Some((multi_noise.clone(), biome_supplier)),
            ..Self::new()
        }
    }

    fn variant_cache(
        &self,
        seed: i64,
        placement: &ConcentricRingsStructurePlacement,
    ) -> Option<Arc<Self>> {
        let key = RingKey::from(placement);
        let (router, supplier) = self.ring_source.as_ref()?;
        if self
            .stronghold_job
            .as_ref()
            .is_some_and(|job| job.seed == seed && job.placement == key)
        {
            return None;
        }
        Some(
            self.ring_variants
                .entry((seed, key))
                .or_insert_with(|| {
                    Arc::new(Self {
                        stronghold_job: Some(StrongholdJob {
                            seed,
                            placement: key,
                            multi_noise: router.clone(),
                            biome_supplier: *supplier,
                        }),
                        ..Self::new()
                    })
                })
                .value()
                .clone(),
        )
    }

    /// Nonblocking layout query for an individual placement.
    /// The returned layout is owned so a `DashMap` guard never escapes the cache.
    pub fn try_get_ring_chunks(
        &self,
        seed: i64,
        placement: &ConcentricRingsStructurePlacement,
    ) -> RingLayout {
        if !RingKey::from(placement).valid() {
            return RingLayout::Failed;
        }
        let variant = self.variant_cache(seed, placement);
        let cache = variant.as_deref().unwrap_or(self);
        match cache.try_get_stronghold_chunks() {
            StrongholdLayout::Pending => RingLayout::Pending,
            StrongholdLayout::Ready(chunks) => RingLayout::Ready(chunks.to_vec()),
            StrongholdLayout::Failed => RingLayout::Failed,
        }
    }

    /// Starts the stronghold ring search if it has not started yet
    pub fn ensure_strongholds_generated(&self) {
        let Some(job) = &self.stronghold_job else {
            return;
        };
        self.stronghold_job_started.call_once(|| {
            let (seed, placement, supplier) = (job.seed, job.placement, job.biome_supplier);
            let target = self.stronghold_chunks.clone();
            let router = job.multi_noise.clone();
            let spawned = std::thread::Builder::new()
                .name("Stronghold-Rings".to_string())
                .spawn(move || {
                    let placement = placement.placement();
                    let compute = || Self::calculate_rings(seed, &placement, &router, supplier);
                    // Global Rayon workers may block on this result, so the search must never
                    // run on that pool: use a private pool, or this thread alone if none can be built.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        rayon::ThreadPoolBuilder::new()
                            .thread_name(|i| format!("Stronghold-Rings-{i}"))
                            .build()
                            .map_or_else(
                                |_| {
                                    Self::calculate_rings_sequential(
                                        seed, &placement, &router, supplier,
                                    )
                                },
                                |pool| pool.install(compute),
                            )
                    }));
                    if result.is_err() {
                        tracing::error!("Stronghold ring calculation panicked");
                    }
                    let _ = target.set(result.ok());
                });
            if let Err(err) = spawned {
                tracing::warn!("Failed to spawn stronghold ring thread, computing inline: {err}");
                // Sequential: the caller may be a pool worker that would otherwise steal a job
                // re-entering this `call_once`.
                let _ = self
                    .stronghold_chunks
                    .set(Some(Self::calculate_rings_sequential(
                        seed,
                        &placement.placement(),
                        &job.multi_noise,
                        supplier,
                    )));
            }
        });
    }

    /// Returns the stronghold ring positions, waiting for the background job if one is running.
    ///
    /// # Panics
    /// If the ring search panicked: no stronghold layout exists to generate against.
    pub fn get_stronghold_chunks(&self) -> &[(i32, i32)] {
        if self.stronghold_job.is_some() {
            self.ensure_strongholds_generated();
            return Self::computed(self.stronghold_chunks.wait().as_deref());
        }
        // Without a job the cell is only filled by `get_or_calculate_strongholds`, never with `None`.
        self.stronghold_chunks
            .get()
            .and_then(Option::as_deref)
            .unwrap_or_default()
    }

    /// Returns the stronghold ring positions without waiting.
    pub fn try_get_stronghold_chunks(&self) -> StrongholdLayout<'_> {
        self.ensure_strongholds_generated();
        match self.stronghold_chunks.get() {
            Some(Some(chunks)) => StrongholdLayout::Ready(chunks),
            Some(None) => StrongholdLayout::Failed,
            None if self.stronghold_job.is_some() => StrongholdLayout::Pending,
            None => StrongholdLayout::Ready(&[]),
        }
    }

    #[expect(
        clippy::panic,
        reason = "chunk generation catches the panic and reports a generation failure"
    )]
    fn computed(chunks: Option<&[(i32, i32)]>) -> &[(i32, i32)] {
        let Some(chunks) = chunks else {
            panic!("Stronghold ring calculation panicked, cannot place strongholds");
        };
        chunks
    }

    /// Returns the memoized structure start for the given structure and start chunk,
    /// computing it via `compute` on the first request and caching the result.
    ///
    /// Because a structure's placement depends only on its start chunk and the world
    /// seed, every chunk whose references overlap that structure can reuse the cached
    /// result instead of re-running the expensive jigsaw expansion.
    pub fn get_or_compute_structure_start(
        &self,
        key: StructureKeys,
        chunk_x: i32,
        chunk_z: i32,
        compute: impl FnOnce() -> Option<StructurePosition>,
    ) -> Option<StructurePosition> {
        let cache = self.structure_starts.get_or_init(Default::default);
        let cache_key = (key, chunk_x, chunk_z);
        let start = {
            let guard = cache
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .hot
                .get(&cache_key)
                .or_else(|| guard.warm.get(&cache_key))
                .cloned()
        };
        let start = start.unwrap_or_else(|| {
            cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert(cache_key)
        });
        start.get_or_init(compute).clone()
    }

    /// Calculates the 128 ring positions matching vanilla Minecraft's
    /// `ChunkGeneratorStructureState.generateRingPositions` exactly.
    #[must_use]
    pub fn calculate_strongholds(
        seed: i64,
        placement: &ConcentricRingsStructurePlacement,
        multi_noise: &ProtoMultiNoiseRouter,
    ) -> Vec<(i32, i32)> {
        Self::calculate_rings(
            seed,
            placement,
            multi_noise,
            ActiveBiomeSupplier::MultiNoise(MultiNoiseBiomeSupplier::OVERWORLD),
        )
    }

    fn calculate_rings(
        seed: i64,
        placement: &ConcentricRingsStructurePlacement,
        multi_noise: &ProtoMultiNoiseRouter,
        supplier: ActiveBiomeSupplier,
    ) -> Vec<(i32, i32)> {
        let (tasks, preferred_biomes) = Self::ring_tasks(seed, placement);
        tasks
            .into_par_iter()
            .panic_fuse()
            .map(|task| Self::search_ring(task, multi_noise, preferred_biomes, supplier))
            .collect()
    }

    /// Same as [`Self::calculate_strongholds`], but on the calling thread only.
    fn calculate_rings_sequential(
        seed: i64,
        placement: &ConcentricRingsStructurePlacement,
        multi_noise: &ProtoMultiNoiseRouter,
        supplier: ActiveBiomeSupplier,
    ) -> Vec<(i32, i32)> {
        let (tasks, preferred_biomes) = Self::ring_tasks(seed, placement);
        tasks
            .into_iter()
            .map(|task| Self::search_ring(task, multi_noise, preferred_biomes, supplier))
            .collect()
    }

    fn ring_tasks(
        seed: i64,
        placement: &ConcentricRingsStructurePlacement,
    ) -> (Vec<RingTask>, &'static [u16]) {
        if !RingKey::from(placement).valid() {
            return (Vec::new(), &[]);
        }
        let distance_param = f64::from(placement.distance);
        let mut spread = placement.spread;
        let count = placement.count;

        let preferred_biomes = super::biome_tag_ids(placement.preferred_biomes).unwrap_or(&[]);

        let mut random = LegacyRand::from_seed(seed as u64);
        let mut angle = random.next_f64() * PI * 2.0;
        let mut position_in_circle = 0;
        let mut circle = 0;

        let mut tasks = Vec::with_capacity(count as usize);

        for i in 0..count {
            let dist = 4.0 * distance_param
                + distance_param * f64::from(circle) * 6.0
                + (random.next_f64() - 0.5) * (distance_param * 2.5);

            let initial_x = (angle.cos() * dist + 0.5).floor() as i32;
            let initial_z = (angle.sin() * dist + 0.5).floor() as i32;

            let fork_seed = random.next_i64() as u64;

            tasks.push(RingTask {
                initial_x,
                initial_z,
                fork_seed,
            });

            angle += (PI * 2.0) / f64::from(spread);
            position_in_circle += 1;

            if position_in_circle == spread {
                circle += 1;
                position_in_circle = 0;

                spread += 2 * spread / (circle + 1);
                spread = spread.min(count - i);
                angle += random.next_f64() * PI * 2.0;
            }
        }

        (tasks, preferred_biomes)
    }

    fn search_ring(
        task: RingTask,
        multi_noise: &ProtoMultiNoiseRouter,
        preferred_biomes: &[u16],
        supplier: ActiveBiomeSupplier,
    ) -> (i32, i32) {
        if preferred_biomes.is_empty() {
            return (task.initial_x, task.initial_z);
        }
        let mut search_rng = LegacyRand::from_seed(task.fork_seed);
        let mut sampler = MultiNoiseSampler::generate(multi_noise);
        let noise_center_x = (task.initial_x << 2) + 2;
        let noise_center_z = (task.initial_z << 2) + 2;

        let mut result = None;
        let mut found = 0;

        for z in -28..=28 {
            for x in -28..=28 {
                let noise_x = noise_center_x + x;
                let noise_z = noise_center_z + z;
                let biome = supplier.biome(noise_x, 0, noise_z, &mut sampler);
                if preferred_biomes.contains(&(biome.id as u16)) {
                    if result.is_none() || search_rng.next_bounded_i32(found + 1) == 0 {
                        result = Some((noise_x >> 2, noise_z >> 2));
                    }
                    found += 1;
                }
            }
        }

        result.unwrap_or((task.initial_x, task.initial_z))
    }

    fn stronghold_bounds(
        &self,
        seed: i64,
        placement: &ConcentricRingsStructurePlacement,
    ) -> &StrongholdRingBounds {
        self.stronghold_bounds.get_or_init(|| {
            let (tasks, preferred_biomes) = Self::ring_tasks(seed, placement);
            let min_radius_sq = tasks
                .iter()
                .map(|t| {
                    let dx = i64::from((t.initial_x.abs() - 7).max(0));
                    let dz = i64::from((t.initial_z.abs() - 7).max(0));
                    dx * dx + dz * dz
                })
                .min()
                .unwrap_or(0);
            let max_radius_sq = tasks
                .iter()
                .map(|t| {
                    let dx = i64::from(t.initial_x.abs() + 7);
                    let dz = i64::from(t.initial_z.abs() + 7);
                    dx * dx + dz * dz
                })
                .max()
                .unwrap_or(0);
            let resolved = (0..tasks.len()).map(|_| OnceLock::new()).collect();
            StrongholdRingBounds {
                min_radius_sq,
                max_radius_sq,
                tasks: tasks.into_boxed_slice(),
                preferred_biomes,
                resolved,
                fallback_router: OnceLock::new(),
            }
        })
    }

    fn resolve_ring_task(
        &self,
        bounds: &StrongholdRingBounds,
        seed: i64,
        index: usize,
    ) -> (i32, i32) {
        *bounds.resolved[index].get_or_init(|| {
            let multi_noise = self.stronghold_job.as_ref().map_or_else(
                || {
                    bounds.fallback_router.get_or_init(|| {
                        let random_config = crate::GlobalRandomConfig::new(seed as u64, false);
                        let base = pumpkin_data::noise_router::BaseNoiseRouters::from_dimension(
                            &pumpkin_data::dimension::Dimension::OVERWORLD,
                        );
                        crate::generation::noise::router::proto_noise_router::ProtoNoiseRouters::generate(
                            base,
                            &random_config,
                        )
                        .multi_noise
                    })
                },
                |job| &job.multi_noise,
            );
            let supplier = self.stronghold_job.as_ref().map_or(
                ActiveBiomeSupplier::MultiNoise(MultiNoiseBiomeSupplier::OVERWORLD),
                |job| job.biome_supplier,
            );
            Self::search_ring(bounds.tasks[index], multi_noise, bounds.preferred_biomes, supplier)
        })
    }

    /// Checks whether `(chunk_x, chunk_z)` is a stronghold start chunk, resolving only
    /// candidate ring tasks whose 15x15 search neighborhood overlaps `(chunk_x, chunk_z)`.
    pub fn is_stronghold_chunk(
        &self,
        seed: i64,
        placement: &ConcentricRingsStructurePlacement,
        chunk_x: i32,
        chunk_z: i32,
    ) -> bool {
        if !RingKey::from(placement).valid() {
            return false;
        }
        if let Some(cache) = self.variant_cache(seed, placement) {
            return cache.is_stronghold_chunk(seed, placement, chunk_x, chunk_z);
        }
        if let Some(Some(chunks)) = self.stronghold_chunks.get() {
            return chunks.contains(&(chunk_x, chunk_z));
        }

        let bounds = self.stronghold_bounds(seed, placement);
        let dist_sq =
            i64::from(chunk_x) * i64::from(chunk_x) + i64::from(chunk_z) * i64::from(chunk_z);
        if dist_sq < bounds.min_radius_sq || dist_sq > bounds.max_radius_sq {
            return false;
        }

        for (i, task) in bounds.tasks.iter().enumerate() {
            if (chunk_x - task.initial_x).abs() <= 7 && (chunk_z - task.initial_z).abs() <= 7 {
                let (sx, sz) = self.resolve_ring_task(bounds, seed, i);
                if sx == chunk_x && sz == chunk_z {
                    return true;
                }
            }
        }
        false
    }

    /// Appends all stronghold start chunks within `range` (Chebyshev distance) of
    /// `(chunk_x, chunk_z)` to `out`, lazily resolving only overlapping ring tasks.
    pub fn collect_strongholds_in_range(
        &self,
        seed: i64,
        placement: &ConcentricRingsStructurePlacement,
        chunk_x: i32,
        chunk_z: i32,
        range: i32,
        out: &mut Vec<(i32, i32)>,
    ) {
        if !RingKey::from(placement).valid() {
            return;
        }
        if let Some(cache) = self.variant_cache(seed, placement) {
            cache.collect_strongholds_in_range(seed, placement, chunk_x, chunk_z, range, out);
            return;
        }
        if let Some(Some(chunks)) = self.stronghold_chunks.get() {
            for &(cx, cz) in chunks {
                if (cx - chunk_x).abs() <= range && (cz - chunk_z).abs() <= range {
                    out.push((cx, cz));
                }
            }
            return;
        }

        let bounds = self.stronghold_bounds(seed, placement);
        let max_dx = i64::from(chunk_x.abs() + range);
        let max_dz = i64::from(chunk_z.abs() + range);
        let min_dx = i64::from((chunk_x.abs() - range).max(0));
        let min_dz = i64::from((chunk_z.abs() - range).max(0));
        if max_dx * max_dx + max_dz * max_dz < bounds.min_radius_sq
            || min_dx * min_dx + min_dz * min_dz > bounds.max_radius_sq
        {
            return;
        }

        let task_range = 7 + range;
        for (i, task) in bounds.tasks.iter().enumerate() {
            if (chunk_x - task.initial_x).abs() <= task_range
                && (chunk_z - task.initial_z).abs() <= task_range
            {
                let (sx, sz) = self.resolve_ring_task(bounds, seed, i);
                if (sx - chunk_x).abs() <= range && (sz - chunk_z).abs() <= range {
                    out.push((sx, sz));
                }
            }
        }
    }

    #[must_use]
    pub fn calculate_strongholds_without_biomes(
        seed: i64,
        placement: &ConcentricRingsStructurePlacement,
    ) -> Vec<(i32, i32)> {
        let distance_param = f64::from(placement.distance);
        let mut spread = placement.spread;
        let count = placement.count;

        let mut random = LegacyRand::from_seed(seed as u64);
        let mut angle = random.next_f64() * PI * 2.0;
        let mut position_in_circle = 0;
        let mut circle = 0;

        let mut chunks = Vec::with_capacity(count as usize);

        for i in 0..count {
            let dist = 4.0 * distance_param
                + distance_param * f64::from(circle) * 6.0
                + (random.next_f64() - 0.5) * (distance_param * 2.5);

            let initial_x = (angle.cos() * dist + 0.5).floor() as i32;
            let initial_z = (angle.sin() * dist + 0.5).floor() as i32;

            chunks.push((initial_x, initial_z));

            angle += (PI * 2.0) / f64::from(spread);
            position_in_circle += 1;

            if position_in_circle == spread {
                circle += 1;
                position_in_circle = 0;

                spread += 2 * spread / (circle + 1);
                spread = spread.min(count - i);
                angle += random.next_f64() * PI * 2.0;
            }
        }

        chunks
    }

    /// Retrieves the list of chunk coordinates for Concentric Ring structures.
    /// If the cache is empty, it calculates the 128 ring positions.
    pub fn get_or_calculate_strongholds(
        &self,
        seed: i64,
        placement: &ConcentricRingsStructurePlacement,
        multi_noise: Option<&ProtoMultiNoiseRouter>,
    ) -> &[(i32, i32)] {
        if self.stronghold_job.is_some() {
            return self.get_stronghold_chunks();
        }
        // A panic here leaves the cell empty, so the next caller retries instead of waiting.
        self.stronghold_chunks.get_or_init(|| {
            Some(multi_noise.map_or_else(
                || {
                    let random_config = crate::GlobalRandomConfig::new(seed as u64, false);
                    let base = pumpkin_data::noise_router::BaseNoiseRouters::from_dimension(&pumpkin_data::dimension::Dimension::OVERWORLD);
                    let base_router = crate::generation::noise::router::proto_noise_router::ProtoNoiseRouters::generate(base, &random_config);
                    Self::calculate_strongholds(seed, placement, &base_router.multi_noise)
                },
                |multi_noise| Self::calculate_strongholds(seed, placement, multi_noise),
            ))
        }).as_deref().unwrap_or_default()
    }
}

impl Default for GlobalStructureCache {
    fn default() -> Self {
        Self::new()
    }
}

#[must_use]
pub fn should_generate_structure(
    placement: &StructurePlacement,
    calculator: &StructurePlacementCalculator,
    chunk_x: i32,
    chunk_z: i32,
    global_cache: &GlobalStructureCache,
) -> bool {
    is_start_chunk(
        &placement.placement_type,
        calculator,
        chunk_x,
        chunk_z,
        placement.salt,
        global_cache,
    ) && apply_frequency_reduction(
        placement.frequency_reduction_method,
        calculator.seed,
        chunk_x,
        chunk_z,
        placement.salt,
        placement.frequency.unwrap_or(1.0),
    ) && !placement.exclusion_zone.as_ref().is_some_and(|zone| {
        zone.other_sets.iter().any(|name| {
            let name = name.strip_prefix("minecraft:").unwrap_or(name);
            StructureSet::get(name).is_some_and(|set| {
                (chunk_x - zone.chunk_count..=chunk_x + zone.chunk_count).any(|x| {
                    (chunk_z - zone.chunk_count..=chunk_z + zone.chunk_count).any(|z| {
                        should_generate_structure(&set.placement, calculator, x, z, global_cache)
                    })
                })
            })
        })
    })
}

fn apply_frequency_reduction(
    method: Option<FrequencyReductionMethod>,
    seed: i64,
    chunk_x: i32,
    chunk_z: i32,
    salt: u32,
    frequency: f32,
) -> bool {
    if frequency >= 1.0 {
        return true;
    }

    let method = method.unwrap_or(FrequencyReductionMethod::Default);
    should_generate_frequency(method, seed, chunk_x, chunk_z, salt, frequency)
}

fn should_generate_frequency(
    method: FrequencyReductionMethod,
    seed: i64,
    chunk_x: i32,
    chunk_z: i32,
    salt: u32,
    frequency: f32,
) -> bool {
    match method {
        FrequencyReductionMethod::Default => {
            let region_seed = get_large_feature_with_salt(seed, salt as i32, chunk_x, chunk_z);
            let mut random = LegacyRand::from_seed(region_seed);
            random.next_f32() < frequency
        }
        FrequencyReductionMethod::LegacyType1 => {
            let x = chunk_x >> 4;
            let z = chunk_z >> 4;
            let mut random = LegacyRand::from_seed((i64::from(x ^ (z << 4)) ^ seed) as u64);
            random.next_i32();
            random.next_bounded_i32((1.0 / frequency) as i32) == 0
        }
        FrequencyReductionMethod::LegacyType2 => {
            let region_seed = get_large_feature_with_salt(seed, chunk_x, chunk_z, 10387320);
            let mut random = LegacyRand::from_seed(region_seed);
            random.next_f32() < frequency
        }
        FrequencyReductionMethod::LegacyType3 => {
            let feature_seed = get_large_feature_seed(seed as u64, chunk_x, chunk_z);
            let mut random = LegacyRand::from_seed(feature_seed);
            random.next_f64() < f64::from(frequency)
        }
    }
}

fn is_start_chunk(
    placement_type: &StructurePlacementType,
    calculator: &StructurePlacementCalculator,
    chunk_x: i32,
    chunk_z: i32,
    salt: u32,
    global_cache: &GlobalStructureCache,
) -> bool {
    match placement_type {
        StructurePlacementType::RandomSpread(placement) => {
            is_start_chunk_random_spread(placement, calculator, chunk_x, chunk_z, salt)
        }
        StructurePlacementType::ConcentricRings(placement) => {
            global_cache.is_stronghold_chunk(calculator.seed, placement, chunk_x, chunk_z)
        }
    }
}

/// Predicts the exact chunk (X, Z) where a structure will attempt to spawn in a given Region (rx, rz).
#[must_use]
pub fn get_structure_chunk_in_region(
    placement: &RandomSpreadStructurePlacement,
    seed: i64,
    rx: i32,
    rz: i32,
    salt: u32,
) -> (i32, i32) {
    let region_seed = get_region_seed(seed as u64, rx, rz, salt);
    let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(region_seed));

    let bound = placement.spacing - placement.separation;
    let spread_type = placement.spread_type.unwrap_or(SpreadType::Linear);

    let rand_x = spread_type.get(&mut random, bound);
    let rand_z = spread_type.get(&mut random, bound);

    (
        rx * placement.spacing + rand_x,
        rz * placement.spacing + rand_z,
    )
}

fn get_start_chunk_random_spread(
    placement: &RandomSpreadStructurePlacement,
    seed: i64,
    chunk_x: i32,
    chunk_z: i32,
    salt: u32,
) -> (i32, i32) {
    // 1. Find the region
    let rx = floor_div(chunk_x, placement.spacing);
    let rz = floor_div(chunk_z, placement.spacing);

    // 2. Get the structure chunk for that region
    get_structure_chunk_in_region(placement, seed, rx, rz, salt)
}

fn is_start_chunk_random_spread(
    placement: &RandomSpreadStructurePlacement,
    calculator: &StructurePlacementCalculator,
    chunk_x: i32,
    chunk_z: i32,
    salt: u32,
) -> bool {
    let pos = get_start_chunk_random_spread(placement, calculator.seed, chunk_x, chunk_z, salt);
    (chunk_x == pos.0) && (chunk_z == pos.1)
}
#[cfg(test)]
mod tests {
    use pumpkin_data::structures::{
        ExclusionZone, RandomSpreadStructurePlacement, StructurePlacement,
        StructurePlacementCalculator, StructurePlacementType, StructureSet,
    };
    use pumpkin_util::random::{
        RandomGenerator, RandomImpl, get_region_seed, legacy_rand::LegacyRand,
    };

    use crate::generation::structure::placement::{
        GlobalStructureCache, apply_frequency_reduction, get_start_chunk_random_spread,
        is_start_chunk, should_generate_structure,
    };

    #[test]
    fn separate_ring_placements_share_only_their_own_layout() {
        use crate::biome::{ActiveBiomeSupplier, FixedBiomeSupplier};
        use crate::generation::noise::router::proto_noise_router::ProtoNoiseRouters;
        use pumpkin_data::structures::ConcentricRingsStructurePlacement;
        use pumpkin_data::{biome::Biome, dimension::Dimension, noise_router::BaseNoiseRouters};
        let seed = 42;
        let router = ProtoNoiseRouters::generate(
            BaseNoiseRouters::from_dimension(&Dimension::OVERWORLD),
            &crate::GlobalRandomConfig::new(seed as u64, false),
        );
        let cache = GlobalStructureCache::for_generator(
            seed,
            None,
            &router.multi_noise,
            ActiveBiomeSupplier::Fixed(FixedBiomeSupplier::new(&Biome::PLAINS)),
        );
        let near = ConcentricRingsStructurePlacement {
            distance: 8,
            spread: 2,
            count: 2,
            preferred_biomes: "#moddedmc:missing",
        };
        let far = ConcentricRingsStructurePlacement {
            distance: 64,
            spread: 2,
            count: 3,
            preferred_biomes: "#moddedmc:missing",
        };
        let near_cache = cache.variant_cache(seed, &near).unwrap();
        let far_cache = cache.variant_cache(seed, &far).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&near_cache, &far_cache));
        assert!(std::sync::Arc::ptr_eq(
            &near_cache,
            &cache.variant_cache(seed, &near).unwrap()
        ));
        let near_chunks = near_cache.get_stronghold_chunks();
        let far_chunks = far_cache.get_stronghold_chunks();
        assert_eq!(near_chunks.len(), 2);
        assert_eq!(far_chunks.len(), 3);
        for &(x, z) in near_chunks {
            assert!(cache.is_stronghold_chunk(seed, &near, x, z));
            assert!(!cache.is_stronghold_chunk(seed, &far, x, z));
        }
        assert!(
            matches!(cache.try_get_ring_chunks(seed, &far), super::RingLayout::Ready(chunks) if chunks == far_chunks)
        );
    }

    #[test]
    fn concurrent_structure_requests_share_computation() {
        use std::sync::{
            Barrier,
            atomic::{AtomicUsize, Ordering},
        };
        use std::time::Duration;

        let cache = GlobalStructureCache::new();
        let requests = Barrier::new(8);
        let computations = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    requests.wait();
                    cache.get_or_compute_structure_start(
                        pumpkin_data::structures::StructureKeys::AncientCity,
                        0,
                        0,
                        || {
                            computations.fetch_add(1, Ordering::Relaxed);
                            std::thread::sleep(Duration::from_millis(20));
                            None
                        },
                    );
                });
            }
        });
        assert_eq!(computations.load(Ordering::Relaxed), 1);
        cache.get_or_compute_structure_start(
            pumpkin_data::structures::StructureKeys::AncientCity,
            0,
            0,
            || {
                computations.fetch_add(1, Ordering::Relaxed);
                None
            },
        );
        assert_eq!(computations.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn get_start_chunk_random() {
        let region_seed = get_region_seed(123, 1, 1, 14357620);
        let mut random = RandomGenerator::Legacy(LegacyRand::from_seed(region_seed));
        assert_eq!(random.next_bounded_i32(32 - 8), 8);
    }

    #[test]
    fn get_start_chunk() {
        let random = RandomSpreadStructurePlacement {
            spacing: 32,
            separation: 8,
            spread_type: None,
        };
        let (x, z) = get_start_chunk_random_spread(&random, 123, 1, 1, 14357620);
        assert_eq!(x, 5);
        assert_eq!(z, 4);
    }

    #[test]
    fn pillager_outposts_respect_the_village_exclusion_zone() -> Result<(), &'static str> {
        let seed = 0;
        let calculator = StructurePlacementCalculator::new(seed);
        let cache = GlobalStructureCache::new();
        let outposts = &StructureSet::PILLAGER_OUTPOSTS;
        let villages = &StructureSet::VILLAGES;
        let excluded = (-1002, -595);
        assert!(is_start_chunk(
            &outposts.placement.placement_type,
            &calculator,
            excluded.0,
            excluded.1,
            outposts.placement.salt,
            &cache,
        ));
        assert!(apply_frequency_reduction(
            outposts.placement.frequency_reduction_method,
            seed,
            excluded.0,
            excluded.1,
            outposts.placement.salt,
            outposts.placement.frequency.unwrap(),
        ));
        assert!((-10..=10).any(|dx| {
            (-10..=10).any(|dz| {
                is_start_chunk(
                    &villages.placement.placement_type,
                    &calculator,
                    excluded.0 + dx,
                    excluded.1 + dz,
                    villages.placement.salt,
                    &cache,
                )
            })
        }));

        assert!(!should_generate_structure(
            &outposts.placement,
            &calculator,
            excluded.0,
            excluded.1,
            &cache,
        ));
        let placement = &outposts.placement;
        let StructurePlacementType::RandomSpread(spread) = &placement.placement_type else {
            return Err("pillager outposts must use random spread");
        };
        let multiple_sets = StructurePlacement {
            locate_offset: placement.locate_offset,
            frequency_reduction_method: placement.frequency_reduction_method,
            frequency: placement.frequency,
            salt: placement.salt,
            exclusion_zone: Some(ExclusionZone {
                other_sets: &["test:absent", "minecraft:villages"],
                chunk_count: 10,
            }),
            placement_type: StructurePlacementType::RandomSpread(RandomSpreadStructurePlacement {
                spacing: spread.spacing,
                separation: spread.separation,
                spread_type: spread.spread_type,
            }),
        };
        assert!(!should_generate_structure(
            &multiple_sets,
            &calculator,
            excluded.0,
            excluded.1,
            &cache,
        ));
        Ok(())
    }
}
