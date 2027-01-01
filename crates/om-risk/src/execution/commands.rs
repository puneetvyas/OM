//! Commands callers may submit and the receipt each one returns.

use super::outcomes::{CancelDispatchResult, ReplaceOutcome};
use crate::gate::{RiskEvaluationRequest, RiskEvaluationResult, RiskOverrides};
use chrono::{DateTime, Utc};
use om_domain::{MarketProtection, Money, Order, OrderType, Price, Validity};
use uuid::Uuid;

/// Changes a live order in place. The executor loads the current order from the ledger; callers
/// name it by ID and cannot supply their own copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceOrderCommand {
    pub internal_id: Uuid,
    pub underlying: String,
    pub is_option: bool,
    pub contract_multiplier: rust_decimal::Decimal,
    pub new_order_type: OrderType,
    pub new_validity: Validity,
    pub new_quantity: u64,
    pub new_price: Option<Price>,
    pub new_trigger_price: Option<Price>,
    pub new_market_protection: Option<MarketProtection>,
    pub estimated_new_margin: Option<Money>,
    pub existing_reserved_exposure: Money,
    pub existing_reserved_margin: Money,
    pub overrides: RiskOverrides,
    pub now_utc: DateTime<Utc>,
}

/// Cancels an order by ID: withdraws it if unsent, otherwise asks the broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelOrderCommand {
    pub internal_id: Uuid,
    pub reason: String,
    pub now_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionCommand {
    /// A new order. Must carry `RiskAction::NewOrder`.
    Place(Box<RiskEvaluationRequest>),
    /// Confirms a saved warning `Draft`. The order terms come from the stored decision, so the
    /// operator confirms exactly what was shown.
    ConfirmWarningDraft {
        internal_id: Uuid,
        overrides: RiskOverrides,
        now_utc: DateTime<Utc>,
    },
    Replace(Box<ReplaceOrderCommand>),
    Cancel(CancelOrderCommand),
}

/// Result of [`super::AccountExecutor::submit`] for the submitted command only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmissionReceipt {
    /// Approved, saved as `RiskCheck` and queued. Not yet sent.
    Queued {
        internal_id: Uuid,
        order: Box<Order>,
        evaluation: RiskEvaluationResult,
        admission_write_us: u64,
        anchor_warning: Option<String>,
    },
    RiskBlocked {
        internal_id: Uuid,
        order: Box<Order>,
        evaluation: RiskEvaluationResult,
        anchor_warning: Option<String>,
    },
    /// Needs operator confirmation. A new order is saved as `Draft`; confirm it with
    /// [`ExecutionCommand::ConfirmWarningDraft`].
    WarnRequiresConfirm {
        internal_id: Uuid,
        order: Box<Order>,
        evaluation: RiskEvaluationResult,
        anchor_warning: Option<String>,
    },
    ReplaceCompleted {
        internal_id: Uuid,
        order: Box<Order>,
        evaluation: RiskEvaluationResult,
        outcome: ReplaceOutcome,
        /// Set if the broker answered but the answer could not be saved.
        ledger_error: Option<String>,
    },
    CancelCompleted {
        internal_id: Uuid,
        order: Box<Order>,
        result: CancelDispatchResult,
    },
    /// The order had not been sent, so it was withdrawn without a broker call.
    Withdrawn {
        internal_id: Uuid,
        order: Box<Order>,
    },
}
