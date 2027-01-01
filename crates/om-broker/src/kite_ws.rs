use crate::adapter::{BrokerError, MarketTick, QuoteDepthLevel, TickMode, UnsupportedBrokerRow};
use crate::kite_connect::parse_supported_product;
use crate::session::ist_offset;
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use om_domain::{BrokerOrderSnapshot, Exchange, KiteBrokerStatus, OrderType, Price, Side};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration as StdDuration, Instant};

/// Outcome of decoding a Kite Connect v3 binary WebSocket frame (SF-M1, R2-SF8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryFrameResult {
    pub ticks: Vec<MarketTick>,
    /// Number of packets with unsupported/unknown lengths skipped without discarding good ticks.
    pub skipped_unknown_packets: usize,
    /// Number of packets with corrupted/invalid field values (e.g. negative prices) skipped without discarding good ticks (R2-SF8).
    pub skipped_invalid_packets: usize,
}

/// Parses a single Kite Connect v3 binary WebSocket frame (`MKT-4`).
///
/// Supports 1B heartbeats, 8B LTP, 28B/32B Index Quote/Full, 44B Quote, and 184B Full (5-level depth).
/// Unsupported packet lengths AND individual invalid-price packets inside a structurally valid frame
/// are skipped & counted rather than discarding good ticks (SF-M1, R2-SF8).
/// Truncated frames still return `Err(BrokerError::Parse)`.
pub fn parse_kite_binary_frame(
    frame: &[u8],
    received_utc: DateTime<Utc>,
) -> Result<BinaryFrameResult, BrokerError> {
    if frame.len() <= 1 {
        return Ok(BinaryFrameResult {
            ticks: Vec::new(),
            skipped_unknown_packets: 0,
            skipped_invalid_packets: 0,
        });
    }
    let packet_count = u16::from_be_bytes([frame[0], frame[1]]) as usize;
    let mut offset = 2usize;
    let mut ticks = Vec::with_capacity(packet_count);
    let mut skipped_unknown_packets = 0usize;
    let mut skipped_invalid_packets = 0usize;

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
        match parse_single_packet(pkt, received_utc) {
            Ok(Some(tick)) => ticks.push(tick),
            Ok(None) => skipped_unknown_packets += 1,
            Err(_) => skipped_invalid_packets += 1,
        }
    }

    Ok(BinaryFrameResult {
        ticks,
        skipped_unknown_packets,
        skipped_invalid_packets,
    })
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

fn parse_single_packet(
    pkt: &[u8],
    received_utc: DateTime<Utc>,
) -> Result<Option<MarketTick>, BrokerError> {
    if !matches!(pkt.len(), 8 | 28 | 32 | 44 | 184) {
        // SF-M1: Skip unrecognized packet layouts without discarding valid ticks in the frame.
        return Ok(None);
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

    let tick = match pkt.len() {
        8 => MarketTick {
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
        },
        28 | 32 => {
            let high = Some(scale_price(read_i32(pkt, 8), scale)?);
            let low = Some(scale_price(read_i32(pkt, 12), scale)?);
            let open = Some(scale_price(read_i32(pkt, 16), scale)?);
            let close = Some(scale_price(read_i32(pkt, 20), scale)?);
            let exchange_timestamp_utc = if pkt.len() == 32 {
                unix_secs_opt(read_u32(pkt, 28))
            } else {
                None
            };
            MarketTick {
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
            }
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

            MarketTick {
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
            }
        }
        _ => unreachable!(),
    };
    Ok(Some(tick))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RowParseOutcome<T> {
    Parsed(T),
    Unsupported(UnsupportedBrokerRow),
}

/// Outcome of decoding a Kite WebSocket text message (`{"type": "order", "data": {...}}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsTextPostback {
    NotAnOrderMessage,
    Order(BrokerOrderSnapshot),
    UnsupportedOrder(UnsupportedBrokerRow),
}

/// Parses a Kite Connect WebSocket text message into `WsTextPostback`, preserving `status_message`
/// (`ORD-13`) and surfacing unsupported external orders (e.g. `MTF`/`CO`) instead of failing blindly.
pub fn parse_kite_ws_text_postback(
    text: &str,
    fallback_utc: DateTime<Utc>,
) -> Result<WsTextPostback, BrokerError> {
    let val: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| BrokerError::Parse(format!("invalid WS text JSON: {e}")))?;
    if val.get("type").and_then(|v| v.as_str()) != Some("order") {
        return Ok(WsTextPostback::NotAnOrderMessage);
    }
    let data = val
        .get("data")
        .ok_or_else(|| BrokerError::Parse("WS order postback missing 'data'".into()))?;
    match parse_kite_order_row(data, 0, fallback_utc)? {
        RowParseOutcome::Parsed(snap) => Ok(WsTextPostback::Order(snap)),
        RowParseOutcome::Unsupported(u) => Ok(WsTextPostback::UnsupportedOrder(u)),
    }
}

