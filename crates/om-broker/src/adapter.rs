use chrono::{DateTime, Utc};
use om_domain::{
    BrokerOrderSnapshot, ClientTag, Exchange, MarketProtection, Money, OrderSource, OrderType,
    Price, Product, Side, TradingMode, Validity,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Broker connection implementation kind (ADR-01, ADR-02, ADR-04).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BrokerAdapterKind {
    Paper,
    KiteConnect,
    KiteCli,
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
    /// Exit code 4: Deterministic broker 4xx rejection with plain-language + raw reason (`ORD-13`).
    #[error("broker rejected order: {plain_reason} (raw: {raw_reason})")]
    Rejected {
        plain_reason: String,
        raw_reason: String,
    },
    /// Exit code 7: Timeout, socket drop, or 5xx during order mutation — outcome is UNKNOWN (`ACT-1`).
    /// Callers MUST transition the order to `Unknown` and reconcile by `client_tag`; NEVER auto-resend!
    #[error("ambiguous network outcome (reconcile by tag, do not resend): {0}")]
    AmbiguousNetwork(String),
    /// Exit code 6: Non-mutating network / transport / feed connectivity failure.
    #[error("broker connectivity error: {0}")]
    Connectivity(String),
    /// Exit code 3: Hard policy block — automated sources are forbidden on `KiteCliAdapter` (`ACT-12`).
    #[error("automated order source ({order_source:?}) is blocked on Kite CLI adapter (ACT-12)")]
    AutomatedOrderBlockedOnKiteCli { order_source: OrderSource },
    /// Exit code 2: Invalid order or request parameter.
    #[error("invalid broker request: {0}")]
    InvalidInput(String),
    /// Broker payload failed schema / decimal parsing.
    #[error("broker response parse error: {0}")]
    Parse(String),
    /// Secret store / storage error.
    #[error("storage error: {0}")]
    Storage(String),
}

impl BrokerError {
    /// Maps directly to documented `tt` CLI exit codes (`CLI-5`).
    pub fn cli_exit_code(&self) -> i32 {
        match self {
            Self::InvalidInput(_) => 2,
            Self::AutomatedOrderBlockedOnKiteCli { .. } => 3,
            Self::Rejected { .. } => 4,
            Self::SessionExpired(_) => 5,
            Self::Connectivity(_) | Self::Parse(_) | Self::Storage(_) => 6,
            Self::AmbiguousNetwork(_) => 7,
        }
    }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifyOrderRequest {
    pub broker_order_id: String,
    pub source: OrderSource,
    pub order_type: OrderType,
    pub validity: Validity,
    pub quantity: u64,
    pub price: Option<Price>,
    pub trigger_price: Option<Price>,
    pub confirm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelOrderRequest {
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
    pub commodity: SegmentMargin,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub form_body: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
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

/// Unified broker-agnostic adapter contract shared by `KiteConnectAdapter`, `KiteCliAdapter`,
/// and Phase 1C's `PaperEngine` (Architectural Principle #3 & #4).
pub trait BrokerAdapter: Send + Sync {
    fn kind(&self) -> BrokerAdapterKind;
    fn session_info(&self, now_utc: DateTime<Utc>) -> SessionInfo;
    fn fetch_margins(&self, now_utc: DateTime<Utc>) -> Result<MarginsSnapshot, BrokerError>;
    fn fetch_orders(&self) -> Result<Vec<BrokerOrderSnapshot>, BrokerError>;
    fn fetch_trades(&self) -> Result<Vec<BrokerTradeSnapshot>, BrokerError>;
    fn fetch_positions(&self, now_utc: DateTime<Utc>) -> Result<PositionsSnapshot, BrokerError>;
    fn fetch_holdings(&self) -> Result<Vec<HoldingSnapshot>, BrokerError>;
    fn place_order(&self, req: &PlaceOrderRequest) -> Result<PlaceOrderAck, BrokerError>;
    fn modify_order(&self, req: &ModifyOrderRequest) -> Result<String, BrokerError>;
    fn cancel_order(&self, req: &CancelOrderRequest) -> Result<String, BrokerError>;
}
