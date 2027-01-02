//! Risk Gate, account-owned execution, stop controls and the offline Paper Engine.
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `gate` | Pure, fail-closed rules (`RSK-1..11`) |
//! | `execution` | The only path from an approved intent to a broker call |
//! | `rate_limiter` | Exit-first queue and broker rate budget (crate-private) |
//! | `controls` | Halt, Flatten and startup recovery (`STP-1..6`) |
//! | `paper` | Simulated broker behind the same `BrokerAdapter` trait |
//!
//! Other crates can request execution but cannot hold an approval, touch the queue or reach the
//! broker through this crate. See `docs/EXECUTION-INVARIANTS.md`.

pub mod controls;
pub mod execution;
pub mod gate;
pub mod paper;
mod rate_limiter;

pub use controls::{
    classify_fsm_auto_halt, holdings_to_risk_summaries, leg_key, recover_account, AcceptedDiffs,
    AccountRecovery, ConsecutiveRejectTracker, FlattenApplyResult, FlattenLegPhase,
    FlattenLegState, FlattenPricing, FlattenSession, FlattenStatus, FlattenSubmitSummary,
    FlattenTarget, FlattenTerms, HaltController, HaltReason, HaltReport, PositionSnapshotScope,
    StopControlError, StopOrderAction, StopOrderOutcome, StopSnapshot, StopTime,
};
pub use execution::{
    AccountExecutionContext, AccountExecutor, AdmissionMismatch, CancelDispatchResult,
    CancelOrderCommand, DequeueDropReason, DispatchBatch, DispatchInterruption, DraftPreview,
    ExecutionCommand, ExecutionError, ExecutionEvent, ExecutionLatency, ExecutionStateProvider,
    InstrumentMeta, OrderRecovery, ReplaceOrderCommand, ReplaceOutcome, ReplaceReconciliation,
    SubmissionReceipt, REPLACE_SETTLE_SECS,
};
pub use gate::{
    compute_strictly_risk_reducing, is_product_valid_for_exchange, HoldingPositionSummary,
    PendingRiskUpdate, RecentOrderSignature, RiskAction, RiskConfigManager, RiskDecisionOutcome,
    RiskEvaluationRequest, RiskEvaluationResult, RiskGate, RiskMarketSnapshot, RiskOverrides,
    RiskPortfolioSnapshot, RuleId, RuleOutcome, RuleStatus, SymbolPositionSummary,
    WorkingOrderSummary,
};
pub use paper::{
    IndianChargeBreakdown, IndianChargeSchedule, PaperBrokerAdapter, PaperEngineConfig,
    PaperExecutionEvent, PaperFault, PaperFillEvent, PaperStateSnapshot,
};
pub use rate_limiter::{QueueStats, RateLimitError, RateLimitWaitReason};
