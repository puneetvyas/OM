//! Changes to orders that are already live: modify, lost modify replies, and cancel.

use super::clock::RunningClock;
use super::modification::ModificationTerms;
use super::outcomes::record_outcome;
use super::{
    AccountExecutor, CancelDispatchResult, CancelOrderCommand, ExecutionError,
    ExecutionStateProvider, ReplaceOrderCommand, ReplaceOutcome, SubmissionReceipt,
};
use crate::gate::{GateAdmission, RiskDecisionOutcome, RiskGate};
use chrono::{DateTime, Duration, Utc};
use om_broker::{CancelOrderRequest, MutationFailure};
use om_domain::{
    BrokerOrderSnapshot, BrokerOrderStatus, OmConfig, Order, OrderEvent, OrderSource, OrderState,
};
use om_storage::{Ledger, WriteOutcome};
use serde_json::json;
use std::time::Instant;
use uuid::Uuid;

/// How long the broker must keep showing the old terms before a lost modify counts as not applied.
/// Matches the 30 s window used for `Unknown` placements (`ADR-10`).
pub const REPLACE_SETTLE_SECS: i64 = 30;

/// When an emergency cancel is saved, and what a failed save does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelSave {
    /// Saved before the broker call. If that fails, nothing is sent.
    Required,
    /// Saved before the broker call, which goes ahead even if saving fails.
    BestEffort,
    /// Sent first. The caller saves the changed order afterwards, usually in a batch.
    Deferred,
}

/// Result of checking a pending modify against a broker order snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceReconciliation {
    /// The broker shows the new terms; the order now carries them.
    Applied,
    /// The broker still showed the old terms after the settle window; the reservation is released.
    NotApplied,
    /// Not provable yet. Worst-case exposure stays reserved.
    StillPending,
}

