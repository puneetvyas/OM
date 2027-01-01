//! Storage-agnostic analytical market history contract (`ADR-23`).
//!
//! ## Defined Storage Semantics
//!
//! 1. **Timestamp precision:** All timestamps are UTC (`DateTime<Utc>`) truncated to **microsecond
//!    precision** via [`normalize_utc_micros`], matching Parquet `TIMESTAMP(MICROS)` and DuckDB
//!    `TIMESTAMP` so in-memory and on-disk backends round-trip identically.
//! 2. **Ordering:**
//!    - [`MarketHistoryStore::query_ticks`] returns rows sorted strictly ascending by
//!      `(effective_timestamp_utc, sequence, instrument_token)`.
//!    - [`MarketHistoryStore::query_candles`] returns rows sorted strictly ascending by
//!      `(interval_start_utc, instrument_token)`.
//! 3. **Deduplication:**
//!    - Ticks deduplicate by natural key `(instrument_token, effective_timestamp_utc, sequence)`.
//!      Repeating an existing key is idempotent and counted in [`TickWriteResult::deduplicated`].
//!    - Candles deduplicate by `(instrument_token, interval, interval_start_utc)`.
//! 4. **Late-arriving ticks:**
//!    - A tick with `effective_timestamp_utc` strictly earlier than the highest timestamp already
//!      stored for `instrument_token` is **accepted** (never silently dropped), stored in sorted
//!      order, and reported in [`TickWriteResult::late_arrived`].
//! 5. **Historical candle corrections:**
//!    - Candles carry a monotonic `revision: u32` and `is_complete: bool`.
//!    - A higher `revision`, or completing a bar (`is_complete: false -> true`) at the same
//!      `revision`, replaces the stored candle (`updated`). An older `revision` or identical
//!      completed bar is ignored (`ignored_stale` / `unchanged`).
//! 6. **Trading sessions & partitioning:**
//!    - [`ist_trading_date`] maps any UTC timestamp to its Indian trading date (`UTC+05:30`,
//!      `YYYY-MM-DD`), defining the canonical partition key across backends.
//! 7. **Retention & durability:**
//!    - [`MarketHistoryStore::prune_ticks_before`] deletes only ticks with
//!      `effective_timestamp_utc < cutoff_utc` and leaves candles intact.
//!    - [`MarketHistoryHealth`] explicitly reports [`HistoryBackendKind`] and
//!      [`HistoryDurability`] so production services never silently fall back to volatile memory.

use chrono::{DateTime, FixedOffset, NaiveDate, Timelike, Utc};
use om_domain::{Exchange, Price};
use serde::{Deserialize, Serialize};
use thiserror::Error;

const IST_OFFSET_SECS: i32 = 5 * 3600 + 30 * 60;

/// Truncates a UTC timestamp to microsecond precision (discarding sub-microsecond nanoseconds)
/// so all backends store and compare identical timestamps.
pub fn normalize_utc_micros(ts: DateTime<Utc>) -> DateTime<Utc> {
    let micros = ts.nanosecond() / 1_000;
    ts.with_nanosecond(micros * 1_000).unwrap_or(ts)
}

/// Canonical IST (`UTC+05:30`) trading date for partitioning and session queries.
pub fn ist_trading_date(ts: DateTime<Utc>) -> NaiveDate {
    let ist = FixedOffset::east_opt(IST_OFFSET_SECS).expect("valid IST offset");
    ts.with_timezone(&ist).date_naive()
}

/// Explicit backend identifier. Production callers MUST configure this explicitly and refuse
/// silent fallback to [`Self::InMemory`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HistoryBackendKind {
    InMemory,
    DuckDbParquet,
}

/// Explicit durability classification reported in [`MarketHistoryHealth`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HistoryDurability {
    VolatileInMemory,
    DurableOnDisk,
}

/// Explicit error semantics for analytical market history storage.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum MarketHistoryError {
    #[error("invalid market history record: {0}")]
    InvalidRecord(String),
    #[error("invalid market history query: {0}")]
    InvalidQuery(String),
    #[error("market history backend unavailable: {0}")]
    Unavailable(String),
    #[error("market history storage I/O failure: {0}")]
    StorageIo(String),
    #[error("market history data corruption detected: {0}")]
    Corrupted(String),
}

