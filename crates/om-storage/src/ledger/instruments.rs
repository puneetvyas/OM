//! The saved instrument list. Whether a new download may replace it is decided in `om-broker`.

use super::{Ledger, StorageError};
use chrono::NaiveDate;
use om_domain::{Exchange, Instrument};
use rusqlite::params;
use rust_decimal::Decimal;
use std::collections::BTreeMap;

const DATE: &str = "%Y-%m-%d";

impl Ledger {
    /// Number of saved instruments on each exchange.
    pub fn instrument_counts(&self) -> Result<BTreeMap<String, usize>, StorageError> {
        let mut stmt = self
            .conn
            .prepare("SELECT exchange, COUNT(*) FROM instruments GROUP BY exchange")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?)))?;
        rows.map(|row| row.map(|(exchange, count)| (exchange, count.max(0) as usize)))
            .collect::<Result<_, _>>()
            .map_err(StorageError::from)
    }

    /// Replaces the whole list in one transaction.
    pub fn replace_instruments(&self, instruments: &[Instrument]) -> Result<(), StorageError> {
        // No other transaction can be open: one thread uses this connection.
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM instruments", [])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO instruments (
                    instrument_token, exchange, tradingsymbol, name,
                    instrument_type, segment,
                    expiry, strike_dec, lot_size, tick_size_dec, valid_date
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            for inst in instruments {
                stmt.execute(params![
                    inst.instrument_token as i64,
                    inst.exchange.to_string(),
                    inst.tradingsymbol,
                    inst.name,
                    inst.instrument_type,
                    inst.segment,
                    inst.expiry.map(|d| d.format(DATE).to_string()),
                    inst.strike.map(|s| s.to_string()),
                    inst.lot_size as i64,
                    inst.tick_size.to_string(),
                    inst.valid_date.format(DATE).to_string(),
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn load_instruments(&self) -> Result<Vec<Instrument>, StorageError> {
        let mut stmt = self.conn.prepare(
            "SELECT instrument_token, exchange, tradingsymbol, name,
                    instrument_type, segment,
                    expiry, strike_dec, lot_size, tick_size_dec, valid_date
             FROM instruments ORDER BY instrument_token ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let exchange: String = r.get(1)?;
            let expiry: Option<String> = r.get(6)?;
            let strike: Option<String> = r.get(7)?;
            out.push(Instrument {
                instrument_token: r.get::<_, i64>(0)? as u64,
                exchange: Exchange::from_code(&exchange)
                    .ok_or_else(|| invalid("exchange", &exchange))?,
                tradingsymbol: r.get(2)?,
                name: r.get(3)?,
                instrument_type: r.get(4)?,
                segment: r.get(5)?,
                expiry: expiry.as_deref().map(parse_date).transpose()?,
                strike: strike.as_deref().map(parse_decimal).transpose()?,
                lot_size: r.get::<_, i64>(8)? as u32,
                tick_size: parse_decimal(&r.get::<_, String>(9)?)?,
                valid_date: parse_date(&r.get::<_, String>(10)?)?,
            });
        }
        Ok(out)
    }

    /// Trading day of the saved list, or `None` if nothing is saved.
    pub fn instruments_valid_date(&self) -> Result<Option<NaiveDate>, StorageError> {
        let raw: Option<String> =
            self.conn
                .query_row("SELECT MAX(valid_date) FROM instruments", [], |r| r.get(0))?;
        raw.as_deref().map(parse_date).transpose()
    }
}

fn invalid(what: &str, raw: &str) -> StorageError {
    StorageError::Domain(format!("invalid {what} '{raw}' in instruments"))
}

fn parse_date(raw: &str) -> Result<NaiveDate, StorageError> {
    NaiveDate::parse_from_str(raw, DATE).map_err(|_| invalid("date", raw))
}

fn parse_decimal(raw: &str) -> Result<Decimal, StorageError> {
    raw.parse().map_err(|_| invalid("number", raw))
}
