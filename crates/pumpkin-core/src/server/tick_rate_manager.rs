use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crossbeam::atomic::AtomicCell;
use pumpkin_data::translation;
use pumpkin_protocol::java::client::play::{CSystemChatMessage, CTickingState, CTickingStep};
use pumpkin_util::text::{TextComponent, color::NamedColor};

use crate::entity::player::Player;
use crate::server::Server;
const NANOSECONDS_PER_SECOND: i64 = 1_000_000_000;
/// Vanilla `TickRateManager.MIN_TICKRATE`.
const MIN_TICKRATE: f32 = 1.0;
/// Vanilla `TickCommand.MAX_TICKRATE`. Without this, `nanoseconds_per_tick` could truncates to 0.
const MAX_TICKRATE: f32 = 10000.0;

/// NaN falls back to the minimum.
const fn clamp_tickrate(rate: f32) -> f32 {
    if rate.is_nan() {
        return MIN_TICKRATE;
    }
    rate.clamp(MIN_TICKRATE, MAX_TICKRATE)
}

fn nanoseconds_for_rate(rate: f32) -> i64 {
    (NANOSECONDS_PER_SECOND as f64 / f64::from(rate)) as i64
}

// The low two bits are the immutable in-iteration decision shared by the ticker,
// world and tick handlers. The high bits offer a positive ordinary tick period.
// No ordinary offer means admission must take the control lock.
const RUN_NORMAL: i64 = 1;
const RUN_SPRINT: i64 = 2;
const RUN_MASK: i64 = RUN_NORMAL | RUN_SPRINT;
const OFFER_SHIFT: u32 = 2;

// The clamped period is 100_000..=1_000_000_000 nanoseconds, so this is positive
// and fits in i64 with both low bits clear.
const fn ordinary_offer(nanoseconds: i64) -> i64 {
    nanoseconds << OFFER_SHIFT
}

pub(super) struct TickIteration {
    pub(super) nanoseconds: i64,
    pub(super) sprint_generation: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SprintReport {
    ticks: i64,
    spent_nanos: i64,
}

pub struct ServerTickRateManager {
    tickrate: AtomicCell<f32>,
    nanoseconds_per_tick: AtomicI64,
    frozen_ticks_to_run: AtomicI32,
    tick_admission: AtomicI64,
    is_frozen: AtomicBool,

    // Serialize all control mutations and nonordinary admission, never the workload
    // or a callback. Ordinary admission uses the packed atomic above. The generation
    // also prevents an old sprint's completion from debiting a replacement.
    control_generation: Mutex<u64>,

    // Sprinting state
    remaining_sprint_ticks: AtomicI64,
    sprint_time_spend: AtomicI64,
    scheduled_current_sprint_ticks: AtomicI64,
    previous_is_frozen: AtomicBool,
}

// Keep the generation lock until the complete state has been republished. An
// unwinding mutation leaves the ordinary offer invalidated; the next controlled
// admission recovers the poisoned lock exactly as before.
struct TickControl<'a> {
    manager: &'a ServerTickRateManager,
    generation: MutexGuard<'a, u64>,
}

impl Drop for TickControl<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.manager.publish_ordinary_offer();
        }
    }
}

impl ServerTickRateManager {
    #[must_use]
    pub fn new(tickrate: f32) -> Self {
        let tickrate = clamp_tickrate(tickrate);
        let nanoseconds = nanoseconds_for_rate(tickrate);
        Self {
            tickrate: AtomicCell::new(tickrate),
            nanoseconds_per_tick: AtomicI64::new(nanoseconds),
            frozen_ticks_to_run: AtomicI32::new(0),
            tick_admission: AtomicI64::new(ordinary_offer(nanoseconds) | RUN_NORMAL),
            is_frozen: AtomicBool::new(false),
            control_generation: Mutex::new(0),
            remaining_sprint_ticks: AtomicI64::new(0),
            sprint_time_spend: AtomicI64::new(0),
            scheduled_current_sprint_ticks: AtomicI64::new(0),
            previous_is_frozen: AtomicBool::new(false),
        }
    }
}

