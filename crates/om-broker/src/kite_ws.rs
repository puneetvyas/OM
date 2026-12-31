use crate::adapter::{BrokerError, MarketTick, QuoteDepthLevel, TickMode};
use crate::session::ist_offset;
use chrono::{DateTime, Datelike, Duration, NaiveTime, Utc, Weekday};
use om_domain::{BrokerOrderSnapshot, Exchange, KiteBrokerStatus, OrderType, Price, Product, Side};
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap, VecDeque};

/// Parses a single Kite Connect v3 binary WebSocket frame into zero or more `MarketTick`s (`MKT-4`).
///
/// Supports:
/// - 0/1-byte heartbeat frames (returns empty `Vec`)
/// - 8-byte LTP packets
/// - 28-byte / 32-byte Index Quote / Full packets
/// - 44-byte Quote packets
/// - 184-byte Full packets (including 5-level bid/ask market depth)
///
/// All prices are decoded using exact fixed-precision `Decimal` scaling (never `f64`).
pub fn parse_kite_binary_frame(
    frame: &[u8],
    received_utc: DateTime<Utc>,
) -> Result<Vec<MarketTick>, BrokerError> {
    if frame.len() <= 1 {
        // Kite sends a 1-byte heartbeat packet when idle.
        return Ok(Vec::new());
    }
    if frame.len() < 2 {
        return Err(BrokerError::Parse("truncated WS binary header".into()));
    }
    let packet_count = u16::from_be_bytes([frame[0], frame[1]]) as usize;
    let mut offset = 2usize;
    let mut ticks = Vec::with_capacity(packet_count);

    for idx in 0..packet_count {
        if offset + 2 > frame.len() {
            return Err(BrokerError::Parse(format!(
                "truncated WS packet length at index {idx}"
            )));
        }
        let pkt_len = u16::from_be_bytes([frame[offset], frame[offset + 1]]) as usize;
        offset += 2;
        if offset + pkt_len > frame.len() {
            return Err(BrokerError::Parse(format!(
                "truncated WS packet body at index {idx}: declared {pkt_len} bytes, remaining {}",
                frame.len() - offset
            )));
        }
        let pkt = &frame[offset..offset + pkt_len];
        offset += pkt_len;
        ticks.push(parse_single_packet(pkt, received_utc)?);
    }

    Ok(ticks)
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_i32(buf: &[u8], off: usize) -> i32 {
    i32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([buf[off], buf[off + 1]])
}

fn scale_price(raw: i32, scale: u32) -> Result<Price, BrokerError> {
    let dec = Decimal::new(i64::from(raw), scale);
    Price::new(dec).map_err(|e| BrokerError::Parse(format!("invalid tick price ({raw}): {e}")))
}

fn unix_secs_opt(raw: u32) -> Option<DateTime<Utc>> {
    if raw == 0 {
        None
    } else {
        DateTime::<Utc>::from_timestamp(i64::from(raw), 0)
    }
}

fn parse_single_packet(pkt: &[u8], received_utc: DateTime<Utc>) -> Result<MarketTick, BrokerError> {
    if pkt.len() < 8 {
        return Err(BrokerError::Parse(format!(
            "WS packet too short: {} bytes",
            pkt.len()
        )));
    }
    let token = u64::from(read_u32(pkt, 0));
    let segment = (token & 0xff) as u8;
    let tradable = segment != 9; // Segment 9 = INDICES
    let scale: u32 = match segment {
        3 => 7, // CDS (divisor 10_000_000)
        6 => 4, // BCD (divisor 10_000)
        _ => 2, // NSE, NFO, BSE, BFO, MCX, INDICES (divisor 100)
    };

    let last_price = scale_price(read_i32(pkt, 4), scale)?;

    match pkt.len() {
        8 => Ok(MarketTick {
            instrument_token: token,
            mode: TickMode::Ltp,
            tradable,
            last_price,
            last_traded_qty: None,
            average_traded_price: None,
            volume_traded: None,
            total_buy_qty: None,
            total_sell_qty: None,
            open: None,
            high: None,
            low: None,
            close: None,
            oi: None,
            oi_day_high: None,
            oi_day_low: None,
            last_trade_time_utc: None,
            exchange_timestamp_utc: None,
            depth_buy: Vec::new(),
            depth_sell: Vec::new(),
            received_utc,
        }),
        28 | 32 => {
            // Index Quote (28B) / Index Full (32B)
            let high = Some(scale_price(read_i32(pkt, 8), scale)?);
            let low = Some(scale_price(read_i32(pkt, 12), scale)?);
            let open = Some(scale_price(read_i32(pkt, 16), scale)?);
            let close = Some(scale_price(read_i32(pkt, 20), scale)?);
            let exchange_timestamp_utc = if pkt.len() == 32 {
                unix_secs_opt(read_u32(pkt, 28))
            } else {
                None
            };
            Ok(MarketTick {
                instrument_token: token,
                mode: if pkt.len() == 32 {
                    TickMode::Full
                } else {
                    TickMode::Quote
                },
                tradable,
                last_price,
                last_traded_qty: None,
                average_traded_price: None,
                volume_traded: None,
                total_buy_qty: None,
                total_sell_qty: None,
                open,
                high,
                low,
                close,
                oi: None,
                oi_day_high: None,
                oi_day_low: None,
                last_trade_time_utc: None,
                exchange_timestamp_utc,
                depth_buy: Vec::new(),
                depth_sell: Vec::new(),
                received_utc,
            })
        }
        44 | 184 => {
            let last_traded_qty = Some(read_u32(pkt, 8));
            let average_traded_price = Some(scale_price(read_i32(pkt, 12), scale)?);
            let volume_traded = Some(u64::from(read_u32(pkt, 16)));
            let total_buy_qty = Some(u64::from(read_u32(pkt, 20)));
            let total_sell_qty = Some(u64::from(read_u32(pkt, 24)));
            let open = Some(scale_price(read_i32(pkt, 28), scale)?);
            let high = Some(scale_price(read_i32(pkt, 32), scale)?);
            let low = Some(scale_price(read_i32(pkt, 36), scale)?);
            let close = Some(scale_price(read_i32(pkt, 40), scale)?);

            let (
                mode,
                last_trade_time_utc,
                oi,
                oi_day_high,
                oi_day_low,
                exchange_timestamp_utc,
                depth_buy,
                depth_sell,
            ) = if pkt.len() == 184 {
                let ltt = unix_secs_opt(read_u32(pkt, 44));
                let oi = Some(u64::from(read_u32(pkt, 48)));
                let oi_high = Some(u64::from(read_u32(pkt, 52)));
                let oi_low = Some(u64::from(read_u32(pkt, 56)));
                let ex_ts = unix_secs_opt(read_u32(pkt, 60));

                let mut buy = Vec::with_capacity(5);
                let mut sell = Vec::with_capacity(5);
                for i in 0..5 {
                    let base = 64 + i * 12;
                    buy.push(QuoteDepthLevel {
                        quantity: read_u32(pkt, base),
                        price: scale_price(read_i32(pkt, base + 4), scale)?,
                        orders: read_u16(pkt, base + 8),
                    });
                }
                for i in 0..5 {
                    let base = 124 + i * 12;
                    sell.push(QuoteDepthLevel {
                        quantity: read_u32(pkt, base),
                        price: scale_price(read_i32(pkt, base + 4), scale)?,
                        orders: read_u16(pkt, base + 8),
                    });
                }
                (TickMode::Full, ltt, oi, oi_high, oi_low, ex_ts, buy, sell)
            } else {
                (
                    TickMode::Quote,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Vec::new(),
                    Vec::new(),
                )
            };

            Ok(MarketTick {
                instrument_token: token,
                mode,
                tradable,
                last_price,
                last_traded_qty,
                average_traded_price,
                volume_traded,
                total_buy_qty,
                total_sell_qty,
                open,
                high,
                low,
                close,
                oi,
                oi_day_high,
                oi_day_low,
                last_trade_time_utc,
                exchange_timestamp_utc,
                depth_buy,
                depth_sell,
                received_utc,
            })
        }
        other => Err(BrokerError::Parse(format!(
            "unsupported Kite WS packet length: {other} bytes"
        ))),
    }
}

/// Parses a Kite Connect WebSocket text message (`{"type": "order", "data": {...}}`) into
/// `Option<BrokerOrderSnapshot>` (returns `None` for non-order text messages like `"error"`/`"message"`).
pub fn parse_kite_ws_text_postback(
    text: &str,
    fallback_utc: DateTime<Utc>,
) -> Result<Option<BrokerOrderSnapshot>, BrokerError> {
    let val: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| BrokerError::Parse(format!("invalid WS text JSON: {e}")))?;
    if val.get("type").and_then(|v| v.as_str()) != Some("order") {
        return Ok(None);
    }
    let data = val
        .get("data")
        .ok_or_else(|| BrokerError::Parse("WS order postback missing 'data'".into()))?;
    let snap = parse_kite_order_value(data, fallback_utc)?;
    Ok(Some(snap))
}

