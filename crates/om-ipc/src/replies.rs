//! Typed replies for the human views `tt` prints.
//!
//! Each struct is the reply for one command. Extra fields are ignored. A missing or mistyped
//! field fails deserialization so the client can print the JSON instead of a defaulted number.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Reply for `tt positions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionsReply {
    pub account_id: String,
    pub mode: String,
    pub net: Vec<PositionRowReply>,
    pub unsupported_count: u64,
}

/// One net position row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionRowReply {
    pub exchange: String,
    pub tradingsymbol: String,
    pub product: String,
    pub quantity: i64,
    pub average_price: String,
    pub last_price: String,
    pub total_pnl: String,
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

/// Reply for `tt doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReply {
    pub account_id: String,
    pub mode: String,
    pub is_halted: bool,
    pub trading_lock: DoctorTradingLock,
    pub premarket: DoctorPremarket,
    pub audit_chain: DoctorAuditChain,
    pub instruments_loaded: u64,
    pub stale_token_count: u64,
    #[serde(default)]
    pub broker_degraded_reason: Option<String>,
    #[serde(default)]
    pub last_reconcile_error: Option<String>,
    #[serde(default)]
    pub unverified_prior_day_orders: Vec<Value>,
}

/// Lock flag read from a doctor reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorTradingLock {
    pub is_locked: bool,
}

/// Premarket verdict read from a doctor reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorPremarket {
    pub verdict: String,
}

/// Audit-chain flag read from a doctor reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorAuditChain {
    pub ok: bool,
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