/// Parses a single Kite order JSON object, preserving `status_message` (MF-7) and returning
/// `RowParseOutcome::Unsupported` for unsupported products/exchanges/order_types like `MTF`/`CO` (MF-3).
pub(crate) fn parse_kite_order_row(
    v: &serde_json::Value,
    index: usize,
    fallback_utc: DateTime<Utc>,
) -> Result<RowParseOutcome<BrokerOrderSnapshot>, BrokerError> {
    let req_str = |field: &str| -> Result<&str, BrokerError> {
        v.get(field)
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BrokerError::Parse(format!("order[{index}] missing '{field}'")))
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

    let exchange = match parse_exchange_str(req_str("exchange")?) {
        Ok(ex) => ex,
        Err(e) => {
            return Ok(RowParseOutcome::Unsupported(UnsupportedBrokerRow {
                index,
                identifier: Some(broker_order_id),
                reason: e.to_string(),
                raw_json: v.clone(),
            }));
        }
    };
    let product = match parse_supported_product(req_str("product")?) {
        Ok(p) => p,
        Err(reason) => {
            return Ok(RowParseOutcome::Unsupported(UnsupportedBrokerRow {
                index,
                identifier: Some(broker_order_id),
                reason,
                raw_json: v.clone(),
            }));
        }
    };
    let order_type = match req_str("order_type")? {
        "MARKET" => OrderType::Market,
        "LIMIT" => OrderType::Limit,
        "SL" => OrderType::StopLossLimit,
        "SL-M" => OrderType::StopLossMarket,
        other => {
            return Ok(RowParseOutcome::Unsupported(UnsupportedBrokerRow {
                index,
                identifier: Some(broker_order_id),
                reason: format!("unsupported order_type '{other}'"),
                raw_json: v.clone(),
            }));
        }
    };

    let tradingsymbol = req_str("tradingsymbol")?.to_string();
    let side = match req_str("transaction_type")? {
        "BUY" => Side::Buy,
        "SELL" => Side::Sell,
        other => {
            return Err(BrokerError::Parse(format!(
                "order[{index}] unknown transaction_type '{other}'"
            )))
        }
    };
    let quantity = v
        .get("quantity")
        .and_then(|x| x.as_u64())
        .ok_or_else(|| BrokerError::Parse(format!("order[{index}] missing integer 'quantity'")))?;
    let filled_quantity = v
        .get("filled_quantity")
        .and_then(|x| x.as_u64())
        .ok_or_else(|| {
            BrokerError::Parse(format!("order[{index}] missing integer 'filled_quantity'"))
        })?;
    let price = parse_optional_json_price(v.get("price"))?;
    let trigger_price = parse_optional_json_price(v.get("trigger_price"))?;
    let status = KiteBrokerStatus::from_kite_str(req_str("status")?);
    let status_message = v
        .get("status_message")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let order_timestamp_utc = v
        .get("order_timestamp")
        .and_then(|x| x.as_str())
        .and_then(parse_kite_timestamp_ist_or_rfc3339)
        .unwrap_or(fallback_utc);

    Ok(RowParseOutcome::Parsed(BrokerOrderSnapshot {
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
        trigger_price,
        status,
        status_message,
        order_timestamp_utc,
    }))
}