/// Shared Kite JSON -> `BrokerOrderSnapshot` decoder used by both WebSocket postbacks and REST `GET /orders`.
pub fn parse_kite_order_value(
    v: &serde_json::Value,
    fallback_utc: DateTime<Utc>,
) -> Result<BrokerOrderSnapshot, BrokerError> {
    let req_str = |field: &str| -> Result<&str, BrokerError> {
        v.get(field)
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BrokerError::Parse(format!("Kite order missing '{field}'")))
    };

    let broker_order_id = req_str("order_id")?.to_string();
    let parent_order_id = v
        .get("parent_order_id")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let tag = v
        .get("tag")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let exchange = parse_exchange_str(req_str("exchange")?)?;
    let tradingsymbol = req_str("tradingsymbol")?.to_string();
    let side = match req_str("transaction_type")? {
        "BUY" => Side::Buy,
        "SELL" => Side::Sell,
        other => {
            return Err(BrokerError::Parse(format!(
                "unknown transaction_type '{other}'"
            )))
        }
    };
    let product = match req_str("product")? {
        "CNC" => Product::CNC,
        "MIS" => Product::MIS,
        "NRML" => Product::NRML,
        other => return Err(BrokerError::Parse(format!("unknown product '{other}'"))),
    };
    let order_type = match req_str("order_type")? {
        "MARKET" => OrderType::Market,
        "LIMIT" => OrderType::Limit,
        "SL" => OrderType::StopLossLimit,
        "SL-M" => OrderType::StopLossMarket,
        other => return Err(BrokerError::Parse(format!("unknown order_type '{other}'"))),
    };
    let quantity = v
        .get("quantity")
        .and_then(|x| x.as_u64())
        .ok_or_else(|| BrokerError::Parse("Kite order missing integer 'quantity'".into()))?;
    let filled_quantity = v
        .get("filled_quantity")
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let price = parse_optional_json_price(v.get("price"))?;
    let status = parse_kite_status(req_str("status")?);
    let order_timestamp_utc = v
        .get("order_timestamp")
        .and_then(|x| x.as_str())
        .and_then(parse_kite_timestamp_ist_or_rfc3339)
        .unwrap_or(fallback_utc);

    Ok(BrokerOrderSnapshot {
        broker_order_id,
        parent_order_id,
        tag,
        exchange,
        tradingsymbol,
        side,
        product,
        order_type,
        quantity,
        filled_quantity,
        price,
        status,
        order_timestamp_utc,
    })
}

