//! Comparing what the ledger says was traded with what the broker says is held (`STP-4`).

use chrono::{DateTime, TimeZone, Utc};
use om_broker::{ist_offset, BrokerTradeSnapshot, PositionEntry};
use om_domain::{Exchange, Product};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Start of the period that the broker's trade list and intraday quantities describe.
///
/// Kite lists today's trades only. The Paper Engine has no end of day and lists every trade since
/// it was created. In both cases the period starts at the oldest listed trade or at midnight IST,
/// whichever is earlier; ledger fills from before it are already in the overnight quantity.
pub(super) fn comparison_window_start(
    broker_trades: &[BrokerTradeSnapshot],
    now_utc: DateTime<Utc>,
) -> DateTime<Utc> {
    let midnight = start_of_ist_day(now_utc);
    broker_trades
        .iter()
        .map(|t| t.fill_timestamp_utc)
        .min()
        .map_or(midnight, |oldest| oldest.min(midnight))
}

/// Midnight IST at the start of the day containing `now_utc`.
pub(crate) fn start_of_ist_day(now_utc: DateTime<Utc>) -> DateTime<Utc> {
    let ist = ist_offset();
    let midnight = now_utc
        .with_timezone(&ist)
        .date_naive()
        .and_time(chrono::NaiveTime::MIN);
    // A fixed offset has no gaps or overlaps, so there is always exactly one answer.
    ist.from_local_datetime(&midnight)
        .single()
        .map_or(now_utc, |t| t.with_timezone(&Utc))
}

/// `EXCHANGE:SYMBOL:PRODUCT`. One function builds this so a resume and a later compare agree.
pub(crate) fn position_instrument_key(
    exchange: Exchange,
    symbol: &str,
    product: Product,
) -> String {
    format!("{exchange:?}:{symbol}:{product:?}")
}

/// One instrument on which OM and the broker disagree about the traded quantity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionMismatch {
    /// `EXCHANGE:SYMBOL:PRODUCT`.
    pub instrument: String,
    pub ledger_quantity: i64,
    pub broker_quantity: i64,
}

impl PositionMismatch {
    pub(crate) fn difference(&self) -> i64 {
        self.broker_quantity - self.ledger_quantity
    }
}

impl std::fmt::Display for PositionMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} ledger_intraday_qty={} != broker_intraday_qty={}",
            self.instrument, self.ledger_quantity, self.broker_quantity
        )
    }
}

/// Instruments whose net traded quantity differs between the ledger and the broker.
///
/// The broker's side is `quantity - overnight_quantity`: what changed during the period that
/// `ledger_net` must also cover.
pub fn detect_position_mismatches(
    ledger_net: &HashMap<(Exchange, String, Product), i64>,
    broker_positions: &[PositionEntry],
) -> Vec<PositionMismatch> {
    // Keyed by display name so that the output order is stable.
    let mut net: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for ((exchange, symbol, product), qty) in ledger_net {
        net.entry(position_instrument_key(*exchange, symbol, *product))
            .or_default()
            .0 += qty;
    }
    for p in broker_positions {
        let symbol = p.tradingsymbol.to_ascii_uppercase();
        net.entry(position_instrument_key(p.exchange, &symbol, p.product))
            .or_default()
            .1 += p.quantity - p.overnight_quantity;
    }
    net.into_iter()
        .filter(|(_, (ledger, broker))| ledger != broker)
        .map(|(instrument, (ledger, broker))| PositionMismatch {
            instrument,
            ledger_quantity: ledger,
            broker_quantity: broker,
        })
        .collect()
}
