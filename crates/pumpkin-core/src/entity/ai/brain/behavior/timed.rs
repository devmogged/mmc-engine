use rand::RngExt;

use super::super::BrainTick;
use super::super::memory::{MemoryConditionMask, MemoryModuleId, MemoryStatus};
use super::{BehaviorControl, Status};

pub const DEFAULT_DURATION: i32 = 60;

pub trait Behavior: Send + Sync {
    fn entry_conditions(&self) -> &[(MemoryModuleId, MemoryStatus)];

    fn min_duration(&self) -> i32 {
        DEFAULT_DURATION
    }

    fn max_duration(&self) -> i32 {
        DEFAULT_DURATION
    }

    fn check_extra_start_conditions(&mut self, _tick: &mut BrainTick<'_>) -> bool {
        true
    }

    fn start(&mut self, _tick: &mut BrainTick<'_>) {}

    fn tick(&mut self, _tick: &mut BrainTick<'_>) {}

    fn stop(&mut self, _tick: &mut BrainTick<'_>, _timed_out: bool) {}

    fn can_still_use(&mut self, _tick: &mut BrainTick<'_>) -> bool {
        false
    }

    fn debug_name(&self) -> &'static str;
}

pub struct Timed<B: Behavior> {
    inner: B,
    entry_mask: MemoryConditionMask,
    status: Status,
    end_timestamp: i64,
}

impl<B: Behavior> Timed<B> {
    pub fn new(inner: B) -> Self {
        let entry_mask = MemoryConditionMask::from_conditions(inner.entry_conditions());
        Self {
            inner,
            entry_mask,
            status: Status::Stopped,
            end_timestamp: 0,
        }
    }

    #[must_use]
    pub const fn has_timed_out(&self, time: i64) -> bool {
        time > self.end_timestamp
    }

    pub const fn start_at(&mut self, time: i64, duration: i32) {
        self.status = Status::Running;
        self.end_timestamp = time + duration as i64;
    }

    #[must_use]
    pub const fn inner(&self) -> &B {
        &self.inner
    }
}

impl<B: Behavior> From<B> for Timed<B> {
    fn from(inner: B) -> Self {
        Self::new(inner)
    }
}

impl<B: Behavior> BehaviorControl for Timed<B> {
    fn status(&self) -> Status {
        self.status
    }

    fn required_memories_mask(&self) -> u128 {
        self.entry_mask.required_mask()
    }
    fn entry_condition_mask(&self) -> MemoryConditionMask {
        self.entry_mask
    }

    fn try_start(&mut self, tick: &mut BrainTick<'_>) -> bool {
        if !tick.state.check_mask(self.entry_mask) || !self.inner.check_extra_start_conditions(tick)
        {
            return false;
        }
        let min = self.inner.min_duration();
        let max = self.inner.max_duration();
        let duration = min
            + tick
                .mob
                .get_random()
                .random_range(0..(max + 1 - min).max(1));
        self.start_at(tick.time, duration);
        self.inner.start(tick);
        true
    }

    fn tick_or_stop(&mut self, tick: &mut BrainTick<'_>) {
        if !self.has_timed_out(tick.time) && self.inner.can_still_use(tick) {
            self.inner.tick(tick);
        } else {
            self.do_stop(tick);
        }
    }

    fn do_stop(&mut self, tick: &mut BrainTick<'_>) {
        self.status = Status::Stopped;
        let timed_out = self.has_timed_out(tick.time);
        self.inner.stop(tick, timed_out);
    }

    fn debug_string(&self) -> String {
        self.inner.debug_name().to_owned()
    }
}
