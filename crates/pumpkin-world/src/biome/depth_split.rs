use std::sync::LazyLock;

use pumpkin_data::chunk::{FlatBiomeNode, OVERWORLD_FLAT_BIOME_TREE};

#[cfg(target_arch = "x86_64")]
use super::{HAS_AVX2, flat_tree_search_avx2};
use super::{flat_node_squared_distance, flat_tree_search};

pub(super) struct CaveLeaf {
    pub(super) node: FlatBiomeNode,
    pub(super) biome_id: u8,
}

struct SubFlatTree {
    nodes: Box<[FlatBiomeNode]>,
    orig_node_idx: Box<[u16]>,
    root_len: usize,
    root_bounds: FlatBiomeNode,
}

pub(super) struct OverworldDepthSplit {
    s0: SubFlatTree,
    pub(super) caves: Box<[CaveLeaf]>,
    min_cave_depth: i32,
}

impl SubFlatTree {
    #[inline]
    fn search_strict_interior(
        &self,
        p5: &[i32; 5],
        prev_idx: &mut Option<usize>,
    ) -> Option<(u8, u16)> {
        let p = [p5[0], p5[1], p5[2], p5[3], 0, p5[4], 0];
        if flat_node_squared_distance(&self.root_bounds, &p) != 0 {
            return None;
        }
        let (mut best_dist, mut best_idx) = if let Some(idx) = *prev_idx {
            let node = &self.nodes[idx];
            let dist = flat_node_squared_distance(node, &p);
            if dist == 0 {
                return is_strict_interior_5d(node, p5)
                    .then(|| ((!node.child_or_leaf) as u8, self.orig_node_idx[idx]));
            }
            (dist, idx)
        } else {
            (i64::MAX, 0)
        };
        #[cfg(target_arch = "x86_64")]
        if *HAS_AVX2 {
            // SAFETY: HAS_AVX2 guarantees AVX2 is supported on this CPU.
            unsafe {
                flat_tree_search_avx2_slice(
                    &self.nodes,
                    self.root_len,
                    &p,
                    0,
                    &mut best_dist,
                    &mut best_idx,
                );
            }
        } else {
            flat_tree_search(
                &self.nodes,
                0,
                self.root_len,
                &p,
                0,
                &mut best_dist,
                &mut best_idx,
            );
        }
        #[cfg(not(target_arch = "x86_64"))]
        flat_tree_search(
            &self.nodes,
            0,
            self.root_len,
            &p,
            0,
            &mut best_dist,
            &mut best_idx,
        );
        *prev_idx = Some(best_idx);
        if best_dist != 0 {
            return None;
        }
        let node = &self.nodes[best_idx];
        is_strict_interior_5d(node, p5)
            .then(|| ((!node.child_or_leaf) as u8, self.orig_node_idx[best_idx]))
    }
}

#[inline]
fn is_strict_interior_5d(node: &FlatBiomeNode, p5: &[i32; 5]) -> bool {
    p5[0] > i32::from(node.min[0])
        && p5[0] < i32::from(node.max[0])
        && p5[1] > i32::from(node.min[1])
        && p5[1] < i32::from(node.max[1])
        && p5[2] > i32::from(node.min[2])
        && p5[2] < i32::from(node.max[2])
        && p5[3] > i32::from(node.min[3])
        && p5[3] < i32::from(node.max[3])
        && p5[4] > i32::from(node.min[5])
        && p5[4] < i32::from(node.max[5])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn flat_tree_search_avx2_slice(
    nodes: &[FlatBiomeNode],
    root_len: usize,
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
            nodes, 0, root_len, pv, zero, mask7, lb, best_dist, best_node,
        )
    };
}

enum TempNode {
    Leaf {
        node: FlatBiomeNode,
        orig_node_idx: u16,
    },
    Branch {
        min: [i16; 7],
        max: [i16; 7],
        children: Vec<Self>,
    },
}

