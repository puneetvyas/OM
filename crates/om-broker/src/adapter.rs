use chrono::{DateTime, Utc};
use om_domain::{
    BrokerOrderSnapshot, ClientTag, Exchange, MarketProtection, Money, OrderSource, OrderType,
    Price, Product, Side, TradingMode, Validity,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;
use uuid::Uuid;

/// Broker connection implementation kind (ADR-01, ADR-02, ADR-04).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrokerAdapterKind {
    Paper,
    KiteConnect,
    KiteCli,
}

impl BrokerAdapterKind {
    /// The only mode this adapter may trade in. Real money never goes through a simulator, and
    /// a simulation never reaches a real broker.
    pub fn trading_mode(self) -> TradingMode {
        match self {
            Self::Paper => TradingMode::Paper,
            Self::KiteConnect | Self::KiteCli => TradingMode::Live,
        }
    }
}

/// Session lifecycle state displayed continuously in UI & CLI (ACC-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionState {
    SignedIn,
    ExpiringSoon,
    Expired,
    SignedOutElsewhere,
    Unauthenticated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub account_id: String,
    pub mode: TradingMode,
    pub adapter: BrokerAdapterKind,
    pub state: SessionState,
    pub user_id: Option<String>,
    pub login_utc: Option<DateTime<Utc>>,
    pub expires_utc: Option<DateTime<Utc>>,
    pub message: String,
}

/// Broker adapter errors mapped deterministically to CLI exit codes (`CLI-5`) and OMS outcomes.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum BrokerError {
    /// Exit code 5: Expired, missing, or invalidated Zerodha session (`ACC-2`).
    #[error("broker session expired or missing: {0}")]
    SessionExpired(String),
    /// Exit code 4: Deterministic broker rejection with plain-language + raw reason (`ORD-13`).
    #[error("broker rejected order: {plain_reason} (raw: {raw_reason})")]
    Rejected {
        plain_reason: String,
        raw_reason: String,
    },
    /// Exit code 7: Timeout, socket drop, redirect, unrecognized reply, or 5xx during order mutation (`ACT-1`).
    /// Callers MUST transition the order to `Unknown` and reconcile by `client_tag`; NEVER auto-resend!
    #[error("ambiguous network outcome (reconcile by tag, do not resend): {0}")]
    AmbiguousNetwork(String),
    /// Exit code 6: Broker HTTP 429 rate limit with explicit error envelope (safe to back off).
    #[error("broker rate limited request (HTTP 429): {0}")]
    RateLimited(String),
    /// Exit code 6: Non-mutating network / transport / feed connectivity failure.
    #[error("broker connectivity error: {0}")]
    Connectivity(String),
    /// Exit code 3: Hard safety block — live order mutation attempted while adapter is in Paper mode.
    #[error("live broker order mutation blocked because session is in Paper mode")]
    PaperModeBlocksLiveOrder,
    /// Exit code 3: Hard policy block — automated sources are forbidden on `KiteCliAdapter` (`ACT-12`).
    /// If persisting the `ACT-12` audit record fails, `audit_error` surfaces that failure explicitly.
    #[error("automated order source ({order_source:?}) is blocked on Kite CLI adapter (ACT-12){}", audit_error.as_deref().map(|e| format!(" [audit error: {e}]")).unwrap_or_default())]
    AutomatedOrderBlockedOnKiteCli {
        order_source: OrderSource,
        audit_error: Option<String>,
    },
    /// Exit code 2: Invalid order or request parameter.
    #[error("invalid broker request: {0}")]
    InvalidInput(String),
    /// Broker payload failed schema / required-field / decimal parsing.
    #[error("broker response parse error: {0}")]
    Parse(String),
    /// Secret store / storage error.
    #[error("storage error: {0}")]
    Storage(String),
}

/// What a failed place / modify / cancel call proves about the broker's state (`ACT-1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationFailure {
    /// The broker certainly did not apply the request; local reservations may be released.
    NotApplied,
    /// The broker may have applied it; keep worst-case exposure and reconcile, never resend.
    Ambiguous,
}

