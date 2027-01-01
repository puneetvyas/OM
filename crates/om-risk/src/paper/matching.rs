//! Paper Engine matching primitives: single authoritative liquidity book (`P1-C`), calendar-aware
//! session expiry, tick-aligned slippage, and request validation.

use crate::gate::is_product_valid_for_exchange;
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use om_broker::{
    is_us_dst_date, ist_offset, BrokerError, MarketCalendar, MarketTick, ModifyOrderRequest,
    PlaceOrderRequest, QuoteDepthLevel,
};
use om_domain::{Exchange, MarketProtection, OrderType, Price, Side, Validity};
use rust_decimal::Decimal;

/// Single authoritative remaining-liquidity book per instrument (`P1-C`).
/// Mutated IN PLACE by tick matching, immediate placement, AND order modification so displayed
/// depth can NEVER be double-consumed across ticks or immediate orders!
#[derive(Debug, Clone)]
pub(crate) struct QuoteBook {
    pub instrument_token: u64,
    pub last_price: Price,
    pub depth_buy: Vec<QuoteDepthLevel>,
    pub depth_sell: Vec<QuoteDepthLevel>,
}

impl QuoteBook {
    pub fn from_tick(tick: &MarketTick) -> Self {
        Self {
            instrument_token: tick.instrument_token,
            last_price: tick.last_price,
            depth_buy: tick.depth_buy.clone(),
            depth_sell: tick.depth_sell.clone(),
        }
    }
}

/// Computes the exact UTC close timestamp of the active (or next open!) exchange trading session.
///
/// Advances past weekends and exchange holidays in `MarketCalendar` so a Friday-evening `Day`
/// order expires at **Monday's** session close (never Saturday!).
pub(crate) fn session_close_utc(
    exchange: Exchange,
    now_utc: DateTime<Utc>,
    calendar: &MarketCalendar,
) -> DateTime<Utc> {
    let ist_dt = now_utc.with_timezone(&ist_offset());
    let mut date = ist_dt.date_naive();

    for _ in 0..14 {
        if let Some(close_ist) = trading_day_close_ist(exchange, date, calendar) {
            let close_utc = ist_offset()
                .from_local_datetime(&date.and_time(close_ist))
                .single()
                .expect("unambiguous IST")
                .with_timezone(&Utc);
            if now_utc < close_utc {
                return close_utc;
            }
        }
        date = date.succ_opt().expect("next date");
    }

    // Fallback if calendar blocked 14 consecutive days.
    let fallback_close = NaiveTime::from_hms_opt(15, 30, 0).unwrap();
    ist_offset()
        .from_local_datetime(&date.and_time(fallback_close))
        .single()
        .expect("unambiguous IST")
        .with_timezone(&Utc)
}

fn trading_day_close_ist(
    exchange: Exchange,
    date: NaiveDate,
    calendar: &MarketCalendar,
) -> Option<NaiveTime> {
    if let Some(sess) = calendar.special_sessions.get(&(exchange, date)) {
        return Some(sess.close_ist);
    }
    if calendar.holidays.contains(&(exchange, date)) {
        return None;
    }
    if matches!(date.weekday(), Weekday::Sat | Weekday::Sun) {
        return None;
    }
    Some(match exchange {
        Exchange::NSE | Exchange::BSE | Exchange::NFO | Exchange::BFO => {
            NaiveTime::from_hms_opt(15, 30, 0).unwrap()
        }
        Exchange::CDS => NaiveTime::from_hms_opt(17, 0, 0).unwrap(),
        Exchange::MCX => {
            if is_us_dst_date(date) {
                NaiveTime::from_hms_opt(23, 30, 0).unwrap()
            } else {
                NaiveTime::from_hms_opt(23, 55, 0).unwrap()
            }
        }
    })
}

