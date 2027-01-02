//! Account-owned execution pipeline (`ADR-20`, `docs/EXECUTION-INVARIANTS.md`).
//!
//! [`AccountExecutor`] is the only component that turns an approved intent into a broker call.
//! One executor exists per `(account, mode)` and owns both the broker handle and the queue.
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `commands` | What callers may ask for, and the receipt for that one request |
//! | `admission` | Risk Gate, durable `RiskCheck` row, then queue |
//! | `admitted` | The immutable approval and order pair held in the queue |
//! | `revalidation` | Whether an approved order may still be sent; shared by dispatch and recovery |
//! | `clock` | Real elapsed time during a drain, recovery or broker call |
//! | `dispatch` | Queue, `Submitting` row, broker, recorded outcome |
//! | `modification` | One set of requested modify terms and its conversions |
//! | `mutations` | Modify and cancel of live orders, and lost modify replies |
//! | `outcomes` | Correlated results, including partial success |
//! | `recovery` | Rebuilding work after a restart |
//!
//! `submit` never sends a placement and `dispatch_ready` never admits one.
//!
//! The queue and the approval are not reachable from other crates:
//!
//! ```compile_fail
//! fn bypass(executor: &mut om_risk::AccountExecutor<'_>) {
//!     executor.queue.purge_entries();
//! }
//! ```
//!
//! ```compile_fail
//! use om_risk::rate_limiter::RateLimitQueue;
//! ```

mod admission;
mod admitted;
mod clock;
mod commands;
mod dispatch;
mod modification;
mod mutations;
mod outcomes;
mod recovery;
mod revalidation;

pub use admission::DraftPreview;
pub use admitted::AdmissionMismatch;
pub(crate) use admitted::AdmittedOrder;
pub use commands::{CancelOrderCommand, ExecutionCommand, ReplaceOrderCommand, SubmissionReceipt};
pub(crate) use mutations::CancelSave;
pub use mutations::{ReplaceReconciliation, REPLACE_SETTLE_SECS};
pub use outcomes::{
    CancelDispatchResult, DequeueDropReason, DispatchBatch, DispatchInterruption, ExecutionEvent,
    ExecutionLatency, ReplaceOutcome,
};
pub use recovery::OrderRecovery;

