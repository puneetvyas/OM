//! Thread-safe reference [`InMemoryMarketHistoryStore`] implementing [`MarketHistoryStore`].
//!
//! Intended for unit/integration tests, fast Phase 1D-1/1D-2 iteration, and fault-injection drills.
//! Production configurations must select their backend explicitly and never silently fall back to
//! this volatile store (`ADR-23`).

use crate::store::{
    normalize_utc_micros, CandleInterval, CandleQuery, CandleRecord, CandleWriteResult,
    HistoryBackendKind, HistoryDurability, MarketHistoryError, MarketHistoryHealth,
    MarketHistoryStore, PruneResult, TickQuery, TickRecord, TickWriteResult,
};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;

type TickKey = (DateTime<Utc>, u32);
type CandleKey = (CandleInterval, DateTime<Utc>);

#[derive(Default)]
struct Inner {
    ticks_by_token: HashMap<u64, BTreeMap<TickKey, TickRecord>>,
    latest_tick_ts_by_token: HashMap<u64, DateTime<Utc>>,
    candles_by_token: HashMap<u64, BTreeMap<CandleKey, CandleRecord>>,
    injected_fault: Option<MarketHistoryError>,
    last_error: Option<String>,
}

/// Reference in-memory implementation of [`MarketHistoryStore`].
#[derive(Default)]
pub struct InMemoryMarketHistoryStore {
    inner: RwLock<Inner>,
}

impl InMemoryMarketHistoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Injects a persistent failure (for testing off-path fault isolation in `om-core`).
    /// Pass `None` to restore normal operation.
    pub fn set_fault(&self, fault: Option<MarketHistoryError>) {
        let mut guard = self.inner.write().expect("market history lock");
        guard.last_error = fault.as_ref().map(ToString::to_string);
        guard.injected_fault = fault;
    }

    fn check_fault(guard: &Inner) -> Result<(), MarketHistoryError> {
        if let Some(err) = &guard.injected_fault {
            return Err(err.clone());
        }
        Ok(())
    }
}

impl MarketHistoryStore for InMemoryMarketHistoryStore {
    fn backend_kind(&self) -> HistoryBackendKind {
        HistoryBackendKind::InMemory
    }

    fn append_ticks(&self, ticks: &[TickRecord]) -> Result<TickWriteResult, MarketHistoryError> {
        // Validate the entire batch up front so invalid batches never leave partial writes.
        let mut normalized = Vec::with_capacity(ticks.len());
        for t in ticks {
            normalized.push(t.normalized()?);
        }

        let mut guard = self.inner.write().expect("market history lock");
        Self::check_fault(&guard)?;

        let mut out = TickWriteResult::default();
        for tick in normalized {
            let ts = tick.effective_timestamp_utc();
            let token = tick.instrument_token;
            let key = (ts, tick.sequence);

            let prev_latest = guard.latest_tick_ts_by_token.get(&token).copied();
            let map = guard.ticks_by_token.entry(token).or_default();
            if map.contains_key(&key) {
                out.deduplicated += 1;
                continue;
            }
            if let Some(latest) = prev_latest {
                if ts < latest {
                    out.late_arrived += 1;
                }
            }
            map.insert(key, tick);
            out.inserted += 1;
            let new_latest = prev_latest.map_or(ts, |prev| prev.max(ts));
            guard.latest_tick_ts_by_token.insert(token, new_latest);
        }
        Ok(out)
    }

    fn upsert_candles(
        &self,
        candles: &[CandleRecord],
    ) -> Result<CandleWriteResult, MarketHistoryError> {
        let mut normalized = Vec::with_capacity(candles.len());
        for c in candles {
            normalized.push(c.normalized()?);
        }

        let mut guard = self.inner.write().expect("market history lock");
        Self::check_fault(&guard)?;

        let mut out = CandleWriteResult::default();
        for candle in normalized {
            let token = candle.instrument_token;
            let key = (candle.interval, candle.interval_start_utc);
            let map = guard.candles_by_token.entry(token).or_default();
            match map.get(&key) {
                None => {
                    map.insert(key, candle);
                    out.inserted += 1;
                }
                Some(existing) => {
                    if candle.revision < existing.revision {
                        out.ignored_stale += 1;
                    } else if candle.revision > existing.revision {
                        map.insert(key, candle);
                        out.updated += 1;
                    } else if existing == &candle {
                        out.unchanged += 1;
                    } else if !existing.is_complete {
                        // In-progress bar updates or finalizes at the same revision.
                        map.insert(key, candle);
                        out.updated += 1;
                    } else {
                        // Completed bar cannot be overwritten without bumping revision.
                        out.ignored_stale += 1;
                    }
                }
            }
        }
        Ok(out)
    }

