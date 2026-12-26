use pumpkin_worldgen_model::biome::ClimateEntry;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::sync::LazyLock;

#[cfg(test)]
use pumpkin_data::chunk::BiomeTree;
use pumpkin_data::chunk::{
    Biome, FlatBiomeNode, NETHER_FLAT_BIOME_TREE, OVERWORLD_FLAT_BIOME_TREE, StaticFlatBiomeTree,
};

use self::position_finder::default_distance_metric;
use crate::generation::{
    native_biomes::Selection, noise::router::multi_noise_sampler::MultiNoiseSampler,
};
pub mod cached_chunk_resolver;
pub mod custom;
pub mod end;
pub mod multi_noise;
pub mod position_finder;
pub(crate) mod registry;

pub use position_finder::{
    Climate, ClimateSampler, DistanceMetric, FittestPositionFinder, FittestPositionFinderResult,
    ParameterList, RTree, RTreeLeaf, RTreeNode, RTreeSubTree, SpawnFinder, SpawnFinderResult,
};
pub use pumpkin_data::chunk::{
    Parameter, ParameterPoint, ParameterRange, TargetPoint, quantize_coord, unquantize_coord,
};

#[cfg(target_arch = "x86_64")]
static HAS_AVX2: LazyLock<bool> = LazyLock::new(|| std::arch::is_x86_feature_detected!("avx2"));

fn compute_root_bounds(tree: &StaticFlatBiomeTree) -> FlatBiomeNode {
    let mut min = [i16::MAX; 7];
    let mut max = [i16::MIN; 7];
    for node in &tree.nodes[..tree.root_len] {
        for d in 0..7 {
            if node.min[d] < min[d] {
                min[d] = node.min[d];
            }
            if node.max[d] > max[d] {
                max[d] = node.max[d];
            }
        }
    }
    FlatBiomeNode {
        min,
        max,
        child_or_leaf: 0,
        len: 0,
    }
}

static OVERWORLD_ROOT_BOUNDS: LazyLock<FlatBiomeNode> =
    LazyLock::new(|| compute_root_bounds(&OVERWORLD_FLAT_BIOME_TREE));
static NETHER_ROOT_BOUNDS: LazyLock<FlatBiomeNode> =
    LazyLock::new(|| compute_root_bounds(&NETHER_FLAT_BIOME_TREE));

#[inline]
fn root_bounds_for(kind: FlatTreeKind) -> &'static FlatBiomeNode {
    match kind {
        FlatTreeKind::Overworld => &OVERWORLD_ROOT_BOUNDS,
        FlatTreeKind::Nether => &NETHER_ROOT_BOUNDS,
    }
}

