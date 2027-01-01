use crate::adapter::{
    BrokerAdapter, BrokerAdapterKind, BrokerError, BrokerTradeSnapshot, CancelOrderRequest,
    FetchBatch, HoldingSnapshot, HttpMethod, HttpRequest, HttpResponse, HttpTransport, MarginQuery,
    MarginsSnapshot, ModifyOrderRequest, OrderMutationAck, PlaceOrderAck, PlaceOrderRequest,
    PositionEntry, PositionsFetchResult, PositionsSnapshot, SegmentMargin, SessionInfo,
    UnsupportedBrokerRow,
};
use crate::instruments::{parse_kite_instruments_csv, InstrumentParseReport};
use crate::kite_rows::{
    parse_exchange_str, parse_kite_order_row, parse_kite_timestamp_ist_or_rfc3339, RowParseOutcome,
};
use crate::session::{KiteSessionManager, KITE_API_BASE_URL};
use chrono::{DateTime, NaiveDate, Utc};
use om_domain::{
    BrokerOrderSnapshot, MarketProtection, Money, OrderType, Price, Product, Side, TradingMode,
    Validity,
};
use rust_decimal::Decimal;
use std::sync::RwLock;

/// Definite Kite Connect error types that guarantee an order was rejected (never accepted).
/// Note: `DataException` means Kite's API failed to understand its own OMS reply (so the order
/// may already be live!) and is intentionally EXCLUDED so it maps to `AmbiguousNetwork`.
pub(crate) fn is_definite_kite_rejection(error_type: &str) -> bool {
    matches!(
        error_type,
        "InputException"
            | "OrderException"
            | "MarginException"
            | "PermissionException"
            | "HoldingException"
    )
}

/// Validates a Zerodha `broker_order_id` before interpolating into REST URLs or CLI arguments.
/// Strictly requires non-empty ASCII alphanumeric characters so malformed IDs such as `[1001-1003]`,
/// `{a,b}`, `../orders`, or whitespace can never trigger curl URL globbing or path traversal.
pub(crate) fn validate_broker_order_id(broker_order_id: &str) -> Result<&str, BrokerError> {
    if broker_order_id.is_empty() || !broker_order_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(BrokerError::InvalidInput(format!(
            "invalid broker_order_id '{broker_order_id}': must be non-empty ASCII alphanumeric"
        )));
    }
    Ok(broker_order_id)
}

/// Validates a broker acknowledgement `order_id` returned by `place`, `modify`, or `cancel`.
/// Any missing, malformed, or mismatched ID is routed to `BrokerError::AmbiguousNetwork` (exit 7)
/// so reconciliation resolves it against `GET /orders` rather than silently binding a wrong ID.
pub(crate) fn validate_ack_order_id(
    raw_order_id: Option<&str>,
    expected_order_id: Option<&str>,
    context: &str,
) -> Result<String, BrokerError> {
    let id = raw_order_id
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BrokerError::AmbiguousNetwork(format!("{context}: missing order_id")))?;
    if validate_broker_order_id(id).is_err() {
        return Err(BrokerError::AmbiguousNetwork(format!(
            "{context}: malformed broker order_id '{id}' — routing to reconciliation"
        )));
    }
    if let Some(expected) = expected_order_id {
        if id != expected {
            return Err(BrokerError::AmbiguousNetwork(format!(
                "{context}: acknowledged order_id '{id}' does not match requested '{expected}' — routing to reconciliation"
            )));
        }
    }
    Ok(id.to_string())
}

