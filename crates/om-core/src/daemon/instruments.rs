//! Loading the day's instrument master.

use chrono::Utc;
use om_broker::{
    ist_offset, load_instruments_from_sqlite, parse_kite_instruments_csv,
    save_instruments_to_sqlite,
};
use om_core::MarketHub;
use om_storage::Ledger;
use std::path::Path;

/// Loads instruments from `csv` if given, otherwise from the copy saved last time.
pub fn load(csv: Option<&Path>, ledger: &Ledger, hub: &MarketHub) -> Result<(), String> {
    let instruments = match csv {
        Some(path) => {
            let shown = path.display();
            let raw = std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read instruments '{shown}': {e}"))?;
            // Exchange days are IST days. In UTC the date is a day behind until 05:30 IST.
            let today = Utc::now().with_timezone(&ist_offset()).date_naive();
            let report = parse_kite_instruments_csv(&raw, today)
                .map_err(|e| format!("cannot parse instruments '{shown}': {e}"))?;
            save_instruments_to_sqlite(ledger.connection(), &report.instruments)
                .map_err(|e| format!("cannot save instruments: {e}"))?;
            report.instruments
        }
        None => load_instruments_from_sqlite(ledger.connection())
            .map_err(|e| format!("cannot load saved instruments: {e}"))?,
    };
    let valid_date = instruments.iter().map(|i| i.valid_date).max();
    hub.load_instruments(instruments, valid_date);
    Ok(())
}
