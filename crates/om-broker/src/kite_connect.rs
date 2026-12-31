use crate::adapter::{
    BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerTradeSnapshot, CancelOrderRequest,
    HoldingSnapshot, HttpMethod, HttpRequest, HttpResponse, HttpTransport, MarginsSnapshot,
    ModifyOrderRequest, PlaceOrderAck, PlaceOrderRequest, PositionEntry, PositionsSnapshot,
    SegmentMargin, SessionInfo,
};
use crate::instruments::{parse_kite_instruments_csv, InstrumentParseReport};
use crate::kite_ws::{
    parse_exchange_str, parse_kite_order_value, parse_kite_timestamp_ist_or_rfc3339,
};
use crate::session::{KiteSessionManager, KITE_API_BASE_URL};
use chrono::{DateTime, NaiveDate, Utc};
use om_domain::{
    BrokerOrderSnapshot, MarketProtection, Money, OrderType, Price, Product, Side, Validity,
};
use rust_decimal::Decimal;
use std::sync::RwLock;

/// Primary broker adapter communicating with Zerodha Kite Connect v3 REST APIs (`ADR-01`).
pub struct KiteConnectAdapter<'a> {
    api_base_url: String,
    transport: &'a dyn HttpTransport,
    session: RwLock<KiteSessionManager<'a>>,
    clock: fn() -> DateTime<Utc>,
}

impl<'a> KiteConnectAdapter<'a> {
    pub fn new(transport: &'a dyn HttpTransport, session: KiteSessionManager<'a>) -> Self {
        Self {
            api_base_url: KITE_API_BASE_URL.to_string(),
            transport,
            session: RwLock::new(session),
            clock: Utc::now,
        }
    }

    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.api_base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_clock(mut self, clock: fn() -> DateTime<Utc>) -> Self {
        self.clock = clock;
        self
    }

    fn auth_headers(&self, now_utc: DateTime<Utc>) -> Result<Vec<(String, String)>, BrokerError> {
        let guard = self
            .session
            .read()
            .map_err(|_| BrokerError::Storage("session lock poisoned".into()))?;
        let (api_key, access_token) = guard.load_active_auth(now_utc)?;
        Ok(vec![
            ("X-Kite-Version".into(), "3".into()),
            (
                "Authorization".into(),
                format!(
                    "token {}:{}",
                    api_key.expose_secret(),
                    access_token.expose_secret()
                ),
            ),
        ])
    }

    fn execute_json(
        &self,
        method: HttpMethod,
        path: &str,
        form_body: Vec<(String, String)>,
        is_order_mutation: bool,
        now_utc: DateTime<Utc>,
    ) -> Result<serde_json::Value, BrokerError> {
        let headers = self.auth_headers(now_utc)?;
        let req = HttpRequest {
            method,
            url: format!("{}{path}", self.api_base_url),
            headers,
            form_body,
        };
        let resp = match self.transport.execute(&req) {
            Ok(r) => r,
            Err(e) => {
                return if is_order_mutation {
                    Err(BrokerError::AmbiguousNetwork(e.to_string()))
                } else {
                    Err(BrokerError::Connectivity(e.to_string()))
                };
            }
        };
        self.parse_kite_json_response(resp, is_order_mutation)
    }