/// Validates and formats `market_protection` for `Market` and `StopLossMarket` (`SL-M`) orders.
/// Never sends `"0"`; returns `Ok(Some("-1"))` for `Auto` or `Ok(Some(pct))` for positive `%`.
pub(crate) fn validate_market_protection_param(
    order_type: OrderType,
    market_protection: Option<MarketProtection>,
) -> Result<Option<String>, BrokerError> {
    if !matches!(order_type, OrderType::Market | OrderType::StopLossMarket) {
        return Ok(None);
    }
    let mp = market_protection.ok_or_else(|| {
        BrokerError::InvalidInput(format!(
            "{order_type:?} order requires non-zero market_protection (never send 0)"
        ))
    })?;
    match mp {
        MarketProtection::Auto => Ok(Some("-1".to_string())),
        MarketProtection::Percent(pct) => {
            if pct <= Decimal::ZERO || pct > Decimal::from(100) {
                return Err(BrokerError::InvalidInput(format!(
                    "market_protection percent must be in (0, 100], got {pct}"
                )));
            }
            Ok(Some(pct.to_string()))
        }
    }
}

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

    /// Re-authenticates an existing `KiteConnectAdapter` in place after expiry or `TokenException`
    /// without needing to rebuild the adapter.
    pub fn relogin_with_request_token(
        &self,
        request_token: &str,
        now_utc: DateTime<Utc>,
    ) -> Result<SessionInfo, BrokerError> {
        let mut guard = self
            .session
            .write()
            .map_err(|_| BrokerError::Storage("session lock poisoned".into()))?;
        guard.exchange_request_token(self.transport, request_token, now_utc)
    }

    /// Hard guard: refuses any live broker order mutation unless the session is in `TradingMode::Live`.
    fn ensure_live_mode(&self) -> Result<(), BrokerError> {
        let guard = self
            .session
            .read()
            .map_err(|_| BrokerError::Storage("session lock poisoned".into()))?;
        if guard.mode() != TradingMode::Live {
            return Err(BrokerError::PaperModeBlocksLiveOrder);
        }
        Ok(())
    }

    fn auth_headers(
        &self,
        now_utc: DateTime<Utc>,
    ) -> Result<(Vec<(String, String)>, om_storage::SecretString), BrokerError> {
        let guard = self
            .session
            .read()
            .map_err(|_| BrokerError::Storage("session lock poisoned".into()))?;
        let (api_key, access_token) = guard.load_active_auth(now_utc)?;
        let headers = vec![
            ("X-Kite-Version".into(), "3".into()),
            (
                "Authorization".into(),
                format!(
                    "token {}:{}",
                    api_key.expose_secret(),
                    access_token.expose_secret()
                ),
            ),
        ];
        Ok((headers, access_token))
    }

    fn execute_json(
        &self,
        method: HttpMethod,
        path: &str,
        form_body: Vec<(String, String)>,
        is_order_mutation: bool,
        now_utc: DateTime<Utc>,
    ) -> Result<serde_json::Value, BrokerError> {
        let (headers, used_token) = self.auth_headers(now_utc)?;
        let req = HttpRequest {
            method,
            url: format!("{}{path}", self.api_base_url),
            headers,
            form_body,
            json_body: None,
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
        self.parse_kite_json_response(resp, is_order_mutation, used_token.expose_secret())
    }

    fn parse_kite_json_response(
        &self,
        resp: HttpResponse,
        is_order_mutation: bool,
        used_access_token: &str,
    ) -> Result<serde_json::Value, BrokerError> {
        // 3xx redirects, 408 timeout, and 5xx server errors are NEVER definite order rejections.
        if resp.status >= 500 || resp.status == 408 || (300..400).contains(&resp.status) {
            return if is_order_mutation {
                Err(BrokerError::AmbiguousNetwork(format!(
                    "ambiguous HTTP {} reply on order mutation",
                    resp.status
                )))
            } else {
                Err(BrokerError::Connectivity(format!(
                    "unexpected HTTP {} reply",
                    resp.status
                )))
            };
        }

        // HTTP 429 rate limit: if Kite returns an explicit JSON error envelope, classify as RateLimited;
        // if bare/non-JSON on a mutation, treat fail-safely as AmbiguousNetwork.
        if resp.status == 429 {
            if let Ok(body) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                if body.get("status").and_then(|v| v.as_str()) == Some("error") {
                    let msg = body
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Too many requests");
                    return Err(BrokerError::RateLimited(msg.to_string()));
                }
            }
            return if is_order_mutation {
                Err(BrokerError::AmbiguousNetwork(
                    "HTTP 429 without valid Kite error envelope".into(),
                ))
            } else {
                Err(BrokerError::RateLimited("HTTP 429".into()))
            };
        }

        let body: serde_json::Value = serde_json::from_slice(&resp.body).map_err(|e| {
            if is_order_mutation {
                BrokerError::AmbiguousNetwork(format!("non-JSON HTTP {} reply: {e}", resp.status))
            } else {
                BrokerError::Parse(format!("invalid Kite JSON (HTTP {}): {e}", resp.status))
            }
        })?;

        let status_str = body.get("status").and_then(|v| v.as_str());

        if resp.status == 200 {
            if status_str == Some("success") {
                return match body.get("data") {
                    Some(d) if !d.is_null() => Ok(d.clone()),
                    _ if is_order_mutation => Err(BrokerError::AmbiguousNetwork(
                        "HTTP 200 success reply missing 'data' payload".into(),
                    )),
                    _ => Err(BrokerError::Parse(
                        "Kite success JSON missing 'data'".into(),
                    )),
                };
            }
            // HTTP 200 with unrecognized JSON or missing status MUST NOT be treated as Rejected!
            return if is_order_mutation {
                Err(BrokerError::AmbiguousNetwork(format!(
                    "HTTP 200 with unrecognized status ({status_str:?}) on order mutation"
                )))
            } else {
                Err(BrokerError::Parse(format!(
                    "HTTP 200 with unexpected status ({status_str:?})"
                )))
            };
        }

        let error_type = body.get("error_type").and_then(|v| v.as_str());
        let raw_message = body
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown broker error")
            .to_string();

        // ONLY `TokenException` invalidates the session, and ONLY if the failed
        // token still matches the active session (so a late 403 never kills a fresh re-login).
        if error_type == Some("TokenException") {
            if let Ok(mut guard) = self.session.write() {
                let _ = guard.mark_signed_out_elsewhere_for_token(used_access_token);
            }
            return Err(BrokerError::SessionExpired(format!(
                "TokenException: {raw_message}"
            )));
        }

        // Return Rejected ONLY for explicit status=="error" with an allowlisted definite rejection type.
        if status_str == Some("error") {
            if let Some(et) = error_type {
                if is_definite_kite_rejection(et) {
                    let plain_reason = explain_kite_rejection(et, &raw_message);
                    return Err(BrokerError::Rejected {
                        plain_reason,
                        raw_reason: format!("{et}: {raw_message}"),
                    });
                }
            }
        }

        if is_order_mutation {
            Err(BrokerError::AmbiguousNetwork(format!(
                "unclear HTTP {} error ({error_type:?}): {raw_message}",
                resp.status
            )))
        } else {
            Err(BrokerError::Connectivity(format!(
                "HTTP {} error ({error_type:?}): {raw_message}",
                resp.status
            )))
        }
    }

    /// Downloads and parses Zerodha's daily `/instruments` CSV dump (`MKT-1`).
    pub fn fetch_instruments_csv(
        &self,
        valid_date: NaiveDate,
        now_utc: DateTime<Utc>,
    ) -> Result<InstrumentParseReport, BrokerError> {
        let (headers, used_token) = self.auth_headers(now_utc)?;
        let req = HttpRequest {
            method: HttpMethod::Get,
            url: format!("{}/instruments", self.api_base_url),
            headers,
            form_body: Vec::new(),
            json_body: None,
        };
        let resp = self
            .transport
            .execute(&req)
            .map_err(|e| BrokerError::Connectivity(e.to_string()))?;
        if resp.status != 200 {
            if let Ok(body) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                if body.get("error_type").and_then(|v| v.as_str()) == Some("TokenException") {
                    if let Ok(mut guard) = self.session.write() {
                        let _ =
                            guard.mark_signed_out_elsewhere_for_token(used_token.expose_secret());
                    }
                    let msg = body
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("token invalid");
                    return Err(BrokerError::SessionExpired(format!(
                        "TokenException: {msg}"
                    )));
                }
            }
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
                mode: TradingMode::Paper,
                adapter: BrokerAdapterKind::KiteConnect,
                state: crate::adapter::SessionState::Unauthenticated,
                user_id: None,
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

    fn fetch_orders(&self) -> Result<FetchBatch<BrokerOrderSnapshot>, BrokerError> {
        let now = (self.clock)();
        let data = self.execute_json(HttpMethod::Get, "/orders", Vec::new(), false, now)?;
        parse_kite_orders_array(&data, now)
    }

    fn fetch_trades(&self) -> Result<FetchBatch<BrokerTradeSnapshot>, BrokerError> {
        let now = (self.clock)();
        let data = self.execute_json(HttpMethod::Get, "/trades", Vec::new(), false, now)?;
        parse_kite_trades_array(&data, now)
    }

    fn fetch_positions(&self, now_utc: DateTime<Utc>) -> Result<PositionsFetchResult, BrokerError> {
        let data = self.execute_json(
            HttpMethod::Get,
            "/portfolio/positions",
            Vec::new(),
            false,
            now_utc,
        )?;
        parse_kite_positions_data(&data, now_utc)
    }

    fn fetch_holdings(&self) -> Result<FetchBatch<HoldingSnapshot>, BrokerError> {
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
        self.ensure_live_mode()?;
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

        let mp_param = validate_market_protection_param(req.order_type, req.market_protection)?;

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
        if let Some(mp) = mp_param {
            form.push(("market_protection".into(), mp));
        }

        let now = (self.clock)();
        let data = self.execute_json(HttpMethod::Post, "/orders/regular", form, true, now)?;
        let order_id = validate_ack_order_id(
            data.get("order_id").and_then(|v| v.as_str()),
            None,
            "POST /orders/regular",
        )?;
        Ok(PlaceOrderAck {
            broker_order_id: order_id,
            dry_run: false,
        })
    }

    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        self.ensure_live_mode()?;
        if !req.confirm {
            return Err(BrokerError::InvalidInput(
                "KiteConnectAdapter::modify_order requires confirm=true".into(),
            ));
        }
        let broker_order_id = validate_broker_order_id(&req.broker_order_id)?;
        if req.quantity == 0 {
            return Err(BrokerError::InvalidInput(
                "modify_order requires quantity > 0".into(),
            ));
        }
        let mp_param = validate_market_protection_param(req.order_type, req.market_protection)?;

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
        if let Some(mp) = mp_param {
            form.push(("market_protection".into(), mp));
        }

        let now = (self.clock)();
        let path = format!("/orders/regular/{broker_order_id}");
        let data = self.execute_json(HttpMethod::Put, &path, form, true, now)?;
        let order_id = validate_ack_order_id(
            data.get("order_id").and_then(|v| v.as_str()),
            Some(broker_order_id),
            "PUT /orders/regular",
        )?;
        Ok(OrderMutationAck {
            broker_order_id: order_id,
            dry_run: false,
        })
    }

    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<OrderMutationAck, BrokerError> {
        self.ensure_live_mode()?;
        if !req.confirm {
            return Err(BrokerError::InvalidInput(
                "KiteConnectAdapter::cancel_order requires confirm=true".into(),
            ));
        }
        let broker_order_id = validate_broker_order_id(&req.broker_order_id)?;
        let now = (self.clock)();
        let path = format!("/orders/regular/{broker_order_id}");
        let data = self.execute_json(HttpMethod::Delete, &path, Vec::new(), true, now)?;
        let order_id = validate_ack_order_id(
            data.get("order_id").and_then(|v| v.as_str()),
            Some(broker_order_id),
            "DELETE /orders/regular",
        )?;
        Ok(OrderMutationAck {
            broker_order_id: order_id,
            dry_run: false,
        })
    }

    fn estimate_margin(&self, query: &MarginQuery<'_>) -> Option<Money> {
        if query.quantity == 0 {
            return None;
        }
        let now = (self.clock)();
        let (mut headers, used_token) = self.auth_headers(now).ok()?;
        headers.push(("Content-Type".into(), "application/json".into()));

        // Format exact decimal number token directly without going through f64 (`AGENTS.md`).
        let ex_json = serde_json::to_string(&query.exchange.to_string()).ok()?;
        let sym_json = serde_json::to_string(query.tradingsymbol).ok()?;
        let side_json = serde_json::to_string(side_to_kite(query.side)).ok()?;
        let prod_json = serde_json::to_string(product_to_kite(query.product)).ok()?;
        let price_dec = query.reference_price.as_decimal();
        let body = format!(
            r#"[{{"exchange":{ex_json},"tradingsymbol":{sym_json},"transaction_type":{side_json},"variety":"regular","product":{prod_json},"order_type":"LIMIT","quantity":{},"price":{price_dec},"trigger_price":0}}]"#,
            query.quantity
        );

        let req = HttpRequest {
            method: HttpMethod::Post,
            url: format!("{}/margins/orders", self.api_base_url),
            headers,
            form_body: Vec::new(),
            json_body: Some(body),
        };
        let resp = self.transport.execute(&req).ok()?;
        if resp.status == 403 {
            let _ = self.parse_kite_json_response(resp, false, used_token.expose_secret());
            return None;
        }
        if resp.status != 200 {
            return None;
        }
        // Single-pass typed deserialization with `RawValue` for `total` (`X1-19`, `X3-1`, `C3-5`):
        // - Automatically rejects duplicate `data` or duplicate `total` JSON keys.
        // - Never passes unquoted numeric `total` tokens through IEEE-754 `f64`.
        #[derive(serde::Deserialize)]
        struct MarginRowRaw {
            total: Box<serde_json::value::RawValue>,
        }
        #[derive(serde::Deserialize)]
        struct MarginEnvelopeRaw {
            status: String,
            data: Vec<MarginRowRaw>,
        }
        let parsed: MarginEnvelopeRaw = serde_json::from_slice(&resp.body).ok()?;
        if parsed.status != "success" {
            return None;
        }
        let first = parsed.data.first()?;
        let raw_tok = first.total.get().trim();
        let dec_str = if raw_tok.starts_with('"') {
            serde_json::from_str::<String>(raw_tok).ok()?
        } else {
            raw_tok.to_string()
        };
        let total = Decimal::from_str_exact(dec_str.trim())
            .or_else(|_| Decimal::from_scientific(dec_str.trim()))
            .ok()?;
        if total < Decimal::ZERO {
            return None;
        }
        // Preserve full returned Decimal precision (never round down and understate margin).
        Some(Money::new(total))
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

pub(crate) fn parse_supported_product(raw: &str) -> Result<Product, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "CNC" => Ok(Product::CNC),
        "MIS" => Ok(Product::MIS),
        "NRML" => Ok(Product::NRML),
        other => Err(format!("unsupported product '{other}'")),
    }
}

