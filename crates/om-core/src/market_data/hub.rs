//! Live market state shared by the feed, the IPC server and the account actors.

use super::candles::CandleBuilder;
use super::instruments::InstrumentMaster;
use crate::history_sink::OffPathHistorySink;
use chrono::{DateTime, NaiveDate, Utc};
use om_broker::{
    parse_kite_binary_frame, parse_kite_ws_text_postback, BrokerError, FeedHealth,
    InstrumentMasterDiff, MarketCalendar, MarketTick, QuoteDepthLevel, StalenessTracker,
    SubscriptionAllocator, SubscriptionPriority, TickFreshness, WsPostbackBuffer, WsTextPostback,
};
use om_domain::{BrokerOrderSnapshot, Exchange, Instrument, Price};
use om_market_history::{normalize_utc_micros, CandleRecord, TickRecord};
use om_risk::{InstrumentMeta, RiskMarketSnapshot};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;
use tokio::sync::watch;

/// Kite's limit for one WebSocket connection, unless configured lower. The driver opens one.
const MAX_SUBSCRIBED_TOKENS: usize = 3_000;

/// Quote returned by `tt quote`.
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
    pub depth_buy: Vec<QuoteDepthLevel>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub depth_sell: Vec<QuoteDepthLevel>,
}

/// What one binary WebSocket frame contained.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BinaryIngestSummary {
    pub ticks_ingested: usize,
    pub skipped_unknown_packets: usize,
    pub skipped_invalid_packets: usize,
    pub heartbeat_only: bool,
}

/// Called with every tick, for example to feed the Paper Engine.
pub type TickObserver = Arc<dyn Fn(&MarketTick) + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TickOrigin {
    Exchange,
    /// Invented locally for offline Paper sessions. Must never reach stored history.
    Simulated,
}

struct LiveState {
    latest_ticks: HashMap<u64, MarketTick>,
    /// Ticks seen per token. Gives every stored tick a distinct key even when several carry the
    /// same exchange second or arrive out of order.
    tick_counts: HashMap<u64, u32>,
    candles: CandleBuilder,
    staleness: StalenessTracker,
    postback_buffer: WsPostbackBuffer,
    postback_inbox: Vec<BrokerOrderSnapshot>,
    subscriptions: HashMap<u64, SubscriptionPriority>,
    unsubscribed_over_limit: usize,
}

/// Thread-safe market state. Holds no lock while calling observers or the history sink.
pub struct MarketHub {
    master: RwLock<Arc<InstrumentMaster>>,
    live: RwLock<LiveState>,
    history_sink: Option<Arc<OffPathHistorySink>>,
    tick_observers: RwLock<Vec<TickObserver>>,
    connection_epoch: AtomicU64,
    wanted_tokens: watch::Sender<Arc<BTreeSet<u64>>>,
    max_subscriptions: usize,
}

impl MarketHub {
    pub fn new(
        stale_price_threshold_secs: u64,
        calendar: MarketCalendar,
        history_sink: Option<Arc<OffPathHistorySink>>,
    ) -> Self {
        Self {
            master: RwLock::new(Arc::new(InstrumentMaster::default())),
            live: RwLock::new(LiveState {
                latest_ticks: HashMap::new(),
                tick_counts: HashMap::new(),
                candles: CandleBuilder::default(),
                staleness: StalenessTracker::with_calendar(stale_price_threshold_secs, calendar),
                postback_buffer: WsPostbackBuffer::default(),
                postback_inbox: Vec::new(),
                subscriptions: HashMap::new(),
                unsubscribed_over_limit: 0,
            }),
            history_sink,
            tick_observers: RwLock::new(Vec::new()),
            connection_epoch: AtomicU64::new(0),
            wanted_tokens: watch::Sender::new(Arc::new(BTreeSet::new())),
            max_subscriptions: MAX_SUBSCRIBED_TOKENS,
        }
    }

    pub fn with_max_subscriptions(mut self, max: usize) -> Self {
        self.max_subscriptions = max.min(MAX_SUBSCRIBED_TOKENS);
        self
    }