    fn parse_kite_json_response(
        &self,
        resp: HttpResponse,
        is_order_mutation: bool,
    ) -> Result<serde_json::Value, BrokerError> {
        // 5xx or 408/429 during an order mutation has an AMBIGUOUS outcome (ACT-1).
        if resp.status >= 500 || resp.status == 408 || resp.status == 429 {
            let msg = String::from_utf8_lossy(&resp.body).into_owned();
            return if is_order_mutation {
                Err(BrokerError::AmbiguousNetwork(format!(
                    "HTTP {}: {msg}",
                    resp.status
                )))
            } else {
                Err(BrokerError::Connectivity(format!(
                    "HTTP {}: {msg}",
                    resp.status
                )))
            };
        }

        let body: serde_json::Value = serde_json::from_slice(&resp.body).map_err(|e| {
            if is_order_mutation {
                BrokerError::AmbiguousNetwork(format!("non-JSON HTTP {} reply: {e}", resp.status))
            } else {
                BrokerError::Parse(format!("invalid Kite JSON (HTTP {}): {e}", resp.status))
            }
        })?;

        let status_str = body.get("status").and_then(|v| v.as_str()).unwrap_or("");
        if resp.status == 200 && status_str == "success" {
            return body
                .get("data")
                .cloned()
                .ok_or_else(|| BrokerError::Parse("Kite success JSON missing 'data'".into()));
        }

        let error_type = body
            .get("error_type")
            .and_then(|v| v.as_str())
            .unwrap_or("GeneralException");
        let raw_message = body
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown broker error")
            .to_string();

        if resp.status == 403 || error_type == "TokenException" {
            if let Ok(mut guard) = self.session.write() {
                guard.mark_signed_out_elsewhere();
            }
            return Err(BrokerError::SessionExpired(format!(
                "{error_type}: {raw_message}"
            )));
        }

        if error_type == "NetworkException" {
            return if is_order_mutation {
                Err(BrokerError::AmbiguousNetwork(raw_message))
            } else {
                Err(BrokerError::Connectivity(raw_message))
            };
        }

        let plain_reason = explain_kite_rejection(error_type, &raw_message);
        Err(BrokerError::Rejected {
            plain_reason,
            raw_reason: format!("{error_type}: {raw_message}"),
        })
    }

    /// Downloads and parses Zerodha's daily `/instruments` CSV dump (`MKT-1`).
    pub fn fetch_instruments_csv(
        &self,
        valid_date: NaiveDate,
        now_utc: DateTime<Utc>,
    ) -> Result<InstrumentParseReport, BrokerError> {
        let headers = self.auth_headers(now_utc)?;
        let req = HttpRequest {
            method: HttpMethod::Get,
            url: format!("{}/instruments", self.api_base_url),
            headers,
            form_body: Vec::new(),
        };
        let resp = self
            .transport
            .execute(&req)
            .map_err(|e| BrokerError::Connectivity(e.to_string()))?;
        if resp.status == 403 {
            if let Ok(mut guard) = self.session.write() {
                guard.mark_signed_out_elsewhere();
            }
            return Err(BrokerError::SessionExpired(
                "HTTP 403 downloading /instruments".into(),
            ));
        }
        if resp.status != 200 {
            return Err(BrokerError::Connectivity(format!(
                "HTTP {} downloading /instruments",
                resp.status
            )));
        }
        let csv = String::from_utf8(resp.body)
            .map_err(|e| BrokerError::Parse(format!("non-UTF8 /instruments CSV: {e}")))?;
        parse_kite_instruments_csv(&csv, valid_date)
    }
}

