//! Time that keeps moving while the executor works.

use chrono::{DateTime, Duration, Utc};
use std::time::Instant;

/// Advances the caller's start time by real elapsed time, so a slow read, save or broker call ages
/// every later deadline, price, margin and rate window.
pub(super) struct RunningClock {
    start_utc: DateTime<Utc>,
    start_mono: Instant,
    started: Instant,
}

impl RunningClock {
    pub fn new(start_utc: DateTime<Utc>, start_mono: Instant) -> Self {
        Self {
            start_utc,
            start_mono,
            started: Instant::now(),
        }
    }

    pub fn now(&self) -> (DateTime<Utc>, Instant) {
        let elapsed = self.started.elapsed();
        (
            self.start_utc + Duration::from_std(elapsed).unwrap_or_else(|_| Duration::zero()),
            self.start_mono + elapsed,
        )
    }
}
