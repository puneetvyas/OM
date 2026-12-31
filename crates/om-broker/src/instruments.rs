use crate::adapter::BrokerError;
use crate::session::ist_offset;
use chrono::{DateTime, NaiveDate, Utc};
use om_domain::{Exchange, Instrument, InstrumentDiff};
use rusqlite::{params, Connection};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Outcome of parsing Zerodha's daily `/instruments` CSV file (`MKT-1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstrumentParseReport {
    pub instruments: Vec<Instrument>,
    pub skipped_unsupported_exchange: usize,
    pub skipped_malformed: usize,
}

/// Complete diff between yesterday's cached instrument master and today's refresh (`MKT-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstrumentMasterDiff {
    pub previous_count: usize,
    pub current_count: usize,
    pub changed: Vec<InstrumentDiff>,
    pub added_tokens: Vec<u64>,
    pub removed_tokens: Vec<u64>,
}

impl InstrumentMasterDiff {
    pub fn has_material_changes(&self) -> bool {
        !self.changed.is_empty() || !self.added_tokens.is_empty() || !self.removed_tokens.is_empty()
    }
}

/// Filter parameters for fast local instrument search (`MKT-2`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstrumentSearchQuery {
    pub text: Option<String>,
    pub exchange: Option<Exchange>,
    pub expiry: Option<NaiveDate>,
    pub strike: Option<Decimal>,
    /// Optional option type suffix filter (`"CE"` or `"PE"`).
    pub option_type: Option<String>,
    pub limit: usize,
}

/// Parses RFC-4180 CSV fields (supports quoted fields containing commas and escaped `""`).
fn parse_csv_row(line: &str) -> Vec<String> {
    let mut fields = Vec::with_capacity(12);
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(c);
            }
        } else if c == '"' && current.is_empty() {
            in_quotes = true;
        } else if c == ',' {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(c);
        }
    }
    fields.push(current);
    fields
}

fn parse_exchange(raw: &str) -> Option<Exchange> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "NSE" => Some(Exchange::NSE),
        "BSE" => Some(Exchange::BSE),
        "NFO" => Some(Exchange::NFO),
        "BFO" => Some(Exchange::BFO),
        "CDS" => Some(Exchange::CDS),
        "MCX" => Some(Exchange::MCX),
        _ => None,
    }
}

/// Parses Zerodha Kite Connect's daily `/instruments` CSV into broker-agnostic `Instrument`s (`MKT-1`).
///
/// Expected columns:
/// `instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange`
pub fn parse_kite_instruments_csv(
    csv_body: &str,
    valid_date: NaiveDate,
) -> Result<InstrumentParseReport, BrokerError> {
    let mut lines = csv_body.lines();
    let header_line = lines
        .next()
        .ok_or_else(|| BrokerError::Parse("empty instruments CSV".into()))?;
    let headers = parse_csv_row(header_line.trim_end_matches('\r'));
    let col = |name: &str| -> Result<usize, BrokerError> {
        headers
            .iter()
            .position(|h| h.trim() == name)
            .ok_or_else(|| BrokerError::Parse(format!("instruments CSV missing column '{name}'")))
    };

    let idx_token = col("instrument_token")?;
    let idx_symbol = col("tradingsymbol")?;
    let idx_name = col("name")?;
    let idx_expiry = col("expiry")?;
    let idx_strike = col("strike")?;
    let idx_tick = col("tick_size")?;
    let idx_lot = col("lot_size")?;
    let idx_inst_type = col("instrument_type")?;
    let idx_exchange = col("exchange")?;

    let mut instruments = Vec::new();
    let mut skipped_unsupported_exchange = 0usize;
    let mut skipped_malformed = 0usize;

    for raw_line in lines {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let cols = parse_csv_row(line);
        let get = |idx: usize| cols.get(idx).map(|s| s.trim()).unwrap_or("");

        let Some(exchange) = parse_exchange(get(idx_exchange)) else {
            skipped_unsupported_exchange += 1;
            continue;
        };

        let Ok(instrument_token) = get(idx_token).parse::<u64>() else {
            skipped_malformed += 1;
            continue;
        };
        let tradingsymbol = get(idx_symbol);
        if tradingsymbol.is_empty() {
            skipped_malformed += 1;
            continue;
        }
        let Ok(tick_size) = get(idx_tick).parse::<Decimal>() else {
            skipped_malformed += 1;
            continue;
        };
        let Ok(lot_size) = get(idx_lot).parse::<u32>() else {
            skipped_malformed += 1;
            continue;
        };
        if tick_size <= Decimal::ZERO || lot_size == 0 {
            skipped_malformed += 1;
            continue;
        }

        let expiry_raw = get(idx_expiry);
        let expiry = if expiry_raw.is_empty() {
            None
        } else {
            match NaiveDate::parse_from_str(expiry_raw, "%Y-%m-%d") {
                Ok(d) => Some(d),
                Err(_) => {
                    skipped_malformed += 1;
                    continue;
                }
            }
        };

        let inst_type = get(idx_inst_type);
        let strike_raw = get(idx_strike);
        let strike = if strike_raw.is_empty() {
            None
        } else {
            match strike_raw.parse::<Decimal>() {
                Ok(d) if d.is_zero() && !matches!(inst_type, "CE" | "PE") => None,
                Ok(d) if d.is_sign_negative() => {
                    skipped_malformed += 1;
                    continue;
                }
                Ok(d) => Some(d),
                Err(_) => {
                    skipped_malformed += 1;
                    continue;
                }
            }
        };

        let name_raw = get(idx_name);
        let name = (!name_raw.is_empty()).then(|| name_raw.to_string());

        instruments.push(Instrument {
            instrument_token,
            exchange,
            tradingsymbol: tradingsymbol.to_string(),
            name,
            expiry,
            strike,
            lot_size,
            tick_size,
            valid_date,
        });
    }

    Ok(InstrumentParseReport {
        instruments,
        skipped_unsupported_exchange,
        skipped_malformed,
    })
}