pub(crate) fn parse_exchange_str(raw: &str) -> Result<Exchange, BrokerError> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "NSE" => Ok(Exchange::NSE),
        "BSE" => Ok(Exchange::BSE),
        "NFO" => Ok(Exchange::NFO),
        "BFO" => Ok(Exchange::BFO),
        "CDS" => Ok(Exchange::CDS),
        "MCX" => Ok(Exchange::MCX),
        other => Err(BrokerError::Parse(format!("unknown exchange '{other}'"))),
    }
}

pub(crate) fn parse_optional_json_price(
    val: Option<&serde_json::Value>,
) -> Result<Option<Price>, BrokerError> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let s = if let Some(s) = v.as_str() {
        s.trim().to_string()
    } else if v.is_number() {
        v.to_string()
    } else {
        return Err(BrokerError::Parse(format!("invalid price JSON value: {v}")));
    };
    if s.is_empty() || s == "0" || s == "0.0" || s == "0.00" {
        return Ok(None);
    }
    let p = Price::from_str_exact(&s).map_err(BrokerError::Parse)?;
    Ok(Some(p))
}

pub(crate) fn parse_kite_timestamp_ist_or_rfc3339(raw: &str) -> Option<DateTime<Utc>> {
    let raw = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    // Kite REST / WS timestamps are commonly "YYYY-MM-DD HH:MM:SS" in IST.
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S") {
        return ist_offset()
            .from_local_datetime(&naive)
            .single()
            .map(|dt| dt.with_timezone(&Utc));
    }
    None
}