    fn query_ticks(&self, query: &TickQuery) -> Result<Vec<TickRecord>, MarketHistoryError> {
        if query.instrument_token == 0 {
            return Err(MarketHistoryError::InvalidQuery(
                "instrument_token must be non-zero".into(),
            ));
        }
        let guard = self.inner.read().expect("market history lock");
        Self::check_fault(&guard)?;

        let Some(map) = guard.ticks_by_token.get(&query.instrument_token) else {
            return Ok(Vec::new());
        };
        let mut rows: Vec<TickRecord> = map
            .range((query.range.start_utc, 0)..(query.range.end_utc, 0))
            .map(|(_, v)| v.clone())
            .collect();
        if let Some(limit) = query.limit {
            rows.truncate(limit);
        }
        Ok(rows)
    }

    fn query_candles(&self, query: &CandleQuery) -> Result<Vec<CandleRecord>, MarketHistoryError> {
        if query.instrument_token == 0 {
            return Err(MarketHistoryError::InvalidQuery(
                "instrument_token must be non-zero".into(),
            ));
        }
        let guard = self.inner.read().expect("market history lock");
        Self::check_fault(&guard)?;

        let Some(map) = guard.candles_by_token.get(&query.instrument_token) else {
            return Ok(Vec::new());
        };
        let mut rows: Vec<CandleRecord> = map
            .range((query.interval, query.range.start_utc)..(query.interval, query.range.end_utc))
            .map(|(_, v)| v)
            .filter(|c| query.include_incomplete || c.is_complete)
            .cloned()
            .collect();
        if let Some(limit) = query.limit {
            rows.truncate(limit);
        }
        Ok(rows)
    }

    fn prune_ticks_before(
        &self,
        cutoff_utc: DateTime<Utc>,
    ) -> Result<PruneResult, MarketHistoryError> {
        let cutoff = normalize_utc_micros(cutoff_utc);
        let mut guard = self.inner.write().expect("market history lock");
        Self::check_fault(&guard)?;

        let mut deleted = 0usize;
        let tokens: Vec<u64> = guard.ticks_by_token.keys().copied().collect();
        for token in tokens {
            let new_max = if let Some(map) = guard.ticks_by_token.get_mut(&token) {
                let before = map.len();
                let kept = map.split_off(&(cutoff, 0));
                deleted += before.saturating_sub(kept.len());
                let max_ts = kept.iter().next_back().map(|((ts, _), _)| *ts);
                *map = kept;
                max_ts
            } else {
                None
            };
            if let Some(ts) = new_max {
                guard.latest_tick_ts_by_token.insert(token, ts);
            } else {
                guard.ticks_by_token.remove(&token);
                guard.latest_tick_ts_by_token.remove(&token);
            }
        }
        Ok(PruneResult {
            ticks_deleted: deleted,
        })
    }

    fn health(&self) -> MarketHistoryHealth {
        let guard = self.inner.read().expect("market history lock");
        let total_ticks: u64 = guard.ticks_by_token.values().map(|m| m.len() as u64).sum();
        let total_candles: u64 = guard
            .candles_by_token
            .values()
            .map(|m| m.len() as u64)
            .sum();
        MarketHistoryHealth {
            backend: HistoryBackendKind::InMemory,
            durability: HistoryDurability::VolatileInMemory,
            healthy: guard.injected_fault.is_none(),
            total_ticks,
            total_candles,
            last_error: guard.last_error.clone(),
        }
    }
}
