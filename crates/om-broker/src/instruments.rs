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
    /// Exact or metadata-only duplicate rows (e.g., `NIFTY 50` under `INDICES` & `NSE-INDICES`) cleanly collapsed (R2-SF5, R4-1).
    pub deduplicated_identical: usize,
    /// Instrument tokens whose duplicate rows conflicted on trading-critical fields (`exchange`, `tradingsymbol`,
    /// `instrument_type`, `lot_size`, `tick_size`, `expiry`, or `strike`) — quarantined out of `instruments` and flagged (R3-5, R4-1).
    pub conflicting_duplicates: Vec<u64>,
}

/// Guard rails preventing a corrupt, empty, or truncated `/instruments` download from wiping
/// the cached SQLite instrument master (MF-6, R2-SF4, R3-4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstrumentRefreshGuard {
    /// Minimum parsed instruments required before replacing the table (production default: 10,000).
    pub min_instruments: usize,
    /// Minimum required instruments per traded exchange on every download including the first (R3-4).
    pub min_per_exchange: HashMap<Exchange, usize>,
    /// Maximum tolerated fraction of malformed rows (e.g. `0.05` = 5%).
    pub max_malformed_ratio: Decimal,
    /// Maximum tolerated fractional drop vs existing total SQLite row count (e.g. `0.50` = 50% drop).
    pub max_drop_ratio: Decimal,
    /// Apply `max_drop_ratio` only when existing cached count is at least this threshold.
    pub min_existing_for_drop_check: usize,
    /// Maximum tolerated fractional drop for any single exchange (e.g. losing all MCX rows, R2-SF4).
    pub per_exchange_max_drop_ratio: Decimal,
    /// Apply `per_exchange_max_drop_ratio` to any exchange with at least this many existing rows.
    pub min_existing_per_exchange_for_drop_check: usize,
}

impl Default for InstrumentRefreshGuard {
    fn default() -> Self {
        let mut min_per_exchange = HashMap::new();
        min_per_exchange.insert(Exchange::NSE, 1_000);
        min_per_exchange.insert(Exchange::NFO, 1_000);
        min_per_exchange.insert(Exchange::BSE, 500);
        min_per_exchange.insert(Exchange::MCX, 100);
        Self {
            min_instruments: 10_000,
            min_per_exchange,
            max_malformed_ratio: Decimal::new(5, 2), // 5%
            max_drop_ratio: Decimal::new(50, 2),     // 50%
            min_existing_for_drop_check: 10,
            per_exchange_max_drop_ratio: Decimal::new(50, 2), // 50% per exchange
            min_existing_per_exchange_for_drop_check: 5,
        }
    }
}

impl InstrumentRefreshGuard {
    /// Guard preset with a smaller minimum row threshold and no default per-exchange floor
    /// for unit tests with compact fixture CSVs.
    pub fn with_min_instruments(min_instruments: usize) -> Self {
        Self {
            min_instruments,
            min_per_exchange: HashMap::new(),
            ..Self::default()
        }
    }

    /// Overrides the required minimum instrument count per traded exchange (`R3-4`).
    pub fn with_min_per_exchange(mut self, min_per_exchange: HashMap<Exchange, usize>) -> Self {
        self.min_per_exchange = min_per_exchange;
        self
    }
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
    /// Exact Zerodha `instrument_type` filter (`"CE"`, `"PE"`, `"FUT"`, `"EQ"` — never substring/suffix, SF-I2).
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
///
/// Preserves `INDICES` segment rows (e.g., `NIFTY 50`, `INDIA VIX`) even when `tick_size == 0`
/// or `lot_size == 0` (SF-I1), while rejecting zero tick/lot on tradable segments.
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
    let idx_segment = col("segment")?;
    let idx_exchange = col("exchange")?;

    let mut instruments: Vec<Instrument> = Vec::new();
    let mut seen_tokens: HashMap<u64, usize> = HashMap::new();
    let mut quarantined_tokens: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut skipped_unsupported_exchange = 0usize;
    let mut skipped_malformed = 0usize;
    let mut deduplicated_identical = 0usize;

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

