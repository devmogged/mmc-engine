use crate::entity::ai::goal::{Controls, Goal, GoalReach, PrioritizedGoal};
use crate::entity::mob::Mob;
use crossbeam::atomic::AtomicCell;
use std::any::TypeId;
use std::sync::atomic::{
    AtomicBool, AtomicU16, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, TryLockError};

#[derive(Clone, Copy, PartialEq, Eq)]
enum BorrowKind {
    Callback,
    Reach,
}

struct GoalSlot {
    value: Option<PrioritizedGoal>,
    borrowed: Option<BorrowKind>,
    waiters: u32,
}

struct RegisteredGoal {
    type_id: TypeId,
    debug_key: Option<u64>,
    managed: bool,
    before_native: bool,
    priority: u8,
    registered: AtomicBool,
    running: AtomicBool,
    should_run_every_tick: AtomicBool,
    counted_every_tick: AtomicBool,
    controls: AtomicCell<Controls>,
    goal: Mutex<GoalSlot>,
    available: OnceLock<Box<Condvar>>,
}

struct BorrowedGoal<'a> {
    entry: &'a RegisteredGoal,
    value: Option<PrioritizedGoal>,
}

impl Drop for BorrowedGoal<'_> {
    fn drop(&mut self) {
        let mut slot = self
            .entry
            .goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.value = self.value.take();
        slot.borrowed = None;
        let has_waiters = slot.waiters > 0;
        drop(slot);
        if has_waiters && let Some(available) = self.entry.available.get() {
            available.notify_all();
        }
    }
}

impl RegisteredGoal {
    fn is_running(&self) -> bool {
        self.registered.load(Relaxed) && self.running.load(Relaxed)
    }

    fn borrow(&self, kind: BorrowKind) -> Option<BorrowedGoal<'_>> {
        let mut slot = if kind == BorrowKind::Reach {
            match self.goal.try_lock() {
                Ok(slot) => slot,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                Err(TryLockError::WouldBlock) => return None,
            }
        } else {
            self.goal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        while slot.borrowed.is_some() {
            if kind == BorrowKind::Reach {
                return None;
            }
            slot.waiters += 1;
            slot = self
                .available
                .get_or_init(|| Box::new(Condvar::new()))
                .wait(slot)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.waiters -= 1;
        }
        if !self.registered.load(Relaxed) {
            return None;
        }
        let value = slot.value.take()?;
        slot.borrowed = Some(kind);
        Some(BorrowedGoal {
            entry: self,
            value: Some(value),
        })
    }

    fn finish_retirement(&self, mob: &dyn Mob) {
        let mut slot = self
            .goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            match slot.borrowed {
                // The gameplay callback completes its own stop after returning.
                Some(BorrowKind::Callback) => return,
                // Reporting must not invoke gameplay callbacks, including stop.
                Some(BorrowKind::Reach) => {
                    slot.waiters += 1;
                    slot = self
                        .available
                        .get_or_init(|| Box::new(Condvar::new()))
                        .wait(slot)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    slot.waiters -= 1;
                }
                None => break,
            }
        }
        let retired = slot.value.take();
        drop(slot);
        if let Some(mut goal) = retired {
            goal.stop(mob);
        }
    }
}

#[derive(Default)]
struct GoalRegistry {
    goals_by_control: [Option<Arc<RegisteredGoal>>; 4],
    #[expect(
        clippy::rc_buffer,
        reason = "Arc::make_mut grows and retains registrations in place."
    )]
    goals: Arc<Vec<Arc<RegisteredGoal>>>,
}

#[derive(Default)]
struct GoalSelectorInner {
    registry: Mutex<GoalRegistry>,
    execution: Mutex<()>,
    generation: AtomicU64,
}

impl GoalRegistry {
    fn release_controls(&mut self, keep: impl Fn(&RegisteredGoal) -> bool) {
        for owner in &mut self.goals_by_control {
            if owner.as_ref().is_some_and(|entry| !keep(entry)) {
                *owner = None;
            }
        }
    }
}