/// Supported OHLCV bar intervals for R1 charts and R3 backtests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum CandleInterval {
    Minute1,
    Minute5,
    Minute15,
    Hour1,
    Day1,
}

impl CandleInterval {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minute1 => "1m",
            Self::Minute5 => "5m",
            Self::Minute15 => "15m",
            Self::Hour1 => "1h",
            Self::Day1 => "1d",
        }
    }

    pub fn duration_secs(self) -> i64 {
        match self {
            Self::Minute1 => 60,
            Self::Minute5 => 300,
            Self::Minute15 => 900,
            Self::Hour1 => 3600,
            Self::Day1 => 86_400,
        }
    }
}

/// Storage-agnostic raw tick record using exact [`Price`] values and UTC microsecond timestamps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickRecord {
    pub instrument_token: u64,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    /// Exchange timestamp if provided by feed; otherwise `None` (falls back to `received_utc`).
    pub exchange_timestamp_utc: Option<DateTime<Utc>>,
    /// Local daemon receipt timestamp in UTC.
    pub received_utc: DateTime<Utc>,
    /// Optional tie-breaker sequence within the same microsecond (0 when unspecified).
    pub sequence: u32,
    pub last_price: Price,
    pub last_traded_qty: Option<u64>,
    pub volume_traded: Option<u64>,
    pub oi: Option<u64>,
    pub best_bid: Option<Price>,
    pub best_bid_qty: Option<u64>,
    pub best_ask: Option<Price>,
    pub best_ask_qty: Option<u64>,
}

impl TickRecord {
    /// Canonical event timestamp normalized to UTC microseconds.
    pub fn effective_timestamp_utc(&self) -> DateTime<Utc> {
        normalize_utc_micros(self.exchange_timestamp_utc.unwrap_or(self.received_utc))
    }

    /// Returns a normalized copy with UTC timestamps truncated to microseconds and uppercase symbol.
    pub fn normalized(&self) -> Result<Self, MarketHistoryError> {
        if self.instrument_token == 0 {
            return Err(MarketHistoryError::InvalidRecord(
                "instrument_token must be non-zero".into(),
            ));
        }
        let sym = self.tradingsymbol.trim().to_ascii_uppercase();
        if sym.is_empty() {
            return Err(MarketHistoryError::InvalidRecord(
                "tradingsymbol must not be empty".into(),
            ));
        }
        Ok(Self {
            instrument_token: self.instrument_token,
            exchange: self.exchange,
            tradingsymbol: sym,
            exchange_timestamp_utc: self.exchange_timestamp_utc.map(normalize_utc_micros),
            received_utc: normalize_utc_micros(self.received_utc),
            sequence: self.sequence,
            last_price: self.last_price,
            last_traded_qty: self.last_traded_qty,
            volume_traded: self.volume_traded,
            oi: self.oi,
            best_bid: self.best_bid,
            best_bid_qty: self.best_bid_qty,
            best_ask: self.best_ask,
            best_ask_qty: self.best_ask_qty,
        })
    }
}

/// Storage-agnostic OHLCV candle supporting monotonic historical corrections (`revision`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandleRecord {
    pub instrument_token: u64,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub interval: CandleInterval,
    pub interval_start_utc: DateTime<Utc>,
    pub open: Price,
    pub high: Price,
    pub low: Price,
    pub close: Price,
    pub volume: u64,
    pub oi: Option<u64>,
    pub is_complete: bool,
    /// Monotonic revision number (0 = initial bar; higher values represent exchange/historical corrections).
    pub revision: u32,
}

impl CandleRecord {
    pub fn normalized(&self) -> Result<Self, MarketHistoryError> {
        if self.instrument_token == 0 {
            return Err(MarketHistoryError::InvalidRecord(
                "instrument_token must be non-zero".into(),
            ));
        }
        let sym = self.tradingsymbol.trim().to_ascii_uppercase();
        if sym.is_empty() {
            return Err(MarketHistoryError::InvalidRecord(
                "tradingsymbol must not be empty".into(),
            ));
        }
        if self.high < self.low
            || self.high < self.open
            || self.high < self.close
            || self.low > self.open
            || self.low > self.close
        {
            return Err(MarketHistoryError::InvalidRecord(format!(
                "invalid OHLC bounds: O={} H={} L={} C={}",
                self.open, self.high, self.low, self.close
            )));
        }
        Ok(Self {
            instrument_token: self.instrument_token,
            exchange: self.exchange,
            tradingsymbol: sym,
            interval: self.interval,
            interval_start_utc: normalize_utc_micros(self.interval_start_utc),
            open: self.open,
            high: self.high,
            low: self.low,
            close: self.close,
            volume: self.volume,
            oi: self.oi,
            is_complete: self.is_complete,
            revision: self.revision,
        })
    }
}