fn parse_kite_status(raw: &str) -> KiteBrokerStatus {
    match raw.trim().to_ascii_uppercase().as_str() {
        "OPEN" => KiteBrokerStatus::Open,
        "OPEN PENDING" => KiteBrokerStatus::OpenPending,
        "PUT ORDER REQ RECEIVED" => KiteBrokerStatus::PutOrderReqReceived,
        "VALIDATION PENDING" => KiteBrokerStatus::ValidationPending,
        "TRIGGER PENDING" => KiteBrokerStatus::TriggerPending,
        "AMO REQ RECEIVED" => KiteBrokerStatus::AmoReqReceived,
        "MODIFY PENDING" => KiteBrokerStatus::ModifyPending,
        "CANCEL PENDING" => KiteBrokerStatus::CancelPending,
        "COMPLETE" => KiteBrokerStatus::Complete,
        "CANCELLED" => KiteBrokerStatus::Cancelled,
        "REJECTED" => KiteBrokerStatus::Rejected,
        other => KiteBrokerStatus::Other(other.to_string()),
    }
}

use chrono::TimeZone;

/// WS-Buffer-First postback buffer used during cold boot and reconnect (`ADR-09`).
///
/// Captures WebSocket order updates **before** REST snapshots are fetched so no fill or
/// status change is ever missed in the gap between REST snapshot and live streaming.
#[derive(Debug, Default)]
pub struct WsPostbackBuffer {
    buffering: bool,
    queue: VecDeque<BrokerOrderSnapshot>,
}

impl WsPostbackBuffer {
    pub fn start_buffering(&mut self) {
        self.buffering = true;
    }

    pub fn is_buffering(&self) -> bool {
        self.buffering
    }

    pub fn push(&mut self, postback: BrokerOrderSnapshot) {
        self.queue.push_back(postback);
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Stops buffering and drains all captured postbacks in strict FIFO arrival order.
    pub fn finish_and_drain(&mut self) -> Vec<BrokerOrderSnapshot> {
        self.buffering = false;
        self.queue.drain(..).collect()
    }
}

/// Priority tier for WebSocket token allocation under Zerodha's 3,000/conn × 3-conn cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SubscriptionPriority {
    Watchlist = 1,
    ActivePanel = 2,
    OpenPositionOrOrder = 3,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionAllocation {
    /// Per-connection token lists (at most `max_connections` buckets, each `<= max_per_connection`).
    pub connections: Vec<Vec<u64>>,
    /// Tokens omitted because total demand exceeded Zerodha's API-key streaming cap.
    pub dropped_tokens: Vec<u64>,
}

/// Allocates streaming tokens across Zerodha WebSocket connections by priority.
pub struct SubscriptionAllocator {
    max_per_connection: usize,
    max_connections: usize,
}

impl SubscriptionAllocator {
    pub fn new(max_per_connection: usize, max_connections: usize) -> Self {
        Self {
            max_per_connection,
            max_connections,
        }
    }

