//! The two clocks, read together.

use chrono::{DateTime, Utc};
use std::time::Instant;

/// One moment on the wall clock (for records and exchange rules) and the monotonic clock (for
/// elapsed time). Take a new one after anything slow, such as a broker read: freshness judged
/// against an old reading makes stale prices look fresh.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Now {
    pub(crate) utc: DateTime<Utc>,
    pub(crate) mono: Instant,
}

impl Now {
    pub(crate) fn read() -> Self {
        Self {
            utc: Utc::now(),
            mono: Instant::now(),
        }
    }
}