impl AccountExecutor<'_> {
    pub(super) fn submit_replace(
        &mut self,
        ledger: &mut Ledger,
        cmd: ReplaceOrderCommand,
        state_provider: &dyn ExecutionStateProvider,
        config: &OmConfig,
        now_mono: Instant,
    ) -> Result<SubmissionReceipt, ExecutionError> {
        let clock = RunningClock::new(cmd.now_utc, now_mono);
        let mut order = self.load_scoped_order(ledger, cmd.internal_id)?;
        let internal_id = order.internal_id;
        let Some(broker_order_id) = order
            .broker_order_id
            .clone()
            .filter(|_| order.state.is_live_on_exchange())
        else {
            return Err(ExecutionError::InvalidCommand(format!(
                "order {internal_id} is not live at the broker (state {:?})",
                order.state
            )));
        };
        self.require_modify_capacity(now_mono)?;

        let terms = ModificationTerms::requested(&cmd);
        let req = terms.risk_request(&order, &cmd);
        let portfolio = state_provider.portfolio_snapshot(cmd.now_utc);
        let market = state_provider.market_snapshot(
            order.exchange,
            &order.tradingsymbol,
            cmd.now_utc,
            now_mono,
        );
        let (evaluation, decision_record) = match RiskGate::evaluate_and_approve(
            ledger, req, &portfolio, &market, config, now_mono,
        )? {
            GateAdmission::Approved {
                evaluation,
                decision_record,
                ..
            } => (*evaluation, decision_record),
            GateAdmission::NotApproved {
                evaluation,
                decision_record,
            } => {
                let anchor_warning =
                    super::anchor_warning(ledger.record_risk_decision(&decision_record)?);
                let evaluation = *evaluation;
                let order = Box::new(order);
                return Ok(if evaluation.outcome == RiskDecisionOutcome::Block {
                    SubmissionReceipt::RiskBlocked {
                        internal_id,
                        order,
                        evaluation,
                        anchor_warning,
                    }
                } else {
                    SubmissionReceipt::WarnRequiresConfirm {
                        internal_id,
                        order,
                        evaluation,
                        anchor_warning,
                    }
                });
            }
        };

        // Save the requested terms and the worst-case reservation before the broker call.
        let from = order.state;
        let max_modifications = config.broker.zerodha_limits.max_modifications_per_order;
        order.apply(
            terms.request_event(evaluation.reserved_exposure, max_modifications),
            cmd.now_utc,
        )?;
        let trail = [(Some(from), order.state, "RequestReplace", "{}")];
        ledger.persist_order_admission(
            &mut order,
            Some(from),
            &trail,
            &decision_record,
            cmd.now_utc,
        )?;

        let request = terms.broker_request(&order, broker_order_id);
        let reply = self.ctx.adapter().modify_order(&request);
        self.count_broker_call(&clock);

        let (outcome, ledger_error) = match reply {
            Ok(_) => {
                let saved = record_outcome(
                    ledger,
                    &mut order,
                    terms.accepted_event(),
                    "ReplaceAccepted",
                    &json!({}),
                    cmd.now_utc,
                );
                (ReplaceOutcome::Accepted, saved.ledger_error)
            }
            Err(err) if err.mutation_failure() == MutationFailure::NotApplied => {
                let error = err.to_string();
                let saved = record_outcome(
                    ledger,
                    &mut order,
                    OrderEvent::ReplaceRejected {
                        reason: error.clone(),
                    },
                    "ReplaceRejected",
                    &json!({ "error": error }),
                    cmd.now_utc,
                );
                (ReplaceOutcome::Rejected { error }, saved.ledger_error)
            }
            Err(err) => {
                // No order event: the pending replacement saved above is the correct state.
                let error = err.to_string();
                let state = order.state;
                let ledger_error = ledger
                    .save_order_transition(
                        &mut order,
                        Some(state),
                        "ReplaceAmbiguous",
                        &json!({ "error": error }).to_string(),
                        cmd.now_utc,
                    )
                    .err()
                    .map(|e| e.to_string());
                (ReplaceOutcome::Ambiguous { error }, ledger_error)
            }
        };
        Ok(SubmissionReceipt::ReplaceCompleted {
            internal_id,
            order: Box::new(order),
            evaluation,
            outcome,
            ledger_error,
        })
    }

    /// Modifies need a free slot beyond those that queued exits are waiting for.
    fn require_modify_capacity(&self, now_mono: Instant) -> Result<(), ExecutionError> {
        let free = self.queue.available_slots(now_mono) as usize;
        if free > self.queue.queued_exits_len() {
            return Ok(());
        }
        Err(ExecutionError::RateCapacityExhausted {
            wait_reason: self
                .queue
                .saturated(now_mono)
                .unwrap_or(crate::rate_limiter::RateLimitWaitReason::PerSecondCap),
        })
    }

    /// Settles a modify whose broker reply was lost, using a snapshot of the same broker order
    /// taken at `observed_utc`. Never resends the modify.
    pub fn reconcile_replace(
        &mut self,
        ledger: &mut Ledger,
        internal_id: Uuid,
        broker: &BrokerOrderSnapshot,
        observed_utc: DateTime<Utc>,
    ) -> Result<ReplaceReconciliation, ExecutionError> {
        let mut order = self.load_scoped_order(ledger, internal_id)?;
        if order.broker_order_id.as_deref() != Some(broker.broker_order_id.as_str()) {
            return Err(ExecutionError::InvalidCommand(format!(
                "broker order {} does not belong to order {internal_id}",
                broker.broker_order_id
            )));
        }
        let Some(requested) = ModificationTerms::pending(&order) else {
            return Err(ExecutionError::InvalidCommand(format!(
                "order {internal_id} has no pending modification"
            )));
        };
        let shows_new = requested.shown_by(broker);
        let shows_old = ModificationTerms::current(&order).shown_by(broker);
        let settled = observed_utc - order.updated_utc >= Duration::seconds(REPLACE_SETTLE_SECS);
        let in_transit = broker.status == BrokerOrderStatus::ModifyPending;

        let (event, label, result) = if in_transit || shows_new == shows_old {
            return Ok(ReplaceReconciliation::StillPending);
        } else if shows_new {
            (
                requested.accepted_event(),
                "ReplaceReconciledApplied",
                ReplaceReconciliation::Applied,
            )
        } else if settled {
            (
                OrderEvent::ReplaceRejected {
                    reason: "Broker still shows the original terms".into(),
                },
                "ReplaceReconciledNotApplied",
                ReplaceReconciliation::NotApplied,
            )
        } else {
            return Ok(ReplaceReconciliation::StillPending);
        };
        let from = order.state;
        order.apply(event, observed_utc)?;
        ledger.save_order_transition(&mut order, Some(from), label, "{}", observed_utc)?;
        Ok(result)
    }

    pub(super) fn submit_cancel(
        &mut self,
        ledger: &mut Ledger,
        cmd: CancelOrderCommand,
        now_mono: Instant,
    ) -> Result<SubmissionReceipt, ExecutionError> {
        let internal_id = cmd.internal_id;
        let mut order = self.load_scoped_order(ledger, internal_id)?;
        match order.state {
            OrderState::Draft | OrderState::RiskCheck => {
                let order = self
                    .withdraw_unsent(
                        ledger,
                        internal_id,
                        "UserWithdrew",
                        &cmd.reason,
                        cmd.now_utc,
                    )?
                    .ok_or(ExecutionError::OrderNotFound(internal_id))?;
                Ok(SubmissionReceipt::Withdrawn {
                    internal_id,
                    order: Box::new(order),
                })
            }
            OrderState::Acknowledged | OrderState::PartiallyFilled => {
                let result = self.cancel_order_emergency(
                    ledger,
                    &mut order,
                    "UserCancel",
                    &cmd.reason,
                    cmd.now_utc,
                    now_mono,
                    CancelSave::Required,
                )?;
                Ok(SubmissionReceipt::CancelCompleted {
                    internal_id,
                    order: Box::new(order),
                    result,
                })
            }
            OrderState::Submitting | OrderState::Unknown { .. } => {
                // ADR-08: remember the cancel until the broker order ID is known.
                let from = order.state;
                order.apply(OrderEvent::RequestCancel, cmd.now_utc)?;
                let detail = json!({ "reason": cmd.reason }).to_string();
                let saved = ledger.save_order_transition(
                    &mut order,
                    Some(from),
                    "UserCancelLatched",
                    &detail,
                    cmd.now_utc,
                )?;
                Ok(SubmissionReceipt::CancelCompleted {
                    internal_id,
                    order: Box::new(order),
                    result: CancelDispatchResult {
                        resent: false,
                        broker_accepted: false,
                        broker_error: Some(
                            "broker order ID not known yet; cancel is saved and will be sent once it is"
                                .into(),
                        ),
                        ledger_errors: Vec::new(),
                        anchor_warnings: super::anchor_warning(saved).into_iter().collect(),
                    },
                })
            }
            terminal => Err(ExecutionError::InvalidCommand(format!(
                "order {internal_id} is already closed ({terminal:?})"
            ))),
        }
    }

    /// Asks the broker to cancel a live order.
    ///
    /// Cancels are counted against the rate budget but never wait for it: a cancel removes risk,
    /// and holding one back could leave an unwanted order live. Later placements wait instead.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn cancel_order_emergency(
        &mut self,
        ledger: &mut Ledger,
        order: &mut Order,
        event_prefix: &str,
        reason_text: &str,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
        save: CancelSave,
    ) -> Result<CancelDispatchResult, ExecutionError> {
        let clock = RunningClock::new(now_utc, now_mono);
        self.ctx.verify_scope(&order.account_id, order.mode)?;
        let Some(broker_order_id) = order.broker_order_id.clone() else {
            return Ok(CancelDispatchResult {
                resent: false,
                broker_accepted: false,
                broker_error: Some("live order is missing broker_order_id".into()),
                ledger_errors: Vec::new(),
                anchor_warnings: Vec::new(),
            });
        };

        let mut ledger_errors = Vec::new();
        let mut anchor_warnings = Vec::new();
        let resent = order.in_flight.pending_cancel;

        if !resent {
            let from = order.state;
            if let Err(err) = order.apply(OrderEvent::RequestCancel, now_utc) {
                if save == CancelSave::Required {
                    return Err(ExecutionError::Transition(err));
                }
                ledger_errors.push(format!("FSM RequestCancel error: {err}"));
            } else if save != CancelSave::Deferred {
                match ledger.save_order_transition(
                    order,
                    Some(from),
                    &format!("{event_prefix}RequestCancel"),
                    &serde_json::json!({"broker_order_id": broker_order_id, "reason": reason_text})
                        .to_string(),
                    now_utc,
                ) {
                    Ok(WriteOutcome::Committed) => {}
                    Ok(WriteOutcome::CommittedAnchorPending { anchor_error }) => {
                        anchor_warnings.push(anchor_error);
                    }
                    Err(err) => {
                        if save == CancelSave::Required {
                            return Err(ExecutionError::Storage(err));
                        }
                        ledger_errors.push(format!("ledger save RequestCancel failed: {err}"));
                    }
                }
            }
        }

        let cancel_req = CancelOrderRequest {
            internal_id: Some(order.internal_id),
            broker_order_id: broker_order_id.clone(),
            source: OrderSource::Ui,
            confirm: true,
        };

        let reply = self.ctx.adapter().cancel_order(&cancel_req);
        self.count_broker_call(&clock);
        match reply {
            Ok(_) => Ok(CancelDispatchResult {
                resent,
                broker_accepted: true,
                broker_error: None,
                ledger_errors,
                anchor_warnings,
            }),
            Err(err) => {
                let err_msg = err.to_string();
                // An ambiguous cancel stays pending, so the next Halt or Flatten resends it.
                let clear_pending = err.mutation_failure() == MutationFailure::NotApplied;
                if clear_pending && order.in_flight.pending_cancel {
                    let from2 = order.state;
                    if order
                        .apply(
                            OrderEvent::CancelRejected {
                                reason: err_msg.clone(),
                            },
                            now_utc,
                        )
                        .is_ok()
                        && save != CancelSave::Deferred
                    {
                        match ledger.save_order_transition(
                            order,
                            Some(from2),
                            &format!("{event_prefix}CancelFailedClear"),
                            &serde_json::json!({"error": err_msg}).to_string(),
                            now_utc,
                        ) {
                            Ok(WriteOutcome::Committed) => {}
                            Ok(WriteOutcome::CommittedAnchorPending { anchor_error }) => {
                                anchor_warnings.push(anchor_error);
                            }
                            Err(le) => {
                                if save == CancelSave::Required {
                                    return Err(ExecutionError::Storage(le));
                                }
                                ledger_errors
                                    .push(format!("ledger save CancelRejected failed: {le}"));
                            }
                        }
                    }
                }
                Ok(CancelDispatchResult {
                    resent,
                    broker_accepted: false,
                    broker_error: Some(err_msg),
                    ledger_errors,
                    anchor_warnings,
                })
            }
        }
    }
}