fn filter_s0_and_caves(
    nodes: &[FlatBiomeNode],
    start: usize,
    len: usize,
    caves: &mut Vec<CaveLeaf>,
) -> Vec<TempNode> {
    let mut out = Vec::new();
    for (offset, node) in nodes[start..start + len].iter().enumerate() {
        let orig_idx = (start + offset) as u16;
        if node.child_or_leaf < 0 {
            if node.min[4] == 0 && node.max[4] == 0 {
                out.push(TempNode::Leaf {
                    node: *node,
                    orig_node_idx: orig_idx,
                });
            } else if !(node.min[4] == 10000 && node.max[4] == 10000) {
                caves.push(CaveLeaf {
                    node: *node,
                    biome_id: (!node.child_or_leaf) as u8,
                });
            }
        } else {
            let children =
                filter_s0_and_caves(nodes, node.child_or_leaf as usize, node.len as usize, caves);
            if children.len() == 1 {
                if let Some(only) = children.into_iter().next() {
                    out.push(only);
                }
            } else if !children.is_empty() {
                let mut min = [i16::MAX; 7];
                let mut max = [i16::MIN; 7];
                for ch in &children {
                    let (cmin, cmax) = match ch {
                        TempNode::Leaf { node, .. } => (&node.min, &node.max),
                        TempNode::Branch { min, max, .. } => (min, max),
                    };
                    for d in 0..7 {
                        min[d] = min[d].min(cmin[d]);
                        max[d] = max[d].max(cmax[d]);
                    }
                }
                out.push(TempNode::Branch { min, max, children });
            }
        }
    }
    out
}

fn flatten_sub_tree(roots: Vec<TempNode>) -> SubFlatTree {
    fn emit_level(
        items: Vec<TempNode>,
        nodes: &mut Vec<FlatBiomeNode>,
        orig_node_idx: &mut Vec<u16>,
    ) -> usize {
        let start = nodes.len();
        let count = items.len();
        nodes.resize(
            start + count,
            FlatBiomeNode {
                min: [0; 7],
                max: [0; 7],
                child_or_leaf: 0,
                len: 0,
            },
        );
        orig_node_idx.resize(start + count, 0);
        let mut branches: Vec<(usize, Vec<TempNode>)> = Vec::new();
        for (i, item) in items.into_iter().enumerate() {
            let slot = start + i;
            match item {
                TempNode::Leaf {
                    node,
                    orig_node_idx: orig,
                } => {
                    nodes[slot] = node;
                    orig_node_idx[slot] = orig;
                }
                TempNode::Branch { min, max, children } => {
                    nodes[slot] = FlatBiomeNode {
                        min,
                        max,
                        child_or_leaf: 0,
                        len: children.len() as u16,
                    };
                    branches.push((slot, children));
                }
            }
        }
        for (slot, children) in branches {
            let child_start = emit_level(children, nodes, orig_node_idx);
            nodes[slot].child_or_leaf = child_start as i16;
        }
        start
    }

    let mut nodes: Vec<FlatBiomeNode> = Vec::new();
    let mut orig_node_idx: Vec<u16> = Vec::new();
    let root_len = roots.len();
    emit_level(roots, &mut nodes, &mut orig_node_idx);
    let mut min = [i16::MAX; 7];
    let mut max = [i16::MIN; 7];
    for node in &nodes[..root_len] {
        for d in 0..7 {
            min[d] = min[d].min(node.min[d]);
            max[d] = max[d].max(node.max[d]);
        }
    }
    SubFlatTree {
        nodes: nodes.into_boxed_slice(),
        orig_node_idx: orig_node_idx.into_boxed_slice(),
        root_len,
        root_bounds: FlatBiomeNode {
            min,
            max,
            child_or_leaf: 0,
            len: 0,
        },
    }
}

pub(super) static OVERWORLD_DEPTH_SPLIT: LazyLock<OverworldDepthSplit> = LazyLock::new(|| {
    let mut caves = Vec::new();
    let s0_roots = filter_s0_and_caves(
        OVERWORLD_FLAT_BIOME_TREE.nodes,
        0,
        OVERWORLD_FLAT_BIOME_TREE.root_len,
        &mut caves,
    );
    let min_cave_depth = caves
        .iter()
        .map(|c| i32::from(c.node.min[4]))
        .min()
        .unwrap_or(i32::MAX);
    OverworldDepthSplit {
        s0: flatten_sub_tree(s0_roots),
        caves: caves.into_boxed_slice(),
        min_cave_depth,
    }
});

#[inline]
fn cave_dist5(node: &FlatBiomeNode, p5: &[i32; 5]) -> i64 {
    let d0 = (p5[0] - i32::from(node.max[0]))
        .max(i32::from(node.min[0]) - p5[0])
        .max(0) as i64;
    let d1 = (p5[1] - i32::from(node.max[1]))
        .max(i32::from(node.min[1]) - p5[1])
        .max(0) as i64;
    let d2 = (p5[2] - i32::from(node.max[2]))
        .max(i32::from(node.min[2]) - p5[2])
        .max(0) as i64;
    let d3 = (p5[3] - i32::from(node.max[3]))
        .max(i32::from(node.min[3]) - p5[3])
        .max(0) as i64;
    let d5 = (p5[4] - i32::from(node.max[5]))
        .max(i32::from(node.min[5]) - p5[4])
        .max(0) as i64;
    let d6 = (-i32::from(node.max[6])).max(i32::from(node.min[6])).max(0) as i64;
    d0 * d0 + d1 * d1 + d2 * d2 + d3 * d3 + d5 * d5 + d6 * d6
}