pub(crate) fn parse_exchange_str(raw: &str) -> Result<Exchange, BrokerError> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "NSE" => Ok(Exchange::NSE),
        "BSE" => Ok(Exchange::BSE),
        "NFO" => Ok(Exchange::NFO),
        "BFO" => Ok(Exchange::BFO),
        "CDS" => Ok(Exchange::CDS),
        "MCX" => Ok(Exchange::MCX),
        other => Err(BrokerError::Parse(format!(
            "unsupported exchange '{other}'"
        ))),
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
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S") {
        return ist_offset()
            .from_local_datetime(&naive)
            .single()
            .map(|dt| dt.with_timezone(&Utc));
    }
    None
}

/// WS-Buffer-First postback buffer used during cold boot and reconnect (`ADR-09`).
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
    pub connections: Vec<Vec<u64>>,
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

/// A special exchange trading window (Budget Day, Diwali Muhurat Trading, or MCX partial session).
/// `confirmed = false` flags provisional timings (such as Muhurat Trading before the exchange
/// circular announces exact hours) so pre-market checks warn as the date approaches (`R4-4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpecialSession {
    pub open_ist: NaiveTime,
    pub close_ist: NaiveTime,
    pub confirmed: bool,
}

/// Exchange holiday & special weekend session calendar (SF-M3, SF-M4, R3-3, R4-4).
///
/// Automatically accounts for US Daylight Saving Time on MCX (`23:30 IST` in US summer DST,
/// `23:55 IST` in US winter standard time), plus explicit exchange holidays, special
/// sessions (Budget Day, Diwali Muhurat Trading, MCX evening-only sessions), and
/// per-year coverage tracking so stale/expired calendars trigger pre-market warnings.
#[derive(Debug, Clone, Default)]
pub struct MarketCalendar {
    pub holidays: HashSet<(Exchange, NaiveDate)>,
    pub special_sessions: HashMap<(Exchange, NaiveDate), SpecialSession>,
    /// Calendar years explicitly covered by loaded circulars/entries (`R3-3`).
    pub covered_years: HashSet<i32>,
    /// Per-exchange calendar years whose dates are provisional / pending official circular verification (`R6-2`).
    pub provisional_exchange_years: HashSet<(Exchange, i32)>,
}

impl MarketCalendar {
    pub fn add_holiday(&mut self, exchange: Exchange, date: NaiveDate) {
        self.covered_years.insert(date.year());
        self.holidays.insert((exchange, date));
    }

    pub fn add_special_session(
        &mut self,
        exchange: Exchange,
        date: NaiveDate,
        open_ist: NaiveTime,
        close_ist: NaiveTime,
    ) {
        self.add_special_session_with_confirmation(exchange, date, open_ist, close_ist, true);
    }

    pub fn add_special_session_with_confirmation(
        &mut self,
        exchange: Exchange,
        date: NaiveDate,
        open_ist: NaiveTime,
        close_ist: NaiveTime,
        confirmed: bool,
    ) {
        self.covered_years.insert(date.year());
        self.special_sessions.insert(
            (exchange, date),
            SpecialSession {
                open_ist,
                close_ist,
                confirmed,
            },
        );
    }

    /// Marks `(exchange, year)` as provisional until verified against official exchange circulars (`R6-2`).
    pub fn mark_exchange_year_provisional(&mut self, exchange: Exchange, year: i32) {
        self.provisional_exchange_years.insert((exchange, year));
    }

    /// Returns all exchanges whose holiday calendar for `year` is still marked provisional (`R6-2`).
    pub fn provisional_exchanges_for_year(&self, year: i32) -> Vec<Exchange> {
        let mut out: Vec<Exchange> = self
            .provisional_exchange_years
            .iter()
            .filter_map(|&(ex, y)| (y == year).then_some(ex))
            .collect();
        out.sort_by_key(|e| e.to_string());
        out
    }

    /// Returns `true` iff this calendar contains holiday/circular coverage for `year` (R3-3).
    pub fn has_coverage_for_year(&self, year: i32) -> bool {
        self.covered_years.contains(&year)
    }

