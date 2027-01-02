//! Versioned local IPC protocol (`schema_version: 1`) between `om-core`, `tt`, and `om-desktop`.
//!
//! This crate holds only the messages, so `tt` and the desktop app can talk to the daemon without
//! linking the trading engine.
//!
//! Security boundary (`SEC-1`, `CLI-7`):
//! - Served exclusively over a `0600` local Unix domain socket (`~/.om/core.sock`).
//! - Never transmits API keys, API secrets, access tokens, or HMAC audit keys.
//! - Maps every error deterministically to the `CLI-5` exit code table (`0, 2, 3, 4, 5, 6, 7`).

pub mod location;
pub mod replies;

use chrono::{DateTime, Utc};
use om_domain::{
    Exchange, MarketProtection, OrderRole, OrderType, Price, Product, Side, TradingMode, Validity,
};
use om_market_history::CandleInterval;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;
use uuid::Uuid;

/// Current wire schema version enforced by both `om-core` and `tt` (`CLI-4`).
pub const IPC_SCHEMA_VERSION: u32 = 1;

/// Deterministic CLI exit codes (`CLI-5`, `docs/DESIGN.md` §7).
pub mod exit_codes {
    /// Success (including dry-run preview).
    pub const OK: u8 = 0;
    /// Invalid input or usage error.
    pub const INVALID_INPUT: u8 = 2;
    /// Blocked by Risk Gate, Halted state, Paper-mode live-order block, or `ACT-12` CLI block.
    pub const BLOCKED: u8 = 3;
    /// Broker rejection.
    pub const BROKER_REJECTED: u8 = 4;
    /// Expired or missing Zerodha session.
    pub const SESSION_EXPIRED: u8 = 5;
    /// Network/connectivity, rate-limit, parse, storage, or daemon transport failure.
    pub const INFRA_ERROR: u8 = 6;
    /// Unknown order state (reconciliation pending / ambiguous broker reply).
    pub const UNKNOWN_ORDER: u8 = 7;
}

/// Wire request envelope (one JSON line per request over `~/.om/core.sock`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcRequest {
    pub schema_version: u32,
    pub id: String,
    pub command: IpcCommand,
}

impl IpcRequest {
    pub fn new(command: IpcCommand) -> Self {
        Self {
            schema_version: IPC_SCHEMA_VERSION,
            id: Uuid::new_v4().to_string(),
            command,
        }
    }
}

/// Wire response envelope (never contains secrets; maps directly to `tt --json` stdout).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcResponse {
    pub schema_version: u32,
    pub id: String,
    pub ok: bool,
    pub exit_code: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<IpcError>,
}

impl IpcResponse {
    pub fn ok(id: impl Into<String>, data: serde_json::Value) -> Self {
        Self {
            schema_version: IPC_SCHEMA_VERSION,
            id: id.into(),
            ok: true,
            exit_code: exit_codes::OK,
            data: Some(data),
            error: None,
        }
    }

    pub fn err(
        id: impl Into<String>,
        exit_code: u8,
        code: impl Into<String>,
        message: impl Into<String>,
        detail: Option<serde_json::Value>,
    ) -> Self {
        Self {
            schema_version: IPC_SCHEMA_VERSION,
            id: id.into(),
            ok: false,
            exit_code,
            data: None,
            error: Some(IpcError {
                code: code.into(),
                message: message.into(),
                exit_code,
                detail,
            }),
        }
    }
}

/// Structured error payload returned on `ok == false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcError {
    pub code: String,
    pub message: String,
    pub exit_code: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

/// Order placement parameters sent over IPC (`CLI-2`, `CLI-3`, `CLI-6`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceOrderParams {
    pub account_id: String,
    pub mode: TradingMode,
    pub exchange: Exchange,
    pub tradingsymbol: String,
    pub side: Side,
    pub product: Product,
    pub order_type: OrderType,
    pub validity: Validity,
    pub quantity: u64,
    pub price: Option<Price>,
    pub trigger_price: Option<Price>,
    pub planned_stop_price: Option<Price>,
    pub market_protection: Option<MarketProtection>,
    pub role: OrderRole,
    pub request_id: Option<String>,
    /// Preview-only when `false`; submits through `AccountExecutor` only when `true` (`CLI-3`).
    pub confirm: bool,
    /// Explicit warning overrides (for confirmed manual limit bands, duplicates, etc.).
    pub confirm_warnings: bool,
    pub override_note: Option<String>,
}

