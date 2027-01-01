//! The one decision on whether an approved order may still be sent.
//!
//! Dispatch and restart recovery both use [`check_eligible`], so they cannot come to different
//! answers. An order must satisfy the constraints fixed when it was approved and also pass today's
//! Risk Gate; neither replaces the other.

use super::clock::RunningClock;
use super::{AdmittedOrder, DequeueDropReason, ExecutionStateProvider};
use crate::gate::{
    build_decision_record, RiskDecisionOutcome, RiskEvaluationRequest, RiskEvaluationResult,
    RiskGate, RiskMarketSnapshot, RiskPortfolioSnapshot, RuleId, RuleStatus,
};
use chrono::{DateTime, Utc};
use om_domain::OmConfig;
use om_storage::{Ledger, RiskDecisionRecord, StorageError};
use std::time::Instant;
use uuid::Uuid;

/// The evaluation that found an order still eligible.
pub(super) struct Recheck {
    request: RiskEvaluationRequest,
    portfolio: RiskPortfolioSnapshot,
    market: RiskMarketSnapshot,
    result: RiskEvaluationResult,
}

impl Recheck {
    /// An audit record of this check. It does not restate or replace the admission constraints.
    pub fn decision_record(&self) -> Result<RiskDecisionRecord, StorageError> {
        build_decision_record(
            &self.request,
            &self.portfolio,
            &self.market,
            &self.result,
            None,
        )
    }
}

/// Checks the original constraints and the whole Risk Gate on current configuration, portfolio,
/// market and ledger state.
///
/// The deadline is checked again afterwards, because reading that state can itself be slow.
pub(super) fn check_eligible(
    ledger: &Ledger,
    admitted: &AdmittedOrder,
    state_provider: &dyn ExecutionStateProvider,
    config: &OmConfig,
    clock: &RunningClock,
) -> Result<Recheck, DequeueDropReason> {
    let within_deadline = || {
        let (now_utc, now_mono) = clock.now();
        admitted.check_deadline(config.risk.queue_ttl_secs, now_utc, now_mono)
    };
    within_deadline()?;
    let (now_utc, now_mono) = clock.now();
    let recheck = reevaluate(ledger, admitted, state_provider, config, now_utc, now_mono)?;
    within_deadline()?;
    Ok(recheck)
}

/// Re-evaluating replaces any policy or portfolio version number: whatever changed since approval,
/// an order that would not be admitted now is not sent.
fn reevaluate(
    ledger: &Ledger,
    admitted: &AdmittedOrder,
    state_provider: &dyn ExecutionStateProvider,
    config: &OmConfig,
    now_utc: DateTime<Utc>,
    now_mono: Instant,
) -> Result<Recheck, DequeueDropReason> {
    let changed = |detail: String| DequeueDropReason::PersistedOrderChanged { detail };
    let persisted = ledger
        .find_by_internal_id(admitted.internal_id())
        .map_err(|e| changed(format!("ledger row unreadable: {e}")))?
        .ok_or_else(|| changed("ledger row missing".into()))?;
    admitted.verify_persisted(&persisted).map_err(changed)?;

    let constraints = admitted.approved().constraints();
    let mut request = admitted.approved().request().clone();
    request.now_utc = now_utc;
    let mut portfolio = state_provider.portfolio_snapshot(now_utc);
    portfolio.is_halted |= ledger.is_integrity_failed()
        || ledger
            .is_account_halted(&request.account_id)
            .unwrap_or(true);
    exclude_own_effects(
        &mut portfolio,
        request.internal_id,
        constraints.approved_utc,
    );
    let market =
        state_provider.market_snapshot(request.exchange, &request.tradingsymbol, now_utc, now_mono);

    let result = RiskGate::evaluate(&request, &portfolio, &market, config);
    if constraints.must_reduce_risk && !result.is_strictly_risk_reducing {
        return Err(DequeueDropReason::NoLongerRiskReducing);
    }
    if result.outcome != RiskDecisionOutcome::Pass {
        return Err(drop_reason(&result));
    }
    Ok(Recheck {
        request,
        portfolio,
        market,
        result,
    })
}

/// Removes the effect an admitted order has on its own second evaluation.
///
/// - `RSK-9`: once the order is listed as working it has also been counted for the day.
/// - `RSK-7`: an order placed later was already compared with this one when it was admitted, so it
///   must not now make this one look like the duplicate. The gate itself skips the order's own ID.
fn exclude_own_effects(
    portfolio: &mut RiskPortfolioSnapshot,
    internal_id: Uuid,
    approved_utc: DateTime<Utc>,
) {
    let counted = portfolio
        .working_orders
        .iter()
        .any(|w| w.internal_id == internal_id);
    if counted {
        portfolio.orders_today_count = portfolio.orders_today_count.saturating_sub(1);
    }
    portfolio
        .recent_orders
        .retain(|r| r.submitted_utc < approved_utc);
}

fn drop_reason(result: &RiskEvaluationResult) -> DequeueDropReason {
    let detail = result.summary_reason();
    let failed = |id: RuleId| {
        matches!(
            result.rule_status(id),
            Some(RuleStatus::Block | RuleStatus::WarnRequiresConfirm)
        )
    };
    if failed(RuleId::HaltState) {
        DequeueDropReason::AccountHalted
    } else if failed(RuleId::Rsk10) {
        DequeueDropReason::StalePrice { detail }
    } else if failed(RuleId::MarginFresh) {
        DequeueDropReason::MarginSnapshotStale { detail }
    } else if failed(RuleId::Rsk5) {
        DequeueDropReason::MarginUtilisationExceeded { detail }
    } else {
        DequeueDropReason::RiskRejected { detail }
    }
}