pub(crate) fn required_json_decimal(
    v: Option<&serde_json::Value>,
    field: &str,
) -> Result<Decimal, BrokerError> {
    let val = v.ok_or_else(|| BrokerError::Parse(format!("missing required field '{field}'")))?;
    if val.is_null() {
        return Err(BrokerError::Parse(format!(
            "required field '{field}' is null"
        )));
    }
    let s = if let Some(s) = val.as_str() {
        s.trim().to_string()
    } else if val.is_number() {
        val.to_string()
    } else {
        return Err(BrokerError::Parse(format!(
            "field '{field}' must be number or decimal string, got {val}"
        )));
    };
    if s.is_empty() {
        return Err(BrokerError::Parse(format!(
            "required field '{field}' is empty"
        )));
    }
    s.parse::<Decimal>()
        .map_err(|e| BrokerError::Parse(format!("invalid decimal in '{field}' ('{s}'): {e}")))
}

pub(crate) fn optional_json_decimal(
    v: Option<&serde_json::Value>,
    field: &str,
) -> Result<Decimal, BrokerError> {
    let Some(val) = v else {
        return Ok(Decimal::ZERO);
    };
    if val.is_null() {
        return Ok(Decimal::ZERO);
    }
    required_json_decimal(Some(val), field)
}

