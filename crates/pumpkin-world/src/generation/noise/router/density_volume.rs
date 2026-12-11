use std::cell::RefCell;
use std::ops::{Deref, DerefMut};

pub use pumpkin_util::noise::volume::DensityVolume;

const BUFFER_SIZE_INCREMENT: usize = 16;
const MAX_REUSE_SIZE_FACTOR: usize = 2;
/// Maximum total bytes cached in each thread's local density buffer pool.
/// Bounding by bytes prevents `ChunkGen` workers from pinning full-chunk density
/// arrays indefinitely after a generation burst.
const MAX_POOLED_BYTES: usize = 256 * 1024;
const MAX_POOLED_BUFFERS: usize = 32;

#[derive(Default)]
struct BufferPool {
    buffers: Vec<Box<[f32]>>,
    total_bytes: usize,
}

thread_local! {
    static DENSITY_BUFFER_POOL: RefCell<BufferPool> = const {
        RefCell::new(BufferPool {
            buffers: Vec::new(),
            total_bytes: 0,
        })
    };
}

/// Releases all pooled density scratch buffers cached on the calling thread.
pub fn clear_thread_local_density_pool() {
    DENSITY_BUFFER_POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        pool.buffers.clear();
        pool.buffers.shrink_to_fit();
        pool.total_bytes = 0;
    });
}

fn take_best(
    pool: &mut BufferPool,
    min_capacity: usize,
    max_capacity: usize,
) -> Option<Box<[f32]>> {
    let mut best_index = None;
    let mut best_capacity = max_capacity + 1;
    for i in (0..pool.buffers.len()).rev() {
        let capacity = pool.buffers[i].len();
        if capacity == min_capacity {
            let buf = pool.buffers.remove(i);
            pool.total_bytes = pool
                .total_bytes
                .saturating_sub(std::mem::size_of_val(&*buf));
            return Some(buf);
        }
        if capacity > min_capacity && capacity < best_capacity {
            best_index = Some(i);
            best_capacity = capacity;
        }
    }
    best_index.map(|i| {
        let buf = pool.buffers.remove(i);
        pool.total_bytes = pool
            .total_bytes
            .saturating_sub(std::mem::size_of_val(&*buf));
        buf
    })
}

pub struct DensityBuffer {
    values: Box<[f32]>,
    len: usize,
}

impl DensityBuffer {
    #[must_use]
    pub fn acquire(volume: &DensityVolume) -> Self {
        Self::with_len(volume.size())
    }

    #[must_use]
    pub fn with_len(len: usize) -> Self {
        let min_capacity = len.next_multiple_of(BUFFER_SIZE_INCREMENT);
        let values = DENSITY_BUFFER_POOL
            .with(|pool| {
                take_best(
                    &mut pool.borrow_mut(),
                    min_capacity,
                    min_capacity * MAX_REUSE_SIZE_FACTOR,
                )
            })
            .unwrap_or_else(|| vec![0.0; min_capacity].into_boxed_slice());
        Self { values, len }
    }

    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.values.len()
    }
}

impl Deref for DensityBuffer {
    type Target = [f32];

    #[inline]
    fn deref(&self) -> &[f32] {
        &self.values[..self.len]
    }
}

impl DerefMut for DensityBuffer {
    #[inline]
    fn deref_mut(&mut self) -> &mut [f32] {
        &mut self.values[..self.len]
    }
}

impl Drop for DensityBuffer {
    fn drop(&mut self) {
        let values = std::mem::take(&mut self.values);
        let bytes = std::mem::size_of_val(&*values);
        if bytes == 0 || bytes > MAX_POOLED_BYTES {
            return;
        }
        DENSITY_BUFFER_POOL.with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.buffers.len() < MAX_POOLED_BUFFERS
                && pool.total_bytes.saturating_add(bytes) <= MAX_POOLED_BYTES
            {
                pool.total_bytes += bytes;
                pool.buffers.push(values);
            }
        });
    }
}
