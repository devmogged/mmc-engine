use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicU8, Ordering},
    },
};

use pumpkin_util::math::position::BlockPos;
use rustc_hash::FxHashSet;

use crate::tick::{MAX_TICK_DELAY, OrderedTick, ScheduledTick};

// Reuse the fast presence byte. No per-tick field or extra queue is needed:
// a recheck is always due on the very next step, so any remaining ticks
// after that step necessarily include a persistent tick.
const EMPTY: u8 = 0;
const RECHECKS_ONLY: u8 = 1;
const PERSISTENT: u8 = 2;

pub struct ChunkTickScheduler<T> {
    state: AtomicU8,
    inner: Mutex<Option<Box<ChunkTickSchedulerInner<T>>>>,
}

struct ChunkTickSchedulerInner<T> {
    tick_queue: [Vec<OrderedTick<T>>; MAX_TICK_DELAY],
    long_ticks: BTreeMap<u64, Vec<OrderedTick<T>>>,
    queued_ticks: FxHashSet<(BlockPos, T)>,
    next_tick: u64,
}

impl<T> Default for ChunkTickSchedulerInner<T> {
    fn default() -> Self {
        Self {
            tick_queue: std::array::from_fn(|_| Vec::new()),
            long_ticks: BTreeMap::new(),
            queued_ticks: FxHashSet::default(),
            next_tick: 0,
        }
    }
}

impl<'a, T: std::hash::Hash + Eq> ChunkTickScheduler<&'a T> {
    pub fn step_tick(&self) -> Vec<OrderedTick<&'a T>> {
        self.step_for_save().0
    }

    /// Return the due ticks and whether advancing their queue changes saved data.
    pub(crate) fn step_for_save(&self) -> (Vec<OrderedTick<&'a T>>, bool) {
        if !self.has_ticks() {
            return (Vec::new(), false);
        }
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(inner) = inner_guard.as_mut() else {
            self.state.store(EMPTY, Ordering::Release);
            return (Vec::new(), false);
        };

        let save = self.state.load(Ordering::Relaxed) == PERSISTENT;
        let now = inner.next_tick;
        inner.next_tick += 1;
        let index = now as usize % MAX_TICK_DELAY;
        let mut res = std::mem::take(&mut inner.tick_queue[index]);
        if let Some(mut due) = inner.long_ticks.remove(&now) {
            res.append(&mut due);
        }

        if !res.is_empty() {
            if inner.queued_ticks.len() == res.len() {
                inner.queued_ticks.clear();
                self.state.store(EMPTY, Ordering::Release);
                *inner_guard = None;
            } else {
                for next_tick in &res {
                    inner
                        .queued_ticks
                        .remove(&(next_tick.position, next_tick.value));
                }
                if inner.queued_ticks.is_empty() {
                    self.state.store(EMPTY, Ordering::Release);
                    *inner_guard = None;
                } else if res.len() > 4 {
                    // Active repeating chunks (e.g. clocks) refill this slot shortly;
                    // pre-reserve to avoid repeated doubling reallocations.
                    inner.tick_queue[index] = Vec::with_capacity(res.len().min(64));
                }
            }
        }
        (res, save)
    }

    pub fn schedule_tick(&self, tick: &ScheduledTick<&'a T>, sub_tick_order: u64) {
        self.schedule_tick_returning_was_empty(tick, sub_tick_order);
    }

    /// Schedules a tick and returns `true` if this chunk had no queued ticks
    /// prior to this insertion (meaning the chunk may need to be registered in
    /// `Level::chunks_with_scheduled_ticks`).
    pub fn schedule_tick_returning_was_empty(
        &self,
        tick: &ScheduledTick<&'a T>,
        sub_tick_order: u64,
    ) -> bool {
        self.enqueue(tick, sub_tick_order, true)
    }

    /// A next-tick check whose block also checks itself after a reload.
    pub(crate) fn schedule_recheck(
        &self,
        tick: &ScheduledTick<&'a T>,
        sub_tick_order: u64,
    ) -> bool {
        debug_assert_eq!(tick.delay, 1);
        self.enqueue(tick, sub_tick_order, false)
    }

    fn enqueue(&self, tick: &ScheduledTick<&'a T>, sub_tick_order: u64, persist: bool) -> bool {
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let inner = inner_guard.get_or_insert_with(Default::default);
        let state = self.state.load(Ordering::Relaxed);
        let was_empty = state == EMPTY;

        // A duplicate persistent request promotes even a previously queued recheck.
        if persist && state == RECHECKS_ONLY {
            self.state.store(PERSISTENT, Ordering::Release);
        }
        if inner.queued_ticks.insert((tick.position, tick.value)) {
            // The next bucket corresponds to a delay of one. Overdue saved ticks run there too.
            let offset = (tick.delay.max(1) - 1) as u64;
            let deadline = inner.next_tick + offset;
            let queue = if offset < MAX_TICK_DELAY as u64 {
                &mut inner.tick_queue[deadline as usize % MAX_TICK_DELAY]
            } else {
                inner.long_ticks.entry(deadline).or_default()
            };
            queue.push(OrderedTick {
                priority: tick.priority,
                sub_tick_order,
                position: tick.position,
                value: tick.value,
            });
            if was_empty {
                self.state.store(
                    if persist { PERSISTENT } else { RECHECKS_ONLY },
                    Ordering::Release,
                );
            }
            was_empty
        } else {
            false
        }
    }

    pub fn is_scheduled(&self, pos: BlockPos, value: &T) -> bool {
        if !self.has_ticks() {
            return false;
        }
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|inner| inner.queued_ticks.contains(&(pos, value)))
    }

    pub fn clear_area(&self, min: &BlockPos, max: &BlockPos) {
        if !self.has_ticks() {
            return;
        }
        let mut inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(inner) = inner_guard.as_mut() else {
            return;
        };

        let contains = |position: &BlockPos| {
            position.0.x >= min.0.x
                && position.0.x < max.0.x
                && position.0.y >= min.0.y
                && position.0.y < max.0.y
                && position.0.z >= min.0.z
                && position.0.z < max.0.z
        };

        for queue in &mut inner.tick_queue {
            queue.retain(|tick| !contains(&tick.position));
        }
        inner.long_ticks.retain(|_, queue| {
            queue.retain(|tick| !contains(&tick.position));
            !queue.is_empty()
        });
        inner
            .queued_ticks
            .retain(|(position, _)| !contains(position));
        let became_empty = inner.queued_ticks.is_empty();

        if became_empty {
            self.state.store(EMPTY, Ordering::Release);
            *inner_guard = None;
        }
    }

    pub fn has_ticks(&self) -> bool {
        self.state.load(Ordering::Acquire) != EMPTY
    }

    #[must_use]
    pub fn to_vec(&self) -> Vec<ScheduledTick<&'a T>> {
        if !self.has_ticks() {
            return Vec::new();
        }
        let inner_guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(inner) = inner_guard.as_ref() else {
            return Vec::new();
        };

        let mut res = Vec::with_capacity(inner.queued_ticks.len());

        let offset = inner.next_tick as usize % MAX_TICK_DELAY;
        let ticks = (0..MAX_TICK_DELAY).flat_map(|index| {
            let queue = &inner.tick_queue[(offset + index) % MAX_TICK_DELAY];
            queue.iter().map(move |tick| ((index + 1) as u64, tick))
        });
        let long_ticks = inner.long_ticks.iter().flat_map(|(deadline, queue)| {
            let remaining = deadline - inner.next_tick + 1;
            queue.iter().map(move |tick| (remaining, tick))
        });
        res.extend(ticks.chain(long_ticks).map(|(delay, tick)| ScheduledTick {
            delay: delay as i32,
            priority: tick.priority,
            position: tick.position,
            value: tick.value,
        }));
        res
    }
}

