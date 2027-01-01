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
    FlattenStatus, FlattenSubmitSummary, FlattenTarget, PositionSnapshotScope,
};
pub use halt::{
    classify_fsm_auto_halt, holdings_to_risk_summaries, ConsecutiveRejectTracker, HaltController,
    HaltReason, HaltReport, StopOrderAction, StopOrderOutcome,
};
pub use recovery::{recover_account, AccountRecovery};

use crate::execution::ExecutionError;
use om_domain::TransitionError;
use om_storage::StorageError;
use thiserror::Error;
use uuid::Uuid;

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
