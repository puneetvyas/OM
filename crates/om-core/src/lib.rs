//! Headless OM Core daemon (Phase 1D-1).
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `exit_code` | Which `tt` exit code each error becomes |
//! | `server` | Local socket, and routing of each command |
//! | `actor` | One thread per account: all trading decisions and ledger writes |
//! | `reconciler` | Bringing the ledger into line with the broker |
//! | `market_data` | Instruments, live prices, candles and the Kite feed |
//! | `history_sink` | Writing market history in the background (`ADR-23`) |
//! | `lock` | One daemon per ledger |
//! | `clock` | Reading both clocks together |
//!
//! `server` calls `actor`, `actor` calls `reconciler`, and all of them read `market_data`. Nothing
//! calls back up. The messages themselves are in the `om-ipc` crate. `src/main.rs` and `src/daemon/` only assemble these parts.

pub mod actor;
pub mod clock;
pub mod device_auth;
mod exit_code;
pub mod history_sink;
pub mod lock;
pub mod market_data;
pub mod reconciler;
pub mod server;
pub mod session_ctl;

pub use actor::{
    spawn_account_actor, AccountActorConfig, AccountActorGuard, AccountActorHandle,
    BackupServiceConfig, PaperSnapshotProvider, TradingLockStatus,
};
pub use clock::WallClock;
#[cfg(target_os = "macos")]
pub use device_auth::MacOsDeviceAuthenticator;
pub use device_auth::{DemoDeviceAuthenticator, DenyAllAuthenticator, DeviceAuthenticator};
pub use exit_code::{
    exit_code_for_broker_error, exit_code_for_execution_error, exit_code_for_stop_error,
};
pub use history_sink::{HistorySinkHealth, MarketHistoryBackendConfig, OffPathHistorySink};
pub use lock::ExclusiveFileLock;
pub use market_data::{
    default_contract_multiplier, next_ws_backoff, BinaryIngestSummary, InstrumentMaster,
    KiteWsDriver, MarketHub, QuoteSnapshot, KITE_WS_URL, WS_READ_TIMEOUT_SECS,
    WS_STABLE_SESSION_SECS,
};
pub use om_market_history::{CandleInterval, RetentionPolicy};
pub use reconciler::{
    apply_broker_snapshot_to_order, detect_position_mismatches, FillShortfallSummary,
    PositionMismatch, ReconciliationReport,
};
pub use server::{read_bounded_line, BoundedLineError, CoreRouter, IpcServer, MAX_IPC_LINE_BYTES};
pub use session_ctl::{
    supervise_feed, KiteOAuthSessionController, LiveFeedAuth, LoginAuditHook, SessionController,
    SessionLoginStart, SessionLogoutResult, DEFAULT_KITE_CALLBACK_PORT,
};

/// A closed signal channel means the owner has already stopped. Release the watch
/// borrow before awaiting anything else, including the WebSocket close handshake.
async fn wait_for_shutdown(signal: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = signal.wait_for(|stop| *stop).await;
}