impl<'a, T: std::hash::Hash + Eq + 'static> FromIterator<ScheduledTick<&'a T>>
    for ChunkTickScheduler<&'a T>
{
    fn from_iter<I: IntoIterator<Item = ScheduledTick<&'a T>>>(iter: I) -> Self {
        let scheduler = Self::default();
        let iter = iter.into_iter();

        let (lower, _) = iter.size_hint();
        if lower > 0 {
            let mut inner = scheduler
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let inner = inner.get_or_insert_with(Default::default);
            inner.queued_ticks.reserve(lower);
        }

        for (index, tick) in iter.enumerate() {
            scheduler.schedule_tick(&tick, index as u64);
        }
        scheduler
    }
}

impl<T> Default for ChunkTickScheduler<T> {
    fn default() -> Self {
        Self {
            state: AtomicU8::new(EMPTY),
            inner: Mutex::new(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tick::TickPriority;

    #[test]
    fn next_tick_rechecks_do_not_hide_pending_or_duplicate_persistent_ticks() {
        let scheduler = ChunkTickScheduler::default();
        let check = ScheduledTick {
            value: &1,
            position: BlockPos::new(0, 64, 0),
            priority: TickPriority::Normal,
            delay: 1,
        };
        assert!(scheduler.schedule_recheck(&check, 0));
        assert!(scheduler.is_scheduled(check.position, check.value));
        let (due, save) = scheduler.step_for_save();
        assert_eq!(due.len(), 1);
        assert!(!save);
        assert!(!scheduler.has_ticks());

        assert!(scheduler.schedule_recheck(&check, 1));
        scheduler.schedule_tick(&check, 2);
        let (due, save) = scheduler.step_for_save();
        assert_eq!(due.len(), 1);
        assert!(save);

        let delayed = ScheduledTick {
            position: BlockPos::new(1, 64, 0),
            delay: 2,
            ..check
        };
        scheduler.schedule_tick(&delayed, 3);
        assert!(!scheduler.schedule_recheck(&check, 4));
        let (due, save) = scheduler.step_for_save();
        assert!(save);
        assert_eq!(due[0].position, check.position);
        assert_eq!(scheduler.to_vec()[0].delay, 1);
        let (due, save) = scheduler.step_for_save();
        assert!(save);
        assert_eq!(due[0].position, delayed.position);
        assert!(!scheduler.has_ticks());
    }
}
