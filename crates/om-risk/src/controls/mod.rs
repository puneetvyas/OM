//! Stop controls (`STP-1..6`, `ADR-21`).
//!
//! - `halt`: immediate stop, cancels, and explicit resume.
//! - `flatten`: closing positions, one durable leg per instrument and product.
//! - `recovery`: the single startup entry point for an account.
//!
//! Neither control talks to the broker directly; both go through `AccountExecutor`.

mod flatten;
mod halt;
mod recovery;

pub use flatten::{
    leg_key, FlattenApplyResult, FlattenLegPhase, FlattenLegState, FlattenPricing, FlattenSession,
    FlattenStatus, FlattenSubmitSummary, FlattenTarget, FlattenTerms, PositionSnapshotScope,
};
pub use halt::{
    classify_fsm_auto_halt, holdings_to_risk_summaries, AcceptedDiffs, ConsecutiveRejectTracker,
    HaltController, HaltReason, HaltReport, StopOrderAction, StopOrderOutcome,
};
pub use recovery::{recover_account, AccountRecovery};

use crate::execution::ExecutionError;
use chrono::{DateTime, Utc};
use om_broker::{HoldingSnapshot, PositionEntry};
use om_domain::{Order, TransitionError};
use om_storage::StorageError;
use std::time::Instant;
use thiserror::Error;
use uuid::Uuid;

/// The account as the caller last saw it. Halt uses it to tell a stop that protects a position
/// from an order that adds risk, and Flatten to decide what has to be closed.
#[derive(Debug, Clone, Copy)]
pub struct StopSnapshot<'a> {
    /// A safety net: orders the caller still holds in memory. Used only where the ledger cannot
    /// answer (it is unreadable, fails its audit check, or never saved a broker order ID that the
    /// caller received). Empty if there are none.
    pub last_known: &'a [Order],
    pub positions: &'a [PositionEntry],
    pub holdings: &'a [HoldingSnapshot],
}

/// One moment on the wall clock, for records, and the monotonic clock, for rate limits and
/// freshness. Read both together, after anything slow.
#[derive(Debug, Clone, Copy)]
pub struct StopTime {
    pub utc: DateTime<Utc>,
    pub mono: Instant,
}

/// Save failures met while stopping orders. They never stop a cancel. Halt returns them in its
/// report. Starting a Flatten does not report them yet.
#[derive(Debug, Default)]
struct SaveProblems {
    ledger_errors: Vec<String>,
    anchor_warnings: Vec<String>,
}

#[derive(Debug, Error)]
pub enum StopControlError {
    #[error("explicit operator confirmation is required for {action}")]
    ConfirmationRequired { action: &'static str },
    #[error("non-empty operator_note is required to resume from Halt")]
    MissingOperatorNote,
    #[error("cannot resume trading while ledger audit integrity is failed")]
    LedgerIntegrityFailed,
    #[error("flatten session {flatten_id} is already completed (irreversible)")]
    FlattenAlreadyCompleted { flatten_id: Uuid },
    #[error("bounded limit price missing for flatten leg '{leg_key}'")]
    MissingBoundedLimitPrice { leg_key: String },
    #[error("non-empty operator_note required for BoundedLimit flatten")]
    MissingBoundedLimitNote,
    #[error("flatten session belongs to another account or mode: {0}")]
    WrongExecutor(ExecutionError),
    #[error("execution error: {0}")]
    Execution(#[from] ExecutionError),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("order FSM transition error: {0}")]
    Transition(#[from] TransitionError),
}
