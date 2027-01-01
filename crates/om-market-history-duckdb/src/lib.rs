//! Concrete DuckDB + partitioned ZSTD Parquet adapter implementing [`MarketHistoryStore`] (`ADR-23`).
//!
//! Architectural guarantees:
//! - Kept in its own crate outside `[workspace] default-members` so routine builds stay ~2s.
//! - Exact `DECIMAL(18, 4)` round-trip via `CAST(col AS VARCHAR)` -> [`Price::from_str_exact`]
//!   (zero floating-point values anywhere).
//! - Lossless UTC microsecond `BIGINT` timestamps (`timestamp_micros()`).
//! - Atomic ZSTD Parquet partition exports (`exchange=<EX>/date=<YYYY-MM-DD>/ticks.parquet.tmp` ->
//!   `std::fs::rename`) + explicit DuckDB `CHECKPOINT` on [`MarketHistoryStore::flush`].
//! - Verified against the exact same [`om_market_history::contract_tests`] suite as
//!   `InMemoryMarketHistoryStore`.

use chrono::{DateTime, NaiveDate, Utc};
use duckdb::{params, Connection, OptionalExt};
use om_domain::{Exchange, Price};
use om_market_history::{
    ist_trading_date, normalize_utc_micros, CandleInterval, CandleQuery, CandleRecord,
    CandleWriteResult, HistoryBackendKind, HistoryDurability, MarketHistoryError,
    MarketHistoryHealth, MarketHistoryStore, PruneResult, TickQuery, TickRecord, TickWriteResult,
};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Partition export summary returned by [`DuckDbMarketHistoryStore::export_ticks_parquet`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParquetExportSummary {
    pub partitions_written: Vec<PathBuf>,
    pub total_rows_exported: usize,
}

struct InnerState {
    conn: Connection,
    high_water_us: HashMap<u64, i64>,
    last_error: Option<String>,
}

/// Durable DuckDB + Parquet implementation of [`MarketHistoryStore`].
pub struct DuckDbMarketHistoryStore {
    data_dir: PathBuf,
    db_path: PathBuf,
    inner: Mutex<InnerState>,
}

impl DuckDbMarketHistoryStore {
    /// Opens or creates a durable DuckDB market history store under `data_dir`.
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, MarketHistoryError> {
        let data_dir = data_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&data_dir).map_err(|e| {
            MarketHistoryError::StorageIo(format!(
                "failed to create market history dir '{}': {e}",
                data_dir.display()
            ))
        })?;
        let db_path = data_dir.join("market_history.duckdb");
        let conn = Connection::open(&db_path).map_err(|e| {
            MarketHistoryError::StorageIo(format!(
                "failed to open DuckDB '{}': {e}",
                db_path.display()
            ))
        })?;
        init_schema(&conn)?;
        let high_water_us = load_high_water_marks(&conn)?;
        Ok(Self {
            data_dir,
            db_path,
            inner: Mutex::new(InnerState {
                conn,
                high_water_us,
                last_error: None,
            }),
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Atomically exports all stored ticks into ZSTD-compressed Parquet files partitioned by
    /// `exchange=<EX>/date=<IST_YYYY-MM-DD>/ticks.parquet` using write-to-`.tmp` + rename.
    pub fn export_ticks_parquet(&self) -> Result<ParquetExportSummary, MarketHistoryError> {
        let guard = self.inner.lock().map_err(|_| {
            MarketHistoryError::Unavailable("duckdb market history lock poisoned".into())
        })?;

        let mut stmt = guard
            .conn
            .prepare("SELECT DISTINCT exchange, ist_date FROM ticks ORDER BY exchange, ist_date")
            .map_err(map_duck_err)?;
        let partitions: Vec<(String, String)> = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(map_duck_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_duck_err)?;

        let mut written = Vec::with_capacity(partitions.len());
        let mut total_rows = 0usize;
        let parquet_root = self.data_dir.join("parquet");

        for (exchange, ist_date) in partitions {
            // Guard against path traversal if an unexpected value ever appeared.
            if !exchange.bytes().all(|b| b.is_ascii_alphanumeric())
                || NaiveDate::parse_from_str(&ist_date, "%Y-%m-%d").is_err()
            {
                return Err(MarketHistoryError::Corrupted(format!(
                    "invalid partition key exchange='{exchange}' ist_date='{ist_date}'"
                )));
            }
            let part_dir = parquet_root
                .join(format!("exchange={exchange}"))
                .join(format!("date={ist_date}"));
            std::fs::create_dir_all(&part_dir).map_err(|e| {
                MarketHistoryError::StorageIo(format!(
                    "failed to create parquet partition '{}': {e}",
                    part_dir.display()
                ))
            })?;
            let final_path = part_dir.join("ticks.parquet");
            let tmp_path = part_dir.join("ticks.parquet.tmp");
            if tmp_path.exists() {
                let _ = std::fs::remove_file(&tmp_path);
            }

            let count: i64 = guard
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM ticks WHERE exchange = ?1 AND ist_date = ?2",
                    params![exchange, ist_date],
                    |r| r.get(0),
                )
                .map_err(map_duck_err)?;

            let escaped_tmp = tmp_path.to_string_lossy().replace('\'', "''");
            let copy_sql = format!(
                "COPY (
                    SELECT instrument_token, exchange, tradingsymbol, ist_date,
                           effective_ts_us, exchange_ts_us, received_ts_us, sequence,
                           last_price, last_traded_qty, volume_traded, oi,
                           best_bid, best_bid_qty, best_ask, best_ask_qty
                    FROM ticks
                    WHERE exchange = '{exchange}' AND ist_date = '{ist_date}'
                    ORDER BY effective_ts_us ASC, sequence ASC, instrument_token ASC
                ) TO '{escaped_tmp}' (FORMAT PARQUET, COMPRESSION ZSTD)"
            );
            guard.conn.execute_batch(&copy_sql).map_err(map_duck_err)?;
            std::fs::rename(&tmp_path, &final_path).map_err(|e| {
                MarketHistoryError::StorageIo(format!(
                    "atomic rename '{}' -> '{}' failed: {e}",
                    tmp_path.display(),
                    final_path.display()
                ))
            })?;
            written.push(final_path);
            total_rows += count.max(0) as usize;
        }

        Ok(ParquetExportSummary {
            partitions_written: written,
            total_rows_exported: total_rows,
        })
    }
}

fn init_schema(conn: &Connection) -> Result<(), MarketHistoryError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS ticks (
            instrument_token UBIGINT NOT NULL,
            exchange VARCHAR NOT NULL,
            tradingsymbol VARCHAR NOT NULL,
            ist_date VARCHAR NOT NULL,
            effective_ts_us BIGINT NOT NULL,
            exchange_ts_us BIGINT,
            received_ts_us BIGINT NOT NULL,
            sequence UINTEGER NOT NULL,
            last_price DECIMAL(18, 4) NOT NULL,
            last_traded_qty UBIGINT,
            volume_traded UBIGINT,
            oi UBIGINT,
            best_bid DECIMAL(18, 4),
            best_bid_qty UBIGINT,
            best_ask DECIMAL(18, 4),
            best_ask_qty UBIGINT,
            PRIMARY KEY (instrument_token, effective_ts_us, sequence)
        );
        CREATE TABLE IF NOT EXISTS candles (
            instrument_token UBIGINT NOT NULL,
            exchange VARCHAR NOT NULL,
            tradingsymbol VARCHAR NOT NULL,
            interval VARCHAR NOT NULL,
            interval_start_us BIGINT NOT NULL,
            open DECIMAL(18, 4) NOT NULL,
            high DECIMAL(18, 4) NOT NULL,
            low DECIMAL(18, 4) NOT NULL,
            close DECIMAL(18, 4) NOT NULL,
            volume UBIGINT NOT NULL,
            oi UBIGINT,
            is_complete BOOLEAN NOT NULL,
            revision UINTEGER NOT NULL,
            PRIMARY KEY (instrument_token, interval, interval_start_us)
        );",
    )
    .map_err(map_duck_err)
}