    pub fn allocate(&self, requested: &[(u64, SubscriptionPriority)]) -> SubscriptionAllocation {
        // Deduplicate by keeping the highest priority requested for each token.
        let mut best: BTreeMap<u64, SubscriptionPriority> = BTreeMap::new();
        for &(tok, prio) in requested {
            best.entry(tok)
                .and_modify(|p| {
                    if prio > *p {
                        *p = prio;
                    }
                })
                .or_insert(prio);
        }

        // Sort highest priority first, then deterministic token order.
        let mut ordered: Vec<(u64, SubscriptionPriority)> = best.into_iter().collect();
        ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let cap = self.max_per_connection.saturating_mul(self.max_connections);
        let mut connections: Vec<Vec<u64>> = Vec::new();
        let mut dropped_tokens = Vec::new();

        for (idx, (tok, _)) in ordered.into_iter().enumerate() {
            if idx >= cap {
                dropped_tokens.push(tok);
                continue;
            }
            let conn_idx = idx / self.max_per_connection;
            if connections.len() <= conn_idx {
                connections.push(Vec::with_capacity(self.max_per_connection.min(256)));
            }
            connections[conn_idx].push(tok);
        }

        SubscriptionAllocation {
            connections,
            dropped_tokens,
        }
    }
}

/// Checks whether `now_utc` falls inside regular IST market hours for `exchange` (`MKT-5`).
pub fn is_within_market_hours_ist(exchange: Exchange, now_utc: DateTime<Utc>) -> bool {
    let ist_dt = now_utc.with_timezone(&ist_offset());
    if matches!(ist_dt.weekday(), Weekday::Sat | Weekday::Sun) {
        return false;
    }
    let t = ist_dt.time();
    let (open, close) = match exchange {
        Exchange::NSE | Exchange::BSE | Exchange::NFO | Exchange::BFO => (
            NaiveTime::from_hms_opt(9, 15, 0).unwrap(),
            NaiveTime::from_hms_opt(15, 30, 0).unwrap(),
        ),
        Exchange::CDS => (
            NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            NaiveTime::from_hms_opt(17, 0, 0).unwrap(),
        ),
        Exchange::MCX => (
            NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            NaiveTime::from_hms_opt(23, 30, 0).unwrap(),
        ),
    };
    t >= open && t <= close
}

#[derive(Debug, Clone)]
struct TrackedToken {
    exchange: Exchange,
    subscribed_utc: DateTime<Utc>,
    last_tick_utc: Option<DateTime<Utc>>,
}

/// Tracks per-instrument tick staleness during market hours (`MKT-5`, `RSK-10`) and feed heartbeat health (`ACC-3`).
pub struct StalenessTracker {
    stale_threshold: Duration,
    feed_heartbeat_timeout: Duration,
    last_feed_activity_utc: Option<DateTime<Utc>>,
    tokens: HashMap<u64, TrackedToken>,
}

impl StalenessTracker {
    pub fn new(stale_price_threshold_secs: u64) -> Self {
        Self {
            stale_threshold: Duration::seconds(stale_price_threshold_secs as i64),
            feed_heartbeat_timeout: Duration::seconds(15),
            last_feed_activity_utc: None,
            tokens: HashMap::new(),
        }
    }

    pub fn register_token(&mut self, token: u64, exchange: Exchange, now_utc: DateTime<Utc>) {
        self.tokens.entry(token).or_insert(TrackedToken {
            exchange,
            subscribed_utc: now_utc,
            last_tick_utc: None,
        });
    }

    pub fn record_heartbeat(&mut self, now_utc: DateTime<Utc>) {
        self.last_feed_activity_utc = Some(now_utc);
    }

    pub fn record_tick(&mut self, token: u64, exchange: Exchange, received_utc: DateTime<Utc>) {
        self.last_feed_activity_utc = Some(received_utc);
        self.tokens
            .entry(token)
            .and_modify(|e| e.last_tick_utc = Some(received_utc))
            .or_insert(TrackedToken {
                exchange,
                subscribed_utc: received_utc,
                last_tick_utc: Some(received_utc),
            });
    }

    /// True if a WS heartbeat or tick was observed within `feed_heartbeat_timeout`.
    pub fn is_feed_healthy(&self, now_utc: DateTime<Utc>) -> bool {
        self.last_feed_activity_utc
            .is_some_and(|ts| now_utc - ts <= self.feed_heartbeat_timeout)
    }

    /// True iff `token` is in active market hours AND has no fresh tick within `stale_threshold` (`MKT-5`, `RSK-10`).
    /// Outside market hours, returns `false` so closed markets never trigger false stale alarms.
    pub fn is_stale(&self, token: u64, now_utc: DateTime<Utc>) -> bool {
        let Some(entry) = self.tokens.get(&token) else {
            return true; // Unknown/unsubscribed token cannot be trusted as fresh!
        };
        if !is_within_market_hours_ist(entry.exchange, now_utc) {
            return false;
        }
        let reference = entry.last_tick_utc.unwrap_or(entry.subscribed_utc);
        now_utc - reference > self.stale_threshold
    }