impl BrokerAdapter for KiteConnectAdapter<'_> {
    fn kind(&self) -> BrokerAdapterKind {
        BrokerAdapterKind::KiteConnect
    }

    fn session_info(&self, now_utc: DateTime<Utc>) -> SessionInfo {
        match self.session.read() {
            Ok(guard) => guard.session_info(now_utc),
            Err(_) => SessionInfo {
                account_id: "unknown".into(),
                mode: om_domain::TradingMode::Paper,
                adapter: BrokerAdapterKind::KiteConnect,
                state: crate::adapter::SessionState::Unauthenticated,
                login_utc: None,
                expires_utc: None,
                message: "session lock poisoned".into(),
            },
        }
    }

    fn fetch_margins(&self, now_utc: DateTime<Utc>) -> Result<MarginsSnapshot, BrokerError> {
        let data =
            self.execute_json(HttpMethod::Get, "/user/margins", Vec::new(), false, now_utc)?;
        parse_kite_margins_data(&data, now_utc)
    }

    fn fetch_orders(&self) -> Result<Vec<BrokerOrderSnapshot>, BrokerError> {
        let now = (self.clock)();
        let data = self.execute_json(HttpMethod::Get, "/orders", Vec::new(), false, now)?;
        parse_kite_orders_array(&data, now)
    }

    fn fetch_trades(&self) -> Result<Vec<BrokerTradeSnapshot>, BrokerError> {
        let now = (self.clock)();
        let data = self.execute_json(HttpMethod::Get, "/trades", Vec::new(), false, now)?;
        parse_kite_trades_array(&data, now)
    }

    fn fetch_positions(&self, now_utc: DateTime<Utc>) -> Result<PositionsSnapshot, BrokerError> {
        let data = self.execute_json(
            HttpMethod::Get,
            "/portfolio/positions",
            Vec::new(),
            false,
            now_utc,
        )?;
        parse_kite_positions_data(&data, now_utc)
    }

    fn fetch_holdings(&self) -> Result<Vec<HoldingSnapshot>, BrokerError> {
        let now = (self.clock)();
        let data = self.execute_json(
            HttpMethod::Get,
            "/portfolio/holdings",
            Vec::new(),
            false,
            now,
        )?;
        parse_kite_holdings_array(&data)
    }

    fn place_order(&self, req: &PlaceOrderRequest) -> Result<PlaceOrderAck, BrokerError> {
        if !req.confirm {
            return Err(BrokerError::InvalidInput(
                "KiteConnectAdapter::place_order requires confirm=true (CLI-1/CLI-2)".into(),
            ));
        }
        if req.quantity == 0 {
            return Err(BrokerError::InvalidInput(
                "order quantity must be > 0".into(),
            ));
        }

        let mut form = vec![
            ("exchange".into(), req.exchange.to_string()),
            ("tradingsymbol".into(), req.tradingsymbol.clone()),
            ("transaction_type".into(), side_to_kite(req.side).into()),
            ("quantity".into(), req.quantity.to_string()),
            ("product".into(), product_to_kite(req.product).into()),
            (
                "order_type".into(),
                order_type_to_kite(req.order_type).into(),
            ),
            ("tag".into(), req.client_tag.as_str().to_string()),
        ];

        match req.validity {
            Validity::Day => form.push(("validity".into(), "DAY".into())),
            Validity::Ioc => form.push(("validity".into(), "IOC".into())),
            Validity::TtlMinutes(mins) => {
                if mins == 0 {
                    return Err(BrokerError::InvalidInput(
                        "TTL validity minutes must be > 0".into(),
                    ));
                }
                form.push(("validity".into(), "TTL".into()));
                form.push(("validity_ttl".into(), mins.to_string()));
            }
        }

        if let Some(p) = req.price {
            form.push(("price".into(), p.to_string()));
        }
        if let Some(tp) = req.trigger_price {
            form.push(("trigger_price".into(), tp.to_string()));
        }

        // Regulatory safety invariant: Market orders ALWAYS include non-zero market protection!
        if req.order_type == OrderType::Market {
            let mp = req.market_protection.ok_or_else(|| {
                BrokerError::InvalidInput(
                    "market order requires non-zero market_protection (never send 0)".into(),
                )
            })?;
            match mp {
                MarketProtection::Auto => form.push(("market_protection".into(), "-1".into())),
                MarketProtection::Percent(pct) => {
                    if pct <= Decimal::ZERO || pct > Decimal::from(100) {
                        return Err(BrokerError::InvalidInput(format!(
                            "market_protection percent must be in (0, 100], got {pct}"
                        )));
                    }
                    form.push(("market_protection".into(), pct.to_string()));
                }
            }
        }

        let now = (self.clock)();
        let data = self.execute_json(HttpMethod::Post, "/orders/regular", form, true, now)?;
        let order_id = data
            .get("order_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BrokerError::AmbiguousNetwork("POST /orders/regular missing data.order_id".into())
            })?;
        Ok(PlaceOrderAck {
            broker_order_id: order_id.to_string(),
            dry_run: false,
        })
    }

    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<String, BrokerError> {
        if !req.confirm {
            return Err(BrokerError::InvalidInput(
                "KiteConnectAdapter::modify_order requires confirm=true".into(),
            ));
        }
        if req.broker_order_id.trim().is_empty() || req.quantity == 0 {
            return Err(BrokerError::InvalidInput(
                "modify_order requires non-empty broker_order_id and quantity > 0".into(),
            ));
        }
        let mut form = vec![
            (
                "order_type".into(),
                order_type_to_kite(req.order_type).into(),
            ),
            ("quantity".into(), req.quantity.to_string()),
        ];
        match req.validity {
            Validity::Day => form.push(("validity".into(), "DAY".into())),
            Validity::Ioc => form.push(("validity".into(), "IOC".into())),
            Validity::TtlMinutes(mins) => {
                form.push(("validity".into(), "TTL".into()));
                form.push(("validity_ttl".into(), mins.to_string()));
            }
        }
        if let Some(p) = req.price {
            form.push(("price".into(), p.to_string()));
        }
        if let Some(tp) = req.trigger_price {
            form.push(("trigger_price".into(), tp.to_string()));
        }

        let now = (self.clock)();
        let path = format!("/orders/regular/{}", req.broker_order_id);
        let data = self.execute_json(HttpMethod::Put, &path, form, true, now)?;
        let order_id = data
            .get("order_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&req.broker_order_id);
        Ok(order_id.to_string())
    }

    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<String, BrokerError> {
        if !req.confirm {
            return Err(BrokerError::InvalidInput(
                "KiteConnectAdapter::cancel_order requires confirm=true".into(),
            ));
        }
        if req.broker_order_id.trim().is_empty() {
            return Err(BrokerError::InvalidInput(
                "cancel_order requires non-empty broker_order_id".into(),
            ));
        }
        let now = (self.clock)();
        let path = format!("/orders/regular/{}", req.broker_order_id);
        let data = self.execute_json(HttpMethod::Delete, &path, Vec::new(), true, now)?;
        let order_id = data
            .get("order_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&req.broker_order_id);
        Ok(order_id.to_string())
    }
}

/// Translates Zerodha error types & messages into plain-language trader explanations (`ORD-13`).
pub fn explain_kite_rejection(error_type: &str, raw_message: &str) -> String {
    let lower = raw_message.to_ascii_lowercase();
    if lower.contains("insufficient funds") || lower.contains("margin") {
        "Insufficient available margin or funds for this order.".into()
    } else if lower.contains("freeze") {
        "Order quantity exceeds the exchange freeze quantity limit and must be split.".into()
    } else if lower.contains("tick size") || lower.contains("multiple of") {
        "Order price is not aligned to the instrument's exchange tick size.".into()
    } else if lower.contains("circuit") || lower.contains("execution range") {
        "Order price is outside the exchange circuit or execution range.".into()
    } else if lower.contains("market is closed") || lower.contains("after market") {
        "Exchange market session is closed for regular orders.".into()
    } else if lower.contains("static ip") || lower.contains("ip address") {
        "Order rejected because your current egress IP does not match a registered static IP."
            .into()
    } else if lower.contains("cdsl") || lower.contains("tpin") || lower.contains("authoris") {
        "Selling CNC holdings requires CDSL TPIN authorisation on Kite.".into()
    } else if error_type == "PermissionException" {
        "Broker account or API key does not have permission for this action.".into()
    } else {
        format!("Broker rejected the request ({error_type}).")
    }
}

pub(crate) fn side_to_kite(side: Side) -> &'static str {
    match side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    }
}