fn load_high_water_marks(conn: &Connection) -> Result<HashMap<u64, i64>, MarketHistoryError> {
    let mut stmt = conn
        .prepare(
            "SELECT instrument_token, MAX(effective_ts_us) FROM ticks GROUP BY instrument_token",
        )
        .map_err(map_duck_err)?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, u64>(0)?, row.get::<_, i64>(1)?)))
        .map_err(map_duck_err)?;
    let mut map = HashMap::new();
    for r in rows {
        let (tok, max_us) = r.map_err(map_duck_err)?;
        map.insert(tok, max_us);
    }
    Ok(map)
}

fn map_duck_err(e: duckdb::Error) -> MarketHistoryError {
    MarketHistoryError::StorageIo(format!("duckdb error: {e}"))
}

fn exchange_to_str(ex: Exchange) -> &'static str {
    match ex {
        Exchange::NSE => "NSE",
        Exchange::BSE => "BSE",
        Exchange::NFO => "NFO",
        Exchange::BFO => "BFO",
        Exchange::CDS => "CDS",
        Exchange::MCX => "MCX",
    }
}

fn str_to_exchange(s: &str) -> Result<Exchange, MarketHistoryError> {
    match s {
        "NSE" => Ok(Exchange::NSE),
        "BSE" => Ok(Exchange::BSE),
        "NFO" => Ok(Exchange::NFO),
        "BFO" => Ok(Exchange::BFO),
        "CDS" => Ok(Exchange::CDS),
        "MCX" => Ok(Exchange::MCX),
        other => Err(MarketHistoryError::Corrupted(format!(
            "invalid exchange '{other}' in DuckDB"
        ))),
    }
}