impl BrokerError {
    /// Single classification of mutation errors shared by place, modify and cancel.
    ///
    /// Adapters must return `AmbiguousNetwork` for any transport failure after a mutation may have
    /// left the machine; `Connectivity` and `SessionExpired` therefore mean it was not applied.
    /// `Parse` and `Storage` give no such proof and stay ambiguous.
    pub fn mutation_failure(&self) -> MutationFailure {
        match self {
            Self::Rejected { .. }
            | Self::RateLimited(_)
            | Self::InvalidInput(_)
            | Self::SessionExpired(_)
            | Self::Connectivity(_)
            | Self::PaperModeBlocksLiveOrder
            | Self::AutomatedOrderBlockedOnKiteCli { .. } => MutationFailure::NotApplied,
            Self::AmbiguousNetwork(_) | Self::Parse(_) | Self::Storage(_) => {
                MutationFailure::Ambiguous
            }
        }
    }

    /// Maps directly to documented `tt` CLI exit codes (`CLI-5`).
    pub fn cli_exit_code(&self) -> i32 {
        match self {
            Self::InvalidInput(_) => 2,
            Self::PaperModeBlocksLiveOrder | Self::AutomatedOrderBlockedOnKiteCli { .. } => 3,
            Self::Rejected { .. } => 4,
            Self::SessionExpired(_) => 5,
            Self::RateLimited(_) | Self::Connectivity(_) | Self::Parse(_) | Self::Storage(_) => 6,
            Self::AmbiguousNetwork(_) => 7,
        }
    }
}

/// A broker row using an unsupported product/exchange/order-type (e.g., `MTF` order or `CO` position).
/// Preserved visibly alongside parsed rows so one external row never blinds reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedBrokerRow {
    pub index: usize,
    pub identifier: Option<String>,
    pub reason: String,
    pub raw_json: serde_json::Value,
}

/// Result of fetching a broker collection: all supported rows plus any unsupported rows surfaced visibly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchBatch<T> {
    pub items: Vec<T>,
    pub unsupported: Vec<UnsupportedBrokerRow>,
}

/// Positions snapshot plus any unsupported rows (e.g., `CO`/`BO`/`MTF` positions) surfaced visibly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositionsFetchResult {
    pub positions: PositionsSnapshot,
    pub unsupported: Vec<UnsupportedBrokerRow>,
}

/// Broker-agnostic order placement request passed from Core/Risk Gate into any `BrokerAdapter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceOrderRequest {
    pub internal_id: Uuid,
    pub client_tag: ClientTag,
    pub source: OrderSource,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub side: Side,
    pub product: Product,
    pub order_type: OrderType,
    pub validity: Validity,
    pub quantity: u64,
    pub price: Option<Price>,
    pub trigger_price: Option<Price>,
    pub market_protection: Option<MarketProtection>,
    /// True only when explicitly confirmed; `false` triggers preview/dry-run where supported.
    pub confirm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceOrderAck {
    pub broker_order_id: String,
    pub dry_run: bool,
}

/// Outcome of modifying or cancelling an order, distinguishing dry-run previews from live mutations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderMutationAck {
    pub broker_order_id: String,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifyOrderRequest {
    pub internal_id: Option<Uuid>,
    pub broker_order_id: String,
    pub source: OrderSource,
    pub order_type: OrderType,
    pub validity: Validity,
    pub quantity: u64,
    pub price: Option<Price>,
    pub trigger_price: Option<Price>,
    /// Required whenever `order_type` is `Market` or `StopLossMarket` (`SL-M`).
    pub market_protection: Option<MarketProtection>,
    pub confirm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelOrderRequest {
    pub internal_id: Option<Uuid>,
    pub broker_order_id: String,
    pub source: OrderSource,
    pub confirm: bool,
}

/// Individual executed trade from `GET /trades` (`INT-5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerTradeSnapshot {
    pub broker_order_id: String,
    pub broker_trade_id: String,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub side: Side,
    pub product: Product,
    pub quantity: u64,
    pub average_price: Price,
    pub fill_timestamp_utc: DateTime<Utc>,
}

/// Per-segment funds and margin breakdown (`POS-6`, `RSK-5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentMargin {
    pub enabled: bool,
    pub available_cash: Money,
    pub collateral: Money,
    pub used_margin: Money,
    pub net_available: Money,
}