use self::clock::RunningClock;
use crate::gate::{RiskAction, RiskEvaluationRequest, RiskMarketSnapshot, RiskPortfolioSnapshot};
use crate::rate_limiter::{QueueStats, RateLimitError, RateLimitQueue, RateLimitWaitReason};
use chrono::{DateTime, Utc};
use om_broker::{BrokerAdapter, BrokerAdapterKind};
use om_domain::{Exchange, OmConfig, Order, OrderEvent, OrderState, TradingMode, TransitionError};
use om_storage::{Ledger, StorageError, WriteOutcome};
use std::time::Instant;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum ExecutionError {
    #[error("mode/adapter mismatch: trading mode {mode:?} cannot bind to adapter kind {adapter_kind:?} (session mode {session_mode:?})")]
    ModeAdapterMismatch {
        mode: TradingMode,
        adapter_kind: BrokerAdapterKind,
        session_mode: TradingMode,
    },
    #[error("account mismatch: context is bound to '{expected}' ({expected_mode:?}), got '{actual}' ({actual_mode:?})")]
    AccountMismatch {
        expected: String,
        expected_mode: TradingMode,
        actual: String,
        actual_mode: TradingMode,
    },
    #[error("invalid execution command: {0}")]
    InvalidCommand(String),
    #[error("order {0} does not exist in the ledger")]
    OrderNotFound(Uuid),
    #[error("draft order {internal_id} not found or not in Draft state (state={state:?})")]
    DraftNotConfirmable {
        internal_id: Uuid,
        state: Option<OrderState>,
    },
    /// Only cancels, Halt and reconciliation work before recovery.
    #[error("startup recovery has not completed for this executor; call recover_account first")]
    RecoveryRequired,
    /// Nothing was recorded or sent. The caller may retry once capacity frees up.
    #[error("no broker rate capacity for this modification ({wait_reason:?}); nothing was sent")]
    RateCapacityExhausted { wait_reason: RateLimitWaitReason },
    #[error("rate limit queue error: {0}")]
    RateLimit(#[from] RateLimitError),
    #[error(transparent)]
    AdmissionMismatch(#[from] AdmissionMismatch),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("order FSM transition error: {0}")]
    Transition(#[from] TransitionError),
}

/// Authoritative instrument metadata supplied by the core daemon's daily instrument master
/// (`G-5.3`), eliminating symbol-suffix option guessing and fixed `contract_multiplier = 1`
/// for F&O, CDS, and MCX contracts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstrumentMeta {
    pub underlying: String,
    pub is_option: bool,
    pub contract_multiplier: rust_decimal::Decimal,
    pub tick_size: rust_decimal::Decimal,
}

/// Live portfolio and market state, read by the executor at admission and again before sending.
///
/// Contract: `portfolio_snapshot` must include every order from `RiskCheck` onwards in
/// `working_orders`. The gate relies on it to stop two exits from together reversing a position.
pub trait ExecutionStateProvider {
    fn portfolio_snapshot(&self, now_utc: DateTime<Utc>) -> RiskPortfolioSnapshot;
    fn market_snapshot(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> RiskMarketSnapshot;

    /// Returns authoritative contract metadata (underlying, option flag, multiplier, tick size)
    /// when known from the instrument master (`G-5.3`).
    fn instrument_meta(&self, _exchange: Exchange, _tradingsymbol: &str) -> Option<InstrumentMeta> {
        None
    }
}

/// Validated binding between an account, its `TradingMode` and a compatible broker adapter.
/// The adapter is readable only inside this crate.
pub struct AccountExecutionContext<'a> {
    account_id: String,
    mode: TradingMode,
    adapter: &'a dyn BrokerAdapter,
}

impl<'a> AccountExecutionContext<'a> {
    pub fn new(
        account_id: impl Into<String>,
        mode: TradingMode,
        adapter: &'a dyn BrokerAdapter,
        now_utc: DateTime<Utc>,
    ) -> Result<Self, ExecutionError> {
        let account_id = account_id.into();
        let kind = adapter.kind();
        let session = adapter.session_info(now_utc);

        if kind.trading_mode() != mode || session.mode != mode {
            return Err(ExecutionError::ModeAdapterMismatch {
                mode,
                adapter_kind: kind,
                session_mode: session.mode,
            });
        }
        if !session.account_id.is_empty() && session.account_id != account_id {
            return Err(ExecutionError::AccountMismatch {
                expected: account_id,
                expected_mode: mode,
                actual: session.account_id,
                actual_mode: session.mode,
            });
        }

        Ok(Self {
            account_id,
            mode,
            adapter,
        })
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn mode(&self) -> TradingMode {
        self.mode
    }

    fn adapter(&self) -> &'a dyn BrokerAdapter {
        self.adapter
    }

    pub(crate) fn verify_scope(
        &self,
        account_id: &str,
        mode: TradingMode,
    ) -> Result<(), ExecutionError> {
        if account_id == self.account_id && mode == self.mode {
            return Ok(());
        }
        Err(ExecutionError::AccountMismatch {
            expected: self.account_id.clone(),
            expected_mode: self.mode,
            actual: account_id.to_string(),
            actual_mode: mode,
        })
    }
}

/// Single execution owner for one account and mode.
///
/// A new executor refuses placements, modifies and dispatch until [`crate::recover_account`] has
/// succeeded, and again if a later recovery fails. It can always cancel and Halt, so an unreadable ledger cannot disable the controls
/// that remove risk.
pub struct AccountExecutor<'a> {
    ctx: AccountExecutionContext<'a>,
    queue: RateLimitQueue,
    recovered: bool,
}

impl<'a> AccountExecutor<'a> {
    pub fn new(
        ctx: AccountExecutionContext<'a>,
        config: &OmConfig,
    ) -> Result<Self, ExecutionError> {
        Ok(Self {
            ctx,
            queue: RateLimitQueue::from_config(config)?,
            recovered: false,
        })
    }

    pub fn account_id(&self) -> &str {
        self.ctx.account_id()
    }

    pub fn mode(&self) -> TradingMode {
        self.ctx.mode()
    }

    pub fn is_recovered(&self) -> bool {
        self.recovered
    }

    pub(crate) fn context(&self) -> &AccountExecutionContext<'a> {
        &self.ctx
    }

    /// Read-only queue depth and free capacity.
    pub fn queue_stats(&self, now_mono: Instant) -> QueueStats {
        self.queue.stats(now_mono)
    }

    /// Whether this executor still holds `internal_id` as an unsent, dispatchable order.
    pub fn is_queued(&self, internal_id: Uuid) -> bool {
        self.queue.contains(internal_id)
    }

    /// Handles one command and returns the receipt for that command only.
    pub fn submit(
        &mut self,
        ledger: &mut Ledger,
        cmd: ExecutionCommand,
        state_provider: &dyn ExecutionStateProvider,
        config: &OmConfig,
        now_mono: Instant,
    ) -> Result<SubmissionReceipt, ExecutionError> {
        self.queue.sync_limits(config)?;
        if !matches!(cmd, ExecutionCommand::Cancel(_)) {
            self.ensure_recovered()?;
        }
        match cmd {
            ExecutionCommand::Place(req) => {
                if !matches!(req.action, RiskAction::NewOrder) {
                    return Err(ExecutionError::InvalidCommand(
                        "ExecutionCommand::Place requires RiskAction::NewOrder; use ExecutionCommand::Replace for modifications"
                            .into(),
                    ));
                }
                self.submit_place(ledger, *req, state_provider, config, now_mono)
            }
            ExecutionCommand::ConfirmWarningDraft {
                internal_id,
                overrides,
                now_utc,
            } => self.submit_confirm_draft(
                ledger,
                internal_id,
                overrides,
                now_utc,
                state_provider,
                config,
                now_mono,
            ),
            ExecutionCommand::Replace(cmd) => {
                self.submit_replace(ledger, *cmd, state_provider, config, now_mono)
            }
            ExecutionCommand::Cancel(cmd) => self.submit_cancel(ledger, cmd, now_mono),
        }
    }

    /// Only `recover_account` may call this, because only it knows that every step succeeded.
    pub(crate) fn set_recovered(&mut self, recovered: bool) {
        self.recovered = recovered;
    }

    pub(crate) fn ensure_recovered(&self) -> Result<(), ExecutionError> {
        if self.recovered {
            Ok(())
        } else {
            Err(ExecutionError::RecoveryRequired)
        }
    }

    /// Removes queued entries on Halt (`STP-1`), giving up the right to dispatch them.
    pub(crate) fn purge_entries_on_halt(&mut self) -> Vec<Order> {
        self.queue
            .purge_entries()
            .into_iter()
            .map(AdmittedOrder::into_order)
            .collect()
    }

    /// Withdraws all still-queued entry orders when trading locks (`SEC-2`), closing each unsent
    /// `RiskCheck` row as `Blocked` while leaving exit/flatten/cancel work untouched.
    pub fn withdraw_queued_entries_on_lock(
        &mut self,
        ledger: &mut Ledger,
        reason: &str,
        now_utc: DateTime<Utc>,
    ) -> Vec<Order> {
        let purged = self.purge_entries_on_halt();
        let mut closed = Vec::with_capacity(purged.len());
        for order in purged {
            if let Ok(Some(saved)) = close_unsent_row(
                ledger,
                order.internal_id,
                "TradingLockWithdraw",
                reason,
                now_utc,
            ) {
                closed.push(saved);
            }
        }
        closed
    }

    /// Removes one order from the queue only. The caller must close its ledger row.
    pub(crate) fn forget_queued(&mut self, internal_id: Uuid) {
        self.queue.withdraw(internal_id);
    }

    /// Withdraws an order that has not been sent: removes it from the queue first, then closes its
    /// row. Returns the ledger row, unchanged if the order had already moved past `RiskCheck`.
    pub(crate) fn withdraw_unsent(
        &mut self,
        ledger: &mut Ledger,
        internal_id: Uuid,
        label: &str,
        reason: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<Option<Order>, ExecutionError> {
        self.queue.withdraw(internal_id);
        close_unsent_row(ledger, internal_id, label, reason, now_utc)
    }

    /// Counts a placement, modify or cancel whose broker call has just returned.
    ///
    /// Halt, Flatten and reconciliation make several slow calls after one clock reading, so
    /// `clock` can be behind the real time. The later of the two never frees the slot too early.
    fn count_broker_call(&mut self, clock: &RunningClock) {
        let (_, caller_mono) = clock.now();
        self.queue.record_mutation(caller_mono.max(Instant::now()));
    }

    fn load_scoped_order(
        &self,
        ledger: &Ledger,
        internal_id: Uuid,
    ) -> Result<Order, ExecutionError> {
        let order = ledger
            .find_by_internal_id(internal_id)?
            .ok_or(ExecutionError::OrderNotFound(internal_id))?;
        self.ctx.verify_scope(&order.account_id, order.mode)?;
        Ok(order)
    }
}

/// Closes a row that is still `Draft` or `RiskCheck`, working from the ledger's own copy.
/// The write-ahead `Submitting` row proves that orders in these states never reached the broker.
fn close_unsent_row(
    ledger: &mut Ledger,
    internal_id: Uuid,
    label: &str,
    reason: &str,
    now_utc: DateTime<Utc>,
) -> Result<Option<Order>, ExecutionError> {
    let Some(mut order) = ledger.find_by_internal_id(internal_id)? else {
        return Ok(None);
    };
    let from = order.state;
    let event = match from {
        OrderState::Draft => OrderEvent::DiscardDraft,
        OrderState::RiskCheck => OrderEvent::RiskBlocked {
            reason: reason.to_string(),
        },
        _ => return Ok(Some(order)),
    };
    order.apply(event, now_utc)?;
    let detail = serde_json::json!({ "reason": reason }).to_string();
    ledger.save_order_transition(&mut order, Some(from), label, &detail, now_utc)?;
    Ok(Some(order))
}

fn anchor_warning(outcome: WriteOutcome) -> Option<String> {
    match outcome {
        WriteOutcome::Committed => None,
        WriteOutcome::CommittedAnchorPending { anchor_error } => Some(anchor_error),
    }
}

fn verify_request_scope(
    ctx: &AccountExecutionContext<'_>,
    req: &RiskEvaluationRequest,
) -> Result<(), ExecutionError> {
    ctx.verify_scope(&req.account_id, req.mode)
}
