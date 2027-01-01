//! Kite order rows and order postbacks: JSON to OM types.

use crate::adapter::{BrokerError, UnsupportedBrokerRow};
use crate::kite_connect::parse_supported_product;
use crate::session::ist_offset;
use chrono::{DateTime, TimeZone, Utc};
use om_domain::{BrokerOrderSnapshot, BrokerOrderStatus, Exchange, OrderType, Price, Side};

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

/// Parses a single Kite order JSON object, preserving `status_message` and returning
/// `RowParseOutcome::Unsupported` for unsupported products/exchanges/order_types like `MTF`/`CO`.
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
    let status = parse_order_status(req_str("status")?);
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
    Exchange::from_code(raw)
        .ok_or_else(|| BrokerError::Parse(format!("unsupported exchange '{raw}'")))
}

/// Kite's order status in neutral terms. In-between states such as `VALIDATION PENDING` keep
/// Kite's wording.
pub(crate) fn parse_order_status(raw: &str) -> BrokerOrderStatus {
    match raw.trim().to_ascii_uppercase().as_str() {
        "OPEN" => BrokerOrderStatus::Open,
        "TRIGGER PENDING" => BrokerOrderStatus::TriggerPending,
        "MODIFY PENDING" => BrokerOrderStatus::ModifyPending,
        "CANCEL PENDING" => BrokerOrderStatus::CancelPending,
        "COMPLETE" => BrokerOrderStatus::Complete,
        "CANCELLED" => BrokerOrderStatus::Cancelled,
        "REJECTED" => BrokerOrderStatus::Rejected,
        other => BrokerOrderStatus::Other(other.to_string()),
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