/// Owns registrations and completes lifecycle callbacks outside the registry lock.
pub struct GoalSelector {
    inner: OnceLock<Box<GoalSelectorInner>>,
    has_goals: AtomicBool,
    running_every_tick: AtomicU16,
    disabled_controls: AtomicCell<Controls>,
    /// Packed 4x u16 lanes (one per `Controls` index): `0xFFFF` = empty,
    /// otherwise `(u16::from(priority) << 1) | u16::from(managed)`.
    control_state: AtomicU64,
}

impl Default for GoalSelector {
    fn default() -> Self {
        Self {
            inner: OnceLock::new(),
            has_goals: AtomicBool::new(false),
            running_every_tick: AtomicU16::new(0),
            disabled_controls: AtomicCell::new(Controls::empty()),
            control_state: AtomicU64::new(u64::MAX),
        }
    }
}

impl GoalSelector {
    pub fn add_goal<G: Goal + 'static>(&self, priority: u8, goal: Box<G>) {
        self.add_registration(priority, goal, false, false);
    }

    /// Register a goal owned by an external mod rather than the native carrier.
    pub fn add_managed_goal<G: Goal + 'static>(&self, priority: u8, goal: Box<G>) {
        self.add_registration(priority, goal, true, false);
    }

    /// Add a managed goal that can replace native goals at the same priority.
    pub fn add_managed_goal_before_native<G: Goal + 'static>(&self, priority: u8, goal: Box<G>) {
        self.add_registration(priority, goal, true, true);
    }

    fn add_registration<G: Goal + 'static>(
        &self,
        priority: u8,
        goal: Box<G>,
        managed: bool,
        before_native: bool,
    ) {
        let debug_key = goal.debug_key();
        let goal = PrioritizedGoal::new(TypeId::of::<G>(), priority, goal);
        let entry = Arc::new(RegisteredGoal {
            type_id: goal.type_id,
            debug_key,
            managed,
            before_native,
            priority,
            registered: AtomicBool::new(true),
            running: AtomicBool::new(false),
            should_run_every_tick: AtomicBool::new(goal.should_run_every_tick()),
            counted_every_tick: AtomicBool::new(false),
            controls: AtomicCell::new(goal.controls()),
            goal: Mutex::new(GoalSlot {
                value: Some(goal),
                borrowed: None,
                waiters: 0,
            }),
            available: OnceLock::new(),
        });
        let inner = self.inner_or_init();
        let mut state = Self::lock_inner(inner);
        let goals = Arc::make_mut(&mut state.goals);
        let index = if before_native {
            goals
                .iter()
                .position(|other| !other.managed && other.priority == priority)
        } else {
            None
        };
        goals.insert(index.unwrap_or(goals.len()), entry);
        self.has_goals.store(true, Release);
        inner.generation.fetch_add(1, Release);
    }

    pub fn remove_goal<G: Goal + 'static>(&self, mob: &dyn Mob) {
        self.remove_goal_by_type_id(TypeId::of::<G>(), mob);
    }

    pub fn remove_goal_by_type_id(&self, type_id: TypeId, mob: &dyn Mob) {
        for entry in self.retire_matching(|entry| entry.type_id == type_id) {
            entry.finish_retirement(mob);
        }
    }

    pub fn clear(&self, mob: &dyn Mob) {
        for entry in self.retire_matching(|_| true) {
            entry.finish_retirement(mob);
        }
    }

    /// Retire registrations of this native goal type, optionally at one priority.
    pub fn remove_native_goal<G: Goal + 'static>(
        &self,
        mob: &dyn Mob,
        priority: Option<u8>,
    ) -> usize {
        let retired = self.retire_matching(|entry| {
            !entry.managed
                && entry.type_id == TypeId::of::<G>()
                && priority.is_none_or(|priority| entry.priority == priority)
        });
        let count = retired.len();
        for entry in retired {
            entry.finish_retirement(mob);
        }
        count
    }

    /// Clear carrier goals while preserving registered mod goals.
    pub fn clear_native_goals(&self, mob: &dyn Mob) -> usize {
        let retired = self.retire_matching(|entry| !entry.managed);
        let count = retired.len();
        for entry in retired {
            entry.finish_retirement(mob);
        }
        count
    }

    /// Copies registered mod goal states without borrowing or invoking their callbacks.
    pub fn debug_goals(&self) -> Vec<(u64, u8, bool, Controls)> {
        let Some(inner) = self.inner.get() else {
            return Vec::new();
        };
        Self::snapshot_inner(inner)
            .iter()
            .filter_map(|entry| {
                let key = entry.debug_key?;
                entry.registered.load(Relaxed).then(|| {
                    (
                        key,
                        entry.priority,
                        entry.is_running(),
                        entry.controls.load(),
                    )
                })
            })
            .take(128)
            .collect()
    }

    fn retire_matching(
        &self,
        mut matches: impl FnMut(&RegisteredGoal) -> bool,
    ) -> Vec<Arc<RegisteredGoal>> {
        let Some(inner) = self.inner.get() else {
            return Vec::new();
        };
        let mut registry = Self::lock_inner(inner);
        let mut retired = Vec::new();
        Arc::make_mut(&mut registry.goals).retain(|entry| {
            if !matches(entry) {
                return true;
            }
            entry.registered.store(false, Relaxed);
            entry.running.store(false, Relaxed);
            self.sync_every_tick_count(entry, false);
            retired.push(entry.clone());
            false
        });
        registry.release_controls(|entry| entry.registered.load(Relaxed));
        self.sync_control_state(&registry);
        self.has_goals.store(!registry.goals.is_empty(), Release);
        if !retired.is_empty() {
            inner.generation.fetch_add(1, Release);
        }
        retired
    }

    #[inline]
    const fn uses_any(controls: Controls, disabled: Controls) -> bool {
        controls.intersects(disabled)
    }

    #[inline]
    fn inner_or_init(&self) -> &GoalSelectorInner {
        self.inner
            .get_or_init(|| Box::new(GoalSelectorInner::default()))
    }

    fn lock_inner(inner: &GoalSelectorInner) -> MutexGuard<'_, GoalRegistry> {
        inner
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock(selector: &Self) -> MutexGuard<'_, GoalRegistry> {
        Self::lock_inner(selector.inner_or_init())
    }

    #[expect(
        clippy::rc_buffer,
        reason = "Snapshots share the growable registration list."
    )]
    fn snapshot_inner(inner: &GoalSelectorInner) -> Arc<Vec<Arc<RegisteredGoal>>> {
        Self::lock_inner(inner).goals.clone()
    }

    /// Adds the reach of every registered goal; `None` if one is unaudited or busy.
    pub(in crate::entity) fn tick_reach(
        selector: &Self,
        mob: &dyn Mob,
        reach: &mut GoalReach,
    ) -> Option<()> {
        if !selector.has_goals.load(Acquire) {
            return Some(());
        }
        let Some(inner) = selector.inner.get() else {
            return Some(());
        };
        for entry in Self::snapshot_inner(inner).iter() {
            if !entry.registered.load(Relaxed) {
                continue;
            }
            let borrowed = entry.borrow(BorrowKind::Reach)?;
            let goal = borrowed.value.as_ref()?;
            let report = goal.tick_reach(mob, goal.running);
            drop(borrowed);
            if !entry.registered.load(Relaxed) {
                return None;
            }
            reach.add(report?);
        }
        Some(())
    }

    fn candidate(entry: &RegisteredGoal, disabled: Controls) -> bool {
        entry.registered.load(Relaxed)
            && !entry.running.load(Relaxed)
            && !Self::uses_any(entry.controls.load(), disabled)
    }

    // Retiring a borrowed goal removes its registration immediately. Only that
    // goal's stop waits for its current callback; other stops remain synchronous.
    fn call<R>(
        selector: &Self,
        entry: &RegisteredGoal,
        mob: &dyn Mob,
        running: Option<bool>,
        callback: impl FnOnce(&mut PrioritizedGoal) -> R,
    ) -> Option<R> {
        let Some(mut borrowed) = entry.borrow(BorrowKind::Callback) else {
            if !entry.registered.load(Relaxed) {
                entry.finish_retirement(mob);
            }
            return None;
        };
        let eligible = entry.registered.load(Relaxed)
            && match running {
                Some(true) => {
                    let state = Self::lock(selector);
                    Self::candidate(entry, selector.disabled_controls.load())
                        && Controls::ITER.into_iter().all(|control| {
                            !entry.controls.load().get(control)
                                || state.goals_by_control[control.idx()]
                                    .as_ref()
                                    .is_some_and(|owner| std::ptr::eq(owner.as_ref(), entry))
                        })
                }
                Some(false) => entry.running.load(Relaxed),
                None => true,
            };
        let result = if eligible {
            borrowed.value.as_mut().map(|goal| {
                if let Some(running) = running {
                    entry.running.store(running, Relaxed);
                }
                let result = callback(goal);
                entry.controls.store(goal.controls());
                let every_tick = goal.should_run_every_tick();
                entry.should_run_every_tick.store(every_tick, Relaxed);
                entry.running.store(goal.running, Relaxed);
                selector.sync_every_tick_count(
                    entry,
                    entry.registered.load(Relaxed) && goal.running && every_tick,
                );
                result
            })
        } else {
            None
        };
        drop(borrowed);
        let mob_entity = mob.get_mob_entity();
        if mob_entity.has_pending_navigation_updates() {
            mob_entity.process_navigation_updates();
        }
        if !entry.registered.load(Relaxed) {
            selector.sync_every_tick_count(entry, false);
            entry.finish_retirement(mob);
            return None;
        }
        result
    }

    #[inline]
    fn sync_control_state(&self, state: &GoalRegistry) {
        let mut packed = 0u64;
        for control in Controls::ITER {
            let idx = control.idx();
            let lane = state.goals_by_control[idx]
                .as_ref()
                .map_or(0xFFFF, |owner| {
                    (u16::from(owner.priority) << 1) | u16::from(owner.managed)
                });
            packed |= u64::from(lane) << (idx * 16);
        }
        self.control_state.store(packed, Release);
    }

    fn can_replace_all(selector: &Self, entry: &RegisteredGoal, mob: &dyn Mob) -> bool {
        let controls = entry.controls.load();
        if controls.is_empty() {
            return entry.registered.load(Relaxed) && !entry.running.load(Relaxed);
        }
        if !Self::candidate(entry, selector.disabled_controls.load()) {
            return false;
        }
        let packed = selector.control_state.load(Acquire);
        let mut any_occupied = false;
        for control in Controls::ITER {
            if !controls.get(control) {
                continue;
            }
            let lane = ((packed >> (control.idx() * 16)) & 0xFFFF) as u16;
            if lane != 0xFFFF {
                let owner_priority = (lane >> 1) as u8;
                let owner_managed = (lane & 1) != 0;
                if owner_priority < entry.priority
                    || (owner_priority == entry.priority && (!entry.before_native || owner_managed))
                {
                    return false;
                }
                any_occupied = true;
            }
        }
        if !any_occupied {
            return true;
        }
        let owners = {
            let state = Self::lock(selector);
            if !Self::candidate(entry, selector.disabled_controls.load()) {
                return false;
            }
            let controls = entry.controls.load();
            if controls.is_empty() {
                return true;
            }
            let mut owners: [Option<Arc<RegisteredGoal>>; 4] = [None, None, None, None];
            for control in Controls::ITER {
                if !controls.get(control) {
                    continue;
                }
                if let Some(owner) = &state.goals_by_control[control.idx()] {
                    if owner.priority < entry.priority
                        || (owner.priority == entry.priority
                            && (!entry.before_native || owner.managed))
                    {
                        return false;
                    }
                    owners[control.idx()] = Some(Arc::clone(owner));
                }
            }
            owners
        };
        for control in Controls::ITER {
            if let Some(owner) = &owners[control.idx()] {
                let can_stop = Self::call(selector, owner, mob, None, |goal| goal.can_stop());
                let state = Self::lock(selector);
                if !Self::candidate(entry, selector.disabled_controls.load()) {
                    return false;
                }
                if state.goals_by_control[control.idx()]
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, owner))
                    && can_stop != Some(true)
                {
                    return false;
                }
            }
        }
        true
    }

    fn start_candidate(selector: &Self, entry: &Arc<RegisteredGoal>, mob: &dyn Mob) -> bool {
        if !Self::can_replace_all(selector, entry, mob)
            || Self::call(selector, entry, mob, None, |goal| goal.can_start(mob)) != Some(true)
            || !Self::can_replace_all(selector, entry, mob)
        {
            return false;
        }
        let controls = entry.controls.load();
        let can_start = if controls.is_empty() {
            entry.registered.load(Relaxed) && !entry.running.load(Relaxed)
        } else {
            for control in Controls::ITER {
                if !controls.get(control) {
                    continue;
                }
                let owner = {
                    let state = Self::lock(selector);
                    if !Self::candidate(entry, selector.disabled_controls.load()) {
                        break;
                    }
                    if !entry.controls.load().get(control) {
                        continue;
                    }
                    state.goals_by_control[control.idx()].clone()
                };
                if let Some(owner) = owner {
                    Self::call(selector, &owner, mob, Some(false), |goal| goal.stop(mob));
                }
            }
            let mut state = Self::lock(selector);
            if Self::candidate(entry, selector.disabled_controls.load()) {
                let live_controls = entry.controls.load();
                for control in Controls::ITER {
                    if live_controls.get(control) {
                        state.goals_by_control[control.idx()] = Some(entry.clone());
                    }
                }
                selector.sync_control_state(&state);
                true
            } else {
                false
            }
        };
        can_start
            && Self::call(selector, entry, mob, Some(true), |goal| goal.start(mob)).is_some()
            && entry.is_running()
    }

    /// Run admission and start for a single managed target goal. An active selector
    /// pass (including reentry from its own callback) declines the immediate start.
    pub fn try_start_target(&self, mob: &dyn Mob, key: u64) -> bool {
        let native = mob.get_mob_entity();
        if !std::ptr::eq(self, &raw const native.target_selector)
            || native.is_no_ai()
            || !native.living_entity.is_alive()
        {
            return false;
        }
        let Some(inner) = self.inner.get() else {
            return false;
        };
        let _execution = match inner.execution.try_lock() {
            Ok(execution) => execution,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        Self::snapshot_inner(inner).iter().any(|entry| {
            entry.managed
                && entry.debug_key == Some(key)
                && entry.controls.load() == Controls::TARGET
                && Self::start_candidate(self, entry, mob)
        })
    }

    /// Runs one selector pass. Scheduler entry points must not be called from callbacks.
    pub(in crate::entity) fn tick(selector: &Self, mob: &dyn Mob) {
        if !selector.has_goals.load(Acquire) {
            return;
        }
        let Some(inner) = selector.inner.get() else {
            return;
        };
        let _execution = inner
            .execution
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mut entries, mut snapshot_gen) = {
            let mut state = Self::lock_inner(inner);
            if state.goals.is_empty() {
                return;
            }
            // Goals displaced by `start_candidate` keep their other controls until this release,
            // which vanilla's `GoalSelector.tick` runs every pass.
            if selector.control_state.load(Acquire) != u64::MAX {
                state.release_controls(RegisteredGoal::is_running);
                selector.sync_control_state(&state);
            }
            (state.goals.clone(), inner.generation.load(Acquire))
        };
        let mut any_stopped = false;
        for entry in entries.iter() {
            if entry.is_running()
                && (Self::uses_any(entry.controls.load(), selector.disabled_controls.load())
                    || Self::call(selector, entry, mob, None, |goal| goal.should_continue(mob))
                        == Some(false))
            {
                Self::call(selector, entry, mob, Some(false), |goal| goal.stop(mob));
                any_stopped = true;
            }
        }
        let current_gen = inner.generation.load(Acquire);
        if any_stopped || current_gen != snapshot_gen {
            let mut state = Self::lock_inner(inner);
            if any_stopped {
                state.release_controls(RegisteredGoal::is_running);
                selector.sync_control_state(&state);
            }
            if current_gen != snapshot_gen {
                entries = state.goals.clone();
                snapshot_gen = current_gen;
            }
        }
        for entry in entries.iter() {
            if !entry.registered.load(Relaxed)
                || entry.running.load(Relaxed)
                || Self::uses_any(entry.controls.load(), selector.disabled_controls.load())
            {
                continue;
            }
            Self::start_candidate(selector, entry, mob);
        }
        if inner.generation.load(Acquire) != snapshot_gen {
            entries = Self::snapshot_inner(inner);
        }
        Self::tick_running_entries(selector, &entries, mob, true);
    }

    fn sync_every_tick_count(&self, entry: &RegisteredGoal, active: bool) {
        let prev = entry.counted_every_tick.swap(active, Relaxed);
        if prev != active {
            if active {
                self.running_every_tick.fetch_add(1, Release);
            } else {
                self.running_every_tick.fetch_sub(1, Release);
            }
        }
    }

    pub(in crate::entity) fn tick_goals(selector: &Self, mob: &dyn Mob, tick_all: bool) {
        if !selector.has_goals.load(Acquire) {
            return;
        }
        if !tick_all && selector.running_every_tick.load(Acquire) == 0 {
            return;
        }
        let Some(inner) = selector.inner.get() else {
            return;
        };
        let _execution = inner
            .execution
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries = Self::snapshot_inner(inner);
        Self::tick_running_entries(selector, &entries, mob, tick_all);
    }

    fn tick_running_entries(
        selector: &Self,
        entries: &[Arc<RegisteredGoal>],
        mob: &dyn Mob,
        tick_all: bool,
    ) {
        for entry in entries {
            if entry.is_running() && (tick_all || entry.should_run_every_tick.load(Relaxed)) {
                Self::call(selector, entry, mob, None, |goal| {
                    if goal.running && (tick_all || goal.should_run_every_tick()) {
                        goal.tick(mob);
                    }
                });
            }
        }
    }

    /// Whether a registered goal of type `G` is running.
    pub fn is_running<G: Goal + 'static>(&self) -> bool {
        if !self.has_goals.load(Acquire) {
            return false;
        }
        let Some(inner) = self.inner.get() else {
            return false;
        };
        let type_id = TypeId::of::<G>();
        Self::lock_inner(inner)
            .goals
            .iter()
            .any(|entry| entry.type_id == type_id && entry.running.load(Relaxed))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.has_goals.load(Acquire)
    }

    pub fn disable_control(&self, control: Controls) {
        self.set_control_enabled(control, false);
    }

    pub fn enable_control(&self, control: Controls) {
        self.set_control_enabled(control, true);
    }

    pub fn set_control_enabled(&self, control: Controls, enabled: bool) {
        let mut current = self.disabled_controls.load();
        loop {
            let mut next = current;
            next.set(control, !enabled);
            if next == current {
                return;
            }
            match self.disabled_controls.compare_exchange(current, next) {
                Ok(_) => return,
                Err(observed) => current = observed,
            }
        }
    }
}
