//! The two clocks, read together.

use chrono::{DateTime, Utc};
use om_risk::StopTime;
use std::sync::Arc;
use std::time::Instant;

/// Injectable UTC wall clock for deterministic multi-day soak and rollover tests.
pub type WallClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// One moment on the wall clock (for records and exchange rules) and the monotonic clock (for
/// elapsed time). Take a new one after anything slow, such as a broker read: freshness judged
/// against an old reading makes stale prices look fresh.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Now {
    pub(crate) utc: DateTime<Utc>,
    pub(crate) mono: Instant,
}

impl Now {
    pub(crate) fn read_with(clock: Option<&WallClock>) -> Self {
        Self {
            utc: clock.map_or_else(Utc::now, |f| f()),
            mono: Instant::now(),
        }
    }
}

impl From<Now> for StopTime {
    fn from(now: Now) -> Self {
        Self {
            utc: now.utc,
            mono: now.mono,
        }
    }
}
