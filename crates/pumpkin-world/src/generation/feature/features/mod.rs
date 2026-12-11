pub mod bamboo;
pub mod basalt_columns;
pub mod basalt_pillar;
pub mod block_column;
pub mod block_pile;
pub mod blue_ice;
pub mod bonus_chest;
pub mod chorus_plant;
pub mod coral;
pub mod delta_feature;
pub mod desert_well;
pub mod disk;
pub mod drip_stone;
pub mod end_gateway;
pub mod end_island;
pub mod end_platform;
pub mod end_podium;
pub mod end_spike;
pub mod fallen_tree;
pub mod fill_layer;
pub mod forest_rock;
pub mod fossil;
pub mod freeze_top_layer;
pub mod geode;
pub mod glowstone_blob;
pub mod huge_brown_mushroom;
pub mod huge_fungus;
pub mod huge_red_mushroom;
pub mod ice_spike;
pub mod iceberg;
pub mod kelp;
pub mod lake;
pub mod monster_room;
pub mod multiface_growth;
pub mod nether_forest_vegetation;
pub mod netherrack_replace_blobs;
pub mod ore;
pub mod overlay;
pub mod projected_random_patchy_square;
pub mod random_boolean_selector;
pub mod random_neighbor_spread;
pub mod random_patch;
pub mod random_selector;
pub mod replace_single_block;
pub mod root_system;
pub mod scattered_ore;
pub mod sculk;
pub mod sculk_patch;
pub mod sea_pickle;
pub mod seagrass;
pub mod sequence;
pub mod simple_block;
pub mod simple_random_selector;
pub mod single_block_pillar;
pub mod spring_feature;
pub mod stepped_column_cluster;
pub mod template;
pub mod tree;
pub mod twisting_vines;
pub mod underwater_magma;
pub mod vegetation_patch;
pub mod vines;
pub mod void_start_platform;
pub mod waterlogged_vegetation_patch;
pub mod weeping_vines;
pub mod weighted_random_selector;

use pumpkin_util::math::position::BlockPos;

/// A hash set of [`BlockPos`] that preserves `OpenJDK` `java.util.HashSet<BlockPos>` iteration order.
///
/// Backed by a flat node arena (`entries`) and `(head, tail)` bucket index table instead of
/// `Vec<Vec<...>>`, so empty sets perform zero heap allocations and populated sets need only
/// two allocations total while preserving exact Java bucket chain order.
const EMPTY_IDX: u32 = u32::MAX;

#[derive(Clone, Debug)]
pub struct JavaBlockPosHashSet {
    buckets: Vec<(u32, u32)>,
    entries: Vec<(i32, BlockPos, u32)>,
    len: usize,
    threshold: usize,
}

impl Default for JavaBlockPosHashSet {
    fn default() -> Self {
        Self::new()
    }
}