/// Computes all lot-size, tick-size, expiry, addition, and removal diffs in O(N) (`MKT-1`).
pub fn diff_instrument_masters(
    previous: &[Instrument],
    current: &[Instrument],
) -> InstrumentMasterDiff {
    let prev_map: HashMap<u64, &Instrument> =
        previous.iter().map(|i| (i.instrument_token, i)).collect();
    let curr_map: HashMap<u64, &Instrument> =
        current.iter().map(|i| (i.instrument_token, i)).collect();

    let mut changed = Vec::new();
    let mut added_tokens = Vec::new();
    for inst in current {
        match prev_map.get(&inst.instrument_token) {
            Some(old) => {
                if let Some(diff) = old.diff(inst) {
                    changed.push(diff);
                }
            }
            None => added_tokens.push(inst.instrument_token),
        }
    }

    let mut removed_tokens: Vec<u64> = previous
        .iter()
        .filter(|old| !curr_map.contains_key(&old.instrument_token))
        .map(|old| old.instrument_token)
        .collect();

    changed.sort_by_key(|d| d.instrument_token);
    added_tokens.sort_unstable();
    removed_tokens.sort_unstable();

    InstrumentMasterDiff {
        previous_count: previous.len(),
        current_count: current.len(),
        changed,
        added_tokens,
        removed_tokens,
    }
}

/// Atomically replaces the cached `instruments` snapshot in SQLite inside one transaction (`MKT-1`).
pub fn save_instruments_to_sqlite(
    conn: &mut Connection,
    instruments: &[Instrument],
) -> Result<usize, BrokerError> {
    let tx = conn
        .transaction()
        .map_err(|e| BrokerError::Storage(e.to_string()))?;
    tx.execute("DELETE FROM instruments", [])
        .map_err(|e| BrokerError::Storage(e.to_string()))?;
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO instruments (
                    instrument_token, exchange, tradingsymbol, name,
                    expiry, strike_dec, lot_size, tick_size_dec, valid_date
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .map_err(|e| BrokerError::Storage(e.to_string()))?;
        for inst in instruments {
            stmt.execute(params![
                inst.instrument_token as i64,
                inst.exchange.to_string(),
                inst.tradingsymbol,
                inst.name,
                inst.expiry.map(|d| d.format("%Y-%m-%d").to_string()),
                inst.strike.map(|s| s.to_string()),
                inst.lot_size as i64,
                inst.tick_size.to_string(),
                inst.valid_date.format("%Y-%m-%d").to_string(),
            ])
            .map_err(|e| BrokerError::Storage(e.to_string()))?;
        }
    }
    tx.commit()
        .map_err(|e| BrokerError::Storage(e.to_string()))?;
    Ok(instruments.len())
}