fn str_to_interval(s: &str) -> Result<CandleInterval, MarketHistoryError> {
    match s {
        "1m" => Ok(CandleInterval::Minute1),
        "5m" => Ok(CandleInterval::Minute5),
        "15m" => Ok(CandleInterval::Minute15),
        "1h" => Ok(CandleInterval::Hour1),
        "1d" => Ok(CandleInterval::Day1),
        other => Err(MarketHistoryError::Corrupted(format!(
            "invalid candle interval '{other}' in DuckDB"
        ))),
    }
}

fn micros_to_utc(us: i64) -> Result<DateTime<Utc>, MarketHistoryError> {
    DateTime::<Utc>::from_timestamp_micros(us).ok_or_else(|| {
        MarketHistoryError::Corrupted(format!("invalid UTC microsecond timestamp: {us}"))
    })
}

fn parse_price(s: &str) -> Result<Price, MarketHistoryError> {
    Price::from_str_exact(s).map_err(|e| {
        MarketHistoryError::Corrupted(format!("corrupted decimal price '{s}' in DuckDB: {e}"))
    })
}

impl MarketHistoryStore for DuckDbMarketHistoryStore {
    fn backend_kind(&self) -> HistoryBackendKind {
        HistoryBackendKind::DuckDbParquet
    }

