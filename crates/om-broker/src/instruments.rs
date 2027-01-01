use crate::adapter::BrokerError;
use crate::session::ist_offset;
use chrono::{DateTime, NaiveDate, Utc};
use om_domain::{Exchange, Instrument, InstrumentDiff};
use om_storage::Ledger;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Outcome of parsing Zerodha's daily `/instruments` CSV file (`MKT-1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstrumentParseReport {
    pub instruments: Vec<Instrument>,
    pub skipped_unsupported_exchange: usize,
    pub skipped_malformed: usize,
    /// Exact or metadata-only duplicate rows (e.g., `NIFTY 50` under `INDICES` & `NSE-INDICES`) cleanly collapsed.
    pub deduplicated_identical: usize,
    /// Instrument tokens whose duplicate rows conflicted on trading-critical fields (`exchange`, `tradingsymbol`,
    /// `instrument_type`, `lot_size`, `tick_size`, `expiry`, or `strike`) — quarantined out of `instruments` and flagged.
    pub conflicting_duplicates: Vec<u64>,
}

/// Guard rails preventing a corrupt, empty, or truncated `/instruments` download from wiping
/// the cached SQLite instrument master.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstrumentRefreshGuard {
    /// Minimum parsed instruments required before replacing the table (production default: 10,000).
    pub min_instruments: usize,
    /// Minimum required instruments per traded exchange on every download including the first.
    pub min_per_exchange: HashMap<Exchange, usize>,
    /// Maximum tolerated fraction of malformed rows (e.g. `0.05` = 5%).
    pub max_malformed_ratio: Decimal,
    /// Maximum tolerated fractional drop vs existing total SQLite row count (e.g. `0.50` = 50% drop).
    pub max_drop_ratio: Decimal,
    /// Apply `max_drop_ratio` only when existing cached count is at least this threshold.
    pub min_existing_for_drop_check: usize,
    /// Maximum tolerated fractional drop for any single exchange (e.g. losing all MCX rows).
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

    /// Overrides the required minimum instrument count per traded exchange.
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
    /// Exact Zerodha `instrument_type` filter (`"CE"`, `"PE"`, `"FUT"`, `"EQ"` — never substring/suffix).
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

/// Parses Zerodha Kite Connect's daily `/instruments` CSV into broker-agnostic `Instrument`s (`MKT-1`).
///
/// Expected columns:
/// `instrument_token,exchange_token,tradingsymbol,name,last_price,expiry,strike,tick_size,lot_size,instrument_type,segment,exchange`
///
/// Preserves `INDICES` segment rows (e.g., `NIFTY 50`, `INDIA VIX`) even when `tick_size == 0`
/// or `lot_size == 0`, while rejecting zero tick/lot on tradable segments.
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

        let Some(exchange) = Exchange::from_code(get(idx_exchange)) else {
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

        // Duplicate rows:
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

/// Validates a parsed instrument refresh against `InstrumentRefreshGuard` BEFORE deleting
/// any saved rows, then replaces the saved list in one transaction.
pub fn validate_and_save_instruments(
    ledger: &Ledger,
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

    let existing_by_exchange = ledger
        .instrument_counts()
        .map_err(|e| BrokerError::Storage(e.to_string()))?;
    let existing_usize: usize = existing_by_exchange.values().sum();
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

    // Enforce per-exchange minimums on EVERY download (including the very first one!)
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

    // Per-exchange drop guard (e.g. losing all MCX rows while overall drop is < 50%).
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

    ledger
        .replace_instruments(&report.instruments)
        .map_err(|e| BrokerError::Storage(e.to_string()))?;
    Ok(report.instruments.len())
}

/// Saves today's list after checking it against the default `InstrumentRefreshGuard`.
pub fn save_instruments(ledger: &Ledger, instruments: &[Instrument]) -> Result<usize, BrokerError> {
    let report = InstrumentParseReport {
        instruments: instruments.to_vec(),
        skipped_unsupported_exchange: 0,
        skipped_malformed: 0,
        deduplicated_identical: 0,
        conflicting_duplicates: Vec::new(),
    };
    validate_and_save_instruments(ledger, &report, &InstrumentRefreshGuard::default())
}

/// True only if the saved list is for today's IST trading date (`MKT-1`).
pub fn is_instrument_master_fresh(
    ledger: &Ledger,
    now_utc: DateTime<Utc>,
) -> Result<bool, BrokerError> {
    let today_ist = now_utc.with_timezone(&ist_offset()).date_naive();
    let saved = ledger
        .instruments_valid_date()
        .map_err(|e| BrokerError::Storage(e.to_string()))?;
    Ok(saved == Some(today_ist))
}

/// Fast local search across instruments by symbol, company name, exchange, expiry, strike,
/// and exact `instrument_type` (`MKT-2`).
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
                // Compare exact `instrument_type`, never symbol suffix (so "CE" never matches "RELIANCE"!).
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