    /// Returns all unconfirmed special sessions occurring within `0..=horizon_days` from `today_ist`
    /// (sorted by date, then exchange) so pre-market checks warn before provisional Muhurat dates (`R4-4`).
    pub fn upcoming_unconfirmed_sessions(
        &self,
        today_ist: NaiveDate,
        horizon_days: i64,
    ) -> Vec<(Exchange, NaiveDate)> {
        let mut out: Vec<(Exchange, NaiveDate)> = self
            .special_sessions
            .iter()
            .filter_map(|(&(ex, date), sess)| {
                if sess.confirmed {
                    return None;
                }
                let days_until = (date - today_ist).num_days();
                (days_until >= 0 && days_until <= horizon_days).then_some((ex, date))
            })
            .collect();
        out.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.0.to_string().cmp(&b.0.to_string()))
        });
        out
    }

    /// Loads exchange holidays and special sessions from a TOML file (`config/holidays.toml`, R2-SC2, R3-3, R4-4).
    pub fn from_toml_str(raw: &str) -> Result<Self, BrokerError> {
        fn default_true() -> bool {
            true
        }
        #[derive(serde::Deserialize, Default)]
        struct MetaSection {
            #[serde(default)]
            covered_years: Vec<i32>,
        }
        #[derive(serde::Deserialize)]
        struct HolidayEntry {
            exchange: String,
            date: String,
        }
        #[derive(serde::Deserialize)]
        struct SpecialSessionEntry {
            exchange: String,
            date: String,
            open_ist: String,
            close_ist: String,
            #[serde(default = "default_true")]
            confirmed: bool,
        }
        #[derive(serde::Deserialize)]
        struct ProvisionalCalendarEntry {
            exchange: String,
            year: i32,
        }
        #[derive(serde::Deserialize)]
        struct HolidayFile {
            #[serde(default)]
            meta: MetaSection,
            #[serde(default)]
            provisional_calendars: Vec<ProvisionalCalendarEntry>,
            #[serde(default)]
            holidays: Vec<HolidayEntry>,
            #[serde(default)]
            special_sessions: Vec<SpecialSessionEntry>,
        }

        let parsed: HolidayFile = toml::from_str(raw)
            .map_err(|e| BrokerError::Parse(format!("invalid holidays TOML: {e}")))?;
        let mut cal = Self::default();
        for y in parsed.meta.covered_years {
            cal.covered_years.insert(y);
        }
        for p in parsed.provisional_calendars {
            let ex = parse_exchange_str(&p.exchange)?;
            cal.mark_exchange_year_provisional(ex, p.year);
        }

        for h in parsed.holidays {
            let ex = parse_exchange_str(&h.exchange)?;
            let date = NaiveDate::parse_from_str(h.date.trim(), "%Y-%m-%d").map_err(|e| {
                BrokerError::Parse(format!("invalid holiday date '{}': {e}", h.date))
            })?;
            cal.add_holiday(ex, date);
        }
        for s in parsed.special_sessions {
            let ex = parse_exchange_str(&s.exchange)?;
            let date = NaiveDate::parse_from_str(s.date.trim(), "%Y-%m-%d").map_err(|e| {
                BrokerError::Parse(format!("invalid special session date '{}': {e}", s.date))
            })?;
            let open = NaiveTime::parse_from_str(s.open_ist.trim(), "%H:%M").map_err(|e| {
                BrokerError::Parse(format!("invalid open_ist '{}': {e}", s.open_ist))
            })?;
            let close = NaiveTime::parse_from_str(s.close_ist.trim(), "%H:%M").map_err(|e| {
                BrokerError::Parse(format!("invalid close_ist '{}': {e}", s.close_ist))
            })?;
            if close <= open {
                return Err(BrokerError::InvalidInput(format!(
                    "special session close_ist ({close}) must be after open_ist ({open})"
                )));
            }
            cal.add_special_session_with_confirmation(ex, date, open, close, s.confirmed);
        }
        Ok(cal)
    }
}

