use rustc_hash::{FxBuildHasher, FxHashMap};

use pumpkin_util::math::vector3::Vector3;

use crate::entity::ai::pathfinder::node::{Coordinate, Node};

/// Zero-indexed binary min-heap keyed by `Node::f`, with an `FxHashMap` coordinate index
/// for O(1) lookup / decrease-key and hole-sifting to halve map updates per sift.
#[derive(Debug, Clone)]
pub struct BinaryHeap {
    heap: Vec<Node>,
    position_map: FxHashMap<Vector3<i32>, usize>,
}

impl BinaryHeap {
    #[must_use]
    pub fn new() -> Self {
        Self {
            heap: Vec::new(),
            position_map: FxHashMap::default(),
        }
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            heap: Vec::with_capacity(capacity),
            position_map: FxHashMap::with_capacity_and_hasher(capacity, FxBuildHasher),
        }
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.heap.len()
    }

    pub fn clear(&mut self) {
        self.heap.clear();
        self.position_map.clear();
    }

    pub fn insert(&mut self, node: Node) {
        let index = self.heap.len();
        self.heap.push(node);
        self.bubble_up(index);
    }

    pub fn pop(&mut self) -> Option<Node> {
        if self.heap.is_empty() {
            return None;
        }

        let mut min_node = self.heap[0];
        min_node.heap_idx = -1;
        self.position_map.remove(&min_node.as_vector3());

        let last = self.heap.pop()?;
        if !self.heap.is_empty() {
            self.heap[0] = last;
            self.bubble_down(0);
        }

        Some(min_node)
    }

    #[must_use]
    pub fn peek(&self) -> Option<&Node> {
        self.heap.first()
    }

    pub fn change_cost(&mut self, coords: &dyn Coordinate, new_f_score: f32) {
        if let Some(&index) = self.position_map.get(&coords.as_vector3()) {
            let old_f = self.heap[index].f;
            self.heap[index].f = new_f_score;

            if new_f_score < old_f {
                self.bubble_up(index);
            } else if new_f_score > old_f {
                self.bubble_down(index);
            }
        }
    }

    pub fn contains(&self, coords: &dyn Coordinate) -> bool {
        self.position_map.contains_key(&coords.as_vector3())
    }

    /// Get a reference to the node at the given coordinates, if it exists in the heap.
    pub fn get_node(&self, coords: &dyn Coordinate) -> Option<&Node> {
        self.position_map
            .get(&coords.as_vector3())
            .and_then(|&index| self.heap.get(index))
    }

    /// Updates an existing node's fields and reorders the heap.
    /// This is used when we find a better path to an already-open node.
    pub fn update_node(&mut self, coords: &dyn Coordinate, mut updated: Node) {
        if let Some(&index) = self.position_map.get(&coords.as_vector3()) {
            let old_f = self.heap[index].f;
            updated.heap_idx = index as i32;
            self.heap[index] = updated;

            if updated.f < old_f {
                self.bubble_up(index);
            } else if updated.f > old_f {
                self.bubble_down(index);
            }
        }
    }

    /// Drain all nodes from the heap, returning them as a Vec.
    pub fn drain(&mut self) -> Vec<Node> {
        self.position_map.clear();
        std::mem::take(&mut self.heap)
    }

    #[must_use]
    pub fn get_heap(&self) -> Vec<Node> {
        self.heap.clone()
    }

    fn bubble_up(&mut self, mut index: usize) {
        let mut moving = self.heap[index];
        let moving_f = moving.f;
        while index > 0 {
            let parent_index = (index - 1) >> 1;
            let mut parent = self.heap[parent_index];
            if moving_f >= parent.f {
                break;
            }
            parent.heap_idx = index as i32;
            self.position_map.insert(parent.as_vector3(), index);
            self.heap[index] = parent;
            index = parent_index;
        }
        moving.heap_idx = index as i32;
        self.position_map.insert(moving.as_vector3(), index);
        self.heap[index] = moving;
    }

    fn bubble_down(&mut self, mut index: usize) {
        let len = self.heap.len();
        let mut moving = self.heap[index];
        let moving_f = moving.f;
        loop {
            let left = (index << 1) + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let mut smallest = left;
            let mut smallest_f = self.heap[left].f;

            if right < len {
                let right_f = self.heap[right].f;
                if right_f <= smallest_f {
                    smallest = right;
                    smallest_f = right_f;
                }
            }

            if smallest_f >= moving_f {
                break;
            }

            let mut promoted = self.heap[smallest];
            promoted.heap_idx = index as i32;
            self.position_map.insert(promoted.as_vector3(), index);
            self.heap[index] = promoted;
            index = smallest;
        }
        moving.heap_idx = index as i32;
        self.position_map.insert(moving.as_vector3(), index);
        self.heap[index] = moving;
    }
}

