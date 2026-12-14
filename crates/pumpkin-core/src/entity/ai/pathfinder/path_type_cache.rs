use std::cell::RefCell;

use pumpkin_util::math::vector3::Vector3;

use crate::entity::ai::pathfinder::node::PathType;

/// 16x8x16 = 2048 entries x 16 bytes = 32 KiB, sized to stay resident in L1D cache.
/// Using spatial coordinates directly preserves locality across the 24-neighbor scans in
/// `get_node_type_from_neighbors` (consecutive `z` neighbors share a 64-byte cache line)
/// and guarantees zero collisions inside any 16x8x16 neighborhood.
const CACHE_SIZE: usize = 2048;

#[derive(Debug, Clone, Copy)]
struct CacheEntry {
    key: i64,
    stamp: u32,
    path_type: PathType,
}

impl CacheEntry {
    const EMPTY: Self = Self {
        key: 0,
        stamp: 0,
        path_type: PathType::Blocked,
    };
}

struct PooledBuffers {
    entries: Vec<CacheEntry>,
    generation: u32,
}

thread_local! {
    static TLS_CACHE_POOL: RefCell<Option<PooledBuffers>> = const { RefCell::new(None) };
}

/// Direct-mapped 3D spatial path-type cache backed by a generation-stamped TLS buffer pool.
/// Acquiring a cache reuses existing buffers with O(1) generation bump (zero heap alloc / memset).
#[derive(Debug, Clone)]
pub struct PathTypeCache {
    entries: Vec<CacheEntry>,
    generation: u32,
}

impl PathTypeCache {
    #[must_use]
    pub fn new() -> Self {
        let pooled = TLS_CACHE_POOL.with(|cell| cell.borrow_mut().take());
        if let Some(mut buf) = pooled {
            buf.generation = buf.generation.wrapping_add(1);
            if buf.generation == 0 {
                buf.entries.fill(CacheEntry::EMPTY);
                buf.generation = 1;
            }
            Self {
                entries: buf.entries,
                generation: buf.generation,
            }
        } else {
            Self {
                entries: vec![CacheEntry::EMPTY; CACHE_SIZE],
                generation: 1,
            }
        }
    }

    #[inline]
    pub fn get_or_compute<F>(&mut self, pos: Vector3<i32>, compute_fn: F) -> PathType
    where
        F: FnOnce() -> PathType,
    {
        let key = Self::position_to_key(pos);
        let index = Self::pos_to_index(pos);

        let entry = self.entries[index];
        if entry.stamp == self.generation && entry.key == key {
            return entry.path_type;
        }

        let path_type = compute_fn();
        let slot = &mut self.entries[index];
        slot.key = key;
        slot.stamp = self.generation;
        slot.path_type = path_type;
        path_type
    }

    #[inline]
    #[must_use]
    pub fn get(&self, pos: Vector3<i32>) -> Option<PathType> {
        let key = Self::position_to_key(pos);
        let index = Self::pos_to_index(pos);
        let entry = self.entries[index];
        (entry.stamp == self.generation && entry.key == key).then_some(entry.path_type)
    }

    #[inline]
    pub fn insert(&mut self, pos: Vector3<i32>, path_type: PathType) {
        let key = Self::position_to_key(pos);
        let index = Self::pos_to_index(pos);
        let slot = &mut self.entries[index];
        slot.key = key;
        slot.stamp = self.generation;
        slot.path_type = path_type;
    }

    #[inline]
    pub fn invalidate(&mut self, pos: Vector3<i32>) {
        let key = Self::position_to_key(pos);
        let index = Self::pos_to_index(pos);
        let slot = &mut self.entries[index];
        if slot.stamp == self.generation && slot.key == key {
            slot.stamp = 0;
        }
    }

    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.entries.fill(CacheEntry::EMPTY);
            self.generation = 1;
        }
    }

    #[inline]
    const fn position_to_key(pos: Vector3<i32>) -> i64 {
        (((pos.x as i64) & 0x03FF_FFFF) << 38)
            | (((pos.z as i64) & 0x03FF_FFFF) << 12)
            | ((pos.y as i64) & 0xFFF)
    }

    #[inline]
    const fn pos_to_index(pos: Vector3<i32>) -> usize {
        (((pos.y as usize) & 7) << 8) | (((pos.x as usize) & 15) << 4) | ((pos.z as usize) & 15)
    }
}

impl Default for PathTypeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PathTypeCache {
    fn drop(&mut self) {
        if self.entries.len() == CACHE_SIZE {
            let _ = TLS_CACHE_POOL.try_with(|cell| {
                let mut slot = cell.borrow_mut();
                if slot.is_none() {
                    *slot = Some(PooledBuffers {
                        entries: std::mem::take(&mut self.entries),
                        generation: self.generation,
                    });
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_cache_hit_invalidate_clear_and_overwrite() {
        let mut cache = PathTypeCache::new();
        let p1 = Vector3::new(10, 64, -5);
        assert_eq!(cache.get(p1), None);
        assert_eq!(
            cache.get_or_compute(p1, || PathType::Walkable),
            PathType::Walkable
        );
        assert_eq!(cache.get(p1), Some(PathType::Walkable));
        cache.insert(p1, PathType::Blocked);
        assert_eq!(cache.get(p1), Some(PathType::Blocked));
        cache.invalidate(p1);
        assert_eq!(cache.get(p1), None);
        for dy in 0..8 {
            for dx in 0..16 {
                for dz in 0..16 {
                    let pt = if (dx + dy + dz) % 2 == 0 {
                        PathType::Open
                    } else {
                        PathType::Blocked
                    };
                    cache.insert(Vector3::new(100 + dx, 60 + dy, -50 + dz), pt);
                }
            }
        }
        for dy in 0..8 {
            for dx in 0..16 {
                for dz in 0..16 {
                    let expected = if (dx + dy + dz) % 2 == 0 {
                        PathType::Open
                    } else {
                        PathType::Blocked
                    };
                    assert_eq!(
                        cache.get(Vector3::new(100 + dx, 60 + dy, -50 + dz)),
                        Some(expected)
                    );
                }
            }
        }
        cache.clear();
        assert_eq!(cache.get(Vector3::new(100, 60, -50)), None);
    }
}
