//! Off-path bounded market-history ingestion sink (`ADR-23`).
//!
//! Guardrails enforced here:
//! 1. **Off the live execution path:** `try_record_tick` and `try_record_candle` use a bounded
//!    non-blocking channel (`sync_channel`). A slow, congested, or failing `MarketHistoryStore`
//!    NEVER delays order execution or WebSocket tick ingestion.
//! 2. **Explicit backend selection:** Production callers must choose a durable backend explicitly;
//!    [`MarketHistoryBackendConfig::validate_for_production`] refuses `InMemory` so production can
//!    never silently fall back to ephemeral RAM storage.
//! 3. **Observable degradation:** Dropped records and persistence errors increment atomic counters
//!    and surface via [`OffPathHistorySink::health`] and `tt doctor`.

use chrono::{DateTime, Utc};
use om_market_history::{
    CandleQuery, CandleRecord, HistoryBackendKind, MarketHistoryError, MarketHistoryHealth,
    MarketHistoryStore, PruneResult, RetentionPolicy, TickQuery, TickRecord,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

/// Explicit backend selection for analytical market history (`ADR-23`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarketHistoryBackendConfig {
    /// Ephemeral RAM store — allowed only in tests or explicit `--in-memory-history` dev sessions.
    InMemory,
    /// Durable DuckDB + partitioned Parquet backend under `data_dir` (Phase 1D-3).
    DuckDbParquet { data_dir: PathBuf },
}

impl MarketHistoryBackendConfig {
    pub fn kind(&self) -> HistoryBackendKind {
        match self {
            Self::InMemory => HistoryBackendKind::InMemory,
            Self::DuckDbParquet { .. } => HistoryBackendKind::DuckDbParquet,
        }
    }

    /// Rejects silent in-memory fallback in production runs (`ADR-23`).
    pub fn validate_for_production(&self) -> Result<(), String> {
        match self {
            Self::InMemory => Err(
                "in-memory market history backend is forbidden in production without explicit dev opt-in (ADR-23)"
                    .into(),
            ),
            Self::DuckDbParquet { data_dir } if data_dir.as_os_str().is_empty() => {
                Err("DuckDB/Parquet history data_dir cannot be empty".into())
            }
            Self::DuckDbParquet { .. } => Ok(()),
        }
    }
}

/// Snapshot of off-path history ingestion health surfaced by `tt doctor` and `HistoryHealth`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySinkHealth {
    pub store: MarketHistoryHealth,
    pub queue_capacity: usize,
    pub accepted_ticks: u64,
    pub accepted_candles: u64,
    pub dropped_ticks: u64,
    pub dropped_candles: u64,
    pub write_errors: u64,
    pub last_error: Option<String>,
}

enum SinkWork {
    Tick(TickRecord),
    Candle(CandleRecord),
    Flush(mpsc::Sender<Result<(), String>>),
    Shutdown,
}

struct SinkMetrics {
    accepted_ticks: AtomicU64,
    accepted_candles: AtomicU64,
    dropped_ticks: AtomicU64,
    dropped_candles: AtomicU64,
    write_errors: AtomicU64,
    last_error: Mutex<Option<String>>,
}