pub(crate) fn product_to_kite(p: Product) -> &'static str {
    match p {
        Product::CNC => "CNC",
        Product::MIS => "MIS",
        Product::NRML => "NRML",
    }
}

pub(crate) fn order_type_to_kite(ot: OrderType) -> &'static str {
    match ot {
        OrderType::Market => "MARKET",
        OrderType::Limit => "LIMIT",
        OrderType::StopLossLimit => "SL",
        OrderType::StopLossMarket => "SL-M",
    }
}

pub(crate) fn json_to_decimal(v: Option<&serde_json::Value>) -> Result<Decimal, BrokerError> {
    let Some(val) = v else {
        return Ok(Decimal::ZERO);
    };
    if val.is_null() {
        return Ok(Decimal::ZERO);
    }
    let s = if let Some(s) = val.as_str() {
        s.trim().to_string()
    } else if val.is_number() {
        val.to_string()
    } else {
        return Err(BrokerError::Parse(format!(
            "expected number/string decimal, got {val}"
        )));
    };
    if s.is_empty() {
        return Ok(Decimal::ZERO);
    }
    s.parse::<Decimal>()
        .map_err(|e| BrokerError::Parse(format!("invalid decimal '{s}': {e}")))
}

pub(crate) fn json_to_money(v: Option<&serde_json::Value>) -> Result<Money, BrokerError> {
    Ok(Money::new(json_to_decimal(v)?))
}

