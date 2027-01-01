//! `OM_DEMO=1`: enough sample data to try OM without an account, a download or the Keychain.

use chrono::{NaiveTime, Utc};
use om_broker::{ist_offset, parse_kite_instruments_csv, InstrumentParseReport, MarketCalendar};
use om_domain::Exchange;
use om_storage::SecretString;

/// Real NSE names and tokens, invented prices.
const SAMPLE: &str = include_str!("../../../../config/demo-instruments.csv");

/// Signs the demo ledger. Public on purpose: the demo holds nothing worth protecting.
pub fn audit_key() -> SecretString {
    SecretString::new("om-demo-key-not-secret")
}

pub fn instruments() -> Result<InstrumentParseReport, String> {
    let today = Utc::now().with_timezone(&ist_offset()).date_naive();
    parse_kite_instruments_csv(SAMPLE, today).map_err(|e| format!("bad demo instruments: {e}"))
}

/// The sample prices, in the form of `OM_PAPER_SEED_QUOTES`.
pub fn quotes() -> String {
    SAMPLE
        .lines()
        .skip(1)
        .filter_map(|line| {
            let cell: Vec<_> = line.split(',').collect();
            Some(format!(
                "{}:{}={}",
                cell.get(11)?,
                cell.get(2)?,
                cell.get(4)?
            ))
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Opens NSE all day for a week, so demo orders fill at night, on holidays, and after midnight if the
/// demo is left running.
pub fn open_market_all_week(calendar: &mut MarketCalendar) {
    let midnight = NaiveTime::MIN;
    let last_moment = NaiveTime::from_hms_nano_opt(23, 59, 59, 999_999_999).expect("a valid time");
    let today = Utc::now().with_timezone(&ist_offset()).date_naive();
    for date in today.iter_days().take(7) {
        calendar.holidays.remove(&(Exchange::NSE, date));
        calendar.add_special_session(Exchange::NSE, date, midnight, last_moment);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::paper::SimulatedPrices;
    use om_core::MarketHub;

    #[test]
    fn every_sample_instrument_has_a_price() {
        let report = instruments().unwrap();
        assert_eq!(report.instruments.len(), 20);
        assert_eq!(report.skipped_malformed, 0);
        let hub = MarketHub::new(5, MarketCalendar::default(), None);
        hub.load_instruments(report.instruments, None);
        SimulatedPrices::parse(&quotes(), &hub).unwrap();
        assert_eq!(quotes().split(',').count(), 20);
    }

    #[test]
    fn the_demo_keeps_trading_after_midnight_and_on_holidays() {
        let mut calendar = MarketCalendar::default();
        let now = Utc::now();
        let today = now.with_timezone(&ist_offset()).date_naive();
        calendar.holidays.insert((Exchange::NSE, today));
        calendar
            .holidays
            .insert((Exchange::NSE, today.succ_opt().unwrap()));
        open_market_all_week(&mut calendar);
        for hours in 0..=6 * 24 {
            let at = now + chrono::Duration::hours(hours);
            assert_eq!(
                om_broker::market_hours_status_ist(Exchange::NSE, at, &calendar),
                om_broker::MarketHoursStatus::Open,
                "after {hours} h"
            );
        }
    }
}
