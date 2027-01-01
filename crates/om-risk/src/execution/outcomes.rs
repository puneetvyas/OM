//! Results of broker work, and the helper that records them without ever hiding one.

use super::{anchor_warning, ExecutionError};
use crate::rate_limiter::RateLimitWaitReason;
use chrono::{DateTime, Utc};
use om_domain::{Order, OrderEvent};
use om_storage::Ledger;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Wall time of each dispatch stage in microseconds (`NFR-2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExecutionLatency {
    pub queue_wait_us: u64,
    /// Second Risk Gate pass and persisted-row check.
    pub revalidation_us: u64,
    /// Write-ahead `Submitting` row.
    pub submitting_write_us: u64,
    pub broker_call_us: u64,
    /// Saving the broker's answer.
    pub outcome_write_us: u64,
}

/// Why a queued order was refused at dispatch. The order moves to `Blocked` and is never sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DequeueDropReason {
    QueueTtlExpired {
        elapsed_ms: i64,
        ttl_secs: u64,
    },
    AccountHalted,
    NoLongerRiskReducing,
    StalePrice {
        detail: String,
    },
    MarginSnapshotStale {
        detail: String,
    },
    MarginUtilisationExceeded {
        detail: String,
    },
    /// Any other rule that no longer passes, including limits tightened after approval.
    RiskRejected {
        detail: String,
    },
    /// The saved order is no longer the one that was approved.
    PersistedOrderChanged {
        detail: String,
    },
}

/// One order's result. Every variant about an order carries that order's `internal_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionEvent {
    Acknowledged {
        internal_id: Uuid,
        order: Box<Order>,
        broker_order_id: String,
        latency: ExecutionLatency,
        /// Set if the broker accepted the order but saving that failed. The order is live.
        ledger_error: Option<String>,
        anchor_warnings: Vec<String>,
    },
    Rejected {
        internal_id: Uuid,
        order: Box<Order>,
        plain_reason: String,
        raw_reason: String,
        latency: ExecutionLatency,
        ledger_error: Option<String>,
    },
    /// HTTP 429: the broker did not accept the order.
    RateLimitedNotAccepted {
        internal_id: Uuid,
        order: Box<Order>,
        detail: String,
        latency: ExecutionLatency,
        ledger_error: Option<String>,
    },
    /// The broker may hold the order. Reconcile by tag; never resend.
    AmbiguousUnknown {
        internal_id: Uuid,
        order: Box<Order>,
        detail: String,
        latency: ExecutionLatency,
        ledger_error: Option<String>,
    },
    /// Refused by the checks before sending. The broker never saw it.
    DroppedAtDequeue {
        internal_id: Uuid,
        order: Box<Order>,
        reason: DequeueDropReason,
        ledger_error: Option<String>,
    },
    RateLimitedWaiting {
        wait_reason: RateLimitWaitReason,
        queued_remaining: usize,
    },
}

impl ExecutionEvent {
    pub fn internal_id(&self) -> Option<Uuid> {
        match self {
            Self::Acknowledged { internal_id, .. }
            | Self::Rejected { internal_id, .. }
            | Self::RateLimitedNotAccepted { internal_id, .. }
            | Self::AmbiguousUnknown { internal_id, .. }
            | Self::DroppedAtDequeue { internal_id, .. } => Some(*internal_id),
            Self::RateLimitedWaiting { .. } => None,
        }
    }
}

/// Why a drain stopped early.
#[derive(Debug)]
pub struct DispatchInterruption {
    /// The order being prepared. It was not sent and is still queued with its original deadline.
    pub internal_id: Option<Uuid>,
    pub error: ExecutionError,
}

/// Everything one drain did. An interruption never removes the events that came before it, so
/// callers must process `events` first and then look at `interruption`.
#[derive(Debug, Default)]
#[must_use = "events report orders that may already be live at the broker"]
pub struct DispatchBatch {
    pub events: Vec<ExecutionEvent>,
    pub interruption: Option<DispatchInterruption>,
    /// Orders still queued when the drain stopped.
    pub remaining: usize,
}

/// What is known about a modify after the broker call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaceOutcome {
    Accepted,
    /// The order is certainly still live on its old terms.
    Rejected {
        error: String,
    },
    /// The broker may have applied the change. The order keeps its pending replacement and its
    /// worst-case exposure until `AccountExecutor::reconcile_replace` settles it.
    Ambiguous {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelDispatchResult {
    pub resent: bool,
    pub broker_accepted: bool,
    pub broker_error: Option<String>,
    pub ledger_errors: Vec<String>,
    pub anchor_warnings: Vec<String>,
}

pub(super) struct SavedOutcome {
    pub ledger_error: Option<String>,
    pub anchor_warning: Option<String>,
}

/// Applies and saves a broker answer. Failures are returned as data, because the broker call has
/// already happened and its result must still reach the caller.
pub(super) fn record_outcome(
    ledger: &mut Ledger,
    order: &mut Order,
    event: OrderEvent,
    label: &str,
    detail: &serde_json::Value,
    now_utc: DateTime<Utc>,
) -> SavedOutcome {
    let from = order.state;
    let result = order
        .apply(event, now_utc)
        .map_err(|e| e.to_string())
        .and_then(|_| {
            ledger
                .save_order_transition(order, Some(from), label, &detail.to_string(), now_utc)
                .map_err(|e| e.to_string())
        });
    match result {
        Ok(saved) => SavedOutcome {
            ledger_error: None,
            anchor_warning: anchor_warning(saved),
        },
        Err(e) => SavedOutcome {
            ledger_error: Some(e),
            anchor_warning: None,
        },
    }
}
