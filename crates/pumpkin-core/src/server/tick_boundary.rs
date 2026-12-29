//! Read-only snapshots between complete dedicated server ticker iterations.
//!
//! One ticker writer marks the whole iteration, including blocking tick-end
//! handlers. A reader never waits for the ticker or interrupts simulation.

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
pub(super) struct TickBoundary(AtomicU64);

impl TickBoundary {
    pub(super) fn begin(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn complete(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) fn snapshot<T>(&self, read: impl FnOnce() -> Option<T>) -> Option<T> {
        let before = self.0.load(Ordering::SeqCst);
        // Zero has never published a completed iteration; odd means in progress.
        if before == 0 || before & 1 != 0 {
            return None;
        }
        let value = read()?;
        // A full intervening iteration is also a conflict, even if the actual
        // game clock did not move while frozen.
        (self.0.load(Ordering::SeqCst) == before).then_some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::TickBoundary;

    #[test]
    fn no_receipt_exists_until_the_whole_iteration_is_complete() {
        let boundary = TickBoundary::default();
        assert_eq!(boundary.snapshot(|| Some(7)), None);
        boundary.begin();
        assert_eq!(boundary.snapshot(|| Some(8)), None);
        boundary.complete();
        assert_eq!(boundary.snapshot(|| Some(8)), Some(8));
        assert_eq!(boundary.snapshot(|| None::<i64>), None);
    }

    #[test]
    fn a_concurrent_iteration_invalidates_the_whole_observation() {
        let boundary = TickBoundary::default();
        boundary.begin();
        boundary.complete();
        assert_eq!(
            boundary.snapshot(|| {
                boundary.begin();
                Some(9)
            }),
            None
        );
        boundary.complete();
        assert_eq!(
            boundary.snapshot(|| {
                boundary.begin();
                boundary.complete();
                Some(9)
            }),
            None
        );
        assert_eq!(boundary.snapshot(|| Some(9)), Some(9));
    }

    #[test]
    fn another_thread_completing_a_tick_cannot_pass_a_stale_snapshot() {
        use std::{sync::mpsc, thread, time::Duration};

        let boundary = TickBoundary::default();
        boundary.begin();
        boundary.complete();
        let (begin, started) = mpsc::sync_channel(1);
        let (finished, end) = mpsc::sync_channel(1);
        thread::scope(|scope| {
            let other = &boundary;
            let worker = scope.spawn(move || {
                started.recv_timeout(Duration::from_secs(5)).unwrap();
                other.begin();
                other.complete();
                finished.send(()).unwrap();
            });
            assert_eq!(
                boundary.snapshot(|| {
                    begin.send(()).unwrap();
                    end.recv_timeout(Duration::from_secs(5)).unwrap();
                    Some(10)
                }),
                None
            );
            worker.join().unwrap();
        });
        assert_eq!(boundary.snapshot(|| Some(10)), Some(10));
    }
}
