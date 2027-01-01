//! Live market data hub, dual-clock staleness tracking, WS postback buffer, and Kite WebSocket driver.
//!
//! Responsibilities:
//! - Maintains the daily `Instrument` master index and authoritative `InstrumentMeta` (`G-5.3`).
//! - Caches latest `MarketTick` quotes & 5-level depth per instrument token.
//! - Tracks tick & feed freshness using **dual-clock** `StalenessTracker` (`R7-1`: monotonic `Instant`
//!   + wall-clock UTC — never calling `_utc_replay` in production!).
//! - Buffers Kite WS order postbacks in `WsPostbackBuffer` during boot & reconnect (`ADR-09`).
//! - Fans out incoming ticks off-path to [`OffPathHistorySink`] without blocking live execution.
//! - Provides an async `KiteWsDriver` over `tokio-tungstenite` for live `wss://ws.kite.trade` streams.

use crate::history_sink::OffPathHistorySink;
use chrono::{DateTime, NaiveDate, Utc};
use futures_util::{SinkExt, StreamExt};
use om_broker::{
    parse_kite_binary_frame, parse_kite_ws_text_postback, search_instruments, FeedHealth,
    InstrumentSearchQuery, MarketCalendar, MarketTick, StalenessTracker, SubscriptionAllocation,
    SubscriptionAllocator, SubscriptionPriority, TickFreshness, WsPostbackBuffer, WsTextPostback,
};
use om_domain::{BrokerOrderSnapshot, Exchange, Instrument, Price};
use om_market_history::TickRecord;
use om_risk::{InstrumentMeta, RiskMarketSnapshot};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;

/// Kite Connect v3 WebSocket endpoint.
pub const KITE_WS_URL: &str = "wss://ws.kite.trade";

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

struct MarketHubInner {
    instruments_by_token: HashMap<u64, Instrument>,
    token_by_symbol: HashMap<(Exchange, String), u64>,
    instrument_valid_date: Option<NaiveDate>,
    latest_ticks: HashMap<u64, MarketTick>,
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
                instrument_valid_date: None,
                latest_ticks: HashMap::new(),
                staleness: StalenessTracker::with_calendar(stale_price_threshold_secs, calendar),
                postback_buffer: WsPostbackBuffer::default(),
                postback_inbox: Vec::new(),
                subscriptions: HashMap::new(),
                allocator: SubscriptionAllocator::new(3_000, 3),
            }),
            history_sink,
            tick_observers: RwLock::new(Vec::new()),
        }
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

    /// Derives authoritative [`InstrumentMeta`] (`G-5.3`) from the loaded instrument master.
    pub fn instrument_meta(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
    ) -> Option<InstrumentMeta> {
        let inst = self.find_instrument(exchange, tradingsymbol)?;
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
        let contract_multiplier = match inst.exchange {
            Exchange::NSE | Exchange::BSE | Exchange::NFO | Exchange::BFO => Decimal::ONE,
            Exchange::CDS | Exchange::MCX => Decimal::from(inst.lot_size.max(1)),
        };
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
    /// notifies registered observers, and enqueues an off-path [`TickRecord`] (never blocking).
    pub fn ingest_tick(&self, tick: MarketTick, now_mono: Instant) {
        let (exchange, tradingsymbol) = {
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
            (exchange, tradingsymbol)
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
                sequence: 0,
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
    /// `WsPostbackBuffer` until the reconciliation pass calls [`Self::finish_postback_buffering`].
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

/// Async live Kite Connect v3 WebSocket driver with exponential reconnect backoff (`MKT-4`, `ADR-09`).
///
/// Connects to `wss://ws.kite.trade?api_key=...&access_token=...`, sends subscribe/mode JSON
/// frames, and routes binary ticks and text order postbacks straight into [`MarketHub`].
pub struct KiteWsDriver {
    ws_url: String,
    hub: Arc<MarketHub>,
    tokens: Vec<u64>,
    mode: String,
}

impl KiteWsDriver {
    /// Builds a live Kite WebSocket driver for the given endpoint URL (keep URL internal; never log).
    pub fn new(ws_url: String, hub: Arc<MarketHub>, tokens: Vec<u64>, mode: &str) -> Self {
        Self {
            ws_url,
            hub,
            tokens,
            mode: mode.to_string(),
        }
    }

    /// Runs the reconnect loop until `shutdown_rx` signals `true`.
    pub async fn run(self, mut shutdown_rx: watch::Receiver<bool>) {
        let mut backoff = Duration::from_secs(1);
        let max_backoff = Duration::from_secs(30);

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            match tokio_tungstenite::connect_async(&self.ws_url).await {
                Ok((mut ws_stream, _)) => {
                    backoff = Duration::from_secs(1);
                    self.hub.record_heartbeat(Utc::now(), Instant::now());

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
                            maybe_msg = ws_stream.next() => {
                                match maybe_msg {
                                    Some(Ok(Message::Binary(bytes))) => {
                                        let _ = self.hub.ingest_binary_frame(&bytes, Utc::now(), Instant::now());
                                    }
                                    Some(Ok(Message::Text(txt))) => {
                                        let _ = self.hub.ingest_text_frame(&txt, Utc::now(), Instant::now());
                                    }
                                    Some(Ok(Message::Ping(payload))) => {
                                        self.hub.record_heartbeat(Utc::now(), Instant::now());
                                        let _ = ws_stream.send(Message::Pong(payload)).await;
                                    }
                                    Some(Ok(Message::Pong(_))) => {
                                        self.hub.record_heartbeat(Utc::now(), Instant::now());
                                    }
                                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                                        // Connection dropped: activate WS postback buffering for next reconnect.
                                        self.hub.start_postback_buffering();
                                        break;
                                    }
                                    Some(Ok(_)) => {}
                                }
                            }
                        }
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
