//! Admission: Risk Gate, one durable transaction, then the queue. Never calls the broker.

use super::{
    anchor_warning, close_unsent_row, verify_request_scope, AccountExecutor, AdmittedOrder,
    ExecutionError, ExecutionStateProvider, SubmissionReceipt,
};
use crate::gate::{
    request_from_decision_snapshot, GateAdmission, RiskDecisionOutcome, RiskEvaluationRequest,
    RiskEvaluationResult, RiskGate, RiskOverrides, RuleId, RuleOutcome, RuleStatus,
};
use chrono::{DateTime, Utc};
use om_domain::{OmConfig, Order, OrderEvent, OrderState, TransitionError};
use om_storage::{Ledger, StorageError};
use std::time::Instant;
use uuid::Uuid;

/// One `order_events` row: from, to, label, detail JSON.
type TrailStep<'a> = (Option<OrderState>, OrderState, &'a str, &'a str);

/// A saved draft judged against current prices and positions.
#[derive(Debug, Clone)]
pub struct DraftPreview {
    pub order: Order,
    pub evaluation: RiskEvaluationResult,
    /// Warnings that were not there when the draft was last judged, so the operator has not
    /// accepted them by choosing to confirm it.
    pub new_warnings: Vec<RuleId>,
}

impl AccountExecutor<'_> {
    /// Judges a saved draft again without changing it.
    pub fn preview_draft(
        &self,
        ledger: &Ledger,
        internal_id: Uuid,
        state_provider: &dyn ExecutionStateProvider,
        config: &OmConfig,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Result<DraftPreview, ExecutionError> {
        let order = self.load_draft(ledger, internal_id)?;
        let mut req = stored_request(ledger, internal_id)?;
        req.overrides = RiskOverrides::default();
        req.now_utc = now_utc;
        let evaluation = RiskGate::evaluate(
            &req,
            &state_provider.portfolio_snapshot(now_utc),
            &state_provider.market_snapshot(req.exchange, &req.tradingsymbol, now_utc, now_mono),
            config,
        );
        let seen = warnings_in(&stored_rules(ledger, internal_id)?);
        let new_warnings = warnings_in(&evaluation.rules)
            .into_iter()
            .filter(|id| !seen.contains(id))
            .collect();
        Ok(DraftPreview {
            order,
            evaluation,
            new_warnings,
        })
    }

    fn load_draft(&self, ledger: &Ledger, internal_id: Uuid) -> Result<Order, ExecutionError> {
        let state = match self.load_scoped_order(ledger, internal_id) {
            Ok(order) if order.state == OrderState::Draft => return Ok(order),
            Ok(order) => Some(order.state),
            Err(ExecutionError::OrderNotFound(_)) => None,
            Err(e) => return Err(e),
        };
        Err(ExecutionError::DraftNotConfirmable { internal_id, state })
    }

    pub(super) fn submit_place(
        &mut self,
        ledger: &mut Ledger,
        req: RiskEvaluationRequest,
        state_provider: &dyn ExecutionStateProvider,
        config: &OmConfig,
        now_mono: Instant,
    ) -> Result<SubmissionReceipt, ExecutionError> {
        verify_request_scope(&self.ctx, &req)?;
        let draft = draft_from_request(&req)?;
        self.admit(ledger, draft, None, req, state_provider, config, now_mono)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn submit_confirm_draft(
        &mut self,
        ledger: &mut Ledger,
        internal_id: Uuid,
        overrides: RiskOverrides,
        now_utc: DateTime<Utc>,
        state_provider: &dyn ExecutionStateProvider,
        config: &OmConfig,
        now_mono: Instant,
    ) -> Result<SubmissionReceipt, ExecutionError> {
        let draft = self.load_draft(ledger, internal_id)?;
        let mut req = stored_request(ledger, internal_id)?;
        req.overrides = overrides;
        req.now_utc = now_utc;
        self.admit(
            ledger,
            draft,
            Some(OrderState::Draft),
            req,
            state_provider,
            config,
            now_mono,
        )
    }

    /// Evaluates `req` and moves `order` from `Draft` to its next state in one transaction.
    /// `saved_as` is `None` for an order that is not in the ledger yet.
    #[allow(clippy::too_many_arguments)]
    fn admit(
        &mut self,
        ledger: &mut Ledger,
        mut order: Order,
        saved_as: Option<OrderState>,
        req: RiskEvaluationRequest,
        state_provider: &dyn ExecutionStateProvider,
        config: &OmConfig,
        now_mono: Instant,
    ) -> Result<SubmissionReceipt, ExecutionError> {
        let now_utc = req.now_utc;
        let internal_id = order.internal_id;
        let is_new = saved_as.is_none();
        let portfolio = state_provider.portfolio_snapshot(now_utc);
        let market =
            state_provider.market_snapshot(req.exchange, &req.tradingsymbol, now_utc, now_mono);

        let mut trail: Vec<TrailStep<'_>> = Vec::with_capacity(3);
        match RiskGate::evaluate_and_approve(ledger, req, &portfolio, &market, config, now_mono)? {
            GateAdmission::NotApproved {
                evaluation,
                decision_record,
            } if evaluation.outcome == RiskDecisionOutcome::Block => {
                let reason = evaluation.summary_reason();
                let detail = serde_json::json!({ "reason": reason }).to_string();
                if is_new {
                    trail.push((None, OrderState::Draft, "DraftCreated", "{}"));
                }
                trail.push((
                    Some(OrderState::Draft),
                    OrderState::RiskCheck,
                    "BeginRiskCheck",
                    "{}",
                ));
                trail.push((
                    Some(OrderState::RiskCheck),
                    OrderState::Blocked,
                    "RiskBlocked",
                    &detail,
                ));
                order.apply(OrderEvent::BeginRiskCheck, now_utc)?;
                order.apply(OrderEvent::RiskBlocked { reason }, now_utc)?;
                let saved = ledger.persist_order_admission(
                    &mut order,
                    saved_as,
                    &trail,
                    &decision_record,
                    now_utc,
                )?;
                Ok(SubmissionReceipt::RiskBlocked {
                    internal_id,
                    order: Box::new(order),
                    evaluation: *evaluation,
                    anchor_warning: anchor_warning(saved),
                })
            }
            GateAdmission::NotApproved {
                evaluation,
                decision_record,
            } => {
                let label = if is_new {
                    "DraftWarnConfirm"
                } else {
                    "DraftWarnStillUnconfirmed"
                };
                trail.push((saved_as, OrderState::Draft, label, "{}"));
                let saved = ledger.persist_order_admission(
                    &mut order,
                    saved_as,
                    &trail,
                    &decision_record,
                    now_utc,
                )?;
                Ok(SubmissionReceipt::WarnRequiresConfirm {
                    internal_id,
                    order: Box::new(order),
                    evaluation: *evaluation,
                    anchor_warning: anchor_warning(saved),
                })
            }
            GateAdmission::Approved {
                approved,
                evaluation,
                decision_record,
            } => {
                let label = if is_new {
                    trail.push((None, OrderState::Draft, "DraftCreated", "{}"));
                    "BeginRiskCheck"
                } else {
                    "ConfirmDraftRiskCheck"
                };
                trail.push((Some(OrderState::Draft), OrderState::RiskCheck, label, "{}"));
                order.apply(OrderEvent::BeginRiskCheck, now_utc)?;
                let t_write = Instant::now();
                let saved = ledger.persist_order_admission(
                    &mut order,
                    saved_as,
                    &trail,
                    &decision_record,
                    now_utc,
                )?;
                let admission_write_us = t_write.elapsed().as_micros() as u64;
                let receipt_order = order.clone();

                let queued = AdmittedOrder::bind(*approved, order)
                    .map_err(ExecutionError::from)
                    .and_then(|admitted| Ok(self.queue.enqueue(admitted)?));
                if let Err(err) = queued {
                    // Best effort: a row left in RiskCheck is never sent and recovery closes it.
                    let _ = close_unsent_row(
                        ledger,
                        internal_id,
                        "NotQueuedBlocked",
                        &err.to_string(),
                        now_utc,
                    );
                    return Err(err);
                }
                Ok(SubmissionReceipt::Queued {
                    internal_id,
                    order: Box::new(receipt_order),
                    evaluation: *evaluation,
                    admission_write_us,
                    anchor_warning: anchor_warning(saved),
                })
            }
        }
    }
}

/// The request saved with an order's latest risk decision.
fn stored_request(
    ledger: &Ledger,
    internal_id: Uuid,
) -> Result<RiskEvaluationRequest, ExecutionError> {
    let snapshot = ledger
        .load_latest_decision_snapshot(internal_id)?
        .ok_or_else(|| {
            ExecutionError::InvalidCommand(format!(
                "order {internal_id} has no stored risk decision"
            ))
        })?;
    Ok(request_from_decision_snapshot(&snapshot)?)
}

fn stored_rules(ledger: &Ledger, internal_id: Uuid) -> Result<Vec<RuleOutcome>, ExecutionError> {
    match ledger.load_latest_decision_rules(internal_id)? {
        Some(json) => Ok(serde_json::from_str(&json).map_err(StorageError::Serde)?),
        None => Ok(Vec::new()),
    }
}

fn warnings_in(rules: &[RuleOutcome]) -> Vec<RuleId> {
    rules
        .iter()
        .filter(|r| r.status == RuleStatus::WarnRequiresConfirm)
        .map(|r| r.rule_id)
        .collect()
}

fn draft_from_request(req: &RiskEvaluationRequest) -> Result<Order, TransitionError> {
    let mut order = Order::new_draft(
        req.account_id.clone(),
        req.mode,
        req.source.clone(),
        req.role,
        req.exchange,
        req.tradingsymbol.clone(),
        req.instrument_token,
        req.side,
        req.product,
        req.order_type,
        req.validity,
        req.quantity,
        req.price,
        req.trigger_price,
        req.market_protection,
        req.request_id.clone(),
        None,
        req.now_utc,
    )?;
    order.internal_id = req.internal_id;
    Ok(order)
}
