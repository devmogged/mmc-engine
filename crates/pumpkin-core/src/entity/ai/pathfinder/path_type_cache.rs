use std::cell::RefCell;

use pumpkin_util::math::vector3::Vector3;
use rustc_hash::FxHashMap;

use crate::entity::ai::pathfinder::node::PathType;

const CACHE_SIZE: usize = 4096;
const CACHE_MASK: usize = CACHE_SIZE - 1;
const MAX_RETAINED_OVERFLOW_CAP: usize = 512;

#[derive(Debug, Clone, Copy)]
#[repr(C)]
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
    overflow_cache: FxHashMap<Vector3<i32>, PathType>,
    generation: u32,
}

thread_local! {
    static TLS_CACHE_POOL: RefCell<Option<PooledBuffers>> = const { RefCell::new(None) };
}

/// Direct-mapped path-type cache backed by a small generation-stamped buffer pool.
/// Acquiring a cache reuses existing buffers with O(1) generation bump (zero heap alloc / memset).
#[derive(Debug, Clone)]
pub struct PathTypeCache {
    entries: Vec<CacheEntry>,
    generation: u32,
    overflow_cache: FxHashMap<Vector3<i32>, PathType>,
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
            buf.overflow_cache.clear();
            Self {
                entries: buf.entries,
                generation: buf.generation,
                overflow_cache: buf.overflow_cache,
            }
        } else {
            Self {
                entries: vec![CacheEntry::EMPTY; CACHE_SIZE],
                generation: 1,
                overflow_cache: FxHashMap::default(),
            }
        }
    }

    pub fn get_or_compute<F>(&mut self, pos: Vector3<i32>, compute_fn: F) -> PathType
    where
        F: FnOnce() -> PathType,
    {
        let key = Self::position_to_key(pos);
        let index = Self::key_to_index(key);

        if let Some(cached_type) = self.get_from_array(index, key) {
            return cached_type;
        }

        if !self.overflow_cache.is_empty()
            && let Some(&cached_type) = self.overflow_cache.get(&pos)
        {
            return cached_type;
        }

        let path_type = compute_fn();
        self.insert_internal(pos, key, index, path_type);
        path_type
    }

    #[must_use]
    pub fn get(&self, pos: Vector3<i32>) -> Option<PathType> {
        let key = Self::position_to_key(pos);
        let index = Self::key_to_index(key);

        if let Some(cached_type) = self.get_from_array(index, key) {
            return Some(cached_type);
        }

        if self.overflow_cache.is_empty() {
            return None;
        }

        self.overflow_cache.get(&pos).copied()
    }

    pub fn insert(&mut self, pos: Vector3<i32>, path_type: PathType) {
        let key = Self::position_to_key(pos);
        let index = Self::key_to_index(key);
        self.insert_internal(pos, key, index, path_type);
    }

    fn insert_internal(&mut self, pos: Vector3<i32>, key: i64, index: usize, path_type: PathType) {
        let entry = &mut self.entries[index];
        if entry.stamp != self.generation || entry.key == key {
            entry.key = key;
            entry.stamp = self.generation;
            entry.path_type = path_type;
        } else {
            self.overflow_cache.insert(pos, path_type);
        }
    }

    #[inline]
    fn get_from_array(&self, index: usize, key: i64) -> Option<PathType> {
        let entry = self.entries[index];
        (entry.stamp == self.generation && entry.key == key).then_some(entry.path_type)
    }

    pub fn invalidate(&mut self, pos: Vector3<i32>) {
        let key = Self::position_to_key(pos);
        let index = Self::key_to_index(key);

        let entry = &mut self.entries[index];
        if entry.stamp == self.generation && entry.key == key {
            entry.stamp = 0;
        }

        if !self.overflow_cache.is_empty() {
            self.overflow_cache.remove(&pos);
        }
    }

    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.entries.fill(CacheEntry::EMPTY);
            self.generation = 1;
        }
        self.overflow_cache.clear();
    }

    #[inline]
    fn position_to_key(pos: Vector3<i32>) -> i64 {
        ((i64::from(pos.x) & 0x03FF_FFFF) << 38)
            | ((i64::from(pos.z) & 0x03FF_FFFF) << 12)
            | (i64::from(pos.y) & 0xFFF)
    }

    #[inline]
    const fn key_to_index(key: i64) -> usize {
        let hash = Self::hash_long(key);
        (hash as usize) & CACHE_MASK
    }

    #[inline]
    const fn hash_long(mut x: i64) -> i64 {
        x ^= x >> 32;
        x = x.wrapping_mul(0xd6e8_feb8_6659_fd93u64 as i64);
        x ^= x >> 32;
        x = x.wrapping_mul(0xd6e8_feb8_6659_fd93u64 as i64);
        x ^= x >> 32;
        x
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
                    let mut overflow = std::mem::take(&mut self.overflow_cache);
                    if overflow.capacity() > MAX_RETAINED_OVERFLOW_CAP {
                        overflow = FxHashMap::default();
                    } else {
                        overflow.clear();
                    }
                    *slot = Some(PooledBuffers {
                        entries: std::mem::take(&mut self.entries),
                        overflow_cache: overflow,
                        generation: self.generation,
                    });
                }
            });
        }
    }
}
