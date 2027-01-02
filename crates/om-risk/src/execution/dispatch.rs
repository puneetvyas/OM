//! Dispatch: take one queued order, check it, save `Submitting`, call the broker, record the answer.

use super::clock::RunningClock;
use super::outcomes::record_outcome;
use super::revalidation::check_eligible;
use super::{
    anchor_warning, close_unsent_row, AccountExecutor, AdmittedOrder, DequeueDropReason,
    DispatchBatch, DispatchInterruption, ExecutionError, ExecutionEvent, ExecutionLatency,
    ExecutionStateProvider,
};
use chrono::{DateTime, Utc};
use om_broker::{BrokerError, MutationFailure};
use om_domain::{BrokerOrderStatus, OmConfig, OrderEvent};
use om_storage::Ledger;
use serde_json::json;
use std::time::Instant;

impl AccountExecutor<'_> {
    /// Sends queued orders in priority order until the queue is empty, capacity runs out or local
    /// storage fails. Always returns every event produced, even when it stops early.
    pub fn dispatch_ready(
        &mut self,
        ledger: &mut Ledger,
        state_provider: &dyn ExecutionStateProvider,
        config: &OmConfig,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> DispatchBatch {
        let mut batch = DispatchBatch::default();
        let ready = self
            .ensure_recovered()
            .and_then(|()| Ok(self.queue.sync_limits(config)?));
        if let Err(error) = ready {
            batch.interruption = Some(DispatchInterruption {
                internal_id: None,
                error,
            });
            batch.remaining = self.queue.total_queued();
            return batch;
        }

        let clock = RunningClock::new(now_utc, now_mono);
        while self.queue.total_queued() > 0 {
            let (_, picked) = clock.now();
            if let Some(wait_reason) = self.queue.saturated(picked) {
                batch.events.push(ExecutionEvent::RateLimitedWaiting {
                    wait_reason,
                    queued_remaining: self.queue.total_queued(),
                });
                break;
            }
            let Some(admitted) = self.queue.pop_next() else {
                break;
            };
            let waited = picked.checked_duration_since(admitted.approved().approved_mono());

            let t_check = Instant::now();
            let verdict = check_eligible(ledger, &admitted, state_provider, config, &clock);
            let latency = ExecutionLatency {
                queue_wait_us: waited.map_or(0, |d| d.as_micros() as u64),
                revalidation_us: t_check.elapsed().as_micros() as u64,
                ..ExecutionLatency::default()
            };
            if let Err(reason) = verdict {
                let (now_utc, _) = clock.now();
                batch
                    .events
                    .push(record_drop(ledger, admitted, reason, now_utc));
                continue;
            }
            match self.send(ledger, &admitted, latency, &clock) {
                Ok(event) => batch.events.push(event),
                Err(error) => {
                    batch.interruption = Some(DispatchInterruption {
                        internal_id: Some(admitted.internal_id()),
                        error,
                    });
                    self.queue.return_unsent(admitted);
                    break;
                }
            }
        }
        batch.remaining = self.queue.total_queued();
        batch
    }

    /// Sends one order. `Err` is returned only before the broker call; afterwards every outcome,
    /// including a failed save, is an event.
    fn send(
        &mut self,
        ledger: &mut Ledger,
        admitted: &AdmittedOrder,
        mut latency: ExecutionLatency,
        clock: &RunningClock,
    ) -> Result<ExecutionEvent, ExecutionError> {
        let mut order = admitted.order().clone();
        self.ctx.verify_scope(&order.account_id, order.mode)?;
        let internal_id = order.internal_id;
        let (now_utc, _) = clock.now();

        // Write-ahead (INT-1): a row still in RiskCheck proves the broker was never called.
        let from = order.state;
        order.apply(OrderEvent::RiskPassedAndDequeued, now_utc)?;
        let t_write = Instant::now();
        let saved =
            ledger.save_order_transition(&mut order, Some(from), "Submitting", "{}", now_utc)?;
        latency.submitting_write_us = t_write.elapsed().as_micros() as u64;
        let mut anchor_warnings: Vec<String> = anchor_warning(saved).into_iter().collect();

        let t_broker = Instant::now();
        let reply = self.ctx.adapter().place_order(&admitted.place_request());
        latency.broker_call_us = t_broker.elapsed().as_micros() as u64;

        self.count_broker_call(clock);
        let (now_utc, _) = clock.now();
        let t_outcome = Instant::now();
        let (event, label, detail) = classify_reply(&reply);
        if matches!(reply, Err(BrokerError::Rejected { .. })) {
            // Tells a broker's refusal apart from an order that never reached the broker.
            order.broker_sub_status = Some(format!("{:?}", BrokerOrderStatus::Rejected));
        }
        let saved = record_outcome(ledger, &mut order, event, label, &detail, now_utc);
        latency.outcome_write_us = t_outcome.elapsed().as_micros() as u64;
        anchor_warnings.extend(saved.anchor_warning);
        let ledger_error = saved.ledger_error;
        let order = Box::new(order);

        Ok(match reply {
            Ok(ack) => ExecutionEvent::Acknowledged {
                internal_id,
                order,
                broker_order_id: ack.broker_order_id,
                latency,
                ledger_error,
                anchor_warnings,
            },
            Err(BrokerError::RateLimited(detail)) => ExecutionEvent::RateLimitedNotAccepted {
                internal_id,
                order,
                detail,
                latency,
                ledger_error,
            },
            Err(err) if err.mutation_failure() == MutationFailure::Ambiguous => {
                ExecutionEvent::AmbiguousUnknown {
                    internal_id,
                    order,
                    detail: err.to_string(),
                    latency,
                    ledger_error,
                }
            }
            Err(err) => {
                let (plain_reason, raw_reason) = rejection_text(&err);
                ExecutionEvent::Rejected {
                    internal_id,
                    order,
                    plain_reason,
                    raw_reason,
                    latency,
                    ledger_error,
                }
            }
        })
    }
}

