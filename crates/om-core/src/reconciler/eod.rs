//! Safe handling of prior-day open orders absent from today's broker order book.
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
use chrono::{DateTime, NaiveDate, Utc};
use om_broker::ist_offset;
use om_domain::{Order, OrderState, Validity};

/// The IST dates that decide whether an order is left over from an earlier day.
///
/// Reconciliation flags an order by these dates and `tt order resolve-eod` checks the same ones, so
/// the two never disagree about the day. Settlement can still refuse for other reasons, such as the
/// broker listing the order again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OrderDay {
    /// When the order was sent, or created if the send time was never recorded.
    pub(crate) placed: NaiveDate,
    pub(crate) today: NaiveDate,
}

impl OrderDay {
    pub(crate) fn of(order: &Order, now_utc: DateTime<Utc>) -> Self {
        let ist_date = |at: DateTime<Utc>| at.with_timezone(&ist_offset()).date_naive();
        Self {
            placed: ist_date(order.submitted_utc.unwrap_or(order.created_utc)),
            today: ist_date(now_utc),
        }
    }

    pub(crate) fn is_prior(self) -> bool {
        self.placed < self.today
    }
}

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

    let day = OrderDay::of(order, now_utc);
    if !day.is_prior() {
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
        day.placed,
        order.filled_quantity,
        order.quantity,
        order.internal_id
    ));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use om_domain::{
        Exchange, OrderRole, OrderSource, OrderType, Price, Product, Side, TradingMode,
    };

    fn at(rfc3339: &str) -> DateTime<Utc> {
        rfc3339.parse().unwrap()
    }

    fn order(created: &str, submitted: Option<&str>) -> Order {
        let mut order = Order::new_draft(
            "A",
            TradingMode::Paper,
            OrderSource::Cli,
            OrderRole::Entry,
            Exchange::NSE,
            "INFY",
            408065,
            Side::Buy,
            Product::MIS,
            OrderType::Limit,
            Validity::Day,
            10,
            Some(Price::from_str_exact("1500.00").unwrap()),
            None,
            None,
            None,
            None,
            at(created),
        )
        .unwrap();
        order.submitted_utc = submitted.map(at);
        order
    }

    #[test]
    fn an_order_becomes_prior_at_midnight_ist_not_utc() {
        // 15:30 IST on 4 January.
        let order = order("2027-01-04T10:00:00Z", Some("2027-01-04T10:00:00Z"));
        // Midnight IST is 18:30 UTC, still 4 January in UTC.
        assert!(!OrderDay::of(&order, at("2027-01-04T18:29:59Z")).is_prior());
        assert!(OrderDay::of(&order, at("2027-01-04T18:30:00Z")).is_prior());
    }

    #[test]
    fn the_send_time_decides_and_the_creation_time_stands_in_for_it() {
        let now = at("2027-01-05T04:00:00Z");
        let drafted_yesterday_sent_today =
            order("2027-01-04T10:00:00Z", Some("2027-01-05T03:50:00Z"));
        assert!(!OrderDay::of(&drafted_yesterday_sent_today, now).is_prior());
        let never_recorded_as_sent = order("2027-01-04T10:00:00Z", None);
        assert!(OrderDay::of(&never_recorded_as_sent, now).is_prior());
    }
}