/// Bounded off-path background writer wrapping any [`MarketHistoryStore`] implementation.
pub struct OffPathHistorySink {
    store: Arc<dyn MarketHistoryStore>,
    tx: SyncSender<SinkWork>,
    queue_capacity: usize,
    metrics: Arc<SinkMetrics>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl OffPathHistorySink {
    /// Spawns a dedicated background writer thread draining up to `queue_capacity` buffered items.
    pub fn spawn(store: Arc<dyn MarketHistoryStore>, queue_capacity: usize) -> Self {
        let cap = queue_capacity.max(16);
        let (tx, rx) = mpsc::sync_channel::<SinkWork>(cap);
        let metrics = Arc::new(SinkMetrics {
            accepted_ticks: AtomicU64::new(0),
            accepted_candles: AtomicU64::new(0),
            dropped_ticks: AtomicU64::new(0),
            dropped_candles: AtomicU64::new(0),
            write_errors: AtomicU64::new(0),
            last_error: Mutex::new(None),
        });

        let worker_store = Arc::clone(&store);
        let worker_metrics = Arc::clone(&metrics);
        let handle = thread::Builder::new()
            .name("om-history-sink".into())
            .spawn(move || {
                let mut tick_batch: Vec<TickRecord> = Vec::with_capacity(64);
                let mut candle_batch: Vec<CandleRecord> = Vec::with_capacity(32);

                let flush_batches =
                    |ticks: &mut Vec<TickRecord>, candles: &mut Vec<CandleRecord>| {
                        if !ticks.is_empty() {
                            let batch = std::mem::take(ticks);
                            if let Err(err) = worker_store.append_ticks(&batch) {
                                worker_metrics.write_errors.fetch_add(1, Ordering::Relaxed);
                                if let Ok(mut guard) = worker_metrics.last_error.lock() {
                                    *guard = Some(err.to_string());
                                }
                            }
                        }
                        if !candles.is_empty() {
                            let batch = std::mem::take(candles);
                            if let Err(err) = worker_store.upsert_candles(&batch) {
                                worker_metrics.write_errors.fetch_add(1, Ordering::Relaxed);
                                if let Ok(mut guard) = worker_metrics.last_error.lock() {
                                    *guard = Some(err.to_string());
                                }
                            }
                        }
                    };

                while let Ok(item) = rx.recv() {
                    match item {
                        SinkWork::Tick(t) => {
                            tick_batch.push(t);
                            // Drain any already-queued ticks/candles into a single batch.
                            while tick_batch.len() < 128 {
                                match rx.try_recv() {
                                    Ok(SinkWork::Tick(next_t)) => tick_batch.push(next_t),
                                    Ok(SinkWork::Candle(next_c)) => candle_batch.push(next_c),
                                    Ok(SinkWork::Flush(ack)) => {
                                        flush_batches(&mut tick_batch, &mut candle_batch);
                                        let res = worker_store.flush().map_err(|e| e.to_string());
                                        let _ = ack.send(res);
                                        break;
                                    }
                                    Ok(SinkWork::Shutdown) => {
                                        flush_batches(&mut tick_batch, &mut candle_batch);
                                        let _ = worker_store.flush();
                                        return;
                                    }
                                    Err(_) => break,
                                }
                            }
                            flush_batches(&mut tick_batch, &mut candle_batch);
                        }
                        SinkWork::Candle(c) => {
                            candle_batch.push(c);
                            flush_batches(&mut tick_batch, &mut candle_batch);
                        }
                        SinkWork::Flush(ack) => {
                            flush_batches(&mut tick_batch, &mut candle_batch);
                            let res = worker_store.flush().map_err(|e| e.to_string());
                            let _ = ack.send(res);
                        }
                        SinkWork::Shutdown => {
                            flush_batches(&mut tick_batch, &mut candle_batch);
                            let _ = worker_store.flush();
                            return;
                        }
                    }
                }
                flush_batches(&mut tick_batch, &mut candle_batch);
                let _ = worker_store.flush();
            })
            .expect("spawn om-history-sink thread");

        Self {
            store,
            tx,
            queue_capacity: cap,
            metrics,
            worker: Mutex::new(Some(handle)),
        }
    }

    /// Non-blocking tick enqueue. Returns `false` if the bounded queue is full or closed
    /// (counted in `dropped_ticks`; NEVER blocks the caller).
    pub fn try_record_tick(&self, tick: TickRecord) -> bool {
        match self.tx.try_send(SinkWork::Tick(tick)) {
            Ok(()) => {
                self.metrics.accepted_ticks.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.metrics.dropped_ticks.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Non-blocking candle enqueue. Returns `false` if the bounded queue is full or closed.
    pub fn try_record_candle(&self, candle: CandleRecord) -> bool {
        match self.tx.try_send(SinkWork::Candle(candle)) {
            Ok(()) => {
                self.metrics
                    .accepted_candles
                    .fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.metrics.dropped_candles.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Waits for all already-queued writes to drain and calls `MarketHistoryStore::flush`.
    pub fn flush_blocking(&self) -> Result<(), String> {
        let (ack_tx, ack_rx) = mpsc::channel();
        self.tx
            .send(SinkWork::Flush(ack_tx))
            .map_err(|_| "history sink worker is closed".to_string())?;
        ack_rx
            .recv()
            .map_err(|_| "history sink worker exited during flush".to_string())?
    }

    /// Queries persisted ticks directly from the underlying store.
    pub fn query_ticks(&self, query: &TickQuery) -> Result<Vec<TickRecord>, MarketHistoryError> {
        self.store.query_ticks(query)
    }

    /// Queries persisted candles directly from the underlying store.
    pub fn query_candles(
        &self,
        query: &CandleQuery,
    ) -> Result<Vec<CandleRecord>, MarketHistoryError> {
        self.store.query_candles(query)
    }

    /// Applies retention pruning (`ADR-23`, 30-day rolling tick retention).
    pub fn prune_ticks_before(
        &self,
        cutoff_utc: DateTime<Utc>,
    ) -> Result<PruneResult, MarketHistoryError> {
        self.store.prune_ticks_before(cutoff_utc)
    }

    /// Applies a [`RetentionPolicy`] relative to `now_utc`.
    pub fn apply_retention(
        &self,
        policy: RetentionPolicy,
        now_utc: DateTime<Utc>,
    ) -> Result<PruneResult, MarketHistoryError> {
        self.store.prune_ticks_before(policy.tick_cutoff(now_utc))
    }

    /// Returns combined store + off-path sink health telemetry for `tt doctor`.
    pub fn health(&self) -> HistorySinkHealth {
        let store = self.store.health();
        let last_error = self.metrics.last_error.lock().ok().and_then(|g| g.clone());
        HistorySinkHealth {
            store,
            queue_capacity: self.queue_capacity,
            accepted_ticks: self.metrics.accepted_ticks.load(Ordering::Relaxed),
            accepted_candles: self.metrics.accepted_candles.load(Ordering::Relaxed),
            dropped_ticks: self.metrics.dropped_ticks.load(Ordering::Relaxed),
            dropped_candles: self.metrics.dropped_candles.load(Ordering::Relaxed),
            write_errors: self.metrics.write_errors.load(Ordering::Relaxed),
            last_error,
        }
    }

    /// Gracefully drains and joins the background writer thread.
    pub fn shutdown(&self) {
        let _ = self.tx.send(SinkWork::Shutdown);
        if let Ok(mut guard) = self.worker.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for OffPathHistorySink {
    fn drop(&mut self) {
        self.shutdown();
    }
}