/// Order event, history label and detail for a broker reply to a placement.
fn classify_reply(
    reply: &Result<om_broker::PlaceOrderAck, BrokerError>,
) -> (OrderEvent, &'static str, serde_json::Value) {
    match reply {
        Ok(ack) => (
            OrderEvent::BrokerAcknowledged {
                broker_order_id: ack.broker_order_id.clone(),
                sub_status: Some("OPEN".into()),
            },
            "BrokerAcknowledged",
            json!({ "broker_order_id": ack.broker_order_id }),
        ),
        Err(err) if err.mutation_failure() == MutationFailure::Ambiguous => (
            OrderEvent::SubmissionAmbiguous,
            "SubmissionAmbiguous",
            json!({ "error": err.to_string() }),
        ),
        Err(err) => {
            let (plain_reason, raw_reason) = rejection_text(err);
            let label = match err {
                BrokerError::Rejected { .. } => "BrokerSyncRejected",
                BrokerError::RateLimited(_) => "BrokerRateLimited429",
                _ => "NotSentToBroker",
            };
            let detail = json!({ "plain": plain_reason, "raw": raw_reason });
            (
                OrderEvent::BrokerSyncRejected {
                    plain_reason,
                    raw_reason,
                },
                label,
                detail,
            )
        }
    }
}

fn rejection_text(err: &BrokerError) -> (String, String) {
    match err {
        BrokerError::Rejected {
            plain_reason,
            raw_reason,
        } => (plain_reason.clone(), raw_reason.clone()),
        BrokerError::RateLimited(msg) => (
            "Broker HTTP 429 rate limited (not accepted; safe to retry)".into(),
            msg.clone(),
        ),
        other => (other.to_string(), other.to_string()),
    }
}

fn record_drop(
    ledger: &mut Ledger,
    admitted: AdmittedOrder,
    reason: DequeueDropReason,
    now_utc: DateTime<Utc>,
) -> ExecutionEvent {
    let internal_id = admitted.internal_id();
    let text = format!("Dropped before sending: {reason:?}");
    let (order, ledger_error) =
        match close_unsent_row(ledger, internal_id, "DequeueDropped", &text, now_utc) {
            Ok(Some(order)) => (order, None),
            Ok(None) => (admitted.into_order(), Some("ledger row missing".into())),
            Err(e) => (admitted.into_order(), Some(e.to_string())),
        };
    ExecutionEvent::DroppedAtDequeue {
        internal_id,
        order: Box::new(order),
        reason,
        ledger_error,
    }
}