impl SegmentMargin {
    /// Returns margin utilisation percentage (`used / (used + net_available) * 100`), or 0 when zero.
    pub fn utilisation_pct(&self) -> Decimal {
        let total = self.used_margin.as_decimal() + self.net_available.as_decimal();
        if total <= Decimal::ZERO {
            return Decimal::ZERO;
        }
        (self.used_margin.as_decimal() * Decimal::from(100)) / total
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarginsSnapshot {
    pub equity: SegmentMargin,
    pub commodity: Option<SegmentMargin>,
    pub fetched_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionEntry {
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub instrument_token: u64,
    pub product: Product,
    pub quantity: i64,
    pub overnight_quantity: i64,
    pub average_price: Price,
    pub last_price: Price,
    pub realised_pnl: Money,
    pub unrealised_pnl: Money,
    pub total_pnl: Money,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionsSnapshot {
    pub net: Vec<PositionEntry>,
    pub day: Vec<PositionEntry>,
    pub fetched_utc: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldingSnapshot {
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub instrument_token: u64,
    pub isin: String,
    pub quantity: u64,
    pub t1_quantity: u64,
    pub pledged_quantity: u64,
    pub average_price: Price,
    pub last_price: Price,
    pub pnl: Money,
}

/// One level of 5-level market depth (`MKT-4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteDepthLevel {
    pub quantity: u32,
    pub price: Price,
    pub orders: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TickMode {
    Ltp,
    Quote,
    Full,
}

/// Decoded live market tick from WebSocket or quote endpoint (`MKT-4`, `MKT-5`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketTick {
    pub instrument_token: u64,
    pub mode: TickMode,
    pub tradable: bool,
    pub last_price: Price,
    pub last_traded_qty: Option<u32>,
    pub average_traded_price: Option<Price>,
    pub volume_traded: Option<u64>,
    pub total_buy_qty: Option<u64>,
    pub total_sell_qty: Option<u64>,
    pub open: Option<Price>,
    pub high: Option<Price>,
    pub low: Option<Price>,
    pub close: Option<Price>,
    pub oi: Option<u64>,
    pub oi_day_high: Option<u64>,
    pub oi_day_low: Option<u64>,
    pub last_trade_time_utc: Option<DateTime<Utc>>,
    pub exchange_timestamp_utc: Option<DateTime<Utc>>,
    pub depth_buy: Vec<QuoteDepthLevel>,
    pub depth_sell: Vec<QuoteDepthLevel>,
    pub received_utc: DateTime<Utc>,
}

/// Pluggable HTTP transport for broker REST adapters (sans-IO testability).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Delete,
}

/// HTTP request with secret-redacting `Debug` implementation (`CLI-7`, `SEC-1`).
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub form_body: Vec<(String, String)>,
    pub json_body: Option<String>,
}

fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "authorization"
        || lower.contains("token")
        || lower.contains("cookie")
        || lower.contains("secret")
}

fn is_sensitive_field(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "api_key"
            | "api_secret"
            | "request_token"
            | "access_token"
            | "checksum"
            | "password"
            | "totp"
    )
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                if is_sensitive_header(k) {
                    (k.as_str(), "[REDACTED]")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        let redacted_body: Vec<(&str, &str)> = self
            .form_body
            .iter()
            .map(|(k, v)| {
                if is_sensitive_field(k) {
                    (k.as_str(), "[REDACTED]")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &redacted_headers)
            .field("form_body", &redacted_body)
            .field("json_body_len", &self.json_body.as_ref().map(String::len))
            .finish()
    }
}

/// HTTP response with body-redacting `Debug` implementation so access tokens never leak into logs.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .field("body", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HttpTransportError {
    #[error("HTTP request timed out: {0}")]
    Timeout(String),
    #[error("HTTP connection error: {0}")]
    Connection(String),
    #[error("HTTP TLS error: {0}")]
    Tls(String),
}

pub trait HttpTransport: Send + Sync {
    fn execute(&self, req: &HttpRequest) -> Result<HttpResponse, HttpTransportError>;
}

/// Something a broker reports about an order without being asked, such as a fill.
///
/// Fields describe the order as it was when the event happened, not as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokerExecutionUpdate {
    pub order: BrokerOrderSnapshot,
    /// Present when this update is a fill.
    pub trade: Option<BrokerTradeSnapshot>,
    /// Exact charges for `trade`, when the broker states them.
    pub charges: Option<Money>,
}