/// Loads all cached instruments from SQLite.
pub fn load_instruments_from_sqlite(conn: &Connection) -> Result<Vec<Instrument>, BrokerError> {
    let mut stmt = conn
        .prepare(
            "SELECT instrument_token, exchange, tradingsymbol, name,
                    expiry, strike_dec, lot_size, tick_size_dec, valid_date
             FROM instruments ORDER BY instrument_token ASC",
        )
        .map_err(|e| BrokerError::Storage(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
            ))
        })
        .map_err(|e| BrokerError::Storage(e.to_string()))?;

    let mut out = Vec::new();
    for row in rows {
        let (tok, ex_s, sym, name, exp_s, strike_s, lot, tick_s, valid_s) =
            row.map_err(|e| BrokerError::Storage(e.to_string()))?;
        let exchange = parse_exchange(&ex_s)
            .ok_or_else(|| BrokerError::Parse(format!("unknown exchange in SQLite: {ex_s}")))?;
        let expiry = exp_s
            .as_deref()
            .map(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d"))
            .transpose()
            .map_err(|e| BrokerError::Parse(e.to_string()))?;
        let strike = strike_s
            .as_deref()
            .map(|s| s.parse::<Decimal>())
            .transpose()
            .map_err(|e| BrokerError::Parse(e.to_string()))?;
        let tick_size = tick_s
            .parse::<Decimal>()
            .map_err(|e| BrokerError::Parse(e.to_string()))?;
        let valid_date = NaiveDate::parse_from_str(&valid_s, "%Y-%m-%d")
            .map_err(|e| BrokerError::Parse(e.to_string()))?;
        out.push(Instrument {
            instrument_token: tok as u64,
            exchange,
            tradingsymbol: sym,
            name,
            expiry,
            strike,
            lot_size: lot as u32,
            tick_size,
            valid_date,
        });
    }
    Ok(out)
}