impl ServerTickRateManager {
    fn control(&self) -> TickControl<'_> {
        let generation = self
            .control_generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Invalidate the offer before any control mutation, but leave the current
        // iteration's flags intact. An ordinary CAS either precedes this RMW or
        // observes the invalidated/completely republished state.
        self.tick_admission.fetch_and(RUN_MASK, Ordering::AcqRel);
        TickControl {
            manager: self,
            generation,
        }
    }

    // Called only with the generation lock held after all control changes. The
    // offer is still invalidated and the low bits still belong to the admitted tick.
    fn publish_ordinary_offer(&self) {
        if !self.is_frozen() && !self.is_stepping_forward() && !self.is_sprinting() {
            self.tick_admission.fetch_or(
                ordinary_offer(self.nanoseconds_per_tick()),
                Ordering::Release,
            );
        }
    }

    fn try_admit_ordinary(&self, observed: i64) -> Option<TickIteration> {
        let nanoseconds = observed >> OFFER_SHIFT;
        if nanoseconds == 0 {
            return None;
        }
        let admitted = ordinary_offer(nanoseconds) | RUN_NORMAL;
        // The period and the iteration latch are one CAS. A stale sample
        // cannot overwrite an invalidated or currently different value.
        // Contention falls back to the existing serialized admission.
        self.tick_admission
            .compare_exchange(observed, admitted, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(TickIteration {
            nanoseconds,
            sprint_generation: None,
        })
    }

    // Manual ordinary ticks still use the same decision and step accounting.
    pub fn tick(&self) {
        self.begin_tick();
    }

    pub(super) fn begin_tick(&self) -> TickIteration {
        if let Some(iteration) =
            self.try_admit_ordinary(self.tick_admission.load(Ordering::Acquire))
        {
            return iteration;
        }

        let control = self.control();
        let sprint_generation = self.is_sprinting().then_some(*control.generation);
        let frozen_ticks = self.frozen_ticks_to_run.load(Ordering::Relaxed);
        let run_normal = !self.is_frozen() || frozen_ticks > 0;
        let mut flags = if run_normal { RUN_NORMAL } else { 0 };
        if sprint_generation.is_some() {
            flags |= RUN_SPRINT;
        }
        // The offer is invalidated while the generation lock is held; no fast
        // admission can overwrite this latch before the control guard publishes.
        self.tick_admission.store(flags, Ordering::Release);

        if frozen_ticks > 0 {
            self.frozen_ticks_to_run.fetch_sub(1, Ordering::Relaxed);
        }

        TickIteration {
            nanoseconds: if sprint_generation.is_some() {
                0
            } else {
                self.nanoseconds_per_tick()
            },
            sprint_generation,
        }
    }

    // Getters
    pub fn tickrate(&self) -> f32 {
        self.tickrate.load()
    }

    pub fn nanoseconds_per_tick(&self) -> i64 {
        self.nanoseconds_per_tick.load(Ordering::Relaxed)
    }

    pub fn is_frozen(&self) -> bool {
        self.is_frozen.load(Ordering::Relaxed)
    }

    pub fn runs_normally(&self) -> bool {
        self.tick_admission.load(Ordering::Acquire) & RUN_NORMAL != 0
    }

    pub fn runs_game_elements(&self) -> bool {
        self.tick_admission.load(Ordering::Acquire) & RUN_MASK != 0
    }

    pub(super) fn is_frozen_idle(&self) -> bool {
        // The completed fence is a nonblocking observation, not a control operation.
        let Ok(_control) = self.control_generation.try_lock() else {
            return false;
        };
        self.is_frozen() && !self.is_stepping_forward() && !self.is_sprinting()
    }

    pub fn is_sprinting(&self) -> bool {
        self.remaining_sprint_ticks.load(Ordering::Relaxed) > 0
    }

    pub fn is_stepping_forward(&self) -> bool {
        self.frozen_ticks_to_run.load(Ordering::Relaxed) > 0
    }

    fn set_tick_rate_state(&self, rate: f32) {
        let rate = clamp_tickrate(rate);
        let _control = self.control();
        self.tickrate.store(rate);
        self.nanoseconds_per_tick
            .store(nanoseconds_for_rate(rate), Ordering::Relaxed);
    }

    pub fn set_tick_rate(&self, server: &Server, rate: f32) {
        self.set_tick_rate_state(rate);
        // server.on_tick_rate_changed(); // Might need this hook if autosave interval depends on it
        self.update_state_to_clients(server);
    }

    fn set_frozen_state(&self, frozen: bool) {
        let _control = self.control();
        self.is_frozen.store(frozen, Ordering::Relaxed);
    }

    pub fn set_frozen(&self, server: &Server, frozen: bool) {
        self.set_frozen_state(frozen);
        self.update_state_to_clients(server);
    }

    fn step_state(&self, ticks: i32) -> bool {
        let _control = self.control();
        if !self.is_frozen() {
            return false;
        }
        self.frozen_ticks_to_run.store(ticks, Ordering::Relaxed);
        true
    }

    pub fn step_game_if_paused(&self, server: &Server, ticks: i32) -> bool {
        let stepped = self.step_state(ticks);
        if stepped {
            self.update_step_ticks(server);
        }
        stepped
    }

    fn stop_step_state(&self) -> bool {
        let _control = self.control();
        if self.is_stepping_forward() {
            self.frozen_ticks_to_run.store(0, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn stop_stepping(&self, server: &Server) -> bool {
        let stopped = self.stop_step_state();
        if stopped {
            self.update_step_ticks(server);
        }
        stopped
    }

    fn request_sprint_state(&self, ticks: i64) -> bool {
        let mut control = self.control();
        let was_sprinting = self.is_sprinting();
        *control.generation = control.generation.wrapping_add(1);
        self.sprint_time_spend.store(0, Ordering::Relaxed);
        self.scheduled_current_sprint_ticks
            .store(ticks, Ordering::Relaxed);
        self.remaining_sprint_ticks.store(ticks, Ordering::Relaxed);
        self.previous_is_frozen
            .store(self.is_frozen(), Ordering::Relaxed);
        self.is_frozen.store(false, Ordering::Relaxed);
        was_sprinting
    }

    pub fn request_game_to_sprint(&self, server: &Server, ticks: i64) -> bool {
        let was_sprinting = self.request_sprint_state(ticks);
        self.update_state_to_clients(server);
        was_sprinting
    }

    fn stop_sprint_state(&self) -> Option<SprintReport> {
        let _control = self.control();
        self.is_sprinting().then(|| self.finish_sprint_locked())
    }

    pub fn stop_sprinting(&self, server: &Server) -> bool {
        let Some(report) = self.stop_sprint_state() else {
            return false;
        };
        self.send_sprint_report(server, report);
        true
    }

    /// Charge only the sprint generation admitted by this iteration. A command can
    /// stop or replace that sprint while the world runs; never debit its successor.
    fn account_sprint_tick(&self, generation: u64, spent: Duration) -> Option<SprintReport> {
        let control = self.control();
        if *control.generation != generation || !self.is_sprinting() {
            return None;
        }
        self.sprint_time_spend
            .fetch_add(spent.as_nanos() as i64, Ordering::Relaxed);
        // Finish and restore the freeze state in the same control transition.
        (self.remaining_sprint_ticks.fetch_sub(1, Ordering::Relaxed) == 1)
            .then(|| self.finish_sprint_locked())
    }

    pub(super) fn complete_sprint_tick(&self, server: &Server, generation: u64, spent: Duration) {
        if let Some(report) = self.account_sprint_tick(generation, spent) {
            self.send_sprint_report(server, report);
        }
    }

    // Called only while the control lock is held; no packet or callback in this transition.
    fn finish_sprint_locked(&self) -> SprintReport {
        let report = SprintReport {
            ticks: self.scheduled_current_sprint_ticks.load(Ordering::Relaxed)
                - self.remaining_sprint_ticks.load(Ordering::Relaxed),
            spent_nanos: self.sprint_time_spend.load(Ordering::Relaxed),
        };
        self.scheduled_current_sprint_ticks
            .store(0, Ordering::Relaxed);
        self.sprint_time_spend.store(0, Ordering::Relaxed);
        self.remaining_sprint_ticks.store(0, Ordering::Relaxed);
        self.is_frozen.store(
            self.previous_is_frozen.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        report
    }

    fn send_sprint_report(&self, server: &Server, report: SprintReport) {
        let total_sprinted_ticks = report.ticks;
        let time_spent_nanos = report.spent_nanos;
        let inner_message = if total_sprinted_ticks > 0 && time_spent_nanos > 0 {
            let time_spent_ms = time_spent_nanos as f64 / 1_000_000.0;
            let tps = (total_sprinted_ticks as f64 * 1000.0) / time_spent_ms;
            let mspt = time_spent_ms / total_sprinted_ticks as f64;

            TextComponent::translate_cross(
                translation::java::COMMANDS_TICK_SPRINT_REPORT,
                translation::java::COMMANDS_TICK_SPRINT_REPORT,
                [
                    TextComponent::text(format!("{tps:.2}")),
                    TextComponent::text(format!("{mspt:.2}")),
                ],
            )
        } else {
            // This is the message for `/tick sprint stop` or a zero-tick sprint.
            TextComponent::translate_cross(
                translation::java::COMMANDS_TICK_SPRINT_STOP_SUCCESS,
                translation::java::COMMANDS_TICK_SPRINT_STOP_SUCCESS,
                [],
            )
        };

        // Construct the final component with the [Server: ...] wrapper
        let final_report = TextComponent::text("[Server: ")
            .add_child(inner_message)
            .add_child(TextComponent::text("]"))
            .italic()
            .color_named(NamedColor::Gray);

        // Send as a system chat message, which does not add a sender prefix.
        server.broadcast_packet_all(&CSystemChatMessage::new(&final_report, false));

        // The control transition already restored the state. Publish it without the lock.
        self.update_state_to_clients(server);
        // server.on_tick_rate_changed();
    }

    fn update_state_to_clients(&self, server: &Server) {
        server.broadcast_packet_all(&CTickingState::new(
            self.tickrate.load(),
            self.is_frozen.load(Ordering::Relaxed),
        ));
    }

    fn update_step_ticks(&self, server: &Server) {
        server.broadcast_packet_all(&CTickingStep::new(
            self.frozen_ticks_to_run.load(Ordering::Relaxed).into(),
        ));
    }
    pub async fn update_joining_player(&self, player: &Player) {
        if player.client.java_version() >= pumpkin_util::version::JavaMinecraftVersion::V_1_20_3 {
            player
                .send_client_packet(&CTickingState::new(self.tickrate(), self.is_frozen()))
                .await;
            player
                .send_client_packet(&CTickingStep::new(
                    self.frozen_ticks_to_run.load(Ordering::Relaxed).into(),
                ))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        OFFER_SHIFT, RUN_MASK, RUN_NORMAL, RUN_SPRINT, ServerTickRateManager, SprintReport,
    };
    use crate::server::tick_boundary::TickBoundary;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    #[test]
    fn ordinary_admission_does_not_wait_for_a_read_only_control_guard() {
        let manager = ServerTickRateManager::new(20.0);
        // A raw lock observation has not changed any pending control state.
        let held = manager.control_generation.lock().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let manager = &manager;
            let worker = scope.spawn(move || {
                let admitted = manager.begin_tick();
                send.send((admitted.nanoseconds, admitted.sprint_generation))
                    .unwrap();
            });
            // Drop before joining even on failure, so a regressed lock-taking
            // ordinary admission fails boundedly rather than hanging the suite.
            let received = receive.recv_timeout(Duration::from_secs(10));
            drop(held);
            worker.join().unwrap();
            assert_eq!(received.unwrap(), (50_000_000, None));
        });
        assert!(manager.runs_normally());
    }

    #[test]
    fn stale_ordinary_sample_cannot_overwrite_a_controlled_latch() {
        let manager = ServerTickRateManager::new(20.0);
        let stale = manager.tick_admission.load(Ordering::Acquire);
        assert_eq!(stale >> OFFER_SHIFT, 50_000_000);
        let control = manager.control();
        assert!(manager.try_admit_ordinary(stale).is_none());
        assert!(manager.runs_normally());
        drop(control);

        manager.set_frozen_state(true);
        let frozen = manager.begin_tick();
        assert_eq!(frozen.sprint_generation, None);
        assert!(!manager.runs_game_elements());
        assert!(manager.try_admit_ordinary(stale).is_none());
        assert!(!manager.runs_game_elements());

        assert!(!manager.request_sprint_state(1));
        let generation = manager.begin_tick().sprint_generation.unwrap();
        assert!(manager.try_admit_ordinary(stale).is_none());
        assert_eq!(
            manager.tick_admission.load(Ordering::Acquire) & RUN_MASK,
            RUN_NORMAL | RUN_SPRINT
        );
        assert_eq!(
            manager.account_sprint_tick(generation, Duration::from_nanos(1_000)),
            Some(SprintReport {
                ticks: 1,
                spent_nanos: 1_000,
            })
        );
        assert!(manager.is_frozen_idle());
        assert!(manager.runs_game_elements());
        assert!(manager.try_admit_ordinary(stale).is_none());
        manager.begin_tick();
        assert!(!manager.runs_game_elements());

        manager.set_frozen_state(false);
        let same_offer = manager.tick_admission.load(Ordering::Acquire);
        assert!(!manager.request_sprint_state(2));
        assert!(manager.stop_sprint_state().is_some());
        // An equal positive offer after cancellation is again valid: the CAS
        // admits the current ordinary state, with no sprint generation to charge.
        let resumed = manager.try_admit_ordinary(same_offer).unwrap();
        assert_eq!(resumed.nanoseconds, 50_000_000);
        assert_eq!(resumed.sprint_generation, None);
        assert!(!manager.is_sprinting());
    }

    #[test]
    fn ordinary_offer_tracks_rate_and_unfrozen_residual_steps() {
        let manager = ServerTickRateManager::new(20.0);
        let original = manager.tick_admission.load(Ordering::Acquire);
        manager.set_tick_rate_state(40.0);
        // A sample of the old period must not overwrite the republished period.
        assert!(manager.try_admit_ordinary(original).is_none());
        let changed = manager.begin_tick();
        assert_eq!(changed.nanoseconds, 25_000_000);
        assert_eq!(changed.sprint_generation, None);
        manager.set_tick_rate_state(f32::NAN);
        assert_eq!(manager.begin_tick().nanoseconds, 1_000_000_000);
        manager.set_tick_rate_state(f32::INFINITY);
        assert_eq!(manager.begin_tick().nanoseconds, 100_000);
        manager.set_tick_rate_state(20.0);

        manager.set_frozen_state(true);
        assert!(manager.step_state(2));
        manager.set_frozen_state(false);
        // Unfreezing does not discard an already scheduled step count.
        assert!(manager.try_admit_ordinary(original).is_none());
        let first = manager.begin_tick();
        assert_eq!(first.sprint_generation, None);
        assert!(manager.runs_normally());
        assert!(manager.is_stepping_forward());
        assert!(manager.try_admit_ordinary(original).is_none());
        let second = manager.begin_tick();
        assert_eq!(second.nanoseconds, 50_000_000);
        assert!(!manager.is_stepping_forward());
        assert_eq!(
            manager.try_admit_ordinary(original).unwrap().nanoseconds,
            50_000_000
        );
        assert!(manager.runs_game_elements());
    }

    #[test]
    fn ordinary_admission_before_sprint_request_does_not_charge_the_sprint() {
        let manager = ServerTickRateManager::new(20.0);
        let boundary = TickBoundary::default();
        boundary.begin();
        let ordinary = manager.begin_tick();
        assert_eq!(ordinary.sprint_generation, None);
        assert_eq!(ordinary.nanoseconds, 50_000_000);
        let was_sprinting = std::thread::scope(|scope| {
            scope
                .spawn(|| manager.request_sprint_state(2))
                .join()
                .unwrap()
        });
        assert!(!was_sprinting);
        assert_eq!(
            manager.tick_admission.load(Ordering::Acquire) & RUN_MASK,
            RUN_NORMAL
        );
        boundary.complete();
        assert!(manager.is_sprinting());
        for tick in 1..=2 {
            boundary.begin();
            let admitted = manager.begin_tick();
            assert_eq!(admitted.nanoseconds, 0);
            let generation = admitted.sprint_generation.unwrap();
            assert_eq!(
                manager.account_sprint_tick(generation, Duration::from_nanos(1_000)),
                (tick == 2).then_some(SprintReport {
                    ticks: 2,
                    spent_nanos: 2_000,
                })
            );
            assert_eq!(
                manager.tick_admission.load(Ordering::Acquire) & RUN_MASK,
                RUN_NORMAL | RUN_SPRINT
            );
            boundary.complete();
        }
        assert!(!manager.is_sprinting());
        assert!(!manager.is_frozen());
        let ordinary = manager.begin_tick();
        assert_eq!(ordinary.sprint_generation, None);
        assert_eq!(ordinary.nanoseconds, 50_000_000);
        assert_eq!(
            manager.tick_admission.load(Ordering::Acquire) & RUN_MASK,
            RUN_NORMAL
        );
    }

    #[test]
    fn frozen_iteration_does_not_adopt_a_sprint_requested_after_admission() {
        // Reproduce both observed +1 shapes with the actual manager and completed fence.
        for (base, ticks, expected) in [(80i64, 20i64, 100i64), (39, 24, 63)] {
            let manager = ServerTickRateManager::new(20.0);
            let boundary = TickBoundary::default();
            let mut age = base;
            manager.set_frozen_state(true);
            boundary.begin();
            manager.tick();
            boundary.complete();
            assert_eq!(
                boundary.snapshot(|| manager.is_frozen_idle().then_some(age)),
                Some(base)
            );

            boundary.begin();
            let admitted = manager.begin_tick();
            assert_eq!(admitted.sprint_generation, None);
            assert_eq!(admitted.nanoseconds, 50_000_000);
            // Command-thread mutation between ticker admission and the actual game gate.
            let was_sprinting = std::thread::scope(|scope| {
                scope
                    .spawn(|| manager.request_sprint_state(ticks))
                    .join()
                    .unwrap()
            });
            assert!(!was_sprinting);
            assert!(manager.is_sprinting());
            assert!(!manager.runs_normally());
            assert!(!manager.runs_game_elements());
            assert_eq!(
                boundary.snapshot(|| manager.is_frozen_idle().then_some(age)),
                None
            );
            if manager.runs_game_elements() {
                age += 1;
            }
            boundary.complete();

            for tick in 1..=ticks {
                boundary.begin();
                let admitted = manager.begin_tick();
                let generation = admitted.sprint_generation.unwrap();
                assert_eq!(admitted.nanoseconds, 0);
                assert!(manager.runs_normally());
                assert!(manager.runs_game_elements());
                age += 1;
                let report = manager.account_sprint_tick(generation, Duration::from_nanos(1_000));
                let last = tick == ticks;
                assert_eq!(
                    report,
                    last.then_some(SprintReport {
                        ticks,
                        spent_nanos: ticks * 1_000,
                    })
                );
                // The game-test and tick-end events still belong to this exact iteration.
                assert!(manager.runs_game_elements());
                assert_eq!(
                    boundary.snapshot(|| manager.is_frozen_idle().then_some(age)),
                    None
                );
                boundary.complete();
                assert_eq!(
                    boundary.snapshot(|| manager.is_frozen_idle().then_some(age)),
                    last.then_some(expected)
                );
            }

            boundary.begin();
            let next = manager.begin_tick();
            assert_eq!(next.sprint_generation, None);
            assert!(!manager.runs_game_elements());
            boundary.complete();
            assert_eq!(age, expected);
            assert_eq!(
                boundary.snapshot(|| manager.is_frozen_idle().then_some(age)),
                Some(expected)
            );
        }
    }

    #[test]
    fn completed_idle_observation_refuses_a_control_transition_without_waiting() {
        let manager = ServerTickRateManager::new(20.0);
        let boundary = TickBoundary::default();
        manager.set_frozen_state(true);
        boundary.begin();
        manager.tick();
        boundary.complete();

        let control = manager.control();
        assert_eq!(
            boundary.snapshot(|| manager.is_frozen_idle().then_some(80)),
            None
        );
        drop(control);
        assert_eq!(
            boundary.snapshot(|| manager.is_frozen_idle().then_some(80)),
            Some(80)
        );
    }

    #[test]
    fn ordinary_freeze_and_step_transitions_only_affect_the_next_iteration() {
        let manager = ServerTickRateManager::new(20.0);
        let ordinary = manager.begin_tick();
        assert_eq!(ordinary.sprint_generation, None);
        assert_eq!(ordinary.nanoseconds, 50_000_000);
        assert!(manager.runs_normally());
        assert!(!manager.step_state(1));

        manager.set_frozen_state(true);
        assert!(manager.runs_game_elements());
        manager.tick();
        assert!(!manager.runs_normally());
        assert!(!manager.runs_game_elements());

        assert!(manager.step_state(2));
        assert!(!manager.runs_game_elements());
        manager.tick();
        assert!(manager.runs_normally());
        assert!(manager.is_stepping_forward());
        assert!(manager.stop_step_state());
        assert!(manager.runs_game_elements());
        manager.tick();
        assert!(!manager.runs_game_elements());

        assert!(manager.step_state(1));
        manager.tick();
        assert!(manager.runs_normally());
        assert!(!manager.is_stepping_forward());
        assert!(manager.runs_game_elements());
        manager.tick();
        assert!(!manager.runs_game_elements());

        manager.set_frozen_state(false);
        assert!(!manager.runs_game_elements());
        manager.tick();
        assert!(manager.runs_normally());
        assert!(manager.runs_game_elements());
    }

    #[test]
    fn stopped_or_replaced_sprint_cannot_charge_a_different_generation() {
        let manager = ServerTickRateManager::new(20.0);
        let spent = Duration::from_nanos(1_000);
        manager.set_frozen_state(true);
        assert!(!manager.request_sprint_state(2));
        let stopped = manager.begin_tick().sprint_generation.unwrap();
        assert_eq!(
            manager.stop_sprint_state(),
            Some(SprintReport {
                ticks: 0,
                spent_nanos: 0,
            })
        );
        assert!(manager.is_frozen_idle());
        assert!(manager.runs_game_elements());
        assert_eq!(manager.account_sprint_tick(stopped, spent), None);
        assert_eq!(manager.remaining_sprint_ticks.load(Ordering::Relaxed), 0);

        assert!(!manager.request_sprint_state(2));
        assert_eq!(manager.account_sprint_tick(stopped, spent), None);
        assert_eq!(manager.remaining_sprint_ticks.load(Ordering::Relaxed), 2);
        let replaced = manager.begin_tick().sprint_generation.unwrap();
        assert_ne!(stopped, replaced);
        assert!(manager.request_sprint_state(3));
        // A late old completion must not use, finish or time the replacement.
        assert_eq!(manager.account_sprint_tick(replaced, spent), None);
        assert_eq!(manager.remaining_sprint_ticks.load(Ordering::Relaxed), 3);
        for tick in 1..=3 {
            let generation = manager.begin_tick().sprint_generation.unwrap();
            assert_ne!(generation, replaced);
            assert_eq!(
                manager.account_sprint_tick(generation, spent),
                (tick == 3).then_some(SprintReport {
                    ticks: 3,
                    spent_nanos: 3_000,
                })
            );
        }
        // The replacement began while the previous sprint was unfrozen.
        // Keep the existing per-request freeze restoration semantics.
        assert!(!manager.is_frozen());
        assert!(!manager.is_sprinting());
        assert_eq!(manager.remaining_sprint_ticks.load(Ordering::Relaxed), 0);
        assert!(manager.stop_sprint_state().is_none());
        manager.tick();
        assert!(manager.runs_normally());
    }
}
