//! Writing broker order and trade news into the ledger. The broker's records are final (`INT-3`).

use chrono::{DateTime, Utc};
use om_broker::{BrokerExecutionUpdate, BrokerTradeSnapshot};
use om_domain::{
    BrokerOrderSnapshot, BrokerOrderStatus, Money, Order, OrderEvent, OrderState, TradingMode,
    TransitionError, TransitionOutcome,
};
use om_risk::{classify_fsm_auto_halt, HaltReason};
use om_storage::{FillCompleteness, FillRecord, FillWriteOutcome, Ledger, StorageError};
use std::collections::HashMap;
use uuid::Uuid;

/// Latest in-memory copies of orders that are still open.
///
/// Halt falls back to these when the ledger cannot be read, so an order the broker accepted can
/// still be cancelled. Finished orders are dropped.
#[derive(Debug, Default)]
pub(crate) struct KnownOrders(HashMap<Uuid, Order>);

impl KnownOrders {
    pub(crate) fn record(&mut self, order: &Order) {
        if order.state.is_terminal() {
            self.0.remove(&order.internal_id);
        } else {
            self.0.insert(order.internal_id, order.clone());
        }
    }

    pub(crate) fn to_vec(&self) -> Vec<Order> {
        self.0.values().cloned().collect()
    }
}

/// Moves `order` to the state in `snapshot`, never backwards.
///
/// The filled quantity is always the broker's own figure. An order that was reduced outside OM can
/// complete below its original quantity; recording the original would invent a position.
pub fn apply_broker_snapshot_to_order(
    order: &mut Order,
    snapshot: &BrokerOrderSnapshot,
    now_utc: DateTime<Utc>,
) -> Result<TransitionOutcome, TransitionError> {
    let broker_order_id = snapshot.broker_order_id.clone();
    let filled = snapshot.filled_quantity;
    let reason = snapshot
        .status_message
        .clone()
        .unwrap_or_else(|| format!("broker status {:?}", snapshot.status));
    let fill = || OrderEvent::TradeFill {
        broker_order_id: snapshot.broker_order_id.clone(),
        cumulative_filled: filled,
    };

    let event = match snapshot.status {
        BrokerOrderStatus::Complete if filled == 0 => {
            return Ok(TransitionOutcome::AnomalyRequireHalt {
                reason: format!(
                    "broker reported Complete for {broker_order_id} with filled_quantity=0 (local qty={})",
                    order.quantity
                ),
            });
        }
        BrokerOrderStatus::Complete if filled < order.quantity => {
            OrderEvent::ClosedPartialCancelled {
                broker_order_id,
                cumulative_filled: filled,
                reason: format!(
                    "broker completed at reduced quantity {filled}/{} ({reason})",
                    order.quantity
                ),
            }
        }
        BrokerOrderStatus::Complete => fill(),
        BrokerOrderStatus::Cancelled | BrokerOrderStatus::Rejected if filled == 0 => {
            OrderEvent::ClosedZeroFill {
                broker_order_id: Some(broker_order_id),
                plain_reason: reason,
                raw_reason: snapshot.status_message.clone(),
            }
        }
        BrokerOrderStatus::Cancelled | BrokerOrderStatus::Rejected if filled < order.quantity => {
            OrderEvent::ClosedPartialCancelled {
                broker_order_id,
                cumulative_filled: filled,
                reason,
            }
        }
        BrokerOrderStatus::Cancelled | BrokerOrderStatus::Rejected => fill(),
        _ if filled > order.filled_quantity => fill(),
        _ => OrderEvent::BrokerAcknowledged {
            broker_order_id,
            sub_status: Some(format!("{:?}", snapshot.status)),
        },
    };
    let outcome = order.apply(event, now_utc)?;
    if matches!(
        outcome,
        TransitionOutcome::Transitioned | TransitionOutcome::TransitionedFireLatchedCancel
    ) {
        // Otherwise a finished order would keep the status it had while it was open.
        order.broker_sub_status = Some(format!("{:?}", snapshot.status));
    }
    Ok(outcome)
}

/// Writes a run of broker news for one account, collecting what the caller must act on afterwards.
pub(crate) struct Merge<'m> {
    account_id: &'m str,
    mode: TradingMode,
    ledger: &'m mut Ledger,
    known: &'m mut KnownOrders,
    now_utc: DateTime<Utc>,
    findings: MergeFindings,
}

