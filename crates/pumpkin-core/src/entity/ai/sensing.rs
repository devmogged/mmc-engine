use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use crate::entity::Entity;

#[derive(Default)]
struct SensingCache {
    seen: Vec<i32>,
    unseen: Vec<i32>,
}

/// Per tick cache of the line of sight checks a mob makes, so several goals asking
/// about the same target only pay for one raycast.
#[derive(Default)]
pub struct Sensing {
    dirty: AtomicBool,
    cache: OnceLock<Box<Mutex<SensingCache>>>,
}

impl Sensing {
    pub fn tick(&self) {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        if let Some(cache) = self.cache.get() {
            let mut guard = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.seen.clear();
            guard.unseen.clear();
        }
    }

    pub fn has_line_of_sight(&self, mob: &Entity, target: &Entity) -> bool {
        let target_id = target.entity_id;
        let cache = self
            .cache
            .get_or_init(|| Box::new(Mutex::new(SensingCache::default())));
        {
            let guard = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.seen.contains(&target_id) {
                return true;
            }
            if guard.unseen.contains(&target_id) {
                return false;
            }
        }

        let has_line_of_sight = mob.has_line_of_sight(target);
        let mut guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if has_line_of_sight {
            if !guard.seen.contains(&target_id) {
                guard.seen.push(target_id);
            }
        } else if !guard.unseen.contains(&target_id) {
            guard.unseen.push(target_id);
        }
        self.dirty.store(true, Ordering::Relaxed);
        has_line_of_sight
    }
}
