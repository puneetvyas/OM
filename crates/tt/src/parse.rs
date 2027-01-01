//! Turning what the operator typed into OM types.

use om_domain::{Exchange, OrderRole, OrderType, Price, Product, Validity};
use om_market_history::CandleInterval;
use std::collections::BTreeMap;

/// Parses `"EXCHANGE:SYMBOL"` (e.g. `"NSE:INFY"`).
pub fn parse_exchange_symbol(raw: &str) -> Result<(Exchange, String), String> {
    let Some((ex_str, sym_str)) = raw.split_once(':') else {
        return Err(format!(
            "invalid symbol '{raw}': expected EXCHANGE:SYMBOL (e.g. NSE:INFY)"
        ));
    };
    let ex = parse_exchange(ex_str)?;
    let sym = sym_str.trim().to_ascii_uppercase();
    if sym.is_empty() {
        return Err(format!("missing tradingsymbol in '{raw}'"));
    }
    Ok((ex, sym))
}

pub fn parse_exchange(raw: &str) -> Result<Exchange, String> {
    Exchange::from_code(raw).ok_or_else(|| {
        format!("unsupported exchange '{raw}' (expected NSE, BSE, NFO, BFO, CDS, or MCX)")
    })
}

pub(crate) fn parse_product(raw: &str) -> Result<Product, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "CNC" => Ok(Product::CNC),
        "MIS" => Ok(Product::MIS),
        "NRML" => Ok(Product::NRML),
        other => Err(format!(
            "unsupported product '{other}' (expected CNC, MIS, or NRML)"
        )),
    }
}

pub(crate) fn parse_order_type(raw: &str) -> Result<OrderType, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "MARKET" => Ok(OrderType::Market),
        "LIMIT" => Ok(OrderType::Limit),
        "SL" => Ok(OrderType::StopLossLimit),
        "SL-M" | "SLM" => Ok(OrderType::StopLossMarket),
        other => Err(format!(
            "unsupported order type '{other}' (expected MARKET, LIMIT, SL, or SL-M)"
        )),
    }
}

pub(crate) fn parse_validity(raw: &str) -> Result<Validity, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "DAY" => Ok(Validity::Day),
        "IOC" => Ok(Validity::Ioc),
        other => Err(format!(
            "unsupported validity '{other}' (expected DAY or IOC)"
        )),
    }
}

pub(crate) fn parse_role(raw: &str) -> Result<OrderRole, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "ENTRY" | "E" => Ok(OrderRole::Entry),
        "EXIT" | "STOP" | "X" => Ok(OrderRole::ExitOrStop),
        "FLATTEN" | "F" => Ok(OrderRole::Flatten),
        "BASKET" | "B" => Ok(OrderRole::Basket),
        other => Err(format!(
            "unsupported role '{other}' (expected ENTRY, EXIT, FLATTEN, or BASKET)"
        )),
    }
}

pub(crate) fn parse_interval(raw: &str) -> Result<CandleInterval, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1m" => Ok(CandleInterval::Minute1),
        "5m" => Ok(CandleInterval::Minute5),
        "15m" => Ok(CandleInterval::Minute15),
        "1h" => Ok(CandleInterval::Hour1),
        "1d" => Ok(CandleInterval::Day1),
        other => Err(format!(
            "unsupported candle interval '{other}' (expected 1m, 5m, 15m, 1h, or 1d)"
        )),
    }
}

pub(crate) fn parse_opt_price(raw: &Option<String>, field: &str) -> Result<Option<Price>, String> {
    raw.as_deref()
        .map(|s| Price::from_str_exact(s.trim()).map_err(|e| format!("invalid {field} '{s}': {e}")))
        .transpose()
}

/// Parses `--limit` entries: `EXCHANGE:SYMBOL=PRICE` or `EXCHANGE:SYMBOL:PRODUCT=PRICE`.
pub(crate) fn parse_bounded_limit_entries(
    raw: &[String],
) -> Result<BTreeMap<String, Price>, String> {
    raw.iter()
        .map(|entry| {
            let (key, price) = entry.split_once('=').ok_or_else(|| {
                format!(
                    "invalid --limit entry '{entry}': expected EXCHANGE:SYMBOL=PRICE or EXCHANGE:SYMBOL:PRODUCT=PRICE"
                )
            })?;
            let price = Price::from_str_exact(price.trim())
                .map_err(|e| format!("invalid price in --limit '{entry}': {e}"))?;
            Ok((key.trim().to_ascii_uppercase(), price))
        })
        .collect()
}