impl PlaceOrderParams {
    /// Apply the same default on first submission and on a request-ID replay.
    pub fn effective_protection(&self) -> Option<MarketProtection> {
        let market = matches!(
            self.order_type,
            OrderType::Market | OrderType::StopLossMarket
        );
        self.market_protection
            .or(market.then_some(MarketProtection::Auto))
    }
}

/// Order modification parameters sent over IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifyOrderParams {
    pub account_id: String,
    pub mode: TradingMode,
    pub internal_id: Uuid,
    pub new_order_type: Option<OrderType>,
    pub new_validity: Option<Validity>,
    pub new_quantity: Option<u64>,
    pub new_price: Option<Price>,
    pub new_trigger_price: Option<Price>,
    pub new_market_protection: Option<MarketProtection>,
    /// The order version the operator reviewed. If the order has changed since, the modify is
    /// refused. `None` applies the change to whatever the order is now.
    #[serde(default)]
    pub expected_version: Option<u64>,
    pub confirm: bool,
    pub confirm_warnings: bool,
    pub override_note: Option<String>,
}

/// Typed IPC commands supported by `om-core`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcCommand {
    Ping,
    Doctor {
        account_id: String,
        mode: TradingMode,
    },
    SessionStatus {
        account_id: String,
        mode: TradingMode,
    },
    /// Initiate OAuth login flow for the account (`ACC-1`, `ADR-15`).
    SessionLogin {
        account_id: String,
        mode: TradingMode,
        timeout_secs: u64,
    },
    SessionPremarket {
        account_id: String,
        mode: TradingMode,
    },
    SessionLogout {
        account_id: String,
        mode: TradingMode,
    },
    InstrumentsSearch {
        query: String,
        exchange: Option<Exchange>,
        instrument_type: Option<String>,
        #[serde(default)]
        expiry: Option<chrono::NaiveDate>,
        #[serde(default)]
        strike: Option<rust_decimal::Decimal>,
        limit: usize,
    },
    QuoteGet {
        exchange: Exchange,
        tradingsymbol: String,
        include_depth: bool,
    },
    /// Batch quote lookup & watchlist subscription (`MKT-3`, `MKT-4`).
    /// Never fails the whole batch when individual symbols lack a tick yet.
    QuotesBatch {
        instruments: Vec<(Exchange, String)>,
        #[serde(default)]
        include_depth: bool,
    },
    HistoryTicks {
        instrument_token: u64,
        from_utc: DateTime<Utc>,
        to_utc: DateTime<Utc>,
        limit: Option<usize>,
    },
    HistoryCandles {
        instrument_token: u64,
        interval: CandleInterval,
        from_utc: DateTime<Utc>,
        to_utc: DateTime<Utc>,
        limit: Option<usize>,
        /// Defaults to `false` (preserving `tt` CLI behavior); desktop charts can pass `true`
        /// to render gap bars marked `is_complete = false` per `ADR-27`.
        #[serde(default)]
        include_incomplete: bool,
    },
    HistoryHealth,
    OrderPlace(Box<PlaceOrderParams>),
    OrderConfirmDraft {
        account_id: String,
        mode: TradingMode,
        internal_id: Uuid,
        confirm: bool,
        override_note: Option<String>,
    },
    OrderModify(Box<ModifyOrderParams>),
    OrderCancel {
        account_id: String,
        mode: TradingMode,
        internal_id: Uuid,
        reason: String,
        confirm: bool,
    },
    /// Audited operator resolution of a prior-day order absent from today's broker order book,
    /// using the verified final fill quantity.
    OrderResolvePriorDay {
        account_id: String,
        mode: TradingMode,
        internal_id: Uuid,
        final_filled_qty: u64,
        confirm: bool,
        note: String,
    },
    /// Asks whether a modify whose reply was lost is over (`ADR-30`). If it never reached
    /// `om-core`, it is withdrawn, so a copy that arrives late is refused.
    OrderSettleModify {
        account_id: String,
        mode: TradingMode,
        internal_id: Uuid,
        /// The `expected_version` the modify was sent with.
        sent_version: u64,
    },
    OrderList {
        account_id: String,
        mode: TradingMode,
        open_only: bool,
        limit: usize,
    },
    OrderShow {
        account_id: String,
        mode: TradingMode,
        internal_id: Uuid,
    },
    Positions {
        account_id: String,
        mode: TradingMode,
    },
    Holdings {
        account_id: String,
        mode: TradingMode,
    },
    Funds {
        account_id: String,
        mode: TradingMode,
    },
    RiskStatus {
        account_id: String,
        mode: TradingMode,
    },
    /// Immediate Halt — no confirmation required (`STP-1`, `CLI-3`).
    RiskHalt {
        account_id: String,
        mode: TradingMode,
        note: Option<String>,
    },
    /// Confirmed Resume — requires `confirm == true` and non-empty `note` (`STP-5`).
    RiskResume {
        account_id: String,
        mode: TradingMode,
        confirm: bool,
        note: String,
    },
    /// Confirmed Flatten — requires `confirm == true` (`STP-2`, `CLI-3`).
    RiskFlatten {
        account_id: String,
        mode: TradingMode,
        confirm: bool,
        note: Option<String>,
        symbols: Option<Vec<(Exchange, String)>>,
        /// Optional bounded limit prices (`"EXCHANGE:SYMBOL"` or `"EXCHANGE:SYMBOL:PRODUCT"` -> `Price`)
        /// for stale-feed exits (`ADR-19`).
        bounded_limit_prices: Option<BTreeMap<String, Price>>,
    },
    /// Immediate trading lock — blocks new risk orders while leaving Halt/Cancel/reads open (`SEC-2`).
    RiskLock {
        account_id: String,
        mode: TradingMode,
        note: Option<String>,
    },
    /// Unlock trading after idle or manual lock (`SEC-2`, preview-first unless `confirm == true`).
    RiskUnlock {
        account_id: String,
        mode: TradingMode,
        confirm: bool,
        note: String,
    },
    /// Create an authenticated-encrypted ledger + anchor backup at `out_path` (`SEC-3`).
    BackupCreate {
        account_id: String,
        mode: TradingMode,
        out_path: String,
    },
    /// Decrypt and verify an encrypted backup archive using the daemon's Keychain key (`SEC-3`).
    BackupVerify {
        account_id: String,
        mode: TradingMode,
        path: String,
    },
    /// Trigger an on-demand broker reconciliation cycle (`ADR-09`, `ADR-13`).
    ReconcileNow {
        account_id: String,
        mode: TradingMode,
    },
}