pub(crate) fn required_json_money(
    v: Option<&serde_json::Value>,
    field: &str,
) -> Result<Money, BrokerError> {
    Ok(Money::new(required_json_decimal(v, field)?))
}

pub(crate) fn required_json_price(
    v: Option<&serde_json::Value>,
    field: &str,
) -> Result<Price, BrokerError> {
    let dec = required_json_decimal(v, field)?;
    Price::new(dec).map_err(|e| BrokerError::Parse(format!("invalid price in '{field}': {e}")))
}

pub(crate) fn parse_kite_margins_data(
    data: &serde_json::Value,
    fetched_utc: DateTime<Utc>,
) -> Result<MarginsSnapshot, BrokerError> {
    let parse_seg = |seg: &serde_json::Value, name: &str| -> Result<SegmentMargin, BrokerError> {
        let enabled = seg
            .get("enabled")
            .and_then(|v| v.as_bool())
            .ok_or_else(|| {
                BrokerError::Parse(format!("margins.{name} missing boolean 'enabled'"))
            })?;
        let available_cash = required_json_money(
            seg.pointer("/available/cash"),
            &format!("margins.{name}.available.cash"),
        )?;
        let collateral = required_json_money(
            seg.pointer("/available/collateral"),
            &format!("margins.{name}.available.collateral"),
        )?;
        let used_margin = required_json_money(
            seg.pointer("/utilised/debits"),
            &format!("margins.{name}.utilised.debits"),
        )?;
        let net_available = required_json_money(seg.get("net"), &format!("margins.{name}.net"))?;
        Ok(SegmentMargin {
            enabled,
            available_cash,
            collateral,
            used_margin,
            net_available,
        })
    };

    let equity_val = data
        .get("equity")
        .filter(|v| v.is_object())
        .ok_or_else(|| {
            BrokerError::Parse("margins payload missing required 'equity' object".into())
        })?;
    let equity = parse_seg(equity_val, "equity")?;

    let commodity = match data.get("commodity") {
        Some(v) if !v.is_null() => {
            if !v.is_object() {
                return Err(BrokerError::Parse(
                    "margins.commodity must be an object".into(),
                ));
            }
            Some(parse_seg(v, "commodity")?)
        }
        _ => None,
    };

    Ok(MarginsSnapshot {
        equity,
        commodity,
        fetched_utc,
    })
}