#[inline]
/// 26.4 `Climate.Parameter.distance`: `max` is exclusive, so a point at `max` is 1 away.
fn flat_node_squared_distance(node: &FlatBiomeNode, p: &[i32; 7]) -> i64 {
    let d0 = (p[0] - i32::from(node.max[0]) + 1)
        .max(i32::from(node.min[0]) - p[0])
        .max(0) as i64;
    let d1 = (p[1] - i32::from(node.max[1]) + 1)
        .max(i32::from(node.min[1]) - p[1])
        .max(0) as i64;
    let d2 = (p[2] - i32::from(node.max[2]) + 1)
        .max(i32::from(node.min[2]) - p[2])
        .max(0) as i64;
    let d3 = (p[3] - i32::from(node.max[3]) + 1)
        .max(i32::from(node.min[3]) - p[3])
        .max(0) as i64;
    let d4 = (p[4] - i32::from(node.max[4]) + 1)
        .max(i32::from(node.min[4]) - p[4])
        .max(0) as i64;
    let d5 = (p[5] - i32::from(node.max[5]) + 1)
        .max(i32::from(node.min[5]) - p[5])
        .max(0) as i64;
    let d6 = (p[6] - i32::from(node.max[6]) + 1)
        .max(i32::from(node.min[6]) - p[6])
        .max(0) as i64;
    d0 * d0 + d1 * d1 + d2 * d2 + d3 * d3 + d4 * d4 + d5 * d5 + d6 * d6
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn flat_node_squared_distance_avx2(
    node: &FlatBiomeNode,
    pv: std::arch::x86_64::__m256i,
    zero: std::arch::x86_64::__m256i,
    mask7: std::arch::x86_64::__m256i,
) -> i64 {
    use std::arch::x86_64::{
        __m128i, _mm_add_epi64, _mm_cvtsi128_si64, _mm_loadu_si128, _mm_unpackhi_epi64,
        _mm256_add_epi32, _mm256_add_epi64, _mm256_and_si256, _mm256_castsi256_si128,
        _mm256_cvtepi16_epi32, _mm256_extracti128_si256, _mm256_max_epi32, _mm256_mul_epi32,
        _mm256_set1_epi32, _mm256_srli_epi64, _mm256_sub_epi32,
    };
    // SAFETY: FlatBiomeNode is #[repr(C, align(32))] with 32 bytes total:
    // min starts at byte 0 (16 bytes readable: 0..14 = min[0..7], 14..16 = max[0], masked off by mask7).
    #[expect(clippy::cast_ptr_alignment)]
    let min128 = unsafe { _mm_loadu_si128(node.min.as_ptr().cast::<__m128i>()) };
    // SAFETY: max starts at byte 14 of the 32-byte FlatBiomeNode (16 bytes readable: 14..28 = max[0..7],
    // 28..30 = child_or_leaf, masked off by mask7).
    #[expect(clippy::cast_ptr_alignment)]
    let max128 = unsafe { _mm_loadu_si128(node.max.as_ptr().cast::<__m128i>()) };
    let minv = _mm256_cvtepi16_epi32(min128);
    let maxv = _mm256_cvtepi16_epi32(max128);
    let d = _mm256_max_epi32(
        _mm256_max_epi32(
            _mm256_add_epi32(_mm256_sub_epi32(pv, maxv), _mm256_set1_epi32(1)),
            _mm256_sub_epi32(minv, pv),
        ),
        zero,
    );
    let d = _mm256_and_si256(d, mask7);
    let even_sq = _mm256_mul_epi32(d, d);
    let odd = _mm256_srli_epi64(d, 32);
    let odd_sq = _mm256_mul_epi32(odd, odd);
    let sum4 = _mm256_add_epi64(even_sq, odd_sq);
    let hi = _mm256_extracti128_si256(sum4, 1);
    let lo = _mm256_castsi256_si128(sum4);
    let sum2 = _mm_add_epi64(lo, hi);
    let sum1 = _mm_add_epi64(sum2, _mm_unpackhi_epi64(sum2, sum2));
    _mm_cvtsi128_si64(sum1)
}

#[derive(Clone, Copy)]
struct CachedFlatLeaf {
    kind: FlatTreeKind,
    node_idx: usize,
    point: [i32; 7],
    biome: &'static Biome,
}

#[inline]
fn flat_tree_get_clamped(
    tree: &StaticFlatBiomeTree,
    kind: FlatTreeKind,
    p: &[i32; 7],
    cache: &mut Option<CachedFlatLeaf>,
) -> (&'static Biome, usize) {
    if let Some(prev) = cache
        && prev.kind == kind
        && *p == prev.point
    {
        return (prev.biome, prev.node_idx);
    }
    let lb = flat_node_squared_distance(root_bounds_for(kind), p);
    let (mut best_dist, mut best_idx) = if let Some(prev) = *cache
        && prev.kind == kind
    {
        let node = &tree.nodes[prev.node_idx];
        let dist = flat_node_squared_distance(node, p);
        if dist == lb {
            if let Some(c) = cache {
                c.point = *p;
            }
            return (prev.biome, prev.node_idx);
        }
        (dist, prev.node_idx)
    } else {
        (i64::MAX, 0)
    };
    #[cfg(target_arch = "x86_64")]
    if *HAS_AVX2 {
        // SAFETY: HAS_AVX2 guarantees AVX2 is supported on this CPU.
        unsafe { flat_tree_search_avx2_entry(tree, p, lb, &mut best_dist, &mut best_idx) };
    } else {
        flat_tree_search(
            tree.nodes,
            0,
            tree.root_len,
            p,
            lb,
            &mut best_dist,
            &mut best_idx,
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    flat_tree_search(
        tree.nodes,
        0,
        tree.root_len,
        p,
        lb,
        &mut best_dist,
        &mut best_idx,
    );
    let biome_id = (!tree.nodes[best_idx].child_or_leaf) as u8;
    let biome = Biome::vanilla_from_id(biome_id).unwrap_or(&Biome::THE_VOID);
    *cache = Some(CachedFlatLeaf {
        kind,
        node_idx: best_idx,
        point: *p,
        biome,
    });
    (biome, best_idx)
}

#[inline]
fn flat_tree_get(
    tree: &StaticFlatBiomeTree,
    kind: FlatTreeKind,
    p64: &[i64; 7],
    cache: &mut Option<CachedFlatLeaf>,
) -> &'static Biome {
    let p: [i32; 7] = [
        p64[0].clamp(-1_000_000_000, 1_000_000_000) as i32,
        p64[1].clamp(-1_000_000_000, 1_000_000_000) as i32,
        p64[2].clamp(-1_000_000_000, 1_000_000_000) as i32,
        p64[3].clamp(-1_000_000_000, 1_000_000_000) as i32,
        p64[4].clamp(-1_000_000_000, 1_000_000_000) as i32,
        p64[5].clamp(-1_000_000_000, 1_000_000_000) as i32,
        p64[6].clamp(-1_000_000_000, 1_000_000_000) as i32,
    ];
    flat_tree_get_clamped(tree, kind, &p, cache).0
}

#[inline]
fn flat_tree_search(
    nodes: &[FlatBiomeNode],
    start: usize,
    len: usize,
    p: &[i32; 7],
    lb: i64,
    best_dist: &mut i64,
    best_node: &mut usize,
) {
    let children = &nodes[start..start + len];
    for (i, node) in children.iter().enumerate() {
        let dist = flat_node_squared_distance(node, p);
        if dist >= *best_dist {
            continue;
        }
        if node.child_or_leaf < 0 {
            *best_dist = dist;
            *best_node = start + i;
            if dist == lb {
                return;
            }
        } else {
            flat_tree_search(
                nodes,
                node.child_or_leaf as usize,
                node.len as usize,
                p,
                lb,
                best_dist,
                best_node,
            );
            if *best_dist == lb {
                return;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn flat_tree_search_avx2_entry(
    tree: &StaticFlatBiomeTree,
    p: &[i32; 7],
    lb: i64,
    best_dist: &mut i64,
    best_node: &mut usize,
) {
    use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_setr_epi32, _mm256_setzero_si256};
    let p8 = [p[0], p[1], p[2], p[3], p[4], p[5], p[6], 0];
    // SAFETY: p8 is an 8-element i32 array (32 bytes), and _mm256_loadu_si256 allows unaligned loads.
    #[expect(clippy::cast_ptr_alignment)]
    let pv = unsafe { _mm256_loadu_si256(p8.as_ptr().cast::<__m256i>()) };
    let zero = _mm256_setzero_si256();
    let mask7 = _mm256_setr_epi32(-1, -1, -1, -1, -1, -1, -1, 0);
    // SAFETY: Caller guarantees AVX2 is enabled on this CPU.
    let _ = unsafe {
        flat_tree_search_avx2(
            tree.nodes,
            0,
            tree.root_len,
            pv,
            zero,
            mask7,
            lb,
            best_dist,
            best_node,
        )
    };
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[expect(clippy::too_many_arguments)]
unsafe fn flat_tree_search_avx2(
    nodes: &[FlatBiomeNode],
    start: usize,
    len: usize,
    pv: std::arch::x86_64::__m256i,
    zero: std::arch::x86_64::__m256i,
    mask7: std::arch::x86_64::__m256i,
    lb: i64,
    best_dist: &mut i64,
    best_node: &mut usize,
) -> bool {
    let children = &nodes[start..start + len];
    for (i, node) in children.iter().enumerate() {
        // SAFETY: Caller guarantees AVX2 is enabled on this CPU.
        let dist = unsafe { flat_node_squared_distance_avx2(node, pv, zero, mask7) };
        if dist >= *best_dist {
            continue;
        }
        if node.child_or_leaf < 0 {
            *best_dist = dist;
            *best_node = start + i;
            if dist == lb {
                return true;
            }
        } else {
            // SAFETY: Caller guarantees AVX2 is enabled on this CPU.
            if unsafe {
                flat_tree_search_avx2(
                    nodes,
                    node.child_or_leaf as usize,
                    node.len as usize,
                    pv,
                    zero,
                    mask7,
                    lb,
                    best_dist,
                    best_node,
                )
            } {
                return true;
            }
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlatTreeKind {
    Overworld,
    Nether,
}

static OVERWORLD_NON_SURFACE_BIOMES: std::sync::LazyLock<FxHashSet<u16>> =
    std::sync::LazyLock::new(|| {
        let mut out = FxHashSet::default();
        for node in OVERWORLD_FLAT_BIOME_TREE.nodes {
            if node.child_or_leaf < 0 {
                let dmin = node.min[4];
                let dmax = node.max[4];
                if !((dmin == 0 && dmax == 0) || (dmin == 10_000 && dmax == 10_000)) {
                    out.insert(u16::from((!node.child_or_leaf) as u8));
                }
            }
        }
        out
    });

thread_local! {
    /// A shortcut; check if last used biome is what we should use.
    ///
    /// Keyed by the tree the leaf came from. `BiomeTree::get` seeds its search distance from
    /// this leaf and only accepts strictly closer nodes, so a leaf cached from one dimension's
    /// tree would otherwise beat every node of another's and be returned unchanged. Vanilla
    /// stores `lastResult` on the `RTree` itself rather than sharing one across all of them.
    static LAST_FLAT_LEAF: RefCell<Option<CachedFlatLeaf>> =
        const { RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn seed_nether_cache_for_test(previous: Option<&'static BiomeTree>) {
    LAST_FLAT_LEAF.with_borrow_mut(|cache| {
        *cache = None;
        if let Some(BiomeTree::Leaf { parameters, biome }) = previous {
            let point = std::array::from_fn(|i| parameters[i].min);
            assert_eq!(
                flat_tree_get(&NETHER_FLAT_BIOME_TREE, FlatTreeKind::Nether, &point, cache),
                *biome
            );
        }
    });
}

pub fn reset_last_biome_leaf() {
    LAST_FLAT_LEAF.with_borrow_mut(|last_result| *last_result = None);
}

pub trait BiomeSupplier {
    fn biome(&self, x: i32, y: i32, z: i32, noise: &mut MultiNoiseSampler<'_>) -> &'static Biome;

    /// Conservative column pre-check before sampling 3D terrain height for a structure start.
    ///
    /// Returns `Some(false)` only when it is guaranteed that no `y` in the column `(x, z)` can
    /// resolve to a biome in `allowed_biomes`. Returns `None` when the exact `y` must be checked.
    fn column_can_match_biomes(
        &self,
        _x: i32,
        _z: i32,
        _allowed_biomes: &[u16],
        _noise: &mut MultiNoiseSampler<'_>,
    ) -> Option<bool> {
        None
    }

    /// Populate a chunk's biome array in vanilla section -> x -> y -> z order.
    #[expect(clippy::too_many_arguments)]
    fn fill_chunk_biomes(
        &self,
        start_biome_x: i32,
        start_biome_z: i32,
        bottom_section: i32,
        top_section: i32,
        min_biome_y: i32,
        biomes_per_section: i32,
        noise: &mut MultiNoiseSampler<'_>,
        mut write_biome: impl FnMut(i32, i32, i32, u8),
    ) where
        Self: Sized,
    {
        for sec in bottom_section..=top_section {
            let start_biome_y = sec * biomes_per_section;
            for x in 0..biomes_per_section {
                for y in 0..biomes_per_section {
                    for z in 0..biomes_per_section {
                        let biome = self.biome(
                            start_biome_x + x,
                            start_biome_y + y,
                            start_biome_z + z,
                            noise,
                        );
                        write_biome(x, start_biome_y + y - min_biome_y, z, biome.id);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct MultiNoiseBiomeSupplier {
    tree: StaticFlatBiomeTree,
    flat_kind: FlatTreeKind,
}

impl MultiNoiseBiomeSupplier {
    pub const OVERWORLD: Self = Self::new(OVERWORLD_FLAT_BIOME_TREE, FlatTreeKind::Overworld);
    pub const NETHER: Self = Self::new(NETHER_FLAT_BIOME_TREE, FlatTreeKind::Nether);

    #[must_use]
    pub fn from_preset(preset: &str) -> Option<Self> {
        let preset = preset.strip_prefix("minecraft:").unwrap_or(preset);
        match preset {
            "overworld" | "large_biomes" | "amplified" => Some(Self::OVERWORLD),
            "nether" => Some(Self::NETHER),
            _ => None,
        }
    }

    const fn new(tree: StaticFlatBiomeTree, flat_kind: FlatTreeKind) -> Self {
        Self { tree, flat_kind }
    }
}

impl MultiNoiseBiomeSupplier {
    fn biome_at_point(&self, point: &TargetPoint) -> &'static Biome {
        let point_list = point.convert_to_list();
        LAST_FLAT_LEAF.with_borrow_mut(|last_result| {
            flat_tree_get(&self.tree, self.flat_kind, &point_list, last_result)
        })
    }
}

impl BiomeSupplier for MultiNoiseBiomeSupplier {
    fn biome(&self, x: i32, y: i32, z: i32, noise: &mut MultiNoiseSampler<'_>) -> &'static Biome {
        self.biome_at_point(&noise.sample(x, y, z))
    }

    fn column_can_match_biomes(
        &self,
        x: i32,
        z: i32,
        allowed_biomes: &[u16],
        noise: &mut MultiNoiseSampler<'_>,
    ) -> Option<bool> {
        if self.flat_kind != FlatTreeKind::Overworld {
            return None;
        }
        let non_surface = &*OVERWORLD_NON_SURFACE_BIOMES;
        if allowed_biomes.iter().any(|id| non_surface.contains(id)) {
            return None;
        }
        let point = noise.sample_surface_zero_depth(x, z)?;
        let surface_biome = self.biome_at_point(&point);
        if allowed_biomes.contains(&(surface_biome.id as u16)) {
            None
        } else {
            Some(false)
        }
    }

    #[expect(clippy::too_many_lines)]
    fn fill_chunk_biomes(
        &self,
        start_biome_x: i32,
        start_biome_z: i32,
        bottom_section: i32,
        top_section: i32,
        min_biome_y: i32,
        biomes_per_section: i32,
        noise: &mut MultiNoiseSampler<'_>,
        mut write_biome: impl FnMut(i32, i32, i32, u8),
    ) {
        let total_y = ((top_section - bottom_section + 1).max(0) * biomes_per_section) as usize;
        if min_biome_y == bottom_section * biomes_per_section
            && biomes_per_section > 0
            && let Some(vol) = noise.column_2d_with_depth(
                start_biome_x,
                start_biome_z,
                min_biome_y,
                biomes_per_section as usize,
                total_y,
            )
        {
            #[derive(Clone, Copy)]
            struct DepthLock {
                d0: i32,
                prev_node: Option<usize>,
                best_node: usize,
                biome: &'static Biome,
            }
            let root = root_bounds_for(self.flat_kind);
            let root_min_depth = i32::from(root.min[4]);
            let root_max_depth = i32::from(root.max[4]);
            let cols_i32: [[i32; 5]; 16] = std::array::from_fn(|i| {
                let c = vol.cols[i];
                [
                    c[0].clamp(-1_000_000_000, 1_000_000_000) as i32,
                    c[1].clamp(-1_000_000_000, 1_000_000_000) as i32,
                    c[2].clamp(-1_000_000_000, 1_000_000_000) as i32,
                    c[3].clamp(-1_000_000_000, 1_000_000_000) as i32,
                    c[4].clamp(-1_000_000_000, 1_000_000_000) as i32,
                ]
            });
            // Exact monotonicity lock preserving vanilla's `sec -> x -> y -> z`
            // `lastResult` tie-break history: `(d0, entry_prev_node, best_node, biome)`.
            // When `entry_prev_node` matches and `depth <= d0 <= root_min_depth` with
            // `best.min[4] == root_min_depth`, every other leaf L (including `prev`)
            // satisfies `L.min[4] >= best.min[4]`, so `dist(L) - dist(best)` can only
            // grow as `depth` decreases; `best` and tie-breaking are bit-identical.
            // Symmetric for `depth >= d0 >= root_max_depth` with `best.max[4] == root_max_depth`.
            let mut surface_locks: [Option<DepthLock>; 16] = [None; 16];
            let mut deep_locks: [Option<DepthLock>; 16] = [None; 16];

            LAST_FLAT_LEAF.with_borrow_mut(|last_result| {
                for sec in bottom_section..=top_section {
                    let start_rel_y = ((sec - bottom_section) * biomes_per_section) as usize;
                    for x in 0..vol.size_x {
                        for y in 0..biomes_per_section as usize {
                            let rel_y = start_rel_y + y;
                            for z in 0..vol.size_z {
                                let col_idx = x + z * vol.size_x;
                                let c = cols_i32[col_idx];
                                let depth =
                                    multi_noise::to_long(vol.depth[col_idx * vol.size_y + rel_y])
                                        .clamp(-1_000_000_000, 1_000_000_000)
                                        as i32;
                                let p: [i32; 7] = [c[0], c[1], c[2], c[3], depth, c[4], 0];
                                let entry_prev = last_result
                                    .filter(|prev| prev.kind == self.flat_kind)
                                    .map(|prev| prev.node_idx);

                                if let Some(lock) = surface_locks[col_idx]
                                    && depth <= lock.d0
                                    && entry_prev == lock.prev_node
                                {
                                    *last_result = Some(CachedFlatLeaf {
                                        kind: self.flat_kind,
                                        node_idx: lock.best_node,
                                        point: p,
                                        biome: lock.biome,
                                    });
                                    write_biome(x as i32, rel_y as i32, z as i32, lock.biome.id);
                                    continue;
                                }
                                if let Some(lock) = deep_locks[col_idx]
                                    && depth >= lock.d0
                                    && entry_prev == lock.prev_node
                                {
                                    *last_result = Some(CachedFlatLeaf {
                                        kind: self.flat_kind,
                                        node_idx: lock.best_node,
                                        point: p,
                                        biome: lock.biome,
                                    });
                                    write_biome(x as i32, rel_y as i32, z as i32, lock.biome.id);
                                    continue;
                                }

                                let (biome, node_idx) = flat_tree_get_clamped(
                                    &self.tree,
                                    self.flat_kind,
                                    &p,
                                    last_result,
                                );
                                let node = &self.tree.nodes[node_idx];
                                if depth <= root_min_depth
                                    && i32::from(node.min[4]) == root_min_depth
                                {
                                    surface_locks[col_idx] = Some(DepthLock {
                                        d0: depth,
                                        prev_node: entry_prev,
                                        best_node: node_idx,
                                        biome,
                                    });
                                } else if depth >= root_max_depth
                                    && i32::from(node.max[4]) == root_max_depth
                                {
                                    deep_locks[col_idx] = Some(DepthLock {
                                        d0: depth,
                                        prev_node: entry_prev,
                                        best_node: node_idx,
                                        biome,
                                    });
                                }
                                write_biome(x as i32, rel_y as i32, z as i32, biome.id);
                            }
                        }
                    }
                }
            });
            return;
        }
        LAST_FLAT_LEAF.with_borrow_mut(|last_result| {
            for sec in bottom_section..=top_section {
                let start_biome_y = sec * biomes_per_section;
                for x in 0..biomes_per_section {
                    for y in 0..biomes_per_section {
                        for z in 0..biomes_per_section {
                            let point = noise.sample(
                                start_biome_x + x,
                                start_biome_y + y,
                                start_biome_z + z,
                            );
                            let point_list = point.convert_to_list();
                            let biome =
                                flat_tree_get(&self.tree, self.flat_kind, &point_list, last_result);
                            write_biome(x, start_biome_y + y - min_biome_y, z, biome.id);
                        }
                    }
                }
            }
        });
    }
}

#[derive(Clone, Copy)]
pub struct FixedBiomeSupplier {
    pub biome: &'static Biome,
}

impl FixedBiomeSupplier {
    #[must_use]
    pub const fn new(biome: &'static Biome) -> Self {
        Self { biome }
    }
}

impl BiomeSupplier for FixedBiomeSupplier {
    fn biome(
        &self,
        _x: i32,
        _y: i32,
        _z: i32,
        _noise: &mut MultiNoiseSampler<'_>,
    ) -> &'static Biome {
        self.biome
    }

    fn column_can_match_biomes(
        &self,
        _x: i32,
        _z: i32,
        allowed_biomes: &[u16],
        _noise: &mut MultiNoiseSampler<'_>,
    ) -> Option<bool> {
        Some(allowed_biomes.contains(&(self.biome.id as u16)))
    }
}

type ClimateTree = RTree<&'static Biome>;

thread_local! {
    static LAST_RUNTIME_LEAF: RefCell<FxHashMap<usize, &'static RTreeLeaf<&'static Biome>>> =
        RefCell::default();
}

/// Releases the per-thread biome runtime leaf cache map.
pub(crate) fn clear_thread_local_biome_cache() {
    let _ = LAST_RUNTIME_LEAF.try_with(|cell| {
        if let Ok(mut map) = cell.try_borrow_mut() {
            *map = FxHashMap::default();
        }
    });
}

fn direct_biome(tree: &'static ClimateTree, point: &TargetPoint) -> &'static Biome {
    LAST_RUNTIME_LEAF.with_borrow_mut(|cache| {
        cache
            .entry(std::ptr::from_ref(tree).addr())
            .and_modify(|leaf| {
                *leaf = tree.find_leaf(point, Some(*leaf), &default_distance_metric);
            })
            .or_insert_with(|| tree.find_leaf(point, None, &default_distance_metric))
            .value
    })
}

#[derive(Clone, Copy)]
enum MultiNoiseSource {
    Preset(MultiNoiseBiomeSupplier),
    Direct(&'static ClimateTree),
}

#[derive(Clone, Copy)]
pub struct NativeMultiNoiseSupplier {
    base: MultiNoiseSource,
    selection: Selection,
}

impl NativeMultiNoiseSupplier {
    const fn base(self) -> ActiveBiomeSupplier {
        match self.base {
            MultiNoiseSource::Preset(supplier) => ActiveBiomeSupplier::MultiNoise(supplier),
            MultiNoiseSource::Direct(tree) => ActiveBiomeSupplier::DirectMultiNoise(tree),
        }
    }
}

#[derive(Clone, Copy)]
pub enum ActiveBiomeSupplier {
    MultiNoise(MultiNoiseBiomeSupplier),
    DirectMultiNoise(&'static ClimateTree),
    NativeMultiNoise(NativeMultiNoiseSupplier),
    Checkerboard {
        biomes: &'static [&'static Biome],
        bit_shift: u32,
    },
    End(end::TheEndBiomeSupplier),
    Fixed(FixedBiomeSupplier),
}

impl BiomeSupplier for ActiveBiomeSupplier {
    fn biome(&self, x: i32, y: i32, z: i32, noise: &mut MultiNoiseSampler<'_>) -> &'static Biome {
        match self {
            Self::MultiNoise(supplier) => supplier.biome(x, y, z, noise),
            Self::DirectMultiNoise(tree) => direct_biome(tree, &noise.sample(x, y, z)),
            Self::NativeMultiNoise(supplier) => {
                let climate = noise.sample(x, y, z);
                let original = match supplier.base {
                    MultiNoiseSource::Preset(preset) => preset.biome_at_point(&climate),
                    MultiNoiseSource::Direct(tree) => direct_biome(tree, &climate),
                };
                supplier
                    .selection
                    .select([x, y, z], climate, original, noise)
            }
            Self::Checkerboard { biomes, bit_shift } => {
                let column = (x >> bit_shift).wrapping_add(z >> bit_shift);
                biomes[column.rem_euclid(biomes.len() as i32) as usize]
            }
            Self::End(supplier) => supplier.biome(x, y, z, noise),
            Self::Fixed(supplier) => supplier.biome(x, y, z, noise),
        }
    }

    fn column_can_match_biomes(
        &self,
        x: i32,
        z: i32,
        allowed_biomes: &[u16],
        noise: &mut MultiNoiseSampler<'_>,
    ) -> Option<bool> {
        match self {
            Self::MultiNoise(supplier) => {
                supplier.column_can_match_biomes(x, z, allowed_biomes, noise)
            }
            Self::Checkerboard { biomes, bit_shift } => {
                let column = (x >> bit_shift).wrapping_add(z >> bit_shift);
                let biome = biomes[column.rem_euclid(biomes.len() as i32) as usize];
                Some(allowed_biomes.contains(&(biome.id as u16)))
            }
            Self::End(supplier) => supplier.column_can_match_biomes(x, z, allowed_biomes, noise),
            Self::Fixed(supplier) => supplier.column_can_match_biomes(x, z, allowed_biomes, noise),
            Self::DirectMultiNoise(_) | Self::NativeMultiNoise(_) => None,
        }
    }

    fn fill_chunk_biomes(
        &self,
        start_biome_x: i32,
        start_biome_z: i32,
        bottom_section: i32,
        top_section: i32,
        min_biome_y: i32,
        biomes_per_section: i32,
        noise: &mut MultiNoiseSampler<'_>,
        write_biome: impl FnMut(i32, i32, i32, u8),
    ) {
        if let Self::MultiNoise(supplier) = self {
            supplier.fill_chunk_biomes(
                start_biome_x,
                start_biome_z,
                bottom_section,
                top_section,
                min_biome_y,
                biomes_per_section,
                noise,
                write_biome,
            );
            return;
        }
        let mut write_biome = write_biome;
        for sec in bottom_section..=top_section {
            let start_biome_y = sec * biomes_per_section;
            for x in 0..biomes_per_section {
                for y in 0..biomes_per_section {
                    for z in 0..biomes_per_section {
                        let biome = self.biome(
                            start_biome_x + x,
                            start_biome_y + y,
                            start_biome_z + z,
                            noise,
                        );
                        write_biome(x, start_biome_y + y - min_biome_y, z, biome.id);
                    }
                }
            }
        }
    }
}

impl ActiveBiomeSupplier {
    pub(crate) fn with_native(self, seed: u64, dimension: &'static str) -> Self {
        let base = match self {
            Self::MultiNoise(preset) => MultiNoiseSource::Preset(preset),
            Self::DirectMultiNoise(tree) => MultiNoiseSource::Direct(tree),
            _ => return self,
        };
        Selection::for_dimension(seed, dimension).map_or(self, |selection| {
            Self::NativeMultiNoise(NativeMultiNoiseSupplier { base, selection })
        })
    }

    pub(crate) fn native_candidates(self) -> impl Iterator<Item = &'static Biome> {
        let selection = match self {
            Self::NativeMultiNoise(supplier) => Some(supplier.selection),
            _ => None,
        };
        selection.into_iter().flat_map(Selection::candidates)
    }

    pub(crate) const fn base(self) -> Self {
        match self {
            Self::NativeMultiNoise(supplier) => supplier.base(),
            _ => self,
        }
    }

    #[must_use]
    pub fn possible_biomes(&self) -> FxHashSet<u16> {
        match self {
            Self::MultiNoise(supplier) => supplier
                .tree
                .nodes
                .iter()
                .filter(|node| node.child_or_leaf < 0)
                .map(|node| u16::from((!node.child_or_leaf) as u8))
                .collect(),
            Self::DirectMultiNoise(tree) => {
                fn collect(node: &RTreeNode<&Biome>, biomes: &mut FxHashSet<u16>) {
                    match node {
                        RTreeNode::Leaf(leaf) => {
                            biomes.insert(u16::from(leaf.value.id));
                        }
                        RTreeNode::SubTree(branch) => {
                            for child in &branch.children {
                                collect(child, biomes);
                            }
                        }
                    }
                }
                let mut biomes = FxHashSet::default();
                collect(&tree.root, &mut biomes);
                biomes
            }
            Self::NativeMultiNoise(supplier) => {
                let mut biomes = supplier.base().possible_biomes();
                biomes.extend(
                    supplier
                        .selection
                        .candidates()
                        .map(|biome| u16::from(biome.id)),
                );
                biomes
            }
            Self::Checkerboard { biomes, .. } => {
                biomes.iter().map(|biome| u16::from(biome.id)).collect()
            }
            Self::End(_) => end::TheEndBiomeSupplier::POSSIBLE_BIOMES
                .iter()
                .map(|biome| u16::from(biome.id))
                .collect(),
            Self::Fixed(supplier) => std::iter::once(u16::from(supplier.biome.id)).collect(),
        }
    }

    fn from_direct_source(
        biome_type: &str,
        biomes: &serde_json::Value,
        scale: Option<u8>,
    ) -> Result<Self, String> {
        fn resolve_biome(id: &str) -> Result<&'static Biome, String> {
            Biome::from_name(id.strip_prefix("minecraft:").unwrap_or(id))
                .ok_or_else(|| format!("unknown biome {id}"))
        }

        match biome_type.strip_prefix("minecraft:").unwrap_or(biome_type) {
            "multi_noise" => {
                let entries =
                    Vec::<ClimateEntry>::deserialize(biomes).map_err(|error| error.to_string())?;
                if entries.is_empty() {
                    return Err("empty multi-noise parameters".into());
                }
                let values = entries
                    .into_iter()
                    .map(|entry| {
                        let ranges = entry.parameter_space()?;
                        let [
                            temperature,
                            humidity,
                            continentalness,
                            erosion,
                            depth,
                            weirdness,
                            offset,
                        ] = ranges.map(|(min, max)| Parameter::new(min, max));
                        let point = ParameterPoint::new(
                            temperature,
                            humidity,
                            continentalness,
                            erosion,
                            depth,
                            weirdness,
                            offset.min,
                        );
                        Ok((point, resolve_biome(&entry.biome)?))
                    })
                    .collect::<Result<_, String>>()?;
                Ok(Self::DirectMultiNoise(Box::leak(Box::new(
                    ClimateTree::create(values),
                ))))
            }
            "checkerboard" => {
                let scale = scale.unwrap_or(2);
                if scale > 62 {
                    return Err("checkerboard scale must be within 0..=62".into());
                }
                let biome_ids =
                    Vec::<String>::deserialize(biomes).map_err(|error| error.to_string())?;
                if biome_ids.is_empty() {
                    return Err("empty checkerboard biome list".into());
                }
                let biomes = biome_ids
                    .iter()
                    .map(|id| resolve_biome(id))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Self::Checkerboard {
                    biomes: Box::leak(biomes.into_boxed_slice()),
                    bit_shift: u32::from(scale + 2) % i32::BITS,
                })
            }
            _ => Err(format!("unsupported biome source {biome_type}")),
        }
    }

    #[must_use]
    pub fn from_biome_source(
        source: Option<&crate::world_info::BiomeSource>,
        dimension: &pumpkin_data::dimension::Dimension,
    ) -> Self {
        match source {
            Some(crate::world_info::BiomeSource::WithBiomes {
                biomes,
                scale,
                biome_type,
            }) => Self::from_direct_source(biome_type, biomes, *scale).unwrap_or_else(|error| {
                tracing::warn!(
                    "Skipping biome source for {}: {error}",
                    dimension.minecraft_name
                );
                Self::from_dimension(dimension)
            }),
            Some(crate::world_info::BiomeSource::Fixed { biome, .. }) => {
                let clean = biome.strip_prefix("minecraft:").unwrap_or(biome);
                let resolved = pumpkin_data::biome::Biome::from_name(clean)
                    .unwrap_or(&pumpkin_data::biome::Biome::PLAINS);
                Self::Fixed(FixedBiomeSupplier::new(resolved))
            }
            Some(crate::world_info::BiomeSource::WithPreset { preset, .. }) => {
                let clean = preset.strip_prefix("minecraft:").unwrap_or(preset);
                if clean == "nether" {
                    Self::MultiNoise(MultiNoiseBiomeSupplier::NETHER)
                } else {
                    Self::MultiNoise(MultiNoiseBiomeSupplier::OVERWORLD)
                }
            }
            Some(crate::world_info::BiomeSource::Simple { biome_type }) => {
                let clean = biome_type.strip_prefix("minecraft:").unwrap_or(biome_type);
                if clean == "the_end" {
                    Self::End(end::TheEndBiomeSupplier)
                } else if clean == "the_nether" {
                    Self::MultiNoise(MultiNoiseBiomeSupplier::NETHER)
                } else {
                    Self::from_dimension(dimension)
                }
            }
            None => Self::from_dimension(dimension),
        }
    }

    #[must_use]
    pub fn from_dimension(dimension: &pumpkin_data::dimension::Dimension) -> Self {
        if dimension == &pumpkin_data::dimension::Dimension::THE_END {
            Self::End(end::TheEndBiomeSupplier)
        } else if dimension == &pumpkin_data::dimension::Dimension::THE_NETHER {
            Self::MultiNoise(MultiNoiseBiomeSupplier::NETHER)
        } else {
            Self::MultiNoise(MultiNoiseBiomeSupplier::OVERWORLD)
        }
    }
}

#[must_use]
pub fn hash_seed(seed: u64) -> i64 {
    let mut hasher = Sha256::new();
    hasher.update(seed.to_le_bytes());
    let result = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&result[..8]);
    i64::from_le_bytes(bytes)
}

#[cfg(test)]
mod column_fastpath_tests {
    use super::*;

    #[test]
    fn fill_chunk_biomes_column_fastpath_matches_point_sampling() {
        use crate::generation::noise::router::density_volume::DensityVolume;
        use crate::generation::noise::router::proto_noise_router::ProtoNoiseRouters;
        use crate::generation::{GlobalRandomConfig, biome_coords};

        let random_config = GlobalRandomConfig::new(42, false);
        let base_router = ProtoNoiseRouters::generate(
            &pumpkin_data::noise_router::OVERWORLD_BASE_NOISE_ROUTER,
            &random_config,
        );
        let min_y: i32 = -64;
        let height: i32 = 384;
        let bottom_section = min_y >> 4;
        let top_section = (min_y + height - 1) >> 4;
        let min_biome_y = biome_coords::from_block(min_y);
        let biomes_per_section = 4;
        let total_y = ((top_section - bottom_section + 1) * biomes_per_section) as usize;
        let supplier = MultiNoiseBiomeSupplier::OVERWORLD;

        for cz in -2..2 {
            for cx in -2..2 {
                let start_block_x = cx * 16;
                let start_block_z = cz * 16;
                let start_biome_x = biome_coords::from_block(start_block_x);
                let start_biome_z = biome_coords::from_block(start_block_z);

                let mut sampler = MultiNoiseSampler::generate(&base_router.multi_noise);
                sampler.fill_volume(DensityVolume::new(
                    4,
                    total_y,
                    4,
                    start_block_x,
                    min_y,
                    start_block_z,
                    4,
                    4,
                    4,
                ));
                assert!(
                    sampler
                        .column_2d_with_depth(start_biome_x, start_biome_z, min_biome_y, 4, total_y)
                        .is_some(),
                    "expected Overworld column_2d_with_depth fast path to activate"
                );

                LAST_FLAT_LEAF.with_borrow_mut(|c| *c = None);
                let mut fast = vec![0u8; 4 * 4 * total_y];
                supplier.fill_chunk_biomes(
                    start_biome_x,
                    start_biome_z,
                    bottom_section,
                    top_section,
                    min_biome_y,
                    biomes_per_section,
                    &mut sampler,
                    |x, rel_y, z, id| {
                        fast[((rel_y as usize) << 4) | ((z as usize) << 2) | (x as usize)] = id;
                    },
                );

                LAST_FLAT_LEAF.with_borrow_mut(|c| *c = None);
                for sec in bottom_section..=top_section {
                    let start_biome_y = sec * biomes_per_section;
                    for x in 0..biomes_per_section {
                        for y in 0..biomes_per_section {
                            let rel_y = (start_biome_y + y - min_biome_y) as usize;
                            for z in 0..biomes_per_section {
                                let expected = supplier
                                    .biome(
                                        start_biome_x + x,
                                        start_biome_y + y,
                                        start_biome_z + z,
                                        &mut sampler,
                                    )
                                    .id;
                                let got = fast[(rel_y << 4) | ((z as usize) << 2) | (x as usize)];
                                assert_eq!(
                                    got, expected,
                                    "biome mismatch at chunk ({cx},{cz}) local ({x},{rel_y},{z})"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