impl From<BrokerOrderSnapshot> for BrokerExecutionUpdate {
    /// An update that says what state the order is in, but not through which trade it got there.
    fn from(order: BrokerOrderSnapshot) -> Self {
        Self {
            order,
            trade: None,
            charges: None,
        }
    }
}

/// The order a margin estimate is wanted for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarginQuery<'a> {
    pub exchange: Exchange,
    pub tradingsymbol: &'a str,
    pub side: Side,
    pub product: Product,
    pub quantity: u64,
    /// Limit, trigger or last price the margin is based on.
    pub reference_price: Price,
}

/// Unified broker-agnostic adapter contract shared by `KiteConnectAdapter`, `KiteCliAdapter`,
/// and Phase 1C's `PaperEngine` (architecture principles 3 and 4).
pub trait BrokerAdapter: Send + Sync {
    fn kind(&self) -> BrokerAdapterKind;
    fn session_info(&self, now_utc: DateTime<Utc>) -> SessionInfo;
    fn fetch_margins(&self, now_utc: DateTime<Utc>) -> Result<MarginsSnapshot, BrokerError>;
    fn fetch_orders(&self) -> Result<FetchBatch<BrokerOrderSnapshot>, BrokerError>;
    fn fetch_trades(&self) -> Result<FetchBatch<BrokerTradeSnapshot>, BrokerError>;
    fn fetch_positions(&self, now_utc: DateTime<Utc>) -> Result<PositionsFetchResult, BrokerError>;
    fn fetch_holdings(&self) -> Result<FetchBatch<HoldingSnapshot>, BrokerError>;
    fn place_order(&self, req: &PlaceOrderRequest) -> Result<PlaceOrderAck, BrokerError>;
    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<OrderMutationAck, BrokerError>;
    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<OrderMutationAck, BrokerError>;

    /// Takes execution updates this adapter has collected itself.
    ///
    /// Adapters whose updates arrive another way, such as the Kite WebSocket, keep the default.
    fn drain_execution_updates(&self) -> Vec<BrokerExecutionUpdate> {
        Vec::new()
    }

    /// Margin the broker would block for this order, or `None` if it cannot say.
    ///
    /// `None` is not zero: the Risk Gate refuses derivative orders without an estimate.
    fn estimate_margin(&self, _query: &MarginQuery<'_>) -> Option<Money> {
        None
    }

    /// Why this adapter cannot safely take new orders, or `None` while it can.
    fn degraded_reason(&self) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_replies_that_prove_nothing_happened_count_as_not_applied() {
        let not_applied = [
            BrokerError::RateLimited("429".into()),
            BrokerError::Rejected {
                plain_reason: "No".into(),
                raw_reason: "no".into(),
            },
        ];
        for err in not_applied {
            assert_eq!(err.mutation_failure(), MutationFailure::NotApplied);
        }
        assert_eq!(
            BrokerError::AmbiguousNetwork("timeout".into()).mutation_failure(),
            MutationFailure::Ambiguous
        );
    }

    #[test]
    fn http_request_and_response_debug_redact_tokens_and_secrets() {
        let req = HttpRequest {
            method: HttpMethod::Post,
            url: "https://api.kite.trade/session/token".into(),
            headers: vec![
                ("X-Kite-Version".into(), "3".into()),
                (
                    "Authorization".into(),
                    "token my_key:super_secret_token".into(),
                ),
            ],
            form_body: vec![
                ("api_key".into(), "my_key".into()),
                ("request_token".into(), "req_tok_xyz".into()),
                ("checksum".into(), "deadbeef_checksum".into()),
                ("exchange".into(), "NSE".into()),
            ],
            json_body: None,
        };
        let req_dbg = format!("{req:?}");
        assert!(!req_dbg.contains("super_secret_token"));
        assert!(!req_dbg.contains("my_key"));
        assert!(!req_dbg.contains("req_tok_xyz"));
        assert!(!req_dbg.contains("deadbeef_checksum"));
        assert!(req_dbg.contains("[REDACTED]"));
        assert!(req_dbg.contains("NSE"));

        let resp = HttpResponse {
            status: 200,
            body: br#"{"status":"success","data":{"access_token":"tok_top_secret"}}"#.to_vec(),
        };
        let resp_dbg = format!("{resp:?}");
        assert!(!resp_dbg.contains("tok_top_secret"));
        assert!(resp_dbg.contains("[REDACTED]"));
    }
}