/// Walks 5-level depth and decrements consumed quantity IN PLACE (`P1-C`, `P1-4`).
pub(crate) fn walk_and_consume_book_depth(
    levels: &mut [QuoteDepthLevel],
    side: Side,
    max_qty: u64,
    price_cap: Option<Decimal>,
    price_scale: u32,
) -> (u64, Decimal) {
    let mut filled: u64 = 0;
    let mut weighted_value = Decimal::ZERO;

    for lvl in levels.iter_mut() {
        if filled >= max_qty {
            break;
        }
        if lvl.quantity == 0 || lvl.price.as_decimal() <= Decimal::ZERO {
            continue;
        }
        let price_ok = match (side, price_cap) {
            (Side::Buy, Some(cap)) => lvl.price.as_decimal() <= cap,
            (Side::Sell, Some(floor)) => lvl.price.as_decimal() >= floor,
            _ => true,
        };
        if !price_ok {
            continue;
        }
        let take = (max_qty - filled).min(lvl.quantity as u64);
        lvl.quantity -= take as u32;
        filled += take;
        weighted_value += lvl.price.as_decimal() * Decimal::from(take);
    }

    if filled == 0 {
        (0, Decimal::ZERO)
    } else {
        (
            filled,
            (weighted_value / Decimal::from(filled)).round_dp(price_scale),
        )
    }
}

/// Applies adverse slippage with minimum 1-tick adverse move whenever `slippage_bps > 0`,
/// preserving full tick precision (e.g., 4 decimals for CDS `0.0025`).
pub(crate) fn apply_adverse_slippage(
    ltp: Decimal,
    side: Side,
    slippage_bps: Decimal,
    tick_size: Decimal,
) -> Decimal {
    let scale = tick_size.scale().max(2);
    if slippage_bps <= Decimal::ZERO {
        return ltp.round_dp(scale);
    }
    let slip_factor = slippage_bps / Decimal::from(10_000);
    if tick_size <= Decimal::ZERO {
        let raw = match side {
            Side::Buy => ltp * (Decimal::ONE + slip_factor),
            Side::Sell => (ltp * (Decimal::ONE - slip_factor)).max(Decimal::ZERO),
        };
        return raw.round_dp(scale);
    }
    let raw_delta = (ltp * slip_factor).max(tick_size);
    match side {
        Side::Buy => {
            let target = ltp + raw_delta;
            let ticks = (target / tick_size).ceil();
            (ticks * tick_size).round_dp(scale)
        }
        Side::Sell => {
            let target = (ltp - raw_delta).max(tick_size);
            let ticks = (target / tick_size).floor();
            (ticks * tick_size).max(tick_size).round_dp(scale)
        }
    }
}

/// Computes effective market-protection price limit. For `MarketProtection::Auto`, guarantees at
/// least `2 * tick_size` headroom so low-premium options (e.g. ₹1.00 with ₹0.05 tick) can fill!
pub(crate) fn compute_market_protection_cap(
    ltp: Decimal,
    side: Side,
    protection: Option<MarketProtection>,
    auto_pct: Decimal,
    tick_size: Decimal,
) -> Decimal {
    let band = match protection {
        Some(MarketProtection::Percent(p)) => ltp * (p / Decimal::from(100)),
        _ => (ltp * (auto_pct / Decimal::from(100))).max(tick_size * Decimal::from(2)),
    };
    match side {
        Side::Buy => ltp + band,
        Side::Sell => (ltp - band).max(tick_size.max(Decimal::ZERO)),
    }
}

pub(crate) fn validate_place_request(req: &PlaceOrderRequest) -> Result<(), BrokerError> {
    if req.quantity == 0 {
        return Err(BrokerError::InvalidInput("quantity must be > 0".into()));
    }
    if req.tradingsymbol.trim().is_empty() {
        return Err(BrokerError::InvalidInput(
            "tradingsymbol must not be empty".into(),
        ));
    }
    if !is_product_valid_for_exchange(req.exchange, req.product) {
        return Err(BrokerError::Rejected {
            plain_reason: format!(
                "Product {:?} is not allowed on exchange {:?}",
                req.product, req.exchange
            ),
            raw_reason: format!("Invalid product {:?} for {:?}", req.product, req.exchange),
        });
    }
    if matches!(req.validity, Validity::TtlMinutes(0)) {
        return Err(BrokerError::InvalidInput(
            "TtlMinutes validity must be > 0".into(),
        ));
    }
    validate_type_prices(
        req.order_type,
        req.price,
        req.trigger_price,
        req.market_protection,
    )?;
    validate_sl_trigger_direction(req.side, req.order_type, req.price, req.trigger_price)
}

