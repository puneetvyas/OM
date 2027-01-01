//! Safe handling of prior-day open orders absent from today's broker order book (`C1-6`, `X1-1`).
//!
//! Zerodha's `GET /orders` lists only today's orders, so yesterday's order disappearing from
//! today's list proves it is no longer open today — it does **NOT** prove that its final fill
//! quantity was zero (it may have filled while OM was offline).
//!
//! Therefore reconciliation NEVER guesses `NotFilled` or `PartiallyCancelled` for an absent
//! prior-day order. Instead it keeps the order open, records it in
//! `ReconciliationReport::unverified_prior_day_orders`, holds its symbol against new risk, and
//! emits a warning directing the operator to verify the true final fill quantity and settle it
//! explicitly via `tt order resolve-eod`.
//!
//! When the broker DOES still list the prior-day order with its authoritative final status (such
//! as the Paper Engine), ordinary snapshot reconciliation settles it automatically with exact
//! proven fills.

use super::merge::Merge;
use super::report::ReconciliationReport;
use chrono::{DateTime, Utc};
use om_broker::ist_offset;
use om_domain::{Order, OrderState, Validity};

/// Checks whether a non-terminal order missing from today's broker list is from a strictly prior
/// IST trading date. If so, flags it as unverified, holds its symbol, and emits an actionable
/// warning without guessing its final fill quantity.
pub(super) fn flag_if_prior_day_unverified(
    merge: &mut Merge<'_>,
    report: &mut ReconciliationReport,
    order: &Order,
    now_utc: DateTime<Utc>,
) -> bool {
    if order.validity != Validity::Day {
        return false;
    }
    if !matches!(
        order.state,
        OrderState::Acknowledged | OrderState::PartiallyFilled
    ) {
        return false;
    }

    let ist = ist_offset();
    let order_ts = order.submitted_utc.unwrap_or(order.created_utc);
    let order_ist_date = order_ts.with_timezone(&ist).date_naive();
    let today_ist_date = now_utc.with_timezone(&ist).date_naive();
    if order_ist_date >= today_ist_date {
        return false;
    }

    if !report
        .unverified_prior_day_orders
        .contains(&order.internal_id)
    {
        report.unverified_prior_day_orders.push(order.internal_id);
    }
    report.hold_symbol(order.exchange, &order.tradingsymbol);
    let broker_id = order.broker_order_id.as_deref().unwrap_or("<none>");
    merge.warn(format!(
        "prior-day order {} (broker {}, IST date {}, last known filled {}/{}) is absent from today's broker list; final fill is unverified — verify in Zerodha and run `tt order resolve-eod {} --filled <qty> --confirm --note \"...\"`",
        order.internal_id,
        broker_id,
        order_ist_date,
        order.filled_quantity,
        order.quantity,
        order.internal_id
    ));
    true
}