/// Returns `true` if `date` falls inside US Daylight Saving Time (2nd Sunday of March through
/// the day before the 1st Sunday of November), which governs MCX's 23:30 vs 23:55 IST close.
pub fn is_us_dst_date(date: NaiveDate) -> bool {
    let year = date.year();
    let march_1 = NaiveDate::from_ymd_opt(year, 3, 1).expect("valid date");
    let days_to_sun_mar = (7 - march_1.weekday().num_days_from_sunday()) % 7;
    let second_sunday_march =
        NaiveDate::from_ymd_opt(year, 3, 1 + days_to_sun_mar + 7).expect("valid date");

    let nov_1 = NaiveDate::from_ymd_opt(year, 11, 1).expect("valid date");
    let days_to_sun_nov = (7 - nov_1.weekday().num_days_from_sunday()) % 7;
    let first_sunday_nov =
        NaiveDate::from_ymd_opt(year, 11, 1 + days_to_sun_nov).expect("valid date");

    date >= second_sunday_march && date < first_sunday_nov
}

/// Explicit exchange market-hours classification (`SF-M3`, `SF-M4`, `R5-4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketHoursStatus {
    /// Confirmed exchange trading session is currently open.
    Open,
    /// Confirmed holiday, weekend, or outside trading hours.
    Closed,
    /// Date carries an unconfirmed provisional special session (e.g. Diwali Muhurat before circular timing).
    /// Automation MUST NOT treat provisional hours as authoritative (`R5-4`).
    UncertainProvisional { in_provisional_window: bool },
}

/// Evaluates whether `now_utc` falls inside confirmed market hours, confirmed closed hours, or
/// an unconfirmed/provisional schedule for `exchange` in IST (`SF-M3`, `SF-M4`, `R5-4`, `R7-3`).
pub fn market_hours_status_ist(
    exchange: Exchange,
    now_utc: DateTime<Utc>,
    calendar: &MarketCalendar,
) -> MarketHoursStatus {
    let ist_dt = now_utc.with_timezone(&ist_offset());
    let date = ist_dt.date_naive();
    let t = ist_dt.time();
    let is_provisional_calendar = calendar
        .provisional_exchange_years
        .contains(&(exchange, date.year()));

    // Special sessions (e.g., Budget Day, MCX partial sessions, Muhurat Trading) take precedence!
    if let Some(sess) = calendar.special_sessions.get(&(exchange, date)) {
        let in_window = t >= sess.open_ist && t <= sess.close_ist;
        if !sess.confirmed || is_provisional_calendar {
            return MarketHoursStatus::UncertainProvisional {
                in_provisional_window: in_window,
            };
        }
        return if in_window {
            MarketHoursStatus::Open
        } else {
            MarketHoursStatus::Closed
        };
    }
    if calendar.holidays.contains(&(exchange, date)) {
        return if is_provisional_calendar {
            MarketHoursStatus::UncertainProvisional {
                in_provisional_window: false,
            }
        } else {
            MarketHoursStatus::Closed
        };
    }
    if matches!(ist_dt.weekday(), Weekday::Sat | Weekday::Sun) {
        return MarketHoursStatus::Closed;
    }

    let (open, close) = match exchange {
        Exchange::NSE | Exchange::BSE | Exchange::NFO | Exchange::BFO => (
            NaiveTime::from_hms_opt(9, 15, 0).unwrap(),
            NaiveTime::from_hms_opt(15, 30, 0).unwrap(),
        ),
        Exchange::CDS => (
            NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            NaiveTime::from_hms_opt(17, 0, 0).unwrap(),
        ),
        Exchange::MCX => {
            let mcx_close = if is_us_dst_date(date) {
                NaiveTime::from_hms_opt(23, 30, 0).unwrap()
            } else {
                NaiveTime::from_hms_opt(23, 55, 0).unwrap()
            };
            (NaiveTime::from_hms_opt(9, 0, 0).unwrap(), mcx_close)
        }
    };
    let in_regular = t >= open && t <= close;
    // Note: on a provisional calendar, only dates explicitly listed as holidays or special
    // sessions return `UncertainProvisional` (above). Regular weekdays return `Open` inside
    // standard hours so live tick freshness decides (and unlisted holidays naturally stall as
    // `NoTickReceived`), and `Closed` outside standard hours (R7-3 refinement).
    if in_regular {
        MarketHoursStatus::Open
    } else {
        MarketHoursStatus::Closed
    }
}