pub(crate) fn json_to_price(v: Option<&serde_json::Value>) -> Result<Price, BrokerError> {
    let dec = json_to_decimal(v)?;
    Price::new(dec).map_err(|e| BrokerError::Parse(e.to_string()))
}

pub(crate) fn parse_kite_margins_data(
    data: &serde_json::Value,
    fetched_utc: DateTime<Utc>,
) -> Result<MarginsSnapshot, BrokerError> {
    let parse_seg = |key: &str| -> Result<SegmentMargin, BrokerError> {
        let Some(seg) = data.get(key) else {
            return Ok(SegmentMargin {
                enabled: false,
                available_cash: Money::ZERO,
                collateral: Money::ZERO,
                used_margin: Money::ZERO,
                net_available: Money::ZERO,
            });
        };
        Ok(SegmentMargin {
            enabled: seg
                .get("enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            available_cash: json_to_money(seg.pointer("/available/cash"))?,
            collateral: json_to_money(seg.pointer("/available/collateral"))?,
            used_margin: json_to_money(seg.pointer("/utilised/debits"))?,
            net_available: json_to_money(seg.get("net"))?,
        })
    };
    Ok(MarginsSnapshot {
        equity: parse_seg("equity")?,
        commodity: parse_seg("commodity")?,
        fetched_utc,
    })
}

pub(crate) fn parse_kite_orders_array(
    data: &serde_json::Value,
    fallback_utc: DateTime<Utc>,
) -> Result<Vec<BrokerOrderSnapshot>, BrokerError> {
    let arr = data
        .as_array()
        .ok_or_else(|| BrokerError::Parse("expected orders JSON array".into()))?;
    arr.iter()
        .map(|item| parse_kite_order_value(item, fallback_utc))
        .collect()
}

pub(crate) fn parse_kite_trades_array(
    data: &serde_json::Value,
    fallback_utc: DateTime<Utc>,
) -> Result<Vec<BrokerTradeSnapshot>, BrokerError> {
    let arr = data
        .as_array()
        .ok_or_else(|| BrokerError::Parse("expected trades JSON array".into()))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let req_str = |field: &str| -> Result<&str, BrokerError> {
            item.get(field)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| BrokerError::Parse(format!("trade missing '{field}'")))
        };
        let broker_order_id = req_str("order_id")?.to_string();
        let broker_trade_id = req_str("trade_id")?.to_string();
        let exchange = parse_exchange_str(req_str("exchange")?)?;
        let tradingsymbol = req_str("tradingsymbol")?.to_string();
        let side = match req_str("transaction_type")? {
            "BUY" => Side::Buy,
            "SELL" => Side::Sell,
            other => return Err(BrokerError::Parse(format!("unknown trade side '{other}'"))),
        };
        let product = match req_str("product")? {
            "CNC" => Product::CNC,
            "MIS" => Product::MIS,
            "NRML" => Product::NRML,
            other => {
                return Err(BrokerError::Parse(format!(
                    "unknown trade product '{other}'"
                )))
            }
        };
        let quantity = item
            .get("quantity")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| BrokerError::Parse("trade missing quantity".into()))?;
        let average_price = json_to_price(item.get("average_price"))?;
        let fill_timestamp_utc = item
            .get("fill_timestamp")
            .and_then(|v| v.as_str())
            .and_then(parse_kite_timestamp_ist_or_rfc3339)
            .unwrap_or(fallback_utc);
        out.push(BrokerTradeSnapshot {
            broker_order_id,
            broker_trade_id,
            exchange,
            tradingsymbol,
            side,
            product,
            quantity,
            average_price,
            fill_timestamp_utc,
        });
    }
    Ok(out)
}

