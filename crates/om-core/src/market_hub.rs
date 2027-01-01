//! Live market data hub, dual-clock staleness tracking, WS postback buffer, 1-minute OHLCV
//! candle builder, and hardened Kite WebSocket driver.
//!
//! Responsibilities:
//! - Maintains the daily `Instrument` master index and authoritative `InstrumentMeta` (`G-5.3`,
//!   with explicit commodity/currency contract multipliers rather than guessing from `lot_size`).
//! - Caches latest `MarketTick` quotes & 5-level depth per instrument token.
//! - Tracks tick & feed freshness using **dual-clock** `StalenessTracker` (`R7-1`: monotonic `Instant`
//!   + wall-clock UTC — never calling `_utc_replay` in production!).
//! - Assigns strictly monotonic per-token `sequence` numbers for ticks arriving within the same
//!   timestamp microsecond so zero ticks are lost to deduplication (`P2`).
//! - Aggregates live 1-minute OHLCV [`CandleRecord`]s and emits both ticks and candles off-path
//!   to [`OffPathHistorySink`] (`ADR-23`, `P2`).
//! - Buffers Kite WS order postbacks in `WsPostbackBuffer` during boot & reconnect (`ADR-09`),
//!   supports safe requeue on failed reconcile (`P1`), and tracks a `reconnect_epoch` counter so
//!   actors trigger immediate reconciliation after any WebSocket reconnect (`P1`).
//! - Hardened `KiteWsDriver` with 30s read timeout and short-session exponential backoff (`P2`).

use crate::history_sink::OffPathHistorySink;
use chrono::{DateTime, NaiveDate, Timelike, Utc};
use futures_util::{SinkExt, StreamExt};
use om_broker::{
    parse_kite_binary_frame, parse_kite_ws_text_postback, search_instruments, FeedHealth,
    InstrumentSearchQuery, MarketCalendar, MarketTick, StalenessTracker, SubscriptionAllocation,
    SubscriptionAllocator, SubscriptionPriority, TickFreshness, WsPostbackBuffer, WsTextPostback,
};
use om_domain::{BrokerOrderSnapshot, Exchange, Instrument, Price};
use om_market_history::{normalize_utc_micros, CandleInterval, CandleRecord, TickRecord};
use om_risk::{InstrumentMeta, RiskMarketSnapshot};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;

/// Kite Connect v3 WebSocket endpoint.
pub const KITE_WS_URL: &str = "wss://ws.kite.trade";

/// Read timeout for detecting half-open Kite WebSocket connections (`P2`).
pub const WS_READ_TIMEOUT_SECS: u64 = 30;

/// Minimum healthy session duration before resetting reconnect backoff to 1s (`P2`).
pub const WS_STABLE_SESSION_SECS: u64 = 10;

/// Public quote view returned by `tt quote` and IPC (no secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteSnapshot {
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub instrument_token: u64,
    pub last_price: Price,
    pub volume_traded: Option<u64>,
    pub open: Option<Price>,
    pub high: Option<Price>,
    pub low: Option<Price>,
    pub close: Option<Price>,
    pub oi: Option<u64>,
    pub freshness: TickFreshness,
    pub received_utc: DateTime<Utc>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub depth_buy: Vec<om_broker::QuoteDepthLevel>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub depth_sell: Vec<om_broker::QuoteDepthLevel>,
}

/// Summary of ingesting one raw WebSocket binary frame.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BinaryIngestSummary {
    pub ticks_ingested: usize,
    pub skipped_unknown_packets: usize,
    pub skipped_invalid_packets: usize,
    pub heartbeat_only: bool,
}

/// Callback hook notified on each decoded live tick (e.g., forwarding ticks to Paper Engine).
pub type TickObserver = Arc<dyn Fn(&MarketTick) + Send + Sync>;