/// Returns `true` ONLY when `exchange` is confirmed open at `now_utc` (`MarketHoursStatus::Open`).
/// Unconfirmed provisional sessions return `false` — inspect `market_hours_status_ist` directly
/// to distinguish `Closed` from `UncertainProvisional` (`R5-4`).
pub fn is_within_market_hours_ist(
    exchange: Exchange,
    now_utc: DateTime<Utc>,
    calendar: &MarketCalendar,
) -> bool {
    matches!(
        market_hours_status_ist(exchange, now_utc, calendar),
        MarketHoursStatus::Open
    )
}

/// Multi-tier market feed heartbeat health (`NFR-7`: early 5s warning + 15s unhealthy threshold).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FeedHealth {
    /// Feed activity received within the last 5 seconds (dual-clock verified).
    Healthy,
    /// Feed silent for > 5 seconds and <= 15 seconds — surface visible warning (`NFR-7`).
    DegradedWarning,
    /// Feed silent for > 15 seconds, never received activity, or clock anomaly.
    Unhealthy,
}

/// Explicit per-instrument tick freshness state (`MKT-5`, `RSK-10`, SF-M2, R5-3, R5-4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TickFreshness {
    /// Live tick received within `stale_threshold` (monotonic / non-negative elapsed time).
    Fresh,
    /// Market is open, and last tick is older than `stale_threshold` (or clock rolled backwards).
    Stale,
    /// Market is open, and NO tick has ever arrived for this instrument (has no usable price!).
    NoTickReceived,
    /// Exchange is confirmed closed (outside market hours / holiday).
    MarketClosed,
    /// Exchange has an unconfirmed provisional special session today; fail closed for automation (`R5-4`).
    UncertainMarketHours,
}

#[derive(Debug, Clone)]
struct TrackedToken {
    exchange: Exchange,
    last_tick_utc: Option<DateTime<Utc>>,
    last_tick_mono: Option<Instant>,
}

/// Tracks per-instrument tick freshness during market hours (`MKT-5`, `RSK-10`) and feed heartbeat health (`ACC-3`).
///
/// Production consumers (`om-core` / Phase 1D) MUST use the default dual-clock methods
/// (`freshness`, `is_stale`, `stale_tokens`, `is_feed_healthy`) paired with `record_tick_mono` /
/// `record_heartbeat_mono`: both monotonic `Instant` and wall-clock UTC must agree, preventing
/// stale ticks after macOS sleep OR backward clock adjustments while retaining UTC timestamps for
/// audit (`R5-3`, `R6-1`, `R7-1`). Offline replay helpers are explicitly suffixed `*_utc_replay`.
pub struct StalenessTracker {
    stale_threshold: Duration,
    stale_threshold_std: StdDuration,
    feed_heartbeat_timeout: Duration,
    feed_heartbeat_timeout_std: StdDuration,
    last_feed_activity_utc: Option<DateTime<Utc>>,
    last_feed_activity_mono: Option<Instant>,
    calendar: MarketCalendar,
    tokens: HashMap<u64, TrackedToken>,
}

impl StalenessTracker {
    pub fn new(stale_price_threshold_secs: u64) -> Self {
        Self::with_calendar(stale_price_threshold_secs, MarketCalendar::default())
    }

    pub fn with_calendar(stale_price_threshold_secs: u64, calendar: MarketCalendar) -> Self {
        Self {
            stale_threshold: Duration::seconds(stale_price_threshold_secs as i64),
            stale_threshold_std: StdDuration::from_secs(stale_price_threshold_secs),
            feed_heartbeat_timeout: Duration::seconds(15),
            feed_heartbeat_timeout_std: StdDuration::from_secs(15),
            last_feed_activity_utc: None,
            last_feed_activity_mono: None,
            calendar,
            tokens: HashMap::new(),
        }
    }

    pub fn register_token(&mut self, token: u64, exchange: Exchange) {
        self.tokens.entry(token).or_insert(TrackedToken {
            exchange,
            last_tick_utc: None,
            last_tick_mono: None,
        });
    }

