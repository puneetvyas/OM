//! Loading the day's instrument master.

use chrono::Utc;
use om_broker::{
    diff_instrument_masters, ist_offset, parse_kite_instruments_csv, save_instruments,
};
use om_core::MarketHub;
use om_storage::Ledger;
use std::path::Path;

/// Loads instruments from `csv` if given, otherwise from the copy saved last time.
pub fn load(csv: Option<&Path>, ledger: &Ledger, hub: &MarketHub) -> Result<(), String> {
    let previous = ledger
        .load_instruments()
        .map_err(|e| format!("cannot load saved instruments: {e}"))?;
    let (instruments, diff, conflicting_duplicates) = match csv {
        Some(path) => {
            let shown = path.display();
            let raw = std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read instruments '{shown}': {e}"))?;
            // Exchange days are IST days. In UTC the date is a day behind until 05:30 IST.
            let today = Utc::now().with_timezone(&ist_offset()).date_naive();
            let report = parse_kite_instruments_csv(&raw, today)
                .map_err(|e| format!("cannot parse instruments '{shown}': {e}"))?;
            let diff = (!previous.is_empty())
                .then(|| diff_instrument_masters(&previous, &report.instruments));
            save_instruments(ledger, &report.instruments)
                .map_err(|e| format!("cannot save instruments: {e}"))?;
            let conflicts = report.conflicting_duplicates;
            (report.instruments, diff, conflicts)
        }
        None => (previous, None, Vec::new()),
    };
    let valid_date = instruments.iter().map(|i| i.valid_date).max();
    hub.load_instruments_with_report(instruments, valid_date, diff, conflicting_duplicates);
    Ok(())
}