/// Computes the next exponential reconnect backoff delay (`P2`):
/// resets to 1s only if the previous connection stayed alive at least `stable_threshold`.
pub fn next_ws_backoff(
    previous_backoff: Duration,
    session_duration: Duration,
    stable_threshold: Duration,
    max_backoff: Duration,
) -> Duration {
    if session_duration >= stable_threshold {
        Duration::from_secs(1)
    } else {
        (previous_backoff * 2).min(max_backoff)
    }
}

/// Explicit, verifiable contract multipliers for MCX/CDS underlyings (`P1`).
///
/// Zerodha's `/instruments` CSV reports `lot_size` as the order quantity multiple (e.g. `1` for
/// MCX `CRUDEOIL` lots where price is per barrel), NOT the economic unit multiplier. Equity and
/// NFO/BFO contracts quote directly per unit (multiplier = `1`). Known MCX/CDS commodity/currency
/// contract sizes are listed explicitly; unknown symbols default to `1` unless overridden via
/// [`MarketHub::set_contract_multiplier`].
pub fn default_contract_multiplier(exchange: Exchange, underlying: &str) -> Decimal {
    match exchange {
        Exchange::NSE | Exchange::BSE | Exchange::NFO | Exchange::BFO => Decimal::ONE,
        Exchange::CDS => match underlying.trim().to_ascii_uppercase().as_str() {
            "USDINR" | "EURINR" | "GBPINR" | "JPYINR" => Decimal::from(1_000),
            _ => Decimal::ONE,
        },
        Exchange::MCX => match underlying.trim().to_ascii_uppercase().as_str() {
            "CRUDEOIL" => Decimal::from(100),
            "CRUDEOILM" => Decimal::from(10),
            "NATURALGAS" => Decimal::from(1_250),
            "NATGASMINI" => Decimal::from(250),
            "GOLD" => Decimal::from(100),
            "GOLDM" => Decimal::from(10),
            "GOLDGUINEA" | "GOLDPETAL" => Decimal::ONE,
            "SILVER" => Decimal::from(30),
            "SILVERM" => Decimal::from(5),
            "SILVERMIC" => Decimal::ONE,
            "COPPER" => Decimal::from(2_500),
            "ZINC" | "LEAD" | "ALUMINIUM" => Decimal::from(5_000),
            "ZINCMINI" | "LEADMINI" | "ALUMINI" => Decimal::from(1_000),
            _ => Decimal::ONE,
        },
    }
}

/// In-progress 1-minute OHLCV candle tracked per instrument token (`P2`).
#[derive(Debug, Clone)]
struct OpenMinuteCandle {
    exchange: Exchange,
    tradingsymbol: String,
    interval_start_utc: DateTime<Utc>,
    open: Price,
    high: Price,
    low: Price,
    close: Price,
    volume: u64,
    oi: Option<u64>,
}

fn floor_to_minute_utc(ts: DateTime<Utc>) -> DateTime<Utc> {
    ts.with_second(0)
        .and_then(|d| d.with_nanosecond(0))
        .unwrap_or_else(|| normalize_utc_micros(ts))
}

struct MarketHubInner {
    instruments_by_token: HashMap<u64, Instrument>,
    token_by_symbol: HashMap<(Exchange, String), u64>,
    multiplier_overrides: HashMap<(Exchange, String), Decimal>,
    instrument_valid_date: Option<NaiveDate>,
    latest_ticks: HashMap<u64, MarketTick>,
    /// Per-token `(last_effective_ts_us, next_sequence)` guaranteeing unique keys within a microsecond (`P2`).
    tick_seq_state: HashMap<u64, (i64, u32)>,
    /// Live 1-minute candle builder per token (`P2`).
    open_candles: HashMap<u64, OpenMinuteCandle>,
    staleness: StalenessTracker,
    postback_buffer: WsPostbackBuffer,
    postback_inbox: Vec<BrokerOrderSnapshot>,
    subscriptions: HashMap<u64, SubscriptionPriority>,
    allocator: SubscriptionAllocator,
}

