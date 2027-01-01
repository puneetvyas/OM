//! When to repeat background work, and how to slow down when it fails.

use std::time::{Duration, Instant};

const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Doubling delay between attempts after failures, starting at one second.
#[derive(Debug, Default)]
struct Backoff {
    failures: u32,
}

impl Backoff {
    fn after_failure(&mut self) -> Duration {
        let delay = Duration::from_secs(1 << self.failures.min(5)).min(MAX_BACKOFF);
        self.failures += 1;
        delay
    }

    fn reset(&mut self) {
        self.failures = 0;
    }
}

/// When to reconcile: at once for each new feed connection, otherwise periodically.
#[derive(Debug)]
pub(super) struct ReconcileSchedule {
    interval: Duration,
    attempted_epoch: u64,
    next_due: Instant,
    backoff: Backoff,
}

impl ReconcileSchedule {
    pub(super) fn new(interval: Duration, now: Instant) -> Self {
        Self {
            interval,
            attempted_epoch: 0,
            next_due: now,
            backoff: Backoff::default(),
        }
    }

    pub(super) fn is_due(&self, connection_epoch: u64, now: Instant) -> bool {
        connection_epoch != self.attempted_epoch || now >= self.next_due
    }

    /// Call before the attempt, so a connection made during it triggers another one.
    pub(super) fn attempting(&mut self, connection_epoch: u64) {
        self.attempted_epoch = connection_epoch;
    }

    pub(super) fn succeeded(&mut self, now: Instant) {
        self.backoff.reset();
        self.next_due = now + self.interval;
    }

    pub(super) fn failed(&mut self, now: Instant) {
        self.next_due = now + self.backoff.after_failure().min(self.interval);
    }

    /// The attempt gave way to a Halt. That says nothing about the broker, so no backoff.
    pub(super) fn interrupted(&mut self, now: Instant) {
        self.next_due = now + Duration::from_secs(1);
    }
}

/// When to repeat work that follows from broker news.
#[derive(Debug)]
pub(super) struct FollowUp {
    /// Something happened since the last successful run.
    pending: bool,
    not_before: Instant,
    last_run: Instant,
    backoff: Backoff,
}

impl FollowUp {
    /// Shortest gap between runs, so a burst of fills costs a few broker reads, not one each.
    const MIN_GAP: Duration = Duration::from_millis(250);

    pub(super) fn new(now: Instant) -> Self {
        Self {
            pending: false,
            not_before: now,
            last_run: now,
            backoff: Backoff::default(),
        }
    }

    pub(super) fn request(&mut self) {
        self.pending = true;
    }

    /// Due if requested and not held back.
    pub(super) fn is_due(&self, now: Instant) -> bool {
        self.pending && now >= self.not_before
    }

    /// As [`Self::is_due`], and also due once `gap` has passed without news.
    pub(super) fn is_due_within(&self, gap: Duration, now: Instant) -> bool {
        self.is_due(now) || (now >= self.not_before && now.duration_since(self.last_run) >= gap)
    }

    pub(super) fn succeeded(&mut self, now: Instant) {
        self.pending = false;
        self.last_run = now;
        self.not_before = now + Self::MIN_GAP;
        self.backoff.reset();
    }

    pub(super) fn failed(&mut self, now: Instant) {
        self.pending = true;
        self.not_before = now + self.backoff.after_failure();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_reconciliations_slow_down_and_a_new_connection_does_not_wait() {
        let start = Instant::now();
        let mut schedule = ReconcileSchedule::new(Duration::from_secs(60), start);
        let mut delays = Vec::new();
        let mut now = start;
        for _ in 0..7 {
            schedule.attempting(1);
            schedule.failed(now);
            delays.push((schedule.next_due - now).as_secs());
            assert!(!schedule.is_due(1, now));
            now = schedule.next_due;
            assert!(schedule.is_due(1, now));
        }
        assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30]);

        schedule.succeeded(now);
        assert!(!schedule.is_due(1, now + Duration::from_secs(59)));
        assert!(schedule.is_due(2, now));
    }

    #[test]
    fn a_failed_follow_up_is_retried_later_and_not_forgotten() {
        let now = Instant::now();
        let mut work = FollowUp::new(now);
        assert!(!work.is_due(now));
        work.request();
        assert!(work.is_due(now));
        work.failed(now);
        assert!(!work.is_due_within(Duration::ZERO, now + Duration::from_millis(900)));
        assert!(work.is_due(now + Duration::from_secs(1)));
    }
}