impl Default for BinaryHeap {
    fn default() -> Self {
        Self::new()
    }
}

/// Arena-indexed binary min-heap keyed by `nodes[idx].f`, tracking heap positions in
/// `nodes[idx].heap_idx` directly with zero auxiliary hash map.
#[derive(Debug, Default)]
pub(crate) struct IndexedMinHeap {
    heap: Vec<u32>,
}

impl IndexedMinHeap {
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { heap: Vec::new() }
    }

    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    #[inline]
    pub fn clear(&mut self) {
        self.heap.clear();
    }

    #[inline]
    pub fn insert(&mut self, node_idx: u32, nodes: &mut [Node]) {
        let pos = self.heap.len();
        self.heap.push(node_idx);
        self.bubble_up(pos, nodes);
    }

    #[inline]
    pub fn pop(&mut self, nodes: &mut [Node]) -> Option<u32> {
        if self.heap.is_empty() {
            return None;
        }
        let min_idx = self.heap[0];
        nodes[min_idx as usize].heap_idx = -1;

        let last = self.heap.pop()?;
        if !self.heap.is_empty() {
            self.heap[0] = last;
            self.bubble_down(0, nodes);
        }
        Some(min_idx)
    }

    #[inline]
    pub fn update(&mut self, node_idx: u32, nodes: &mut [Node]) {
        let heap_pos = nodes[node_idx as usize].heap_idx;
        if heap_pos < 0 {
            return;
        }
        let pos = heap_pos as usize;
        if pos > 0 {
            let parent = (pos - 1) >> 1;
            if nodes[node_idx as usize].f < nodes[self.heap[parent] as usize].f {
                self.bubble_up(pos, nodes);
                return;
            }
        }
        self.bubble_down(pos, nodes);
    }

    #[inline]
    fn bubble_up(&mut self, mut index: usize, nodes: &mut [Node]) {
        let moving = self.heap[index];
        let moving_f = nodes[moving as usize].f;
        while index > 0 {
            let parent = (index - 1) >> 1;
            let parent_idx = self.heap[parent];
            if moving_f >= nodes[parent_idx as usize].f {
                break;
            }
            self.heap[index] = parent_idx;
            nodes[parent_idx as usize].heap_idx = index as i32;
            index = parent;
        }
        self.heap[index] = moving;
        nodes[moving as usize].heap_idx = index as i32;
    }

    #[inline]
    fn bubble_down(&mut self, mut index: usize, nodes: &mut [Node]) {
        let len = self.heap.len();
        let moving = self.heap[index];
        let moving_f = nodes[moving as usize].f;
        loop {
            let left = (index << 1) + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let mut smallest = left;
            let mut smallest_idx = self.heap[left];
            let mut smallest_f = nodes[smallest_idx as usize].f;
            if right < len {
                let right_idx = self.heap[right];
                let right_f = nodes[right_idx as usize].f;
                if right_f <= smallest_f {
                    smallest = right;
                    smallest_idx = right_idx;
                    smallest_f = right_f;
                }
            }
            if smallest_f >= moving_f {
                break;
            }
            self.heap[index] = smallest_idx;
            nodes[smallest_idx as usize].heap_idx = index as i32;
            index = smallest;
        }
        self.heap[index] = moving;
        nodes[moving as usize].heap_idx = index as i32;
    }
}