    fn append_ticks(&self, ticks: &[TickRecord]) -> Result<TickWriteResult, MarketHistoryError> {
        let mut normalized = Vec::with_capacity(ticks.len());
        for t in ticks {
            normalized.push(t.normalized()?);
        }

        let mut guard = self.inner.lock().map_err(|_| {
            MarketHistoryError::Unavailable("duckdb market history lock poisoned".into())
        })?;
        let mut result = TickWriteResult::default();
        if normalized.is_empty() {
            return Ok(result);
        }

        let mut seen_in_batch: BTreeSet<(u64, i64, u32)> = BTreeSet::new();
        let mut pending_hw: HashMap<u64, i64> = HashMap::new();

        guard
            .conn
            .execute_batch("BEGIN TRANSACTION")
            .map_err(map_duck_err)?;

        let tx_res: Result<(), MarketHistoryError> = (|| {
            for tick in normalized {
                let eff_dt = tick.effective_timestamp_utc();
                let eff_us = eff_dt.timestamp_micros();
                let key = (tick.instrument_token, eff_us, tick.sequence);
                if !seen_in_batch.insert(key) {
                    result.deduplicated += 1;
                    continue;
                }

                let exists: i64 = guard
                    .conn
                    .query_row(
                        "SELECT COUNT(*) FROM ticks
                         WHERE instrument_token = ?1 AND effective_ts_us = ?2 AND sequence = ?3",
                        params![tick.instrument_token, eff_us, tick.sequence],
                        |r| r.get(0),
                    )
                    .map_err(map_duck_err)?;
                if exists > 0 {
                    result.deduplicated += 1;
                    continue;
                }

                let prev_hw = pending_hw
                    .get(&tick.instrument_token)
                    .copied()
                    .or_else(|| guard.high_water_us.get(&tick.instrument_token).copied());
                if let Some(hw) = prev_hw {
                    if eff_us < hw {
                        result.late_arrived += 1;
                    }
                }
                let new_hw = prev_hw.map_or(eff_us, |hw| hw.max(eff_us));
                pending_hw.insert(tick.instrument_token, new_hw);

                let ist_date = ist_trading_date(eff_dt).format("%Y-%m-%d").to_string();
                guard
                    .conn
                    .execute(
                        "INSERT INTO ticks (
                            instrument_token, exchange, tradingsymbol, ist_date,
                            effective_ts_us, exchange_ts_us, received_ts_us, sequence,
                            last_price, last_traded_qty, volume_traded, oi,
                            best_bid, best_bid_qty, best_ask, best_ask_qty
                        ) VALUES (
                            ?1, ?2, ?3, ?4,
                            ?5, ?6, ?7, ?8,
                            CAST(?9 AS DECIMAL(18, 4)), ?10, ?11, ?12,
                            CAST(?13 AS DECIMAL(18, 4)), ?14, CAST(?15 AS DECIMAL(18, 4)), ?16
                        )",
                        params![
                            tick.instrument_token,
                            exchange_to_str(tick.exchange),
                            tick.tradingsymbol,
                            ist_date,
                            eff_us,
                            tick.exchange_timestamp_utc.map(|d| d.timestamp_micros()),
                            tick.received_utc.timestamp_micros(),
                            tick.sequence,
                            tick.last_price.to_string(),
                            tick.last_traded_qty,
                            tick.volume_traded,
                            tick.oi,
                            tick.best_bid.map(|p| p.to_string()),
                            tick.best_bid_qty,
                            tick.best_ask.map(|p| p.to_string()),
                            tick.best_ask_qty,
                        ],
                    )
                    .map_err(map_duck_err)?;
                result.inserted += 1;
            }
            Ok(())
        })();

