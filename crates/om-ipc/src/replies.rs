//! Typed replies to account commands.
//!
//! `om-core` builds [`PositionsReply`] and [`DoctorReply`] from these structs and clients read the
//! same ones, so a renamed or removed field does not compile on one side only. The other structs
//! are still only the client's reading of a reply.
//!
//! Extra fields are ignored. A missing or mistyped field that a client shows fails
//! deserialization, so the client can print the JSON instead of a defaulted number. Fields marked
//! `serde(default)` are for diagnosis and are not needed for a human view.

use chrono::{DateTime, Utc};
use om_domain::{Exchange, Money, Price, Product, TradingMode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Reply for `tt positions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionsReply {
    pub account_id: String,
    pub mode: TradingMode,
    pub net: Vec<PositionRowReply>,
    #[serde(default)]
    pub day: Vec<PositionRowReply>,
    /// Broker rows OM could not read. Above zero, the lists are incomplete.
    pub unsupported_count: usize,
}

/// One position row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionRowReply {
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

/// Reply for `tt order list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderListReply {
    pub account_id: String,
    pub mode: String,
    pub orders: Vec<OrderRowReply>,
}

/// One order row. `state` stays JSON so a structured state prints as its JSON text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderRowReply {
    pub internal_id: String,
    pub exchange: String,
    pub tradingsymbol: String,
    pub side: String,
    pub product: String,
    pub filled_quantity: u64,
    pub quantity: u64,
    pub state: Value,
}

/// Reply to `order_settle_modify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettleModifyReply {
    /// Whether the modify can no longer have an effect that the order does not already show. If
    /// `false`, its outcome is still unknown and it must not be sent again.
    pub settled: bool,
    /// Why, in words for the operator.
    pub message: String,
    /// The order as saved after the check.
    pub order: Value,
}

/// Reply for `tt doctor`.
///
/// Parts owned by another crate, such as queue statistics, stay as JSON here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReply {
    pub account_id: String,
    pub mode: TradingMode,
    pub is_halted: bool,
    pub trading_lock: DoctorTradingLock,
    pub premarket: DoctorPremarket,
    pub audit_chain: DoctorAuditChain,
    pub instruments_loaded: usize,
    pub stale_token_count: usize,
    pub unverified_prior_day_orders: Vec<Uuid>,
    #[serde(default)]
    pub broker_degraded_reason: Option<String>,
    #[serde(default)]
    pub last_reconcile_error: Option<String>,
    #[serde(default)]
    pub executor_recovered: bool,
    #[serde(default)]
    pub accepted_differences_count: usize,
    #[serde(default)]
    pub unsubscribed_over_limit: usize,
    #[serde(default)]
    pub recent_warnings: Vec<String>,
    #[serde(default)]
    pub feed_health: Value,
    #[serde(default)]
    pub queue_stats: Value,
    #[serde(default)]
    pub history_sink: Value,
    #[serde(default)]
    pub last_reconciliation: Value,
}

/// The trading lock in a doctor reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorTradingLock {
    pub is_locked: bool,
    #[serde(default)]
    pub lock_reason: Option<String>,
    #[serde(default)]
    pub locked_utc: Option<DateTime<Utc>>,
    #[serde(default)]
    pub idle_lock_timeout_secs: u64,
}

/// The pre-market report in a doctor reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorPremarket {
    pub verdict: String,
    /// The rest of the report: each check, and when it ran.
    #[serde(flatten)]
    pub report: serde_json::Map<String, Value>,
}

/// The audit-chain check in a doctor reply. A failed check has `error` and no counts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorAuditChain {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries_checked: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Reply for `tt risk status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskStatusReply {
    pub account_id: String,
    pub mode: String,
    pub is_halted: bool,
    pub is_locked: bool,
    #[serde(default)]
    pub halt_reason: Option<String>,
    #[serde(default)]
    pub lock_reason: Option<String>,
    #[serde(default)]
    pub bod_capital: Option<String>,
    pub consecutive_rejects: u64,
    pub idle_lock_timeout_secs: u64,
    pub active_risk_config: Value,
}

/// Reply for `tt quote`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteReply {
    pub exchange: String,
    pub tradingsymbol: String,
    pub instrument_token: u64,
    pub last_price: String,
    #[serde(default)]
    pub volume_traded: Option<u64>,
    pub freshness: Value,
    #[serde(default)]
    pub depth_buy: Vec<DepthLevelReply>,
    #[serde(default)]
    pub depth_sell: Vec<DepthLevelReply>,
}

/// One bid or ask level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepthLevelReply {
    pub quantity: u64,
    pub price: String,
    pub orders: u64,
}

/// Reply for `tt session login`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLoginReply {
    pub account_id: String,
    pub mode: String,
    pub login_url: String,
    pub callback_url: String,
    pub timeout_secs: u64,
}
