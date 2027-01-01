//! Startup recovery of orders (`docs/RECOVERY-MATRIX.md`).

use super::clock::RunningClock;
use super::revalidation::check_eligible;
use super::{AccountExecutor, AdmittedOrder, ExecutionError, ExecutionStateProvider};
use crate::gate::ApprovedOrder;
use chrono::{DateTime, Utc};
use om_domain::{OmConfig, Order, OrderEvent, OrderState};
use om_storage::Ledger;
use std::time::Instant;
use uuid::Uuid;

/// What a fresh executor found in the ledger. Nothing here was sent to the broker.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrderRecovery {
    /// Unsent, still within their original deadline and approved again: back in the queue.
    pub requeued: Vec<Uuid>,
    /// Unsent and no longer eligible: closed as `Blocked`, with the reason.
    pub closed_unsent: Vec<(Uuid, String)>,
    /// The broker may hold these. Match them by tag; never resend.
    pub needs_reconciliation: Vec<Order>,
    /// Live at the broker with a modify whose reply was lost.
    pub pending_replaces: Vec<Uuid>,
    /// Live at the broker; resume monitoring.
    pub live: Vec<Order>,
    /// Warning drafts still waiting for confirmation.
    pub drafts: Vec<Uuid>,
}

impl AccountExecutor<'_> {
    /// Rebuilds the account's orders from the ledger. This is one step of
    /// [`crate::recover_account`], which alone decides when the executor may accept orders.
    /// Running it again is safe: orders already in the queue are left alone.
    pub(crate) fn recover_orders(
        &mut self,
        ledger: &mut Ledger,
        state_provider: &dyn ExecutionStateProvider,
        config: &OmConfig,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Result<OrderRecovery, ExecutionError> {
        self.queue.sync_limits(config)?;
        let clock = RunningClock::new(now_utc, now_mono);
        let mut report = OrderRecovery::default();
        for mut order in ledger.load_open_orders(self.ctx.account_id(), self.ctx.mode())? {
            let id = order.internal_id;
            match order.state {
                OrderState::Draft => report.drafts.push(id),
                OrderState::RiskCheck if self.queue.contains(id) => {}
                OrderState::RiskCheck => {
                    match self.requeue(ledger, order, state_provider, config, &clock)? {
                        Ok(()) => report.requeued.push(id),
                        Err(reason) => {
                            self.withdraw_unsent(
                                ledger,
                                id,
                                "RecoveryClosedUnsent",
                                &reason,
                                now_utc,
                            )?;
                            report.closed_unsent.push((id, reason));
                        }
                    }
                }
                OrderState::Submitting => {
                    // The process stopped between the write-ahead row and the broker's answer.
                    order.apply(OrderEvent::SubmissionAmbiguous, now_utc)?;
                    ledger.save_order_transition(
                        &mut order,
                        Some(OrderState::Submitting),
                        "RecoveryAmbiguous",
                        "{}",
                        now_utc,
                    )?;
                    report.needs_reconciliation.push(order);
                }
                OrderState::Unknown { .. } => report.needs_reconciliation.push(order),
                OrderState::Acknowledged | OrderState::PartiallyFilled => {
                    if order.in_flight.pending_replace.is_some() {
                        report.pending_replaces.push(id);
                    }
                    report.live.push(order);
                }
                OrderState::Filled
                | OrderState::PartiallyCancelled
                | OrderState::Blocked
                | OrderState::NotFilled => {}
            }
        }
        Ok(report)
    }

    /// Puts an unsent order back under its original approval if it is still eligible. The inner
    /// `Err` is the reason it must be closed instead.
    fn requeue(
        &mut self,
        ledger: &mut Ledger,
        order: Order,
        state_provider: &dyn ExecutionStateProvider,
        config: &OmConfig,
        clock: &RunningClock,
    ) -> Result<Result<(), String>, ExecutionError> {
        let Some(snapshot) = ledger.load_admission_snapshot(order.internal_id)? else {
            return Ok(Err("no saved approval; never sent".into()));
        };
        let (now_utc, now_mono) = clock.now();
        let restored = ApprovedOrder::restore(&snapshot, now_utc, now_mono)
            .and_then(|approved| AdmittedOrder::bind(approved, order).map_err(|e| e.to_string()));
        let admitted = match restored {
            Ok(admitted) => admitted,
            Err(e) => return Ok(Err(format!("approval cannot be restored: {e}"))),
        };
        match check_eligible(ledger, &admitted, state_provider, config, clock) {
            Ok(recheck) => ledger.record_risk_decision(&recheck.decision_record()?)?,
            Err(reason) => return Ok(Err(format!("not eligible after restart: {reason:?}"))),
        };
        Ok(self.queue.enqueue(admitted).map_err(|e| e.to_string()))
    }
}