        let segment = get(idx_segment).to_string();
        let is_index = segment.eq_ignore_ascii_case("INDICES");
        if tick_size.is_sign_negative()
            || (!is_index && (tick_size <= Decimal::ZERO || lot_size == 0))
        {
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

        let inst = Instrument {
            instrument_token,
            exchange,
            tradingsymbol: tradingsymbol.to_string(),
            name,
            instrument_type: inst_type.to_string(),
            segment,
            expiry,
            strike,
            lot_size,
            tick_size,
            valid_date,
        };

        // R2-SF5, R3-5 & R4-1:
        // Only quarantine a duplicate token when trading-critical fields differ:
        //   exchange, tradingsymbol, instrument_type, lot_size, tick_size, expiry, or strike.
        // If only non-trading metadata differs (e.g. NIFTY 50 listed under both `INDICES` and
        // `NSE-INDICES` segments), treat as a harmless duplicate and prefer keeping the `INDICES` row!
        if quarantined_tokens.contains(&instrument_token) {
            continue;
        }
        if let Some(&existing_idx) = seen_tokens.get(&instrument_token) {
            let existing = &instruments[existing_idx];
            let trading_fields_match = existing.exchange == inst.exchange
                && existing.tradingsymbol == inst.tradingsymbol
                && existing.instrument_type == inst.instrument_type
                && existing.lot_size == inst.lot_size
                && existing.tick_size == inst.tick_size
                && existing.expiry == inst.expiry
                && existing.strike == inst.strike;
            if trading_fields_match {
                if !existing.segment.eq_ignore_ascii_case("INDICES")
                    && inst.segment.eq_ignore_ascii_case("INDICES")
                {
                    instruments[existing_idx] = inst;
                }
                deduplicated_identical += 1;
            } else {
                quarantined_tokens.insert(instrument_token);
            }
            continue;
        }
        seen_tokens.insert(instrument_token, instruments.len());
        instruments.push(inst);
    }