pub(crate) fn parse_kite_orders_array(
    data: &serde_json::Value,
    fallback_utc: DateTime<Utc>,
) -> Result<FetchBatch<BrokerOrderSnapshot>, BrokerError> {
    let arr = data
        .as_array()
        .ok_or_else(|| BrokerError::Parse("expected orders JSON array".into()))?;
    let mut items = Vec::with_capacity(arr.len());
    let mut unsupported = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        match parse_kite_order_row(item, idx, fallback_utc)? {
            RowParseOutcome::Parsed(snap) => items.push(snap),
            RowParseOutcome::Unsupported(u) => unsupported.push(u),
        }
    }
    Ok(FetchBatch { items, unsupported })
}

pub(crate) fn parse_kite_trades_array(
    data: &serde_json::Value,
    fallback_utc: DateTime<Utc>,
) -> Result<FetchBatch<BrokerTradeSnapshot>, BrokerError> {
    let arr = data
        .as_array()
        .ok_or_else(|| BrokerError::Parse("expected trades JSON array".into()))?;
    let mut items = Vec::with_capacity(arr.len());
    let mut unsupported = Vec::new();

    for (idx, item) in arr.iter().enumerate() {
        let req_str = |field: &str| -> Result<&str, BrokerError> {
            item.get(field)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| BrokerError::Parse(format!("trade[{idx}] missing '{field}'")))
        };
        let broker_order_id = req_str("order_id")?.to_string();
        let broker_trade_id = req_str("trade_id")?.to_string();
        let exchange_raw = req_str("exchange")?;
        let exchange = match parse_exchange_str(exchange_raw) {
            Ok(ex) => ex,
            Err(e) => {
                unsupported.push(UnsupportedBrokerRow {
                    index: idx,
                    identifier: Some(broker_trade_id),
                    reason: e.to_string(),
                    raw_json: item.clone(),
                });
                continue;
            }
        };
        let product_raw = req_str("product")?;
        let product = match parse_supported_product(product_raw) {
            Ok(p) => p,
            Err(reason) => {
                unsupported.push(UnsupportedBrokerRow {
                    index: idx,
                    identifier: Some(broker_trade_id),
                    reason,
                    raw_json: item.clone(),
                });
                continue;
            }
        };

        let tradingsymbol = req_str("tradingsymbol")?.to_string();
        let side = match req_str("transaction_type")? {
            "BUY" => Side::Buy,
            "SELL" => Side::Sell,
            other => {
                return Err(BrokerError::Parse(format!(
                    "trade[{idx}] unknown side '{other}'"
                )))
            }
        };
        let quantity = item
            .get("quantity")
            .and_then(|v| v.as_u64())
            .filter(|&q| q > 0)
            .ok_or_else(|| BrokerError::Parse(format!("trade[{idx}] missing positive quantity")))?;
        // Trade price is strictly required (never silently defaulted to 0).
        let average_price = required_json_price(
            item.get("average_price"),
            &format!("trade[{idx}].average_price"),
        )?;
        let fill_timestamp_utc = item
            .get("fill_timestamp")
            .and_then(|v| v.as_str())
            .and_then(parse_kite_timestamp_ist_or_rfc3339)
            .unwrap_or(fallback_utc);
        items.push(BrokerTradeSnapshot {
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
    Ok(FetchBatch { items, unsupported })
}

pub(crate) fn parse_kite_positions_data(
    data: &serde_json::Value,
    fetched_utc: DateTime<Utc>,
) -> Result<PositionsFetchResult, BrokerError> {
    let mut unsupported = Vec::new();
    let mut parse_list = |key: &str| -> Result<Vec<PositionEntry>, BrokerError> {
        // Both 'net' and 'day' arrays are strictly required (missing 'net' must NOT look like flat book!).
        let arr = data.get(key).and_then(|v| v.as_array()).ok_or_else(|| {
            BrokerError::Parse(format!("positions payload missing '{key}' array"))
        })?;
        let mut out = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let tradingsymbol = item
                .get("tradingsymbol")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    BrokerError::Parse(format!("positions.{key}[{idx}] missing 'tradingsymbol'"))
                })?
                .to_string();
            let exchange_raw = item
                .get("exchange")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    BrokerError::Parse(format!("positions.{key}[{idx}] missing 'exchange'"))
                })?;
            let exchange = match parse_exchange_str(exchange_raw) {
                Ok(ex) => ex,
                Err(e) => {
                    unsupported.push(UnsupportedBrokerRow {
                        index: idx,
                        identifier: Some(format!("{key}:{tradingsymbol}")),
                        reason: e.to_string(),
                        raw_json: item.clone(),
                    });
                    continue;
                }
            };
            let product_raw = item
                .get("product")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    BrokerError::Parse(format!("positions.{key}[{idx}] missing 'product'"))
                })?;
            let product = match parse_supported_product(product_raw) {
                Ok(p) => p,
                Err(reason) => {
                    unsupported.push(UnsupportedBrokerRow {
                        index: idx,
                        identifier: Some(format!("{key}:{tradingsymbol}")),
                        reason,
                        raw_json: item.clone(),
                    });
                    continue;
                }
            };

            let instrument_token = item
                .get("instrument_token")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| {
                    BrokerError::Parse(format!(
                        "positions.{key}[{idx}] missing integer 'instrument_token'"
                    ))
                })?;
            // Missing position quantity MUST fail parsing, NEVER silently become 0!
            let quantity = item
                .get("quantity")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| {
                    BrokerError::Parse(format!("positions.{key}[{idx}] missing integer 'quantity'"))
                })?;
            let overnight_quantity = item
                .get("overnight_quantity")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let average_price = required_json_price(
                item.get("average_price"),
                &format!("positions.{key}[{idx}].average_price"),
            )?;
            let last_price = required_json_price(
                item.get("last_price"),
                &format!("positions.{key}[{idx}].last_price"),
            )?;
            let realised_pnl = Money::new(optional_json_decimal(
                item.get("realised"),
                &format!("positions.{key}[{idx}].realised"),
            )?);
            let unrealised_pnl = Money::new(optional_json_decimal(
                item.get("unrealised"),
                &format!("positions.{key}[{idx}].unrealised"),
            )?);
            let total_pnl =
                required_json_money(item.get("pnl"), &format!("positions.{key}[{idx}].pnl"))?;

            out.push(PositionEntry {
                exchange,
                tradingsymbol,
                instrument_token,
                product,
                quantity,
                overnight_quantity,
                average_price,
                last_price,
                realised_pnl,
                unrealised_pnl,
                total_pnl,
            });
        }
        Ok(out)
    };

    let net = parse_list("net")?;
    let day = parse_list("day")?;
    Ok(PositionsFetchResult {
        positions: PositionsSnapshot {
            net,
            day,
            fetched_utc,
        },
        unsupported,
    })
}

