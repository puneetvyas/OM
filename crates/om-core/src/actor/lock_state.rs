//! Idle trading lock state (`SEC-2`).
//!
//! Locks new order placement, draft confirmation, and modification after `timeout` of operator
//! inactivity (measured monotonically, immune to wall-clock jumps) or on explicit manual lock.
//! Safety and read operations — Halt, Cancel, Flatten, status, reconciliation, and Unlock —
//! remain available at all times.

use crate::clock::Now;
use chrono::{DateTime, Utc};
use om_domain::TradingMode;
use om_storage::Ledger;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Public diagnostic view of the trading lock surfaced in `risk status` and `doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradingLockStatus {
    pub is_locked: bool,
    pub lock_reason: Option<String>,
    pub locked_utc: Option<DateTime<Utc>>,
    pub idle_lock_timeout_secs: u64,
}

pub(super) struct TradingLockState {
    timeout: Duration,
    last_activity: Instant,
    locked: bool,
    reason: Option<String>,
    locked_utc: Option<DateTime<Utc>>,
}

impl TradingLockState {
    pub(super) fn new(timeout_secs: u64, now_mono: Instant) -> Self {
        Self {
            timeout: Duration::from_secs(timeout_secs.max(1)),
            last_activity: now_mono,
            locked: false,
            reason: None,
            locked_utc: None,
        }
    }

    /// Loads the persisted lock. An unlocked row whose idle window has already elapsed, or a
    /// missing row that cannot be saved, starts locked.
    pub(super) fn restore(
        ledger: &mut Ledger,
        account_id: &str,
        mode: TradingMode,
        timeout_secs: u64,
        now: Now,
    ) -> Result<Self, String> {
        match ledger
            .load_trading_lock_state(account_id, mode)
            .map_err(|e| format!("cannot load trading lock state: {e}"))?
        {
            Some(row) => {
                // Fail closed across restarts: if the persisted row is unlocked but the idle
                // window has already elapsed since its `updated_utc` (or wall clock rolled backwards),
                // start locked even if a prior idle-lock write failed before shutdown.
                let elapsed_secs = (now.utc - row.updated_utc).num_seconds();
                let idle_expired = !row.is_locked
                    && (elapsed_secs < 0 || (elapsed_secs as u64) >= timeout_secs.max(1));
                if idle_expired {
                    Ok(Self::from_persisted(
                        timeout_secs,
                        now.mono,
                        true,
                        Some(format!(
                            "auto-locked on startup: idle timeout ({}s) elapsed since last recorded unlock",
                            timeout_secs
                        )),
                        Some(now.utc),
                    ))
                } else {
                    Ok(Self::from_persisted(
                        timeout_secs,
                        now.mono,
                        row.is_locked,
                        row.reason,
                        row.locked_utc,
                    ))
                }
            }
            None => {
                // Establish a durable initial authorization timestamp BEFORE enabling trading so
                // even if the very first idle-lock write fails before restart, startup enforces the
                // elapsed idle timeout fail-closed.
                match ledger.save_trading_lock_state(
                    account_id,
                    mode,
                    false,
                    None,
                    None,
                    Some("initial_session_authorization"),
                    now.utc,
                ) {
                    Ok(_) => Ok(Self::new(timeout_secs, now.mono)),
                    Err(_) => Ok(Self::from_persisted(
                        timeout_secs,
                        now.mono,
                        true,
                        Some("auto-locked: could not persist initial trading authorization".into()),
                        Some(now.utc),
                    )),
                }
            }
        }
    }

    pub(super) fn from_persisted(
        timeout_secs: u64,
        now_mono: Instant,
        is_locked: bool,
        reason: Option<String>,
        locked_utc: Option<DateTime<Utc>>,
    ) -> Self {
        Self {
            timeout: Duration::from_secs(timeout_secs.max(1)),
            last_activity: now_mono,
            locked: is_locked,
            reason,
            locked_utc,
        }
    }

    pub(super) fn is_locked(&self) -> bool {
        self.locked
    }

    pub(super) fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    pub(super) fn status(&self) -> TradingLockStatus {
        TradingLockStatus {
            is_locked: self.locked,
            lock_reason: self.reason.clone(),
            locked_utc: self.locked_utc,
            idle_lock_timeout_secs: self.timeout.as_secs(),
        }
    }

    /// Checks whether monotonic inactivity has reached `timeout`.
    /// Returns `true` ONLY on the transition from unlocked -> locked (so the caller audits once).
    pub(super) fn check_idle(&mut self, now_mono: Instant, now_utc: DateTime<Utc>) -> bool {
        if self.locked {
            return false;
        }
        if now_mono.saturating_duration_since(self.last_activity) >= self.timeout {
            self.locked = true;
            self.reason = Some(format!(
                "idle timeout reached ({}s without trading activity)",
                self.timeout.as_secs()
            ));
            self.locked_utc = Some(now_utc);
            return true;
        }
        false
    }

    /// Locks trading immediately at operator request.
    pub(super) fn lock_manual(&mut self, note: Option<String>, now_utc: DateTime<Utc>) {
        self.locked = true;
        self.reason = Some(
            note.filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| "manual operator lock".into()),
        );
        self.locked_utc = Some(now_utc);
    }

    /// Unlocks trading and refreshes the idle timer.
    pub(super) fn unlock(&mut self, now_mono: Instant) {
        self.locked = false;
        self.reason = None;
        self.locked_utc = None;
        self.last_activity = now_mono;
    }

    /// Records active operator trading interaction while unlocked.
    pub(super) fn touch(&mut self, now_mono: Instant) {
        if !self.locked {
            self.last_activity = now_mono;
        }
    }
}