impl IpcCommand {
    /// Whether this command, once `om-core` has it, may have changed an order at the broker.
    ///
    /// If the answer to such a command is lost, the outcome is unknown (exit 7). Reporting a plain
    /// failure would invite the operator to send the order again.
    pub fn may_change_orders(&self) -> bool {
        match self {
            Self::RiskHalt { .. } => true,
            Self::OrderCancel { confirm, .. } | Self::RiskFlatten { confirm, .. } => *confirm,
            other => other.sends_order_terms(),
        }
    }

    /// Whether this command sends prices and quantities that go out of date while it waits.
    pub fn sends_order_terms(&self) -> bool {
        match self {
            Self::OrderPlace(p) => p.confirm,
            Self::OrderModify(p) => p.confirm,
            Self::OrderConfirmDraft { confirm, .. } => *confirm,
            _ => false,
        }
    }

    /// Account and mode this command is for, or `None` if it is not about an account.
    pub fn account_scope(&self) -> Option<(&str, TradingMode)> {
        match self {
            Self::Doctor { account_id, mode }
            | Self::SessionStatus { account_id, mode }
            | Self::SessionLogin {
                account_id, mode, ..
            }
            | Self::SessionPremarket { account_id, mode }
            | Self::SessionLogout { account_id, mode }
            | Self::OrderConfirmDraft {
                account_id, mode, ..
            }
            | Self::OrderCancel {
                account_id, mode, ..
            }
            | Self::OrderResolvePriorDay {
                account_id, mode, ..
            }
            | Self::OrderSettleModify {
                account_id, mode, ..
            }
            | Self::OrderList {
                account_id, mode, ..
            }
            | Self::OrderShow {
                account_id, mode, ..
            }
            | Self::Positions { account_id, mode }
            | Self::Holdings { account_id, mode }
            | Self::Funds { account_id, mode }
            | Self::RiskStatus { account_id, mode }
            | Self::RiskHalt {
                account_id, mode, ..
            }
            | Self::RiskResume {
                account_id, mode, ..
            }
            | Self::RiskFlatten {
                account_id, mode, ..
            }
            | Self::RiskLock {
                account_id, mode, ..
            }
            | Self::RiskUnlock {
                account_id, mode, ..
            }
            | Self::BackupCreate {
                account_id, mode, ..
            }
            | Self::BackupVerify {
                account_id, mode, ..
            }
            | Self::ReconcileNow { account_id, mode } => Some((account_id.as_str(), *mode)),
            Self::OrderPlace(p) => Some((p.account_id.as_str(), p.mode)),
            Self::OrderModify(p) => Some((p.account_id.as_str(), p.mode)),
            Self::Ping
            | Self::InstrumentsSearch { .. }
            | Self::QuoteGet { .. }
            | Self::QuotesBatch { .. }
            | Self::HistoryTicks { .. }
            | Self::HistoryCandles { .. }
            | Self::HistoryHealth => None,
        }
    }
}