impl JavaBlockPosHashSet {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            buckets: Vec::new(),
            entries: Vec::new(),
            len: 0,
            threshold: 0,
        }
    }

    const fn hash(pos: BlockPos) -> i32 {
        let h = pos
            .0
            .y
            .wrapping_add(pos.0.z.wrapping_mul(31))
            .wrapping_mul(31)
            .wrapping_add(pos.0.x);
        h ^ ((h as u32 >> 16) as i32)
    }

    pub fn insert(&mut self, pos: BlockPos) -> bool {
        if self.buckets.is_empty() {
            self.buckets.resize(16, (EMPTY_IDX, EMPTY_IDX));
            self.threshold = 12;
        }
        let hash = Self::hash(pos);
        let cap = self.buckets.len();
        let idx = (hash as usize) & (cap - 1);
        let mut cur = self.buckets[idx].0;
        while cur != EMPTY_IDX {
            let entry = self.entries[cur as usize];
            if entry.1 == pos {
                return false;
            }
            cur = entry.2;
        }
        let node_idx = u32::try_from(self.entries.len()).unwrap_or(EMPTY_IDX - 1);
        self.entries.push((hash, pos, EMPTY_IDX));
        let (head, tail) = &mut self.buckets[idx];
        if *head == EMPTY_IDX {
            *head = node_idx;
            *tail = node_idx;
        } else {
            self.entries[*tail as usize].2 = node_idx;
            *tail = node_idx;
        }
        self.len += 1;
        if self.len > self.threshold {
            self.resize();
        }
        true
    }

    #[must_use]
    pub fn contains(&self, pos: &BlockPos) -> bool {
        if self.buckets.is_empty() {
            return false;
        }
        let hash = Self::hash(*pos);
        let idx = (hash as usize) & (self.buckets.len() - 1);
        let mut cur = self.buckets[idx].0;
        while cur != EMPTY_IDX {
            let entry = self.entries[cur as usize];
            if entry.1 == *pos {
                return true;
            }
            cur = entry.2;
        }
        false
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    pub fn pop_first(&mut self) -> Option<BlockPos> {
        for (head, tail) in &mut self.buckets {
            if *head != EMPTY_IDX {
                let node = self.entries[*head as usize];
                *head = node.2;
                if *head == EMPTY_IDX {
                    *tail = EMPTY_IDX;
                }
                self.len -= 1;
                return Some(node.1);
            }
        }
        None
    }

    #[must_use]
    pub fn iter(&self) -> JavaBlockPosHashSetIter<'_> {
        JavaBlockPosHashSetIter {
            buckets: &self.buckets,
            entries: &self.entries,
            bucket_idx: 0,
            cur: EMPTY_IDX,
        }
    }

    #[must_use]
    pub fn into_vec(self) -> Vec<BlockPos> {
        let mut out = Vec::with_capacity(self.len);
        for &(head, _) in &self.buckets {
            let mut cur = head;
            while cur != EMPTY_IDX {
                let entry = self.entries[cur as usize];
                out.push(entry.1);
                cur = entry.2;
            }
        }
        out
    }

    fn resize(&mut self) {
        let old_cap = self.buckets.len();
        let new_cap = old_cap << 1;
        self.threshold <<= 1;
        let mut new_buckets = vec![(EMPTY_IDX, EMPTY_IDX); new_cap];
        for j in 0..old_cap {
            let mut cur = self.buckets[j].0;
            while cur != EMPTY_IDX {
                let entry = &mut self.entries[cur as usize];
                let hash = entry.0;
                let next = entry.2;
                entry.2 = EMPTY_IDX;
                let target = if (hash as usize & old_cap) == 0 {
                    j
                } else {
                    j + old_cap
                };
                let (head, tail) = &mut new_buckets[target];
                if *head == EMPTY_IDX {
                    *head = cur;
                    *tail = cur;
                } else {
                    self.entries[*tail as usize].2 = cur;
                    *tail = cur;
                }
                cur = next;
            }
        }
        self.buckets = new_buckets;
    }
}

pub struct JavaBlockPosHashSetIter<'a> {
    buckets: &'a [(u32, u32)],
    entries: &'a [(i32, BlockPos, u32)],
    bucket_idx: usize,
    cur: u32,
}

impl<'a> Iterator for JavaBlockPosHashSetIter<'a> {
    type Item = &'a BlockPos;

    fn next(&mut self) -> Option<Self::Item> {
        while self.cur == EMPTY_IDX {
            if self.bucket_idx >= self.buckets.len() {
                return None;
            }
            self.cur = self.buckets[self.bucket_idx].0;
            self.bucket_idx += 1;
        }
        let entry = &self.entries[self.cur as usize];
        self.cur = entry.2;
        Some(&entry.1)
    }
}

impl FromIterator<BlockPos> for JavaBlockPosHashSet {
    fn from_iter<T: IntoIterator<Item = BlockPos>>(iter: T) -> Self {
        let mut set = Self::new();
        for pos in iter {
            set.insert(pos);
        }
        set
    }
}

impl<'a> IntoIterator for &'a JavaBlockPosHashSet {
    type Item = &'a BlockPos;
    type IntoIter = JavaBlockPosHashSetIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl IntoIterator for JavaBlockPosHashSet {
    type Item = BlockPos;
    type IntoIter = std::vec::IntoIter<BlockPos>;

    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}