#[derive(Debug, Default)]
pub(crate) struct MergeFindings {
    /// First reason found to stop trading.
    pub(crate) halt: Option<HaltReason>,
    /// Orders whose cancel was requested before the broker's ID was known, and can now be sent.
    pub(crate) cancels_to_send: Vec<Uuid>,
    /// Some broker news was refused or not saved.
    pub(crate) had_fault: bool,
    pub(crate) fills_recorded: usize,
    pub(crate) warnings: Vec<String>,
}

impl<'m> Merge<'m> {
    pub(crate) fn new(
        account_id: &'m str,
        mode: TradingMode,
        ledger: &'m mut Ledger,
        known: &'m mut KnownOrders,
        now_utc: DateTime<Utc>,
    ) -> Self {
        Self {
            account_id,
            mode,
            ledger,
            known,
            now_utc,
            findings: MergeFindings::default(),
        }
    }

    pub(crate) fn finish(self) -> MergeFindings {
        self.findings
    }

    pub(super) fn now_utc(&self) -> DateTime<Utc> {
        self.now_utc
    }

    /// Warns that some broker news did not reach the ledger.
    pub(super) fn fault(&mut self, warning: String) {
        self.findings.had_fault = true;
        self.warn(warning);
    }

    pub(super) fn warn(&mut self, warning: String) {
        self.findings.warnings.push(warning);
    }

    /// For news that cannot be right, and was therefore not saved.
    pub(super) fn request_halt(&mut self, reason: HaltReason) {
        self.findings.had_fault = true;
        self.findings.halt.get_or_insert(reason);
    }

    /// Takes in one unprompted update. Updates for orders OM does not know are left to the next
    /// reconciliation, which imports them.
    pub(crate) fn apply_update(&mut self, update: &BrokerExecutionUpdate) {
        // One frame cannot establish a unique tag match. Only the book-wide matcher
        // may bind an unknown submission, including while draining buffered updates.
        let mut order = match self.ledger.find_by_broker_order_id(
            self.account_id,
            self.mode,
            &update.order.broker_order_id,
        ) {
            Ok(Some(order)) => order,
            Ok(None) => return,
            Err(e) => {
                let id = &update.order.broker_order_id;
                self.fault(format!("cannot look up order for update {id}: {e}"));
                return;
            }
        };
        if self.apply_snapshot(&mut order, &update.order, "BrokerUpdate") {
            if let Some(trade) = &update.trade {
                self.record_trade(trade, update.charges);
            }
        }
    }

    /// Moves `order` to the state in `snapshot` and saves it. Returns `false` if the news cannot
    /// be right, in which case nothing is saved and a Halt is requested.
    pub(super) fn apply_snapshot(
        &mut self,
        order: &mut Order,
        snapshot: &BrokerOrderSnapshot,
        label: &str,
    ) -> bool {
        let from = order.state;
        let before = order.clone();
        let result = apply_broker_snapshot_to_order(order, snapshot, self.now_utc);
        if let Some(reason) = classify_fsm_auto_halt(order.internal_id, &result) {
            self.request_halt(reason);
            return false;
        }
        let Ok(outcome) = result else {
            // Not an anomaly: for example an acknowledgement of an order that already finished.
            self.findings.had_fault = true;
            return true;
        };
        if outcome != TransitionOutcome::IgnoredStale && has_news(&before, order) {
            let detail = serde_json::json!({
                "broker_order_id": snapshot.broker_order_id,
                "status": format!("{:?}", snapshot.status),
                "filled_quantity": snapshot.filled_quantity,
            })
            .to_string();
            self.save(order, from, label, &detail);
        }
        let cancel_is_waiting =
            order.cancel_requested && !order.state.is_terminal() && !order.in_flight.pending_cancel;
        let may_cancel =
            cancel_is_waiting || outcome == TransitionOutcome::TransitionedFireLatchedCancel;
        if may_cancel && !self.findings.cancels_to_send.contains(&order.internal_id) {
            self.findings.cancels_to_send.push(order.internal_id);
        }
        true
    }

