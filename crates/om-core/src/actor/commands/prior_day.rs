//! Settling a prior-day order by hand (`tt order resolve-eod`).
//!
//! Zerodha lists only today's orders, so an order missing today may have filled yesterday while OM
//! was offline. Reconciliation flags such an order and never guesses its fill quantity (see
//! `reconciler/eod`). The operator looks it up and settles it here.

use super::{CommandError, CommandResult};
use crate::actor::runtime::AccountRuntime;
use crate::reconciler::OrderDay;
use chrono::{DateTime, Utc};
use om_domain::{Order, OrderEvent, OrderState, Validity};
use om_ipc::exit_codes;
use serde_json::json;
use uuid::Uuid;

impl AccountRuntime<'_> {
    pub(super) fn resolve_prior_day_order(
        &mut self,
        internal_id: Uuid,
        final_filled_qty: u64,
        confirm: bool,
        note: &str,
    ) -> CommandResult {
        if note.trim().is_empty() {
            return Err(CommandError::new(
                exit_codes::INVALID_INPUT,
                "RESOLVE_NOTE_REQUIRED",
                "resolving a prior-day order requires a non-empty --note citing broker verification",
            ));
        }
        let mut order = self.own_order(internal_id)?;
        let now = self.now();
        let day = self.check_can_settle(&order, final_filled_qty, now.utc)?;
        if !confirm {
            return Ok(json!({
                "preview": true,
                "action": "resolve_prior_day_order",
                "confirm_required": true,
                "order": order,
                "order_ist_date": day.placed.to_string(),
                "final_filled_qty": final_filled_qty,
                "target_state": settled_state(&order, final_filled_qty),
                "note": note,
            }));
        }
        self.prove_absent_from_broker(&order)?;

        let from_state = order.state;
        let previous_filled = order.filled_quantity;
        let broker_id = order
            .broker_order_id
            .clone()
            .unwrap_or_else(|| format!("PRIOR-DAY-{internal_id}"));
        let event = closing_event(&order, &broker_id, final_filled_qty, note);
        order.apply(event, now.utc).map_err(|e| {
            CommandError::new(
                exit_codes::INFRA_ERROR,
                "ORDER_RESOLVE_FAILED",
                format!("cannot apply prior-day resolution: {e}"),
            )
        })?;
        let detail = json!({
            "operator_note": note,
            "order_ist_date": day.placed.to_string(),
            "previous_filled_quantity": previous_filled,
            "final_filled_qty": final_filled_qty,
            "broker_order_id": broker_id,
            "resolved_state": order.state.as_db_str(),
        })
        .to_string();
        let outcome = self.ledger.save_order_transition(
            &mut order,
            Some(from_state),
            "OperatorResolvePriorDay",
            &detail,
            now.utc,
        )?;
        self.known_orders.record(&order);
        self.last_reconciliation
            .unverified_prior_day_orders
            .retain(|id| *id != internal_id);
        self.release_symbol_if_certain(&order);
        Ok(json!({
            "resolved": true,
            "internal_id": internal_id,
            "previous_state": from_state,
            "resolved_state": order.state,
            "final_filled_qty": final_filled_qty,
            "note": note,
            "order": order,
            "write_outcome": format!("{outcome:?}"),
        }))
    }

    /// Checks everything that can be known without asking the broker.
    fn check_can_settle(
        &self,
        order: &Order,
        final_filled_qty: u64,
        now_utc: DateTime<Utc>,
    ) -> Result<OrderDay, CommandError> {
        let refuse = |code, message: String| {
            Err(CommandError::new(exit_codes::INVALID_INPUT, code, message))
        };
        let internal_id = order.internal_id;
        if order.validity != Validity::Day {
            return refuse(
                "ORDER_NOT_DAY_VALIDITY",
                format!(
                    "order {internal_id} has validity {:?}; only Day orders can be resolved via resolve-eod",
                    order.validity
                ),
            );
        }
        if !matches!(
            order.state,
            OrderState::Acknowledged | OrderState::PartiallyFilled
        ) {
            return refuse(
                "ORDER_NOT_ELIGIBLE",
                format!(
                    "order {internal_id} is in state {:?}; only open Acknowledged/PartiallyFilled prior-day orders can be resolved via resolve-eod",
                    order.state
                ),
            );
        }
        if !self.is_unverified(internal_id) {
            return refuse(
                "RECONCILE_REQUIRED",
                format!(
                    "order {internal_id} was not flagged as an absent prior-day order by the latest reconciliation; run `tt reconcile` first"
                ),
            );
        }
        let day = OrderDay::of(order, now_utc);
        if !day.is_prior() {
            return refuse(
                "ORDER_NOT_PRIOR_DAY",
                format!(
                    "order {internal_id} belongs to IST date {} (today is {}); use cancel or reconcile instead",
                    day.placed, day.today
                ),
            );
        }
        if final_filled_qty < order.filled_quantity || final_filled_qty > order.quantity {
            return refuse(
                "INVALID_FINAL_FILLED_QTY",
                format!(
                    "final_filled_qty ({final_filled_qty}) must be between already recorded filled_quantity ({}) and order quantity ({})",
                    order.filled_quantity, order.quantity
                ),
            );
        }
        Ok(day)
    }

    /// Asks the broker again just before saving. An order it still lists, or might list in a row OM
    /// cannot read, must never be closed locally and dropped from exposure.
    fn prove_absent_from_broker(&self, order: &Order) -> Result<(), CommandError> {
        let listed = self
            .adapter
            .fetch_orders()
            .map_err(|e| CommandError::broker("BROKER_REVALIDATE_FAILED", &e))?;
        let internal_id = order.internal_id;
        if !listed.unsupported.is_empty() {
            return Err(CommandError::new(
                exit_codes::BLOCKED,
                "BROKER_ORDERS_INCOMPLETE",
                format!(
                    "broker order list contains {} unsupported/unparseable row(s), so absence of order {internal_id} cannot be proven; resolve only once broker order book is complete",
                    listed.unsupported.len(),
                ),
            ));
        }
        let Some(broker_id) = &order.broker_order_id else {
            return Ok(());
        };
        if listed.items.iter().any(|b| b.broker_order_id == *broker_id) {
            return Err(CommandError::new(
                exit_codes::BLOCKED,
                "ORDER_STILL_ON_BROKER",
                format!(
                    "broker still lists order {broker_id} for {internal_id}; run `tt reconcile` instead of resolve-eod"
                ),
            ));
        }
        Ok(())
    }

    /// Lets new orders use the symbol again, unless another order on it is still uncertain. If the
    /// ledger cannot be read, the symbol stays held.
    fn release_symbol_if_certain(&mut self, settled: &Order) {
        let same_symbol = |exchange, symbol: &str| {
            exchange == settled.exchange && symbol.eq_ignore_ascii_case(&settled.tradingsymbol)
        };
        let still_uncertain = self
            .ledger
            .load_open_orders(&self.cfg.account_id, self.cfg.mode)
            .map(|open| {
                open.iter().any(|o| {
                    same_symbol(o.exchange, &o.tradingsymbol)
                        && (matches!(o.state, OrderState::Unknown { .. })
                            || self.is_unverified(o.internal_id))
                })
            })
            .unwrap_or(true);
        if !still_uncertain {
            self.held_unknown_symbols
                .retain(|(exchange, symbol)| !same_symbol(*exchange, symbol));
        }
    }

    fn is_unverified(&self, internal_id: Uuid) -> bool {
        self.last_reconciliation
            .unverified_prior_day_orders
            .contains(&internal_id)
    }
}

fn settled_state(order: &Order, final_filled_qty: u64) -> OrderState {
    if final_filled_qty == 0 {
        OrderState::NotFilled
    } else if final_filled_qty == order.quantity {
        OrderState::Filled
    } else {
        OrderState::PartiallyCancelled
    }
}

fn closing_event(order: &Order, broker_id: &str, final_filled_qty: u64, note: &str) -> OrderEvent {
    if final_filled_qty == 0 {
        OrderEvent::ClosedZeroFill {
            broker_order_id: order.broker_order_id.clone(),
            plain_reason: format!("Operator verified prior-day zero-fill expiry: {note}"),
            raw_reason: Some(note.to_string()),
        }
    } else if final_filled_qty == order.quantity {
        OrderEvent::TradeFill {
            broker_order_id: broker_id.to_string(),
            cumulative_filled: final_filled_qty,
        }
    } else {
        OrderEvent::ClosedPartialCancelled {
            broker_order_id: broker_id.to_string(),
            cumulative_filled: final_filled_qty,
            reason: format!(
                "Operator verified prior-day partial fill ({final_filled_qty}/{}): {note}",
                order.quantity
            ),
        }
    }
}