    if !quarantined_tokens.is_empty() {
        instruments.retain(|inst| !quarantined_tokens.contains(&inst.instrument_token));
    }
    let mut conflicting_duplicates: Vec<u64> = quarantined_tokens.into_iter().collect();
    conflicting_duplicates.sort_unstable();
    Ok(InstrumentParseReport {
        instruments,
        skipped_unsupported_exchange,
        skipped_malformed,
        deduplicated_identical,
        conflicting_duplicates,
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

/// Validates a parsed instrument refresh against `InstrumentRefreshGuard` (MF-6) BEFORE deleting
/// any existing SQLite rows, then atomically replaces the `instruments` table in one transaction.
pub fn validate_and_save_instruments_to_sqlite(
    conn: &Connection,
    report: &InstrumentParseReport,
    guard: &InstrumentRefreshGuard,
) -> Result<usize, BrokerError> {
    let min_req = guard.min_instruments.max(1);
    if report.instruments.len() < min_req {
        return Err(BrokerError::Parse(format!(
            "refusing to wipe instrument master: parsed {} instruments (minimum required {min_req})",
            report.instruments.len()
        )));
    }

    let total_evaluated = report.instruments.len() + report.skipped_malformed;
    if total_evaluated > 0 {
        let malformed_ratio =
            Decimal::from(report.skipped_malformed) / Decimal::from(total_evaluated);
        if malformed_ratio > guard.max_malformed_ratio {
            return Err(BrokerError::Parse(format!(
                "refusing to replace instrument master: malformed ratio {} exceeds limit {} ({}/{})",
                malformed_ratio,
                guard.max_malformed_ratio,
                report.skipped_malformed,
                total_evaluated
            )));
        }
    }

    let existing_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM instruments", [], |r| r.get(0))
        .map_err(|e| BrokerError::Storage(e.to_string()))?;
    let existing_usize = existing_count.max(0) as usize;
    if existing_usize >= guard.min_existing_for_drop_check
        && report.instruments.len() < existing_usize
    {
        let drop_ratio = Decimal::from(existing_usize - report.instruments.len())
            / Decimal::from(existing_usize);
        if drop_ratio > guard.max_drop_ratio {
            return Err(BrokerError::Parse(format!(
                "refusing to replace instrument master: row count dropped from {existing_usize} to {} (drop ratio {drop_ratio} > limit {})",
                report.instruments.len(),
                guard.max_drop_ratio
            )));
        }
    }

    // R3-4: Enforce per-exchange minimums on EVERY download (including the very first one!)
    // so e.g. a truncated 100-row NSE-only file cannot pass as a healthy instrument master.
    let mut new_counts_by_exchange_enum: HashMap<Exchange, usize> = HashMap::new();
    let mut new_counts_by_exchange: HashMap<String, usize> = HashMap::new();
    for inst in &report.instruments {
        *new_counts_by_exchange_enum
            .entry(inst.exchange)
            .or_insert(0) += 1;
        *new_counts_by_exchange
            .entry(inst.exchange.to_string())
            .or_insert(0) += 1;
    }
    let mut required_exchanges: Vec<(Exchange, usize)> = guard
        .min_per_exchange
        .iter()
        .map(|(&ex, &min)| (ex, min))
        .collect();
    required_exchanges.sort_by_key(|(ex, _)| ex.to_string());
    for (ex, min_rows) in required_exchanges {
        let actual = new_counts_by_exchange_enum.get(&ex).copied().unwrap_or(0);
        if actual < min_rows {
            return Err(BrokerError::Parse(format!(
                "refusing to replace instrument master: exchange {ex} has {actual} rows (minimum required {min_rows})"
            )));
        }
    }

    // R2-SF4: Per-exchange drop guard (e.g. losing all MCX rows while overall drop is < 50%).
    let existing_by_exchange: Vec<(String, usize)> = {
        let mut stmt = conn
            .prepare("SELECT exchange, COUNT(*) FROM instruments GROUP BY exchange")
            .map_err(|e| BrokerError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(|e| BrokerError::Storage(e.to_string()))?;
        let mut v = Vec::new();
        for row in rows {
            let (ex, cnt) = row.map_err(|e| BrokerError::Storage(e.to_string()))?;
            v.push((ex, cnt.max(0) as usize));
        }
        v
    };
    for (ex, old_cnt) in existing_by_exchange {
        if old_cnt >= guard.min_existing_per_exchange_for_drop_check {
            let new_cnt = new_counts_by_exchange.get(&ex).copied().unwrap_or(0);
            if new_cnt < old_cnt {
                let ex_drop = Decimal::from(old_cnt - new_cnt) / Decimal::from(old_cnt);
                if ex_drop > guard.per_exchange_max_drop_ratio {
                    return Err(BrokerError::Parse(format!(
                        "refusing to replace instrument master: exchange {ex} dropped from {old_cnt} to {new_cnt} rows (drop ratio {ex_drop} > limit {})",
                        guard.per_exchange_max_drop_ratio
                    )));
                }
            }
        }
    }

    // No other transaction can be open: SQLite work on one connection is single-threaded here.
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| BrokerError::Storage(e.to_string()))?;
    tx.execute("DELETE FROM instruments", [])
        .map_err(|e| BrokerError::Storage(e.to_string()))?;
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO instruments (
                    instrument_token, exchange, tradingsymbol, name,
                    instrument_type, segment,
                    expiry, strike_dec, lot_size, tick_size_dec, valid_date
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )
            .map_err(|e| BrokerError::Storage(e.to_string()))?;
        for inst in &report.instruments {
            stmt.execute(params![
                inst.instrument_token as i64,
                inst.exchange.to_string(),
                inst.tradingsymbol,
                inst.name,
                inst.instrument_type,
                inst.segment,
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
    Ok(report.instruments.len())
}

/// Convenience wrapper saving a slice of `Instrument`s using the default production `InstrumentRefreshGuard`.
pub fn save_instruments_to_sqlite(
    conn: &Connection,
    instruments: &[Instrument],
) -> Result<usize, BrokerError> {
    let report = InstrumentParseReport {
        instruments: instruments.to_vec(),
        skipped_unsupported_exchange: 0,
        skipped_malformed: 0,
        deduplicated_identical: 0,
        conflicting_duplicates: Vec::new(),
    };
    validate_and_save_instruments_to_sqlite(conn, &report, &InstrumentRefreshGuard::default())
}

/// Loads all cached instruments from SQLite.
pub fn load_instruments_from_sqlite(conn: &Connection) -> Result<Vec<Instrument>, BrokerError> {
    let mut stmt = conn
        .prepare(
            "SELECT instrument_token, exchange, tradingsymbol, name,
                    instrument_type, segment,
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
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, String>(10)?,
            ))
        })
        .map_err(|e| BrokerError::Storage(e.to_string()))?;

    let mut out = Vec::new();
    for row in rows {
        let (tok, ex_s, sym, name, inst_type, segment, exp_s, strike_s, lot, tick_s, valid_s) =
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
            instrument_type: inst_type,
            segment,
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

/// Fast local search across instruments by symbol, company name, exchange, expiry, strike,
/// and exact `instrument_type` (`MKT-2`, SF-I2).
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
    let opt_type = query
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
            if let Some(ref wanted_type) = opt_type {
                // SF-I2: Compare exact `instrument_type`, never symbol suffix (so "CE" never matches "RELIANCE"!).
                if !inst.instrument_type.eq_ignore_ascii_case(wanted_type) {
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