pub(crate) fn parse_kite_positions_data(
    data: &serde_json::Value,
    fetched_utc: DateTime<Utc>,
) -> Result<PositionsSnapshot, BrokerError> {
    let parse_list = |key: &str| -> Result<Vec<PositionEntry>, BrokerError> {
        let Some(arr) = data.get(key).and_then(|v| v.as_array()) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let exchange = parse_exchange_str(
                item.get("exchange")
                    .and_then(|v| v.as_str())
                    .unwrap_or("NSE"),
            )?;
            let tradingsymbol = item
                .get("tradingsymbol")
                .and_then(|v| v.as_str())
                .ok_or_else(|| BrokerError::Parse("position missing tradingsymbol".into()))?
                .to_string();
            let instrument_token = item
                .get("instrument_token")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let product = match item
                .get("product")
                .and_then(|v| v.as_str())
                .unwrap_or("MIS")
            {
                "CNC" => Product::CNC,
                "MIS" => Product::MIS,
                "NRML" => Product::NRML,
                other => {
                    return Err(BrokerError::Parse(format!(
                        "unknown position product '{other}'"
                    )))
                }
            };
            out.push(PositionEntry {
                exchange,
                tradingsymbol,
                instrument_token,
                product,
                quantity: item.get("quantity").and_then(|v| v.as_i64()).unwrap_or(0),
                overnight_quantity: item
                    .get("overnight_quantity")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0),
                average_price: json_to_price(item.get("average_price"))?,
                last_price: json_to_price(item.get("last_price"))?,
                realised_pnl: json_to_money(item.get("realised"))?,
                unrealised_pnl: json_to_money(item.get("unrealised"))?,
                total_pnl: json_to_money(item.get("pnl"))?,
            });
        }
        Ok(out)
    };
    Ok(PositionsSnapshot {
        net: parse_list("net")?,
        day: parse_list("day")?,
        fetched_utc,
    })
}