pub(crate) fn parse_kite_holdings_array(
    data: &serde_json::Value,
) -> Result<FetchBatch<HoldingSnapshot>, BrokerError> {
    let arr = data
        .as_array()
        .ok_or_else(|| BrokerError::Parse("expected holdings JSON array".into()))?;
    let mut items = Vec::with_capacity(arr.len());
    let mut unsupported = Vec::new();
    for (idx, item) in arr.iter().enumerate() {
        let tradingsymbol = item
            .get("tradingsymbol")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BrokerError::Parse(format!("holdings[{idx}] missing 'tradingsymbol'")))?
            .to_string();
        let exchange_raw = item
            .get("exchange")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BrokerError::Parse(format!("holdings[{idx}] missing 'exchange'")))?;
        let exchange = match parse_exchange_str(exchange_raw) {
            Ok(ex) => ex,
            Err(e) => {
                unsupported.push(UnsupportedBrokerRow {
                    index: idx,
                    identifier: Some(tradingsymbol),
                    reason: e.to_string(),
                    raw_json: item.clone(),
                });
                continue;
            }
        };
        let instrument_token = item
            .get("instrument_token")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                BrokerError::Parse(format!(
                    "holdings[{idx}] missing integer 'instrument_token'"
                ))
            })?;
        let quantity = item
            .get("quantity")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                BrokerError::Parse(format!("holdings[{idx}] missing integer 'quantity'"))
            })?;
        let average_price = required_json_price(
            item.get("average_price"),
            &format!("holdings[{idx}].average_price"),
        )?;
        let last_price = required_json_price(
            item.get("last_price"),
            &format!("holdings[{idx}].last_price"),
        )?;
        let pnl = required_json_money(item.get("pnl"), &format!("holdings[{idx}].pnl"))?;

        items.push(HoldingSnapshot {
            exchange,
            tradingsymbol,
            instrument_token,
            isin: item
                .get("isin")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            quantity,
            t1_quantity: item
                .get("t1_quantity")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            pledged_quantity: item
                .get("pledged_quantity")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            average_price,
            last_price,
            pnl,
        });
    }
    Ok(FetchBatch { items, unsupported })
}