impl OverworldDepthSplit {
    #[inline]
    pub(super) fn try_fill_column(
        &self,
        p5: &[i32; 5],
        depths: &[f32],
        prev_s0: &mut Option<usize>,
        out_biomes: &mut [u8],
    ) -> Option<(u8, u16)> {
        let (surf_biome, orig_node_idx) = self.s0.search_strict_interior(p5, prev_s0)?;
        let mut cave_d5 = [0i64; 8];
        let mut cave_ready = false;
        let half_cave = self.min_cave_depth / 2;
        let caves = &self.caves;

        for (dst, &raw_depth) in out_biomes.iter_mut().zip(depths.iter()) {
            let depth = crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler::quantize_depth(raw_depth);
            if depth < half_cave {
                *dst = surf_biome;
                continue;
            }
            let surf_dist = if depth <= 5000 {
                let d0 = i64::from(depth);
                d0 * d0
            } else {
                let d1 = i64::from(depth) - 10000;
                d1 * d1
            };
            if !cave_ready {
                for (i, cave) in caves.iter().enumerate() {
                    if i < cave_d5.len() {
                        cave_d5[i] = cave_dist5(&cave.node, p5);
                    }
                }
                cave_ready = true;
            }
            let mut best_dist = surf_dist;
            let mut best_biome = surf_biome;
            let mut tied = false;
            for (i, cave) in caves.iter().enumerate() {
                let dd = (depth - i32::from(cave.node.max[4]))
                    .max(i32::from(cave.node.min[4]) - depth)
                    .max(0) as i64;
                let base = if i < cave_d5.len() {
                    cave_d5[i]
                } else {
                    cave_dist5(&cave.node, p5)
                };
                let cand = base + dd * dd;
                if cand < best_dist {
                    best_dist = cand;
                    best_biome = cave.biome_id;
                    tied = false;
                } else if cand == best_dist && cave.biome_id != best_biome {
                    tied = true;
                }
            }
            if tied {
                return None;
            }
            *dst = best_biome;
        }
        Some((surf_biome, orig_node_idx))
    }
}

#[inline]
pub(super) fn overworld_depth_split() -> &'static OverworldDepthSplit {
    &OVERWORLD_DEPTH_SPLIT
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::biome::{FlatTreeKind, flat_tree_get};
    use crate::generation::noise::router::multi_noise_sampler::MultiNoiseSampler;

    #[test]
    fn strict_interior_depth_split_matches_flat_tree() {
        let split = overworld_depth_split();
        let tree = &OVERWORLD_FLAT_BIOME_TREE;
        let depths: Vec<f32> = (-20..=20).map(|i| i as f32 * 0.1).collect();
        let mut out = vec![0u8; depths.len()];
        let mut hits = 0usize;
        let mut total = 0usize;
        let mut prev_s0 = None;
        for ti in -3..=3 {
            for hi in -3..=3 {
                for ci in -3..=3 {
                    for ei in -2..=2 {
                        for wi in -2..=2 {
                            total += 1;
                            let p5 = [
                                ti * 2700 + 137,
                                hi * 2700 + 137,
                                ci * 2700 + 137,
                                ei * 3200 + 137,
                                wi * 3200 + 137,
                            ];
                            if split
                                .try_fill_column(&p5, &depths, &mut prev_s0, &mut out)
                                .is_some()
                            {
                                hits += 1;
                                let mut cache = None;
                                for (idx, &d) in depths.iter().enumerate() {
                                    let qd = MultiNoiseSampler::quantize_depth(d);
                                    let p64 = [
                                        i64::from(p5[0]),
                                        i64::from(p5[1]),
                                        i64::from(p5[2]),
                                        i64::from(p5[3]),
                                        i64::from(qd),
                                        i64::from(p5[4]),
                                        0,
                                    ];
                                    let expected = flat_tree_get(
                                        tree,
                                        FlatTreeKind::Overworld,
                                        &p64,
                                        &mut cache,
                                    );
                                    assert_eq!(
                                        out[idx], expected.id,
                                        "mismatch at p5={p5:?}, depth={qd}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(
            hits > total * 70 / 100,
            "expected >70% fast-path hit rate: {hits}/{total}"
        );
    }
}