/// Returns the latest `valid_date` present in SQLite's `instruments` table (for `MKT-1` / `ACC-3`).
pub fn latest_instrument_valid_date(conn: &Connection) -> Result<Option<NaiveDate>, BrokerError> {
    let raw: Option<String> = conn
        .query_row("SELECT MAX(valid_date) FROM instruments", [], |r| r.get(0))
        .map_err(|e| BrokerError::Storage(e.to_string()))?;
    raw.as_deref()
        .map(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d"))
        .transpose()
        .map_err(|e| BrokerError::Parse(e.to_string()))
}

/// True iff the cached SQLite instrument master matches today's IST trading date (`MKT-1`).
pub fn is_instrument_master_fresh(
    conn: &Connection,
    now_utc: DateTime<Utc>,
) -> Result<bool, BrokerError> {
    let today_ist = now_utc.with_timezone(&ist_offset()).date_naive();
    Ok(latest_instrument_valid_date(conn)? == Some(today_ist))
}

/// Fast local search across instruments by symbol, company name, exchange, expiry, strike, and option type (`MKT-2`).
pub fn search_instruments<'a>(
    instruments: &'a [Instrument],
    query: &InstrumentSearchQuery,
) -> Vec<&'a Instrument> {
    let text_needle = query
        .text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_uppercase);
    let opt_suffix = query
        .option_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_uppercase);
    let limit = if query.limit == 0 { 50 } else { query.limit };

    instruments
        .iter()
        .filter(|inst| {
            if let Some(ex) = query.exchange {
                if inst.exchange != ex {
                    return false;
                }
            }
            if let Some(exp) = query.expiry {
                if inst.expiry != Some(exp) {
                    return false;
                }
            }
            if let Some(st) = query.strike {
                if inst.strike != Some(st) {
                    return false;
                }
            }
            if let Some(ref suf) = opt_suffix {
                if !inst.tradingsymbol.to_ascii_uppercase().ends_with(suf) {
                    return false;
                }
            }
            if let Some(ref needle) = text_needle {
                let sym_match = inst.tradingsymbol.to_ascii_uppercase().contains(needle);
                let name_match = inst
                    .name
                    .as_deref()
                    .is_some_and(|n| n.to_ascii_uppercase().contains(needle));
                if !sym_match && !name_match {
                    return false;
                }
            }
            true
        })
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_CSV_DAY1: &str = "\
instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
408065,1594,INFY,\"INFOSYS, LTD.\",1500.0,,0,0.05,1,EQ,NSE,NSE\n\
12345678,48225,NIFTY26DEC25000CE,NIFTY,120.5,2026-12-31,25000,0.05,75,CE,NFO-OPT,NFO\n\
99999999,1111,EXPIRED26DEC,OLD,10.0,2026-12-24,0,0.05,50,FUT,NFO-FUT,NFO\n\
88888888,2222,SOMEGLOBAL,UNSUPPORTED,10.0,,0,0.01,1,EQ,GLOBAL,GLOBAL\n";

    const SAMPLE_CSV_DAY2: &str = "\
instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange\n\
408065,1594,INFY,\"INFOSYS, LTD.\",1510.0,,0,0.05,1,EQ,NSE,NSE\n\
12345678,48225,NIFTY26DEC25000CE,NIFTY,115.0,2026-12-31,25000,0.10,65,CE,NFO-OPT,NFO\n\
55555555,3333,NIFTY27JAN25500PE,NIFTY,200.0,2027-01-28,25500,0.05,65,PE,NFO-OPT,NFO\n";

    #[test]
    fn parses_quoted_csv_diffs_lot_and_tick_changes_and_persists_to_sqlite() {
        let day1 = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        let day2 = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();

        let r1 = parse_kite_instruments_csv(SAMPLE_CSV_DAY1, day1).unwrap();
        assert_eq!(r1.instruments.len(), 3);
        assert_eq!(r1.skipped_unsupported_exchange, 1);
        assert_eq!(r1.skipped_malformed, 0);
        assert_eq!(r1.instruments[0].name.as_deref(), Some("INFOSYS, LTD."));
        assert_eq!(r1.instruments[0].strike, None);
        assert_eq!(r1.instruments[1].strike, Some(Decimal::from(25000)));

        let r2 = parse_kite_instruments_csv(SAMPLE_CSV_DAY2, day2).unwrap();
        let diff = diff_instrument_masters(&r1.instruments, &r2.instruments);
        assert!(diff.has_material_changes());
        assert_eq!(diff.changed.len(), 1);
        assert_eq!(diff.changed[0].instrument_token, 12345678);
        assert_eq!(diff.changed[0].lot_size_changed, Some((75, 65)));
        assert_eq!(
            diff.changed[0].tick_size_changed,
            Some(("0.05".parse().unwrap(), "0.10".parse().unwrap()))
        );
        assert_eq!(diff.added_tokens, vec![55555555]);
        assert_eq!(diff.removed_tokens, vec![99999999]);

        // Persist to SQLite and check freshness + search (MKT-1, MKT-2).
        let mut conn = Connection::open_in_memory().unwrap();
        om_storage::migrations::run_migrations(&conn).unwrap();
        save_instruments_to_sqlite(&mut conn, &r2.instruments).unwrap();
        let loaded = load_instruments_from_sqlite(&conn).unwrap();
        assert_eq!(loaded.len(), 3);

        let dec31_ist = DateTime::parse_from_rfc3339("2026-12-31T09:10:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        let jan01_ist = DateTime::parse_from_rfc3339("2027-01-01T09:10:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        assert!(is_instrument_master_fresh(&conn, dec31_ist).unwrap());
        assert!(!is_instrument_master_fresh(&conn, jan01_ist).unwrap());

        let hits = search_instruments(
            &loaded,
            &InstrumentSearchQuery {
                text: Some("nifty".into()),
                exchange: Some(Exchange::NFO),
                expiry: Some(NaiveDate::from_ymd_opt(2027, 1, 28).unwrap()),
                strike: Some(Decimal::from(25500)),
                option_type: Some("PE".into()),
                limit: 10,
            },
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].tradingsymbol, "NIFTY27JAN25500PE");
    }
}