    pub(super) fn save(&mut self, order: &mut Order, from: OrderState, label: &str, detail: &str) {
        if let Err(e) =
            self.ledger
                .save_order_transition(order, Some(from), label, detail, self.now_utc)
        {
            self.fault(format!(
                "cannot save {label} for {}: {e}",
                order.internal_id
            ));
        }
        self.known.record(order);
    }

    /// Saves an order the ledger has not seen before. Returns whether it was saved.
    pub(super) fn insert(&mut self, order: &mut Order, label: &str, detail: &str) -> bool {
        match self
            .ledger
            .save_order_transition(order, None, label, detail, self.now_utc)
        {
            Ok(_) => {
                self.known.record(order);
                true
            }
            Err(e) => {
                self.fault(format!(
                    "cannot save {label} for {}: {e}",
                    order.internal_id
                ));
                false
            }
        }
    }

    /// Records one trade. Safe to repeat: a trade already in the ledger is ignored, and one that
    /// contradicts the ledger requests a Halt.
    pub(super) fn record_trade(&mut self, trade: &BrokerTradeSnapshot, charges: Option<Money>) {
        let found =
            self.ledger
                .find_by_broker_order_id(self.account_id, self.mode, &trade.broker_order_id);
        let mut order = match found {
            Ok(Some(order)) => order,
            Ok(None) => return,
            Err(e) => {
                let id = &trade.broker_trade_id;
                self.fault(format!("cannot look up order for trade {id}: {e}"));
                return;
            }
        };
        let from = order.state;
        let fill = FillRecord {
            fill_id: Uuid::now_v7(),
            internal_id: order.internal_id,
            broker_order_id: trade.broker_order_id.clone(),
            broker_trade_id: trade.broker_trade_id.clone(),
            qty: trade.quantity,
            price: trade.average_price,
            est_charges: charges.unwrap_or(Money::ZERO),
            actual_charges: charges,
            filled_utc: trade.fill_timestamp_utc,
        };
        let detail = serde_json::json!({
            "broker_trade_id": trade.broker_trade_id,
            "qty": trade.quantity,
            "price": trade.average_price.to_string(),
        })
        .to_string();
        match self.ledger.record_fill_and_order_transition(
            &mut order,
            from,
            "TradeRecorded",
            &detail,
            &fill,
            self.now_utc,
        ) {
            Ok(FillWriteOutcome::Applied { fills, .. }) => {
                self.findings.fills_recorded += 1;
                if let FillCompleteness::Incomplete { missing } = fills {
                    let id = order.internal_id;
                    self.warn(format!("order {id} is missing trades for {missing} qty"));
                }
                self.known.record(&order);
            }
            Ok(FillWriteOutcome::DuplicateIgnored) => {}
            Err(StorageError::ConflictingDuplicateFill {
                broker_order_id,
                broker_trade_id,
                detail,
            }) => self.request_halt(HaltReason::PositionMismatch {
                detail: format!(
                    "conflicting duplicate fill {broker_order_id}/{broker_trade_id}: {detail}"
                ),
            }),
            Err(e) => self.fault(format!(
                "cannot record trade {} for order {}: {e}",
                trade.broker_trade_id, trade.broker_order_id
            )),
        }
    }

    /// Finds OM's own order for a broker order, by broker ID or else by tag.
    pub(super) fn find_order(
        &self,
        snapshot: &BrokerOrderSnapshot,
    ) -> Result<Option<Order>, StorageError> {
        let by_id = self.ledger.find_by_broker_order_id(
            self.account_id,
            self.mode,
            &snapshot.broker_order_id,
        )?;
        if by_id.is_some() {
            return Ok(by_id);
        }
        let Some(tag) = snapshot.tag.as_deref() else {
            return Ok(None);
        };
        Ok(self
            .ledger
            .find_by_client_tag(tag)?
            .filter(|o| o.account_id == self.account_id && o.mode == self.mode))
    }
}

/// Whether anything worth a ledger row changed. Reconciliation repeats the same snapshots every
/// minute, and each row costs a disk sync and an audit entry.
fn has_news(before: &Order, after: &Order) -> bool {
    before.state != after.state
        || before.filled_quantity != after.filled_quantity
        || before.broker_order_id != after.broker_order_id
        || before.broker_sub_status != after.broker_sub_status
        || before.in_flight != after.in_flight
        || before.cancel_requested != after.cancel_requested
}