/// Structured transport error returned by [`send_ipc_request_typed`], distinguishing pre-send
/// failures (exit `6`) from post-send read timeouts where `om-core` may already be executing an
/// order (exit `7` for mutating orders).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcTransportError {
    /// Failed before the request reached `om-core` (socket missing, connect refused).
    BeforeSend(String),
    /// Request was written to `om-core`, then reading the reply timed out or the connection closed.
    AmbiguousAfterSend(String),
    /// Reply arrived but was not valid JSON.
    MalformedResponse(String),
}

impl std::fmt::Display for IpcTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BeforeSend(s) | Self::AmbiguousAfterSend(s) | Self::MalformedResponse(s) => {
                f.write_str(s)
            }
        }
    }
}

/// Synchronous NDJSON IPC client returning typed [`IpcTransportError`] so `tt` can return exit `7`
/// (`UNKNOWN_ORDER`) when a mutating order times out after being written to `om-core`.
pub fn send_ipc_request_typed(
    socket_path: &Path,
    request: &IpcRequest,
    timeout: Duration,
) -> Result<IpcResponse, IpcTransportError> {
    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        IpcTransportError::BeforeSend(format!(
            "cannot connect to om-core socket '{}': {e} (is om-core running?)",
            socket_path.display()
        ))
    })?;
    stream.set_read_timeout(Some(timeout)).map_err(|e| {
        IpcTransportError::BeforeSend(format!("failed to set IPC read timeout: {e}"))
    })?;
    stream.set_write_timeout(Some(timeout)).map_err(|e| {
        IpcTransportError::BeforeSend(format!("failed to set IPC write timeout: {e}"))
    })?;

    let mut line = serde_json::to_string(request)
        .map_err(|e| IpcTransportError::BeforeSend(format!("failed to encode IPC request: {e}")))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .and_then(|_| stream.flush())
        // The newline may have been delivered before the failure, so this is not "before send".
        .map_err(|e| {
            IpcTransportError::AmbiguousAfterSend(format!("failed while sending IPC request: {e}"))
        })?;

    // Request bytes have now been delivered to `om-core`; any read timeout or EOF from this point
    // onward is ambiguous for mutating orders!
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line).map_err(|e| {
        IpcTransportError::AmbiguousAfterSend(format!(
            "IPC reply wait failed after request was sent to om-core: {e}"
        ))
    })?;
    if n == 0 {
        return Err(IpcTransportError::AmbiguousAfterSend(
            "om-core closed IPC connection after request was sent".into(),
        ));
    }
    serde_json::from_str::<IpcResponse>(resp_line.trim()).map_err(|e| {
        IpcTransportError::MalformedResponse(format!("malformed IPC response JSON: {e}"))
    })
}

/// Convenience wrapper returning `Result<IpcResponse, String>`.
pub fn send_ipc_request(
    socket_path: &Path,
    request: &IpcRequest,
    timeout: Duration,
) -> Result<IpcResponse, String> {
    send_ipc_request_typed(socket_path, request, timeout).map_err(|e| e.to_string())
}