    /// Records a WebSocket heartbeat with both audit UTC timestamp and monotonic `Instant` (`R5-3`).
    pub fn record_heartbeat_mono(&mut self, now_utc: DateTime<Utc>, now_mono: Instant) {
        self.last_feed_activity_utc = Some(now_utc);
        self.last_feed_activity_mono = Some(now_mono);
    }

    pub fn record_heartbeat(&mut self, now_utc: DateTime<Utc>) {
        self.record_heartbeat_mono(now_utc, Instant::now());
    }

    /// Records a live tick with both audit UTC timestamp and monotonic `Instant` (`R5-3`).
    pub fn record_tick_mono(
        &mut self,
        token: u64,
        exchange: Exchange,
        received_utc: DateTime<Utc>,
        received_mono: Instant,
    ) {
        self.last_feed_activity_utc = Some(received_utc);
        self.last_feed_activity_mono = Some(received_mono);
        self.tokens
            .entry(token)
            .and_modify(|e| {
                e.last_tick_utc = Some(received_utc);
                e.last_tick_mono = Some(received_mono);
            })
            .or_insert(TrackedToken {
                exchange,
                last_tick_utc: Some(received_utc),
                last_tick_mono: Some(received_mono),
            });
    }

    pub fn record_tick(&mut self, token: u64, exchange: Exchange, received_utc: DateTime<Utc>) {
        self.record_tick_mono(token, exchange, received_utc, Instant::now());
    }

    /// Returns the last recorded UTC tick timestamp for audit & reporting (`R5-3`).
    pub fn last_tick_utc(&self, token: u64) -> Option<DateTime<Utc>> {
        self.tokens.get(&token).and_then(|t| t.last_tick_utc)
    }