    fn live(&self) -> RwLockReadGuard<'_, LiveState> {
        self.live.read().expect("market hub lock poisoned")
    }

    fn live_mut(&self) -> RwLockWriteGuard<'_, LiveState> {
        self.live.write().expect("market hub lock poisoned")
    }

    // --- Instruments ---

    /// Replaces the instrument master.
    pub fn load_instruments(&self, instruments: Vec<Instrument>, valid_date: Option<NaiveDate>) {
        self.load_instruments_with_report(instruments, valid_date, None, Vec::new());
    }

    /// Replaces the instrument master together with the daily refresh diff and any quarantined
    /// conflicting duplicates for `ACC-3` pre-market checks.
    pub fn load_instruments_with_report(
        &self,
        instruments: Vec<Instrument>,
        valid_date: Option<NaiveDate>,
        last_diff: Option<InstrumentMasterDiff>,
        conflicting_duplicates: Vec<u64>,
    ) {
        let master = Arc::new(InstrumentMaster::with_refresh_report(
            instruments,
            valid_date,
            last_diff,
            conflicting_duplicates,
        ));
        {
            let mut live = self.live_mut();
            for inst in master.iter() {
                live.staleness
                    .register_token(inst.instrument_token, inst.exchange);
            }
        }
        *self.master.write().expect("instrument lock poisoned") = master;
    }

    /// The current instrument master. Cheap: callers share one copy.
    pub fn instruments(&self) -> Arc<InstrumentMaster> {
        Arc::clone(&self.master.read().expect("instrument lock poisoned"))
    }

    pub fn find_instrument(&self, exchange: Exchange, tradingsymbol: &str) -> Option<Instrument> {
        self.instruments()
            .by_symbol(exchange, tradingsymbol)
            .cloned()
    }

    pub fn find_instrument_by_token(&self, token: u64) -> Option<Instrument> {
        self.instruments().by_token(token).cloned()
    }

    /// See [`InstrumentMaster::meta`].
    pub fn instrument_meta(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
    ) -> Option<InstrumentMeta> {
        self.instruments().meta(exchange, tradingsymbol)
    }

    // --- Ticks ---

    /// Registers a callback for every tick. It runs on the feed's thread, so it must be quick.
    pub fn register_tick_observer(&self, observer: TickObserver) {
        self.tick_observers
            .write()
            .expect("tick observer lock poisoned")
            .push(observer);
    }

    /// Takes in one tick from the exchange.
    pub fn ingest_tick(&self, tick: MarketTick, now_mono: Instant) {
        self.ingest(tick, now_mono, TickOrigin::Exchange);
    }

    /// Takes in a made-up tick for an offline Paper session. It drives prices and the Paper Engine
    /// like a real one but is never written to market history.
    pub fn ingest_simulated_tick(&self, tick: MarketTick, now_mono: Instant) {
        self.ingest(tick, now_mono, TickOrigin::Simulated);
    }

    fn ingest(&self, tick: MarketTick, now_mono: Instant, origin: TickOrigin) {
        let token = tick.instrument_token;
        let master = self.instruments();
        let (exchange, tradingsymbol) = match master.by_token(token) {
            Some(inst) => (inst.exchange, inst.tradingsymbol.clone()),
            None => (Exchange::NSE, format!("TOKEN{token}")),
        };
        let at_utc = normalize_utc_micros(tick.exchange_timestamp_utc.unwrap_or(tick.received_utc));

        let (sequence, finished_bar) = {
            let mut live = self.live_mut();
            live.staleness
                .record_tick_mono(token, exchange, tick.received_utc, now_mono);
            live.latest_ticks.insert(token, tick.clone());
            let count = live.tick_counts.entry(token).or_insert(0);
            let sequence = *count;
            *count = count.wrapping_add(1);
            let bar = match origin {
                TickOrigin::Exchange => live.candles.add(exchange, &tradingsymbol, &tick, at_utc),
                TickOrigin::Simulated => None,
            };
            (sequence, bar)
        };

        let observers = self
            .tick_observers
            .read()
            .expect("tick observer lock poisoned")
            .clone();
        for observer in &observers {
            observer(&tick);
        }

        if origin == TickOrigin::Simulated {
            return;
        }
        if let Some(sink) = &self.history_sink {
            let (best_bid, best_ask) = (tick.depth_buy.first(), tick.depth_sell.first());
            sink.try_record_tick(TickRecord {
                exchange,
                instrument_token: token,
                tradingsymbol,
                received_utc: tick.received_utc,
                exchange_timestamp_utc: tick.exchange_timestamp_utc,
                sequence,
                last_price: tick.last_price,
                last_traded_qty: tick.last_traded_qty.map(u64::from),
                volume_traded: tick.volume_traded,
                oi: tick.oi,
                best_bid: best_bid.map(|d| d.price),
                best_bid_qty: best_bid.map(|d| u64::from(d.quantity)),
                best_ask: best_ask.map(|d| d.price),
                best_ask_qty: best_ask.map(|d| u64::from(d.quantity)),
            });
        }
        self.store_candles(finished_bar);
    }

    /// Stores bars whose minute has ended. Call about once a second.
    pub fn store_finished_candles(&self, now_utc: DateTime<Utc>) {
        let bars = self.live_mut().candles.close_finished(now_utc);
        self.store_candles(bars);
    }

    /// Stores every open bar, for shutdown.
    pub fn store_all_candles(&self, now_utc: DateTime<Utc>) {
        let bars = self.live_mut().candles.close_all(now_utc);
        self.store_candles(bars);
    }

    fn store_candles(&self, bars: impl IntoIterator<Item = CandleRecord>) {
        if let Some(sink) = &self.history_sink {
            for bar in bars {
                // A full queue is counted by the sink and shown by `tt doctor`.
                sink.try_record_candle(bar);
            }
        }
    }

    /// Parses and takes in one raw Kite binary frame.
    pub fn ingest_binary_frame(
        &self,
        frame: &[u8],
        received_utc: DateTime<Utc>,
        received_mono: Instant,
    ) -> Result<BinaryIngestSummary, BrokerError> {
        let parsed = parse_kite_binary_frame(frame, received_utc)?;
        let heartbeat_only = parsed.ticks.is_empty()
            && parsed.skipped_unknown_packets == 0
            && parsed.skipped_invalid_packets == 0;
        if heartbeat_only {
            self.record_heartbeat(received_utc, received_mono);
        }
        let ticks_ingested = parsed.ticks.len();
        for tick in parsed.ticks {
            self.ingest_tick(tick, received_mono);
        }
        Ok(BinaryIngestSummary {
            ticks_ingested,
            skipped_unknown_packets: parsed.skipped_unknown_packets,
            skipped_invalid_packets: parsed.skipped_invalid_packets,
            heartbeat_only,
        })
    }

    // --- Prices and freshness ---

    /// Latest price and its freshness, measured on both the wall clock and the monotonic clock.
    pub fn risk_market_snapshot(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> RiskMarketSnapshot {
        let master = self.instruments();
        let Some(inst) = master.by_symbol(exchange, tradingsymbol) else {
            return RiskMarketSnapshot {
                last_price: None,
                tick_freshness: TickFreshness::NoTickReceived,
            };
        };
        let live = self.live();
        RiskMarketSnapshot {
            last_price: live
                .latest_ticks
                .get(&inst.instrument_token)
                .map(|t| t.last_price),
            tick_freshness: live
                .staleness
                .freshness(inst.instrument_token, now_utc, now_mono),
        }
    }

    pub fn quote_snapshot(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        include_depth: bool,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Option<QuoteSnapshot> {
        let master = self.instruments();
        let inst = master.by_symbol(exchange, tradingsymbol)?;
        let token = inst.instrument_token;
        let live = self.live();
        let tick = live.latest_ticks.get(&token)?;
        let depth = |levels: &Vec<QuoteDepthLevel>| {
            if include_depth {
                levels.clone()
            } else {
                Vec::new()
            }
        };
        Some(QuoteSnapshot {
            exchange,
            tradingsymbol: inst.tradingsymbol.clone(),
            instrument_token: token,
            last_price: tick.last_price,
            volume_traded: tick.volume_traded,
            open: tick.open,
            high: tick.high,
            low: tick.low,
            close: tick.close,
            oi: tick.oi,
            freshness: live.staleness.freshness(token, now_utc, now_mono),
            received_utc: tick.received_utc,
            depth_buy: depth(&tick.depth_buy),
            depth_sell: depth(&tick.depth_sell),
        })
    }

    pub fn record_heartbeat(&self, now_utc: DateTime<Utc>, now_mono: Instant) {
        self.live_mut()
            .staleness
            .record_heartbeat_mono(now_utc, now_mono);
    }

    /// Feed health by age of the last message (`NFR-7`).
    pub fn feed_health(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> FeedHealth {
        self.live().staleness.feed_health(now_utc, now_mono)
    }

    pub fn is_feed_healthy(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> bool {
        self.live().staleness.is_feed_healthy(now_utc, now_mono)
    }

    /// Subscribed tokens whose price is stale. Tokens nobody asked for are not listed.
    pub fn stale_tokens(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> Vec<u64> {
        let live = self.live();
        let mut stale: Vec<u64> = live
            .subscriptions
            .keys()
            .copied()
            .filter(|&t| live.staleness.freshness(t, now_utc, now_mono) != TickFreshness::Fresh)
            .collect();
        stale.sort_unstable();
        stale
    }

    // --- Subscriptions ---

    /// Asks the feed for an instrument's prices. Repeating a request is free, and a request can
    /// raise an instrument's priority but not lower it.
    pub fn subscribe(
        &self,
        exchange: Exchange,
        tradingsymbol: &str,
        priority: SubscriptionPriority,
    ) {
        let master = self.instruments();
        let Some(token) = master
            .by_symbol(exchange, tradingsymbol)
            .map(|i| i.instrument_token)
        else {
            return;
        };
        // Check and raise priority under ONE write lock so a low-priority Watchlist batch
        // can never race and downgrade an OpenPositionOrOrder subscription (`X1-13`).
        let mut live = self.live_mut();
        if live
            .subscriptions
            .get(&token)
            .is_some_and(|p| *p >= priority)
        {
            return;
        }
        live.subscriptions.insert(token, priority);
        let requested: Vec<_> = live.subscriptions.iter().map(|(&t, &p)| (t, p)).collect();
        let plan = SubscriptionAllocator::new(self.max_subscriptions, 1).allocate(&requested);
        live.unsubscribed_over_limit = plan.dropped_tokens.len();
        // Sent under the lock so that two callers cannot publish their sets in the wrong order.
        self.wanted_tokens
            .send_replace(Arc::new(plan.connections.into_iter().flatten().collect()));
    }

    /// Tokens the feed should be subscribed to, and a signal when that changes.
    pub fn watch_subscriptions(&self) -> watch::Receiver<Arc<BTreeSet<u64>>> {
        self.wanted_tokens.subscribe()
    }

    /// Requested instruments that do not fit on the feed connection and therefore get no prices.
    pub fn unsubscribed_over_limit(&self) -> usize {
        self.live().unsubscribed_over_limit
    }

    // --- Connection and order postbacks (ADR-09) ---

    /// Rises each time the feed connects. Actors reconcile when they see a new value.
    pub fn connection_epoch(&self) -> u64 {
        self.connection_epoch.load(Ordering::Acquire)
    }

    /// The feed is connected, for the first time or again. Ticks and order updates before this
    /// moment may be missing, so postbacks are held back until an actor has reconciled.
    pub fn notify_ws_connected(&self, now_utc: DateTime<Utc>, now_mono: Instant) {
        {
            let mut live = self.live_mut();
            live.staleness.record_heartbeat_mono(now_utc, now_mono);
            live.postback_buffer.start_buffering();
            live.candles.mark_gap(now_utc);
        }
        self.connection_epoch.fetch_add(1, Ordering::Release);
    }

    /// Holds back incoming postbacks until [`Self::finish_postback_buffering`].
    pub fn start_postback_buffering(&self) {
        self.live_mut().postback_buffer.start_buffering();
    }

    pub fn is_postback_buffering(&self) -> bool {
        self.live().postback_buffer.is_buffering()
    }

    /// Parses one Kite text frame and keeps any order postback in it.
    pub fn ingest_text_frame(
        &self,
        raw_text: &str,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> Result<WsTextPostback, BrokerError> {
        let postback = parse_kite_ws_text_postback(raw_text, now_utc)?;
        self.record_heartbeat(now_utc, now_mono);
        if let WsTextPostback::Order(snapshot) = &postback {
            self.push_order_postback(snapshot.clone());
        }
        Ok(postback)
    }

    pub fn push_order_postback(&self, snapshot: BrokerOrderSnapshot) {
        let mut live = self.live_mut();
        if live.postback_buffer.is_buffering() {
            live.postback_buffer.push(snapshot);
        } else {
            live.postback_inbox.push(snapshot);
        }
    }

    /// Stops holding postbacks back and returns those held, oldest first.
    pub fn finish_postback_buffering(&self) -> Vec<BrokerOrderSnapshot> {
        self.live_mut().postback_buffer.finish_and_drain()
    }

    /// Stops holding postbacks back after a failed reconciliation, without losing any.
    pub fn abort_postback_buffering(&self) {
        let mut live = self.live_mut();
        let mut held = live.postback_buffer.finish_and_drain();
        held.append(&mut live.postback_inbox);
        live.postback_inbox = held;
    }

    /// Takes postbacks that arrived while not buffering. There must be one consumer: postbacks do
    /// not name their account, so a second actor would take the first one's updates.
    pub fn drain_live_postbacks(&self) -> Vec<BrokerOrderSnapshot> {
        // Called every tick of an idle actor; avoid the write lock when there is nothing to take.
        if self.live().postback_inbox.is_empty() {
            return Vec::new();
        }
        std::mem::take(&mut self.live_mut().postback_inbox)
    }
}