    pub fn stale_tokens(&self, now_utc: DateTime<Utc>) -> Vec<u64> {
        let mut stale: Vec<u64> = self
            .tokens
            .keys()
            .copied()
            .filter(|&tok| self.is_stale(tok, now_utc))
            .collect();
        stale.sort_unstable();
        stale
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_u16(buf: &mut Vec<u8>, v: u16) {
        buf.extend_from_slice(&v.to_be_bytes());
    }
    fn push_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend_from_slice(&v.to_be_bytes());
    }
    fn push_i32(buf: &mut Vec<u8>, v: i32) {
        buf.extend_from_slice(&v.to_be_bytes());
    }

    #[test]
    fn decodes_kite_binary_ltp_full_5_level_depth_and_cds_currency_scale() {
        let now = Utc::now();
        // 1-byte heartbeat -> empty ticks
        assert!(parse_kite_binary_frame(&[0x00], now).unwrap().is_empty());

        // Frame with 2 packets:
        // Packet 1: 8-byte CDS LTP (segment=3 -> scale 7 -> 83.2550000)
        // Packet 2: 184-byte NSE Full mode with 5-level depth (INFY token=408065 -> segment 1 -> scale 2)
        let mut frame = Vec::new();
        push_u16(&mut frame, 2);

        // Packet 1 (8 bytes): token = (1000 << 8) | 3 = 256003 (CDS)
        push_u16(&mut frame, 8);
        push_u32(&mut frame, (1000 << 8) | 3);
        push_i32(&mut frame, 832_550_000); // 83.2550000

        // Packet 2 (184 bytes)
        push_u16(&mut frame, 184);
        let start = frame.len();
        push_u32(&mut frame, 408065); // token (408065 & 0xff == 1 -> NSE)
        push_i32(&mut frame, 150_050); // ltp = 1500.50
        push_u32(&mut frame, 25); // last_qty
        push_i32(&mut frame, 149_825); // avg = 1498.25
        push_u32(&mut frame, 1_234_567); // volume
        push_u32(&mut frame, 50_000); // buy_qty
        push_u32(&mut frame, 45_000); // sell_qty
        push_i32(&mut frame, 149_000); // open
        push_i32(&mut frame, 151_000); // high
        push_i32(&mut frame, 148_500); // low
        push_i32(&mut frame, 149_200); // close
        push_u32(&mut frame, 1_766_822_400); // last_trade_time
        push_u32(&mut frame, 0); // oi
        push_u32(&mut frame, 0); // oi_day_high
        push_u32(&mut frame, 0); // oi_day_low
        push_u32(&mut frame, 1_766_822_401); // exchange_timestamp
        for i in 0..5u32 {
            push_u32(&mut frame, 100 + i * 10); // qty
            push_i32(&mut frame, 150_000 - (i as i32) * 5); // price
            push_u16(&mut frame, 3 + i as u16); // orders
            push_u16(&mut frame, 0); // pad
        }
        for i in 0..5u32 {
            push_u32(&mut frame, 200 + i * 10);
            push_i32(&mut frame, 150_050 + (i as i32) * 5);
            push_u16(&mut frame, 4 + i as u16);
            push_u16(&mut frame, 0);
        }
        assert_eq!(frame.len() - start, 184);

        let ticks = parse_kite_binary_frame(&frame, now).unwrap();
        assert_eq!(ticks.len(), 2);

        assert_eq!(ticks[0].mode, TickMode::Ltp);
        assert_eq!(
            ticks[0].last_price,
            Price::from_str_exact("83.2550000").unwrap()
        );

        assert_eq!(ticks[1].instrument_token, 408065);
        assert_eq!(ticks[1].mode, TickMode::Full);
        assert_eq!(
            ticks[1].last_price,
            Price::from_str_exact("1500.50").unwrap()
        );
        assert_eq!(ticks[1].volume_traded, Some(1_234_567));
        assert_eq!(ticks[1].depth_buy.len(), 5);
        assert_eq!(ticks[1].depth_sell.len(), 5);
        assert_eq!(ticks[1].depth_buy[0].quantity, 100);
        assert_eq!(
            ticks[1].depth_buy[0].price,
            Price::from_str_exact("1500.00").unwrap()
        );
        assert_eq!(
            ticks[1].depth_sell[4].price,
            Price::from_str_exact("1500.70").unwrap()
        );

        // Truncated packet returns clean Parse error (never panics).
        assert!(parse_kite_binary_frame(&frame[..frame.len() - 5], now).is_err());
    }