/// Thread-safe live market hub shared between `om-core`'s WS driver, IPC server, and account actors.
pub struct MarketHub {
    inner: RwLock<MarketHubInner>,
    history_sink: Option<Arc<OffPathHistorySink>>,
    tick_observers: RwLock<Vec<TickObserver>>,
    reconnect_epoch: AtomicU64,
}

impl MarketHub {
    pub fn new(
        stale_price_threshold_secs: u64,
        calendar: MarketCalendar,
        history_sink: Option<Arc<OffPathHistorySink>>,
    ) -> Self {
        Self {
            inner: RwLock::new(MarketHubInner {
                instruments_by_token: HashMap::new(),
                token_by_symbol: HashMap::new(),
                multiplier_overrides: HashMap::new(),
                instrument_valid_date: None,
                latest_ticks: HashMap::new(),
                tick_seq_state: HashMap::new(),
                open_candles: HashMap::new(),
                staleness: StalenessTracker::with_calendar(stale_price_threshold_secs, calendar),
                postback_buffer: WsPostbackBuffer::default(),
                postback_inbox: Vec::new(),
                subscriptions: HashMap::new(),
                allocator: SubscriptionAllocator::new(3_000, 3),
            }),
            history_sink,
            tick_observers: RwLock::new(Vec::new()),
            reconnect_epoch: AtomicU64::new(0),
        }
    }

    /// Monotonic counter incremented on every WebSocket reconnect so actors reconcile immediately (`P1`).
    pub fn reconnect_epoch(&self) -> u64 {
        self.reconnect_epoch.load(Ordering::Acquire)
    }

    /// Records a WebSocket reconnect event, activating postback buffering and incrementing the
    /// reconnect epoch so account actors run reconciliation immediately (`P1`).
    pub fn notify_ws_reconnected(&self, now_utc: DateTime<Utc>, now_mono: Instant) {
        {
            let mut guard = self.inner.write().expect("market hub lock poisoned");
            guard.staleness.record_heartbeat_mono(now_utc, now_mono);
            guard.postback_buffer.start_buffering();
        }
        self.reconnect_epoch.fetch_add(1, Ordering::Release);
    }

    /// Sets an explicit contract multiplier override for `(exchange, underlying)` (`P1`).
    pub fn set_contract_multiplier(
        &self,
        exchange: Exchange,
        underlying: impl Into<String>,
        multiplier: Decimal,
    ) {
        let mut guard = self.inner.write().expect("market hub lock poisoned");
        guard.multiplier_overrides.insert(
            (exchange, underlying.into().trim().to_ascii_uppercase()),
            multiplier,
        );
    }

    /// Registers a synchronous observer notified whenever a tick is ingested (e.g., Paper Engine).
    pub fn register_tick_observer(&self, observer: TickObserver) {
        if let Ok(mut list) = self.tick_observers.write() {
            list.push(observer);
        }
    }

    /// Loads or refreshes the daily instrument master into memory and registers tokens in the
    /// dual-clock `StalenessTracker`.
    pub fn load_instruments(&self, instruments: Vec<Instrument>, valid_date: Option<NaiveDate>) {
        let mut guard = self.inner.write().expect("market hub lock poisoned");
        guard.instruments_by_token.clear();
        guard.token_by_symbol.clear();
        guard.instrument_valid_date = valid_date;
        for inst in instruments {
            let key = (inst.exchange, inst.tradingsymbol.to_ascii_uppercase());
            guard
                .staleness
                .register_token(inst.instrument_token, inst.exchange);
            guard.token_by_symbol.insert(key, inst.instrument_token);
            guard
                .instruments_by_token
                .insert(inst.instrument_token, inst);
        }
    }

    pub fn instrument_valid_date(&self) -> Option<NaiveDate> {
        self.inner
            .read()
            .expect("market hub lock poisoned")
            .instrument_valid_date
    }

    pub fn instrument_count(&self) -> usize {
        self.inner
            .read()
            .expect("market hub lock poisoned")
            .instruments_by_token
            .len()
    }