        match tx_res {
            Ok(()) => {
                guard.conn.execute_batch("COMMIT").map_err(map_duck_err)?;
                for (tok, hw) in pending_hw {
                    guard.high_water_us.insert(tok, hw);
                }
                guard.last_error = None;
                Ok(result)
            }
            Err(e) => {
                let _ = guard.conn.execute_batch("ROLLBACK");
                guard.last_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    fn upsert_candles(
        &self,
        candles: &[CandleRecord],
    ) -> Result<CandleWriteResult, MarketHistoryError> {
        let mut normalized = Vec::with_capacity(candles.len());
        for c in candles {
            normalized.push(c.normalized()?);
        }

        let mut guard = self.inner.lock().map_err(|_| {
            MarketHistoryError::Unavailable("duckdb market history lock poisoned".into())
        })?;
        let mut result = CandleWriteResult::default();
        if normalized.is_empty() {
            return Ok(result);
        }

        guard
            .conn
            .execute_batch("BEGIN TRANSACTION")
            .map_err(map_duck_err)?;

        let tx_res: Result<(), MarketHistoryError> = (|| {
            for c in normalized {
                let start_us = c.interval_start_utc.timestamp_micros();
                let interval_s = c.interval.as_str();
                type ExistingCandleRow =
                    (String, String, String, String, u64, Option<u64>, bool, u32);
                let existing: Option<ExistingCandleRow> = guard
                    .conn
                    .query_row(
                        "SELECT CAST(open AS VARCHAR), CAST(high AS VARCHAR),
                                CAST(low AS VARCHAR), CAST(close AS VARCHAR),
                                volume, oi, is_complete, revision
                         FROM candles
                         WHERE instrument_token = ?1 AND interval = ?2 AND interval_start_us = ?3",
                        params![c.instrument_token, interval_s, start_us],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                                r.get(6)?,
                                r.get(7)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(map_duck_err)?;

                match existing {
                    None => {
                        guard
                            .conn
                            .execute(
                                "INSERT INTO candles (
                                    instrument_token, exchange, tradingsymbol, interval,
                                    interval_start_us, open, high, low, close,
                                    volume, oi, is_complete, revision
                                ) VALUES (
                                    ?1, ?2, ?3, ?4, ?5,
                                    CAST(?6 AS DECIMAL(18, 4)), CAST(?7 AS DECIMAL(18, 4)),
                                    CAST(?8 AS DECIMAL(18, 4)), CAST(?9 AS DECIMAL(18, 4)),
                                    ?10, ?11, ?12, ?13
                                )",
                                params![
                                    c.instrument_token,
                                    exchange_to_str(c.exchange),
                                    c.tradingsymbol,
                                    interval_s,
                                    start_us,
                                    c.open.to_string(),
                                    c.high.to_string(),
                                    c.low.to_string(),
                                    c.close.to_string(),
                                    c.volume,
                                    c.oi,
                                    c.is_complete,
                                    c.revision,
                                ],
                            )
                            .map_err(map_duck_err)?;
                        result.inserted += 1;
                    }
                    Some((o_s, h_s, l_s, c_s, vol, oi, is_complete, rev)) => {
                        let same = parse_price(&o_s)? == c.open
                            && parse_price(&h_s)? == c.high
                            && parse_price(&l_s)? == c.low
                            && parse_price(&c_s)? == c.close
                            && vol == c.volume
                            && oi == c.oi
                            && is_complete == c.is_complete
                            && rev == c.revision;
                        if same {
                            result.unchanged += 1;
                            continue;
                        }
                        // Finalized candles cannot be mutated without bumping `revision`.
                        if c.revision < rev || (c.revision == rev && is_complete) {
                            result.ignored_stale += 1;
                            continue;
                        }
                        guard
                            .conn
                            .execute(
                                "UPDATE candles SET
                                    exchange = ?1,
                                    tradingsymbol = ?2,
                                    open = CAST(?3 AS DECIMAL(18, 4)),
                                    high = CAST(?4 AS DECIMAL(18, 4)),
                                    low = CAST(?5 AS DECIMAL(18, 4)),
                                    close = CAST(?6 AS DECIMAL(18, 4)),
                                    volume = ?7,
                                    oi = ?8,
                                    is_complete = ?9,
                                    revision = ?10
                                 WHERE instrument_token = ?11 AND interval = ?12 AND interval_start_us = ?13",
                                params![
                                    exchange_to_str(c.exchange),
                                    c.tradingsymbol,
                                    c.open.to_string(),
                                    c.high.to_string(),
                                    c.low.to_string(),
                                    c.close.to_string(),
                                    c.volume,
                                    c.oi,
                                    c.is_complete,
                                    c.revision,
                                    c.instrument_token,
                                    interval_s,
                                    start_us,
                                ],
                            )
                            .map_err(map_duck_err)?;
                        result.updated += 1;
                    }
                }
            }
            Ok(())
        })();

        match tx_res {
            Ok(()) => {
                guard.conn.execute_batch("COMMIT").map_err(map_duck_err)?;
                guard.last_error = None;
                Ok(result)
            }
            Err(e) => {
                let _ = guard.conn.execute_batch("ROLLBACK");
                guard.last_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    fn query_ticks(&self, query: &TickQuery) -> Result<Vec<TickRecord>, MarketHistoryError> {
        if query.instrument_token == 0 {
            return Err(MarketHistoryError::InvalidQuery(
                "instrument_token must be non-zero".into(),
            ));
        }
        if query.limit == Some(0) {
            return Ok(Vec::new());
        }

        let guard = self.inner.lock().map_err(|_| {
            MarketHistoryError::Unavailable("duckdb market history lock poisoned".into())
        })?;
        let start_us = normalize_utc_micros(query.range.start_utc).timestamp_micros();
        let end_us = normalize_utc_micros(query.range.end_utc).timestamp_micros();

        let sql = match query.limit {
            Some(lim) => format!(
                "SELECT instrument_token, exchange, tradingsymbol,
                        exchange_ts_us, received_ts_us, sequence,
                        CAST(last_price AS VARCHAR), last_traded_qty, volume_traded, oi,
                        CAST(best_bid AS VARCHAR), best_bid_qty,
                        CAST(best_ask AS VARCHAR), best_ask_qty
                 FROM ticks
                 WHERE instrument_token = ?1 AND effective_ts_us >= ?2 AND effective_ts_us < ?3
                 ORDER BY effective_ts_us ASC, sequence ASC, instrument_token ASC
                 LIMIT {lim}"
            ),
            None => "SELECT instrument_token, exchange, tradingsymbol,
                            exchange_ts_us, received_ts_us, sequence,
                            CAST(last_price AS VARCHAR), last_traded_qty, volume_traded, oi,
                            CAST(best_bid AS VARCHAR), best_bid_qty,
                            CAST(best_ask AS VARCHAR), best_ask_qty
                     FROM ticks
                     WHERE instrument_token = ?1 AND effective_ts_us >= ?2 AND effective_ts_us < ?3
                     ORDER BY effective_ts_us ASC, sequence ASC, instrument_token ASC"
                .to_string(),
        };

        let mut stmt = guard.conn.prepare(&sql).map_err(map_duck_err)?;
        let rows = stmt
            .query_map(params![query.instrument_token, start_us, end_us], |r| {
                Ok((
                    r.get::<_, u64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, u32>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<u64>>(7)?,
                    r.get::<_, Option<u64>>(8)?,
                    r.get::<_, Option<u64>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<u64>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, Option<u64>>(13)?,
                ))
            })
            .map_err(map_duck_err)?;

        let mut out = Vec::new();
        for r in rows {
            let (tok, ex_s, sym, ex_ts, rx_ts, seq, lp_s, ltq, vol, oi, bid_s, bid_q, ask_s, ask_q) =
                r.map_err(map_duck_err)?;
            out.push(TickRecord {
                instrument_token: tok,
                exchange: str_to_exchange(&ex_s)?,
                tradingsymbol: sym,
                exchange_timestamp_utc: ex_ts.map(micros_to_utc).transpose()?,
                received_utc: micros_to_utc(rx_ts)?,
                sequence: seq,
                last_price: parse_price(&lp_s)?,
                last_traded_qty: ltq,
                volume_traded: vol,
                oi,
                best_bid: bid_s.as_deref().map(parse_price).transpose()?,
                best_bid_qty: bid_q,
                best_ask: ask_s.as_deref().map(parse_price).transpose()?,
                best_ask_qty: ask_q,
            });
        }
        Ok(out)
    }

    fn query_candles(&self, query: &CandleQuery) -> Result<Vec<CandleRecord>, MarketHistoryError> {
        if query.instrument_token == 0 {
            return Err(MarketHistoryError::InvalidQuery(
                "instrument_token must be non-zero".into(),
            ));
        }
        if query.limit == Some(0) {
            return Ok(Vec::new());
        }

        let guard = self.inner.lock().map_err(|_| {
            MarketHistoryError::Unavailable("duckdb market history lock poisoned".into())
        })?;
        let start_us = normalize_utc_micros(query.range.start_utc).timestamp_micros();
        let end_us = normalize_utc_micros(query.range.end_utc).timestamp_micros();
        let complete_clause = if query.include_incomplete {
            ""
        } else {
            " AND is_complete = TRUE"
        };
        let limit_clause = query
            .limit
            .map(|l| format!(" LIMIT {l}"))
            .unwrap_or_default();

        let sql = format!(
            "SELECT instrument_token, exchange, tradingsymbol, interval, interval_start_us,
                    CAST(open AS VARCHAR), CAST(high AS VARCHAR),
                    CAST(low AS VARCHAR), CAST(close AS VARCHAR),
                    volume, oi, is_complete, revision
             FROM candles
             WHERE instrument_token = ?1 AND interval = ?2
               AND interval_start_us >= ?3 AND interval_start_us < ?4
               {complete_clause}
             ORDER BY interval_start_us ASC, instrument_token ASC{limit_clause}"
        );

        let mut stmt = guard.conn.prepare(&sql).map_err(map_duck_err)?;
        let rows = stmt
            .query_map(
                params![
                    query.instrument_token,
                    query.interval.as_str(),
                    start_us,
                    end_us
                ],
                |r| {
                    Ok((
                        r.get::<_, u64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, u64>(9)?,
                        r.get::<_, Option<u64>>(10)?,
                        r.get::<_, bool>(11)?,
                        r.get::<_, u32>(12)?,
                    ))
                },
            )
            .map_err(map_duck_err)?;

        let mut out = Vec::new();
        for r in rows {
            let (tok, ex_s, sym, int_s, start_us, o, h, l, c, vol, oi, complete, rev) =
                r.map_err(map_duck_err)?;
            out.push(CandleRecord {
                instrument_token: tok,
                exchange: str_to_exchange(&ex_s)?,
                tradingsymbol: sym,
                interval: str_to_interval(&int_s)?,
                interval_start_utc: micros_to_utc(start_us)?,
                open: parse_price(&o)?,
                high: parse_price(&h)?,
                low: parse_price(&l)?,
                close: parse_price(&c)?,
                volume: vol,
                oi,
                is_complete: complete,
                revision: rev,
            });
        }
        Ok(out)
    }

    fn prune_ticks_before(
        &self,
        cutoff_utc: DateTime<Utc>,
    ) -> Result<PruneResult, MarketHistoryError> {
        let mut guard = self.inner.lock().map_err(|_| {
            MarketHistoryError::Unavailable("duckdb market history lock poisoned".into())
        })?;
        let cutoff_us = normalize_utc_micros(cutoff_utc).timestamp_micros();
        let deleted = guard
            .conn
            .execute(
                "DELETE FROM ticks WHERE effective_ts_us < ?1",
                params![cutoff_us],
            )
            .map_err(map_duck_err)?;
        guard.high_water_us = load_high_water_marks(&guard.conn)?;
        Ok(PruneResult {
            ticks_deleted: deleted,
        })
    }

    fn flush(&self) -> Result<(), MarketHistoryError> {
        let guard = self.inner.lock().map_err(|_| {
            MarketHistoryError::Unavailable("duckdb market history lock poisoned".into())
        })?;
        guard.conn.execute_batch("CHECKPOINT").map_err(map_duck_err)
    }

    fn health(&self) -> MarketHistoryHealth {
        let Ok(guard) = self.inner.lock() else {
            return MarketHistoryHealth {
                backend: HistoryBackendKind::DuckDbParquet,
                durability: HistoryDurability::DurableOnDisk,
                healthy: false,
                total_ticks: 0,
                total_candles: 0,
                last_error: Some("duckdb market history lock poisoned".into()),
            };
        };
        let total_ticks = guard
            .conn
            .query_row("SELECT COUNT(*) FROM ticks", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as u64;
        let total_candles = guard
            .conn
            .query_row("SELECT COUNT(*) FROM candles", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as u64;
        MarketHistoryHealth {
            backend: HistoryBackendKind::DuckDbParquet,
            durability: HistoryDurability::DurableOnDisk,
            healthy: guard.last_error.is_none(),
            total_ticks,
            total_candles,
            last_error: guard.last_error.clone(),
        }
    }
}