    /// Dual-clock heartbeat health check (`R5-3`, `R6-1`, `R7-1` — **production default**):
    /// requires BOTH monotonic `Instant` AND wall-clock UTC elapsed durations to be within
    /// `0..=feed_heartbeat_timeout`. Immune to macOS sleep AND backward wall-clock rollbacks.
    pub fn is_feed_healthy(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> bool {
        !matches!(self.feed_health(now_utc, now_mono), FeedHealth::Unhealthy)
    }

    /// Dual-clock tiered feed health (`NFR-7`): warns after `5s` silence (`DegradedWarning`) and
    /// marks `Unhealthy` after `15s` (or on missing activity / backward clock anomaly).
    pub fn feed_health(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> FeedHealth {
        let warn_std = StdDuration::from_secs(5);
        let warn_utc = Duration::seconds(5);
        let (Some(last_mono), Some(last_utc)) =
            (self.last_feed_activity_mono, self.last_feed_activity_utc)
        else {
            return FeedHealth::Unhealthy;
        };
        let Some(mono_elapsed) = now_mono.checked_duration_since(last_mono) else {
            return FeedHealth::Unhealthy;
        };
        let utc_elapsed = now_utc - last_utc;
        if utc_elapsed < Duration::zero()
            || mono_elapsed > self.feed_heartbeat_timeout_std
            || utc_elapsed > self.feed_heartbeat_timeout
        {
            return FeedHealth::Unhealthy;
        }
        if mono_elapsed > warn_std || utc_elapsed > warn_utc {
            FeedHealth::DegradedWarning
        } else {
            FeedHealth::Healthy
        }
    }

    /// Wall-clock-only heartbeat check strictly for deterministic offline replay/tests (`R7-1`).
    /// Production consumers (`om-core` / Phase 1D) MUST call `is_feed_healthy(now_utc, now_mono)`.
    pub fn is_feed_healthy_utc_replay(&self, now_utc: DateTime<Utc>) -> bool {
        self.last_feed_activity_utc.is_some_and(|ts| {
            let elapsed = now_utc - ts;
            elapsed >= Duration::zero() && elapsed <= self.feed_heartbeat_timeout
        })
    }

    /// Dual-clock tick freshness check (`R5-3`, `R5-4`, `R6-1`, `R7-1` — **production default**):
    /// requires BOTH monotonic `Instant` AND wall-clock UTC elapsed durations to agree within
    /// `0..=stale_threshold`. Immune to macOS sleep (`Instant` pauses while UTC advances) AND
    /// backward system-clock steps.
    pub fn freshness(
        &self,
        token: u64,
        now_utc: DateTime<Utc>,
        now_mono: Instant,
    ) -> TickFreshness {
        let Some(entry) = self.tokens.get(&token) else {
            return TickFreshness::NoTickReceived;
        };
        match market_hours_status_ist(entry.exchange, now_utc, &self.calendar) {
            MarketHoursStatus::Closed => return TickFreshness::MarketClosed,
            MarketHoursStatus::UncertainProvisional { .. } => {
                return TickFreshness::UncertainMarketHours;
            }
            MarketHoursStatus::Open => {}
        }
        match (entry.last_tick_mono, entry.last_tick_utc) {
            (None, _) | (_, None) => TickFreshness::NoTickReceived,
            (Some(last_mono), Some(last_utc)) => {
                let mono_ok = now_mono
                    .checked_duration_since(last_mono)
                    .is_some_and(|elapsed| elapsed <= self.stale_threshold_std);
                let utc_elapsed = now_utc - last_utc;
                let utc_ok = utc_elapsed >= Duration::zero() && utc_elapsed <= self.stale_threshold;
                if mono_ok && utc_ok {
                    TickFreshness::Fresh
                } else {
                    TickFreshness::Stale
                }
            }
        }
    }

    /// Wall-clock-only tick freshness check strictly for deterministic offline replay/tests (`R7-1`).
    /// Production consumers (`om-core` / Phase 1D) MUST call `freshness(token, now_utc, now_mono)`.
    pub fn freshness_utc_replay(&self, token: u64, now_utc: DateTime<Utc>) -> TickFreshness {
        let Some(entry) = self.tokens.get(&token) else {
            return TickFreshness::NoTickReceived;
        };
        match market_hours_status_ist(entry.exchange, now_utc, &self.calendar) {
            MarketHoursStatus::Closed => return TickFreshness::MarketClosed,
            MarketHoursStatus::UncertainProvisional { .. } => {
                return TickFreshness::UncertainMarketHours;
            }
            MarketHoursStatus::Open => {}
        }
        match entry.last_tick_utc {
            None => TickFreshness::NoTickReceived,
            Some(last) => {
                let elapsed = now_utc - last;
                if elapsed < Duration::zero() || elapsed > self.stale_threshold {
                    TickFreshness::Stale
                } else {
                    TickFreshness::Fresh
                }
            }
        }
    }

    /// Dual-clock stale check (**production default**, `R7-1`): blocks automation on `Stale`,
    /// `NoTickReceived`, or `UncertainMarketHours`.
    pub fn is_stale(&self, token: u64, now_utc: DateTime<Utc>, now_mono: Instant) -> bool {
        matches!(
            self.freshness(token, now_utc, now_mono),
            TickFreshness::Stale
                | TickFreshness::NoTickReceived
                | TickFreshness::UncertainMarketHours
        )
    }

    /// Wall-clock-only stale check strictly for deterministic offline replay/tests (`R7-1`).
    pub fn is_stale_utc_replay(&self, token: u64, now_utc: DateTime<Utc>) -> bool {
        matches!(
            self.freshness_utc_replay(token, now_utc),
            TickFreshness::Stale
                | TickFreshness::NoTickReceived
                | TickFreshness::UncertainMarketHours
        )
    }

    /// Dual-clock list of all stale/untrustworthy tokens (**production default**, `R7-1`).
    pub fn stale_tokens(&self, now_utc: DateTime<Utc>, now_mono: Instant) -> Vec<u64> {
        let mut stale: Vec<u64> = self
            .tokens
            .keys()
            .copied()
            .filter(|&tok| self.is_stale(tok, now_utc, now_mono))
            .collect();
        stale.sort_unstable();
        stale
    }

    /// Wall-clock-only stale token list strictly for deterministic offline replay/tests (`R7-1`).
    pub fn stale_tokens_utc_replay(&self, now_utc: DateTime<Utc>) -> Vec<u64> {
        let mut stale: Vec<u64> = self
            .tokens
            .keys()
            .copied()
            .filter(|&tok| self.is_stale_utc_replay(tok, now_utc))
            .collect();
        stale.sort_unstable();
        stale
    }
}