pub(crate) fn validate_modify_request(req: &ModifyOrderRequest) -> Result<(), BrokerError> {
    if req.broker_order_id.trim().is_empty()
        || !req
            .broker_order_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric())
    {
        return Err(BrokerError::InvalidInput(format!(
            "invalid broker_order_id '{}'",
            req.broker_order_id
        )));
    }
    if req.quantity == 0 {
        return Err(BrokerError::InvalidInput("quantity must be > 0".into()));
    }
    if matches!(req.validity, Validity::TtlMinutes(0)) {
        return Err(BrokerError::InvalidInput(
            "TtlMinutes validity must be > 0".into(),
        ));
    }
    validate_type_prices(
        req.order_type,
        req.price,
        req.trigger_price,
        req.market_protection,
    )
}

pub(crate) fn validate_tick_alignment(
    price: Option<Price>,
    trigger_price: Option<Price>,
    tick_size: Decimal,
) -> Result<(), BrokerError> {
    if let Some(p) = price {
        if !p.is_aligned_to_tick(tick_size) {
            return Err(BrokerError::Rejected {
                plain_reason: format!("Limit price {p} is not aligned to tick size {tick_size}"),
                raw_reason: format!("Tick size mismatch: price={p}, tick_size={tick_size}"),
            });
        }
    }
    if let Some(t) = trigger_price {
        if !t.is_aligned_to_tick(tick_size) {
            return Err(BrokerError::Rejected {
                plain_reason: format!("Trigger price {t} is not aligned to tick size {tick_size}"),
                raw_reason: format!("Tick size mismatch: trigger={t}, tick_size={tick_size}"),
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_sl_trigger_direction(
    side: Side,
    order_type: OrderType,
    price: Option<Price>,
    trigger_price: Option<Price>,
) -> Result<(), BrokerError> {
    if order_type == OrderType::StopLossLimit {
        if let (Some(p), Some(t)) = (price, trigger_price) {
            match side {
                Side::Buy if t.as_decimal() > p.as_decimal() => {
                    return Err(BrokerError::Rejected {
                        plain_reason: format!(
                            "Buy StopLossLimit trigger_price ({t}) must be <= limit price ({p})"
                        ),
                        raw_reason: "Trigger price should be <= limit price for Buy SL".into(),
                    });
                }
                Side::Sell if t.as_decimal() < p.as_decimal() => {
                    return Err(BrokerError::Rejected {
                        plain_reason: format!(
                            "Sell StopLossLimit trigger_price ({t}) must be >= limit price ({p})"
                        ),
                        raw_reason: "Trigger price should be >= limit price for Sell SL".into(),
                    });
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn validate_type_prices(
    order_type: OrderType,
    price: Option<Price>,
    trigger_price: Option<Price>,
    market_protection: Option<MarketProtection>,
) -> Result<(), BrokerError> {
    let pos = |p: Price| p.as_decimal() > Decimal::ZERO;
    match order_type {
        OrderType::Market => {
            if market_protection.is_none() {
                return Err(BrokerError::InvalidInput(
                    "Market order requires non-zero market_protection".into(),
                ));
            }
        }
        OrderType::Limit => match price {
            Some(p) if pos(p) => {}
            _ => {
                return Err(BrokerError::InvalidInput(
                    "Limit order requires positive price".into(),
                ));
            }
        },
        OrderType::StopLossLimit => match (price, trigger_price) {
            (Some(p), Some(t)) if pos(p) && pos(t) => {}
            _ => {
                return Err(BrokerError::InvalidInput(
                    "StopLossLimit order requires positive price and trigger_price".into(),
                ));
            }
        },
        OrderType::StopLossMarket => {
            match trigger_price {
                Some(t) if pos(t) => {}
                _ => {
                    return Err(BrokerError::InvalidInput(
                        "StopLossMarket order requires positive trigger_price".into(),
                    ));
                }
            }
            if market_protection.is_none() {
                return Err(BrokerError::InvalidInput(
                    "StopLossMarket order requires non-zero market_protection".into(),
                ));
            }
        }
    }
    Ok(())
}