/// Half-open UTC time range `[start_utc, end_utc)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeRange {
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
}

impl TimeRange {
    pub fn new(
        start_utc: DateTime<Utc>,
        end_utc: DateTime<Utc>,
    ) -> Result<Self, MarketHistoryError> {
        let start = normalize_utc_micros(start_utc);
        let end = normalize_utc_micros(end_utc);
        if end < start {
            return Err(MarketHistoryError::InvalidQuery(format!(
                "time range end ({end}) is before start ({start})"
            )));
        }
        Ok(Self {
            start_utc: start,
            end_utc: end,
        })
    }

    pub fn contains(&self, ts: DateTime<Utc>) -> bool {
        let t = normalize_utc_micros(ts);
        t >= self.start_utc && t < self.end_utc
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickQuery {
    pub instrument_token: u64,
    pub range: TimeRange,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandleQuery {
    pub instrument_token: u64,
    pub interval: CandleInterval,
    pub range: TimeRange,
    pub include_incomplete: bool,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickWriteResult {
    pub inserted: usize,
    pub deduplicated: usize,
    pub late_arrived: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandleWriteResult {
    pub inserted: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub ignored_stale: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneResult {
    pub ticks_deleted: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Rolling retention window for raw ticks in days (`OD-5`: default 30 days).
    pub max_tick_days: u16,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self { max_tick_days: 30 }
    }
}

impl RetentionPolicy {
    /// Returns the UTC timestamp strictly before which raw ticks should be pruned.
    pub fn tick_cutoff(self, now_utc: DateTime<Utc>) -> DateTime<Utc> {
        normalize_utc_micros(now_utc - chrono::Duration::days(i64::from(self.max_tick_days)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketHistoryHealth {
    pub backend: HistoryBackendKind,
    pub durability: HistoryDurability,
    pub healthy: bool,
    pub total_ticks: u64,
    pub total_candles: u64,
    pub last_error: Option<String>,
}

/// Storage-agnostic analytical history store (`ADR-23`).
///
/// Implementations must be thread-safe (`Send + Sync`) so background writers and UI/CLI query
/// readers can share one store instance without coupling to DuckDB or Parquet types.
pub trait MarketHistoryStore: Send + Sync {
    fn backend_kind(&self) -> HistoryBackendKind;

    /// Appends a batch of ticks with exact deduplication and late-arrival reporting.
    fn append_ticks(&self, ticks: &[TickRecord]) -> Result<TickWriteResult, MarketHistoryError>;

    /// Upserts OHLCV candles honoring monotonic `revision` and `is_complete` corrections.
    fn upsert_candles(
        &self,
        candles: &[CandleRecord],
    ) -> Result<CandleWriteResult, MarketHistoryError>;

    /// Returns ticks matching `query`, sorted strictly ascending by
    /// `(effective_timestamp_utc, sequence, instrument_token)`.
    fn query_ticks(&self, query: &TickQuery) -> Result<Vec<TickRecord>, MarketHistoryError>;

    /// Returns candles matching `query`, sorted strictly ascending by
    /// `(interval_start_utc, instrument_token)`.
    fn query_candles(&self, query: &CandleQuery) -> Result<Vec<CandleRecord>, MarketHistoryError>;

    /// Prunes raw ticks strictly older than `cutoff_utc` (candles are retained).
    fn prune_ticks_before(
        &self,
        cutoff_utc: DateTime<Utc>,
    ) -> Result<PruneResult, MarketHistoryError>;

    /// Flushes any buffered analytical writes to durable storage (no-op for in-memory stores).
    fn flush(&self) -> Result<(), MarketHistoryError> {
        Ok(())
    }

    /// Reports explicit backend identity, durability, counts, and health state.
    fn health(&self) -> MarketHistoryHealth;
}