    #[test]
    fn parses_ws_order_postback_and_buffers_fifo() {
        let now = Utc::now();
        let json = serde_json::json!({
            "type": "order",
            "data": {
                "order_id": "261231000123456",
                "tag": "OME01J9X4K8M2P7Q3R9V",
                "exchange": "NSE",
                "tradingsymbol": "INFY",
                "transaction_type": "BUY",
                "product": "CNC",
                "order_type": "LIMIT",
                "quantity": 100,
                "filled_quantity": 40,
                "price": 1500.5,
                "status": "OPEN",
                "order_timestamp": "2026-12-31 09:20:05"
            }
        })
        .to_string();

        let snap = parse_kite_ws_text_postback(&json, now).unwrap().unwrap();
        assert_eq!(snap.broker_order_id, "261231000123456");
        assert_eq!(snap.tag.as_deref(), Some("OME01J9X4K8M2P7Q3R9V"));
        assert_eq!(snap.filled_quantity, 40);
        assert_eq!(snap.price, Some(Price::from_str_exact("1500.5").unwrap()));
        assert_eq!(snap.status, KiteBrokerStatus::Open);

        let mut buf = WsPostbackBuffer::default();
        buf.start_buffering();
        buf.push(snap.clone());
        assert_eq!(buf.len(), 1);
        let drained = buf.finish_and_drain();
        assert!(!buf.is_buffering());
        assert_eq!(drained, vec![snap]);
    }

    #[test]
    fn subscription_allocator_prioritizes_open_positions_and_enforces_caps() {
        let alloc = SubscriptionAllocator::new(2, 2); // total cap = 4 across 2 conns
        let req = vec![
            (10, SubscriptionPriority::Watchlist),
            (11, SubscriptionPriority::Watchlist),
            (20, SubscriptionPriority::ActivePanel),
            (30, SubscriptionPriority::OpenPositionOrOrder),
            (31, SubscriptionPriority::OpenPositionOrOrder),
            (10, SubscriptionPriority::ActivePanel), // duplicate upgraded to ActivePanel
        ];
        let res = alloc.allocate(&req);
        assert_eq!(res.connections.len(), 2);
        assert_eq!(res.connections[0], vec![30, 31]);
        assert_eq!(res.connections[1], vec![10, 20]);
        assert_eq!(res.dropped_tokens, vec![11]);
    }

    #[test]
    fn staleness_tracker_respects_ist_market_hours_and_threshold() {
        let mut tracker = StalenessTracker::new(5);
        // Thursday 2026-12-31 10:00:00 IST (within NSE & MCX hours)
        let t0 = DateTime::parse_from_rfc3339("2026-12-31T10:00:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        tracker.record_tick(408065, Exchange::NSE, t0);
        assert!(tracker.is_feed_healthy(t0 + Duration::seconds(4)));
        assert!(!tracker.is_stale(408065, t0 + Duration::seconds(5)));
        assert!(tracker.is_stale(408065, t0 + Duration::seconds(6)));
        assert_eq!(
            tracker.stale_tokens(t0 + Duration::seconds(6)),
            vec![408065]
        );

        // After NSE close (18:00 IST): NSE is NOT stale, while MCX (open until 23:30 IST) IS stale!
        let evening = DateTime::parse_from_rfc3339("2026-12-31T18:00:00+05:30")
            .unwrap()
            .with_timezone(&Utc);
        tracker.register_token(999, Exchange::MCX, evening - Duration::seconds(10));
        assert!(!tracker.is_stale(408065, evening));
        assert!(tracker.is_stale(999, evening));
    }
}