pub(crate) fn parse_kite_holdings_array(
    data: &serde_json::Value,
) -> Result<Vec<HoldingSnapshot>, BrokerError> {
    let arr = data
        .as_array()
        .ok_or_else(|| BrokerError::Parse("expected holdings JSON array".into()))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let exchange = parse_exchange_str(
            item.get("exchange")
                .and_then(|v| v.as_str())
                .unwrap_or("NSE"),
        )?;
        let tradingsymbol = item
            .get("tradingsymbol")
            .and_then(|v| v.as_str())
            .ok_or_else(|| BrokerError::Parse("holding missing tradingsymbol".into()))?
            .to_string();
        out.push(HoldingSnapshot {
            exchange,
            tradingsymbol,
            instrument_token: item
                .get("instrument_token")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            isin: item
                .get("isin")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            quantity: item.get("quantity").and_then(|v| v.as_u64()).unwrap_or(0),
            t1_quantity: item
                .get("t1_quantity")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            pledged_quantity: item
                .get("pledged_quantity")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            average_price: json_to_price(item.get("average_price"))?,
            last_price: json_to_price(item.get("last_price"))?,
            pnl: json_to_money(item.get("pnl"))?,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{HttpTransportError, SessionState};
    use om_domain::{ClientTag, Exchange, OrderRole, OrderSource, TradingMode};
    use om_storage::{InMemorySecretStore, SecretString};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use uuid::Uuid;

    struct QueuedTransport {
        responses: Mutex<VecDeque<Result<HttpResponse, HttpTransportError>>>,
        requests: Mutex<Vec<HttpRequest>>,
    }

    impl QueuedTransport {
        fn new(items: Vec<Result<HttpResponse, HttpTransportError>>) -> Self {
            Self {
                responses: Mutex::new(items.into()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl HttpTransport for QueuedTransport {
        fn execute(&self, req: &HttpRequest) -> Result<HttpResponse, HttpTransportError> {
            self.requests.lock().unwrap().push(req.clone());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("queued response")
        }
    }

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-31T09:30:00+05:30")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn signed_in_session<'a>(store: &'a InMemorySecretStore) -> KiteSessionManager<'a> {
        let mut mgr =
            KiteSessionManager::new("puneet-main", TradingMode::Paper, "06:00", store).unwrap();
        mgr.store_app_credentials(&SecretString::new("k1"), &SecretString::new("s1"))
            .unwrap();
        let login_transport = QueuedTransport::new(vec![Ok(HttpResponse {
            status: 200,
            body: serde_json::json!({
                "status": "success",
                "data": {"user_id": "PV001", "access_token": "tok1"}
            })
            .to_string()
            .into_bytes(),
        })]);
        mgr.exchange_request_token(&login_transport, "req1", fixed_now())
            .unwrap();
        mgr
    }

    #[test]
    fn places_order_with_market_protection_maps_rejects_timeouts_and_403_session_invalidation() {
        let store = InMemorySecretStore::default();
        let session = signed_in_session(&store);

        let transport = QueuedTransport::new(vec![
            // 1) Successful market order
            Ok(HttpResponse {
                status: 200,
                body: serde_json::json!({"status": "success", "data": {"order_id": "B-9001"}})
                    .to_string()
                    .into_bytes(),
            }),
            // 2) Margin rejection (400) -> plain-language + raw
            Ok(HttpResponse {
                status: 400,
                body: serde_json::json!({
                    "status": "error",
                    "error_type": "OrderException",
                    "message": "Insufficient funds. Required margin is 50000."
                })
                .to_string()
                .into_bytes(),
            }),
            // 3) Network timeout -> AmbiguousNetwork (exit 7, enter Unknown!)
            Err(HttpTransportError::Timeout("read timed out".into())),
            // 4) TokenException 403 -> SessionExpired (exit 5) + marks SignedOutElsewhere!
            Ok(HttpResponse {
                status: 403,
                body: serde_json::json!({
                    "status": "error",
                    "error_type": "TokenException",
                    "message": "Incorrect api_key or access_token."
                })
                .to_string()
                .into_bytes(),
            }),
        ]);

        let adapter = KiteConnectAdapter::new(&transport, session).with_clock(fixed_now);
        let tag = ClientTag::generate(OrderRole::Entry);

        // Market order without market_protection MUST be rejected locally (never send 0!).
        let bad_mkt = PlaceOrderRequest {
            internal_id: Uuid::now_v7(),
            client_tag: tag.clone(),
            source: OrderSource::Cli,
            exchange: Exchange::NSE,
            tradingsymbol: "INFY".into(),
            side: Side::Buy,
            product: Product::CNC,
            order_type: OrderType::Market,
            validity: Validity::Day,
            quantity: 10,
            price: None,
            trigger_price: None,
            market_protection: None,
            confirm: true,
        };
        assert!(matches!(
            adapter.place_order(&bad_mkt),
            Err(BrokerError::InvalidInput(_))
        ));

        // Market order with Auto market protection sends market_protection=-1 and succeeds.
        let mut good_mkt = bad_mkt.clone();
        good_mkt.market_protection = Some(MarketProtection::Auto);
        let ack = adapter.place_order(&good_mkt).unwrap();
        assert_eq!(ack.broker_order_id, "B-9001");
        let sent_form = transport.requests.lock().unwrap()[0].form_body.clone();
        assert!(sent_form.contains(&("market_protection".into(), "-1".into())));
        assert!(sent_form.contains(&("tag".into(), tag.as_str().to_string())));

        // Margin rejection maps to plain-language + raw (exit 4).
        let rej = adapter.place_order(&good_mkt).unwrap_err();
        assert_eq!(rej.cli_exit_code(), 4);
        assert!(matches!(
            rej,
            BrokerError::Rejected { ref plain_reason, .. } if plain_reason.contains("Insufficient available margin")
        ));

        // Timeout during order placement maps to AmbiguousNetwork (exit 7 -> Unknown state!).
        let amb = adapter.place_order(&good_mkt).unwrap_err();
        assert_eq!(amb.cli_exit_code(), 7);
        assert!(matches!(amb, BrokerError::AmbiguousNetwork(_)));

        // 403 TokenException invalidates session immediately (ACC-2).
        let exp = adapter.fetch_orders().unwrap_err();
        assert_eq!(exp.cli_exit_code(), 5);
        assert_eq!(
            adapter.session_info(fixed_now()).state,
            SessionState::SignedOutElsewhere
        );
    }
}