    /// Looks up an instrument by `(Exchange, tradingsymbol)` case-insensitively.
    pub fn find_instrument(&self, exchange: Exchange, tradingsymbol: &str) -> Option<Instrument> {
        let guard = self.inner.read().expect("market hub lock poisoned");
        let key = (exchange, tradingsymbol.trim().to_ascii_uppercase());
        let tok = guard.token_by_symbol.get(&key)?;
        guard.instruments_by_token.get(tok).cloned()
    }

    /// Looks up an instrument by numeric `instrument_token`.
    pub fn find_instrument_by_token(&self, token: u64) -> Option<Instrument> {
        self.inner
            .read()
            .expect("market hub lock poisoned")
            .instruments_by_token
            .get(&token)
            .cloned()
    }

    /// Derives authoritative [`InstrumentMeta`] (`G-5.3`, `P1`) from the loaded instrument master
    /// and explicit contract multiplier configuration (never guessing MCX/CDS multiplier from `lot_size`).
    pub fn instrument_meta(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
    ) -> Option<InstrumentMeta> {
        let guard = self.inner.read().expect("market hub lock poisoned");
        let key = (exchange, tradingsymbol.trim().to_ascii_uppercase());
        let tok = guard.token_by_symbol.get(&key)?;
        let inst = guard.instruments_by_token.get(tok)?;
        let is_option = matches!(
            inst.instrument_type.to_ascii_uppercase().as_str(),
            "CE" | "PE"
        );
        let underlying = inst
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_uppercase)
            .unwrap_or_else(|| inst.tradingsymbol.clone());
        let contract_multiplier = guard
            .multiplier_overrides
            .get(&(inst.exchange, underlying.clone()))
            .copied()
            .unwrap_or_else(|| default_contract_multiplier(inst.exchange, &underlying));
        Some(InstrumentMeta {
            underlying,
            is_option,
            contract_multiplier,
            tick_size: inst.tick_size,
        })
    }

    /// Searches loaded instruments using `om_broker::search_instruments`.
    pub fn search_instruments(&self, query: &InstrumentSearchQuery) -> Vec<Instrument> {
        let guard = self.inner.read().expect("market hub lock poisoned");
        let all: Vec<Instrument> = guard.instruments_by_token.values().cloned().collect();
        search_instruments(&all, query)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Records a WS heartbeat (both UTC and monotonic `Instant`, `R7-1`).
    pub fn record_heartbeat(&self, now_utc: DateTime<Utc>, now_mono: Instant) {
        let mut guard = self.inner.write().expect("market hub lock poisoned");
        guard.staleness.record_heartbeat_mono(now_utc, now_mono);
    }

    /// Ingests a single decoded [`MarketTick`]: updates quote cache, dual-clock `StalenessTracker`,
    /// assigns a collision-free per-token `sequence` (`P2`), updates the 1-minute OHLCV candle
    /// aggregator (`P2`), notifies registered observers, and enqueues off-path history records.
    pub fn ingest_tick(&self, tick: MarketTick, now_mono: Instant) {
        let (exchange, tradingsymbol, sequence, emitted_candles) = {
            let mut guard = self.inner.write().expect("market hub lock poisoned");
            let (exchange, tradingsymbol) = guard
                .instruments_by_token
                .get(&tick.instrument_token)
                .map(|i| (i.exchange, i.tradingsymbol.clone()))
                .unwrap_or_else(|| (Exchange::NSE, format!("TOKEN{}", tick.instrument_token)));
            guard.staleness.record_tick_mono(
                tick.instrument_token,
                exchange,
                tick.received_utc,
                now_mono,
            );
            guard
                .latest_ticks
                .insert(tick.instrument_token, tick.clone());

            // P2: Assign monotonically increasing `sequence` when multiple ticks share the same
            // effective UTC microsecond (e.g. multiple ticks within one exchange second).
            let eff_ts =
                normalize_utc_micros(tick.exchange_timestamp_utc.unwrap_or(tick.received_utc));
            let eff_us = eff_ts.timestamp_micros();
            let sequence = match guard.tick_seq_state.get_mut(&tick.instrument_token) {
                Some((last_us, seq)) if *last_us == eff_us => {
                    *seq = seq.saturating_add(1);
                    *seq
                }
                Some((last_us, seq)) => {
                    *last_us = eff_us;
                    *seq = 0;
                    0
                }
                None => {
                    guard
                        .tick_seq_state
                        .insert(tick.instrument_token, (eff_us, 0));
                    0
                }
            };

            // P2: Update 1-minute OHLCV candle builder and emit completed/updated bars off-path.
            let bar_start = floor_to_minute_utc(eff_ts);
            let tick_vol = tick.last_traded_qty.map(u64::from).unwrap_or(0);
            let mut candles_out = Vec::new();
            match guard.open_candles.get_mut(&tick.instrument_token) {
                Some(cur) if cur.interval_start_utc == bar_start => {
                    if tick.last_price.as_decimal() > cur.high.as_decimal() {
                        cur.high = tick.last_price;
                    }
                    if tick.last_price.as_decimal() < cur.low.as_decimal() {
                        cur.low = tick.last_price;
                    }
                    cur.close = tick.last_price;
                    cur.volume = cur.volume.saturating_add(tick_vol);
                    if tick.oi.is_some() {
                        cur.oi = tick.oi;
                    }
                }
                Some(cur) if bar_start > cur.interval_start_utc => {
                    // Previous minute closed -> finalize and emit it!
                    candles_out.push(CandleRecord {
                        instrument_token: tick.instrument_token,
                        exchange: cur.exchange,
                        tradingsymbol: cur.tradingsymbol.clone(),
                        interval: CandleInterval::Minute1,
                        interval_start_utc: cur.interval_start_utc,
                        open: cur.open,
                        high: cur.high,
                        low: cur.low,
                        close: cur.close,
                        volume: cur.volume,
                        oi: cur.oi,
                        is_complete: true,
                        revision: 0,
                    });
                    *cur = OpenMinuteCandle {
                        exchange,
                        tradingsymbol: tradingsymbol.clone(),
                        interval_start_utc: bar_start,
                        open: tick.last_price,
                        high: tick.last_price,
                        low: tick.last_price,
                        close: tick.last_price,
                        volume: tick_vol,
                        oi: tick.oi,
                    };
                }
                Some(_) => {
                    // Late tick from an earlier minute: do not regress current open bar.
                }
                None => {
                    guard.open_candles.insert(
                        tick.instrument_token,
                        OpenMinuteCandle {
                            exchange,
                            tradingsymbol: tradingsymbol.clone(),
                            interval_start_utc: bar_start,
                            open: tick.last_price,
                            high: tick.last_price,
                            low: tick.last_price,
                            close: tick.last_price,
                            volume: tick_vol,
                            oi: tick.oi,
                        },
                    );
                }
            }

            (exchange, tradingsymbol, sequence, candles_out)
        };

        if let Ok(observers) = self.tick_observers.read() {
            for obs in observers.iter() {
                obs(&tick);
            }
        }

        if let Some(sink) = &self.history_sink {
            let record = TickRecord {
                exchange,
                instrument_token: tick.instrument_token,
                tradingsymbol,
                received_utc: tick.received_utc,
                exchange_timestamp_utc: tick.exchange_timestamp_utc,
                sequence,
                last_price: tick.last_price,
                last_traded_qty: tick.last_traded_qty.map(u64::from),
                volume_traded: tick.volume_traded,
                oi: tick.oi,
                best_bid: tick.depth_buy.first().map(|d| d.price),
                best_bid_qty: tick.depth_buy.first().map(|d| u64::from(d.quantity)),
                best_ask: tick.depth_sell.first().map(|d| d.price),
                best_ask_qty: tick.depth_sell.first().map(|d| u64::from(d.quantity)),
            };
            let _ = sink.try_record_tick(record);
            for candle in emitted_candles {
                let _ = sink.try_record_candle(candle);
            }
        }
    }

    /// Parses and ingests a raw Kite Connect v3 binary WebSocket frame.
    pub fn ingest_binary_frame(
        &self,
        frame: &[u8],
        received_utc: DateTime<Utc>,
        received_mono: Instant,
    ) -> Result<BinaryIngestSummary, om_broker::BrokerError> {
        let parsed = parse_kite_binary_frame(frame, received_utc)?;
        if parsed.ticks.is_empty()
            && parsed.skipped_unknown_packets == 0
            && parsed.skipped_invalid_packets == 0
        {
            self.record_heartbeat(received_utc, received_mono);
            return Ok(BinaryIngestSummary {
                heartbeat_only: true,
                ..Default::default()
            });
        }
        let count = parsed.ticks.len();
        for tick in parsed.ticks {
            self.ingest_tick(tick, received_mono);
        }
        Ok(BinaryIngestSummary {
            ticks_ingested: count,
            skipped_unknown_packets: parsed.skipped_unknown_packets,
            skipped_invalid_packets: parsed.skipped_invalid_packets,
            heartbeat_only: false,
        })
    }

    /// Enables WS-buffer-first mode (`ADR-09`): all incoming order postbacks queue in
    /// `WsPostbackBuffer` until reconciliation calls [`Self::finish_postback_buffering`].
    pub fn start_postback_buffering(&self) {
        let mut guard = self.inner.write().expect("market hub lock poisoned");
        guard.postback_buffer.start_buffering();
    }

    pub fn is_postback_buffering(&self) -> bool {
        self.inner
            .read()
            .expect("market hub lock poisoned")
            .postback_buffer
            .is_buffering()
    }

    /// Parses and routes a Kite WS text postback frame into either `WsPostbackBuffer` (during
    /// reconciliation) or the live postback inbox.
    pub fn ingest_text_frame(
        &self,
        raw_text: &str,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Result<WsTextPostback, om_broker::BrokerError> {
        let postback = parse_kite_ws_text_postback(raw_text, now_utc)?;
        let mut guard = self.inner.write().expect("market hub lock poisoned");
        guard.staleness.record_heartbeat_mono(now_utc, now_mono);
        if let WsTextPostback::Order(ref snap) = postback {
            if guard.postback_buffer.is_buffering() {
                guard.postback_buffer.push(snap.clone());
            } else {
                guard.postback_inbox.push(snap.clone());
            }
        }
        Ok(postback)
    }

    /// Pushes a structured postback directly (used by tests and Paper Engine event relays).
    pub fn push_order_postback(&self, snapshot: BrokerOrderSnapshot) {
        let mut guard = self.inner.write().expect("market hub lock poisoned");
        if guard.postback_buffer.is_buffering() {
            guard.postback_buffer.push(snapshot);
        } else {
            guard.postback_inbox.push(snapshot);
        }
    }

    /// Exits WS-buffer-first mode and returns all buffered postbacks in arrival order (`ADR-09`).
    pub fn finish_postback_buffering(&self) -> Vec<BrokerOrderSnapshot> {
        let mut guard = self.inner.write().expect("market hub lock poisoned");
        guard.postback_buffer.finish_and_drain()
    }

    /// Exits WS-buffer-first mode on a failed reconciliation and moves any buffered postbacks into
    /// the live inbox so live fills are NEVER stranded (`P1`).
    pub fn abort_postback_buffering_requeue(&self) {
        let mut guard = self.inner.write().expect("market hub lock poisoned");
        let drained = guard.postback_buffer.finish_and_drain();
        if !drained.is_empty() {
            // Preserve arrival order ahead of any newer inbox entries.
            let mut combined = drained;
            combined.append(&mut guard.postback_inbox);
            guard.postback_inbox = combined;
        }
    }

    /// Drains live postbacks received outside of buffering mode.
    pub fn drain_live_postbacks(&self) -> Vec<BrokerOrderSnapshot> {
        let mut guard = self.inner.write().expect("market hub lock poisoned");
        std::mem::take(&mut guard.postback_inbox)
    }

    /// Dual-clock risk market snapshot (`R7-1`: always uses `StalenessTracker::freshness`).
    pub fn risk_market_snapshot(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> RiskMarketSnapshot {
        let guard = self.inner.read().expect("market hub lock poisoned");
        let key = (exchange, tradingsymbol.trim().to_ascii_uppercase());
        let Some(&token) = guard.token_by_symbol.get(&key) else {
            return RiskMarketSnapshot {
                last_price: None,
                tick_freshness: TickFreshness::NoTickReceived,
            };
        };
        let last_price = guard.latest_ticks.get(&token).map(|t| t.last_price);
        let tick_freshness = guard.staleness.freshness(token, now_utc, now_mono);
        RiskMarketSnapshot {
            last_price,
            tick_freshness,
        }
    }

    /// Public quote snapshot for `tt quote` (`CLI-2`).
    pub fn quote_snapshot(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        include_depth: bool,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Option<QuoteSnapshot> {
        let guard = self.inner.read().expect("market hub lock poisoned");
        let key = (exchange, tradingsymbol.trim().to_ascii_uppercase());
        let &token = guard.token_by_symbol.get(&key)?;
        let tick = guard.latest_ticks.get(&token)?;
        let freshness = guard.staleness.freshness(token, now_utc, now_mono);
        Some(QuoteSnapshot {
            exchange,
            tradingsymbol: guard
                .instruments_by_token
                .get(&token)
                .map(|i| i.tradingsymbol.clone())
                .unwrap_or_else(|| tradingsymbol.to_string()),
            instrument_token: token,
            last_price: tick.last_price,
            volume_traded: tick.volume_traded,
            open: tick.open,
            high: tick.high,
            low: tick.low,
            close: tick.close,
            oi: tick.oi,
            freshness,
            received_utc: tick.received_utc,
            depth_buy: if include_depth {
                tick.depth_buy.clone()
            } else {
                Vec::new()
            },
            depth_sell: if include_depth {
                tick.depth_sell.clone()
            } else {
                Vec::new()
            },
        })
    }

    /// Dual-clock tiered feed health (`NFR-7`: Healthy / DegradedWarning >5s / Unhealthy >15s).
    pub fn feed_health(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> FeedHealth {
        self.inner
            .read()
            .expect("market hub lock poisoned")
            .staleness
            .feed_health(now_utc, now_mono)
    }

    /// Dual-clock boolean feed health (`R7-1`).
    pub fn is_feed_healthy(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> bool {
        self.inner
            .read()
            .expect("market hub lock poisoned")
            .staleness
            .is_feed_healthy(now_utc, now_mono)
    }

    /// Dual-clock stale tokens list (`R7-1`).
    pub fn stale_tokens(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> Vec<u64> {
        self.inner
            .read()
            .expect("market hub lock poisoned")
            .staleness
            .stale_tokens(now_utc, now_mono)
    }

    /// Registers a token subscription priority and returns the updated multi-connection allocation.
    pub fn subscribe_token(
        &self,
        token: u64,
        priority: SubscriptionPriority,
    ) -> SubscriptionAllocation {
        let mut guard = self.inner.write().expect("market hub lock poisoned");
        guard
            .subscriptions
            .entry(token)
            .and_modify(|p| {
                if priority > *p {
                    *p = priority;
                }
            })
            .or_insert(priority);
        let pairs: Vec<(u64, SubscriptionPriority)> =
            guard.subscriptions.iter().map(|(&t, &p)| (t, p)).collect();
        guard.allocator.allocate(&pairs)
    }
}

/// Async live Kite Connect v3 WebSocket driver with read timeout & exponential reconnect backoff (`MKT-4`, `ADR-09`, `P2`).
///
/// Connects to `wss://ws.kite.trade?api_key=...&access_token=...`, sends subscribe/mode JSON
/// frames, enforces a 30s read timeout, signals reconnect epochs to [`MarketHub`], and backs off
/// exponentially when a connection drops immediately after opening.
pub struct KiteWsDriver {
    ws_url: String,
    hub: Arc<MarketHub>,
    tokens: Vec<u64>,
    mode: String,
    read_timeout: Duration,
}

impl KiteWsDriver {
    /// Builds a live Kite WebSocket driver for the given endpoint URL (keep URL internal; never log).
    pub fn new(ws_url: String, hub: Arc<MarketHub>, tokens: Vec<u64>, mode: &str) -> Self {
        Self {
            ws_url,
            hub,
            tokens,
            mode: mode.to_string(),
            read_timeout: Duration::from_secs(WS_READ_TIMEOUT_SECS),
        }
    }

    /// Runs the reconnect loop until `shutdown_rx` signals `true`.
    pub async fn run(self, mut shutdown_rx: watch::Receiver<bool>) {
        let mut backoff = Duration::from_secs(1);
        let max_backoff = Duration::from_secs(30);
        let stable_threshold = Duration::from_secs(WS_STABLE_SESSION_SECS);
        let mut had_previous_connection = false;

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            match tokio_tungstenite::connect_async(&self.ws_url).await {
                Ok((mut ws_stream, _)) => {
                    let connected_at = Instant::now();
                    if had_previous_connection {
                        // Signal reconnect so actors reconcile immediately (P1).
                        self.hub.notify_ws_reconnected(Utc::now(), connected_at);
                    } else {
                        self.hub.record_heartbeat(Utc::now(), connected_at);
                        had_previous_connection = true;
                    }

                    if !self.tokens.is_empty() {
                        let sub_msg = serde_json::json!({
                            "a": "subscribe",
                            "v": self.tokens,
                        })
                        .to_string();
                        let mode_msg = serde_json::json!({
                            "a": "mode",
                            "v": [self.mode, self.tokens],
                        })
                        .to_string();
                        let _ = ws_stream.send(Message::Text(sub_msg.into())).await;
                        let _ = ws_stream.send(Message::Text(mode_msg.into())).await;
                    }

                    loop {
                        tokio::select! {
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    let _ = ws_stream.close(None).await;
                                    return;
                                }
                            }
                            timed = tokio::time::timeout(self.read_timeout, ws_stream.next()) => {
                                match timed {
                                    Ok(Some(Ok(Message::Binary(bytes)))) => {
                                        let _ = self.hub.ingest_binary_frame(&bytes, Utc::now(), Instant::now());
                                    }
                                    Ok(Some(Ok(Message::Text(txt)))) => {
                                        let _ = self.hub.ingest_text_frame(&txt, Utc::now(), Instant::now());
                                    }
                                    Ok(Some(Ok(Message::Ping(payload)))) => {
                                        self.hub.record_heartbeat(Utc::now(), Instant::now());
                                        let _ = ws_stream.send(Message::Pong(payload)).await;
                                    }
                                    Ok(Some(Ok(Message::Pong(_)))) => {
                                        self.hub.record_heartbeat(Utc::now(), Instant::now());
                                    }
                                    // Read timeout, close, EOF, or socket error -> reconnect with backoff.
                                    Err(_) | Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => {
                                        self.hub.start_postback_buffering();
                                        break;
                                    }
                                    Ok(Some(Ok(_))) => {}
                                }
                            }
                        }
                    }

                    // P2: Back off even when a connection opens and immediately drops!
                    let session_dur = connected_at.elapsed();
                    backoff = next_ws_backoff(backoff, session_dur, stable_threshold, max_backoff);
                    tokio::select! {
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(backoff) => {}
                    }
                }
                Err(_) => {
                    // Never log `self.ws_url` because it contains `api_key` and `access_token`.
                    tokio::select! {
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(backoff) => {
                            backoff = (backoff * 2).min(max_backoff);
                        }
                    }
                }
            }
        }
    }
}
