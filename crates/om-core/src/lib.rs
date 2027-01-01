//! Headless OM Core daemon (`om-core`, Phase 1D-1).
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `ipc` | Versioned NDJSON local IPC protocol (`schema_version = 1`), zero secrets, `CLI-5` exit codes |
//! | `lock` | Exclusive POSIX `flock` lock preventing dual-daemon corruption on one ledger (`P0-3`) |
//! | `history_sink` | Off-path bounded background market-history writer (`ADR-23`) |
//! | `market_hub` | Live instrument master, quote cache, dual-clock `StalenessTracker`, tick sequencer, 1m candle builder, WS postback buffer, hardened Kite WS driver |
//! | `reconciler` | WS-buffer-first startup & periodic reconciliation (`ADR-09`, `ADR-10`, `ADR-13`, `STP-4`) |
//! | `actor` | Dedicated blocking OS thread per `(account_id, TradingMode)` owning `AccountRuntime`, `AccountExecutor`, and `Ledger` |
//! | `server` | Async Unix domain socket (`0600`) IPC server with bounded 1 MiB line reads and blocking history dispatch |

pub mod actor;
pub mod history_sink;
pub mod ipc;
pub mod lock;
pub mod market_hub;
pub mod reconciler;
pub mod server;

pub use actor::{
    parse_bounded_limit_entries, spawn_account_actor, AccountActorConfig, AccountActorGuard,
    AccountActorHandle,
};
pub use history_sink::{HistorySinkHealth, MarketHistoryBackendConfig, OffPathHistorySink};
pub use ipc::{
    exit_code_for_broker_error, exit_code_for_execution_error, exit_code_for_stop_error,
    exit_codes, send_ipc_request, send_ipc_request_typed, IpcCommand, IpcError, IpcRequest,
    IpcResponse, IpcTransportError, ModifyOrderParams, PlaceOrderParams, IPC_SCHEMA_VERSION,
};
pub use lock::ExclusiveFileLock;
pub use market_hub::{
    default_contract_multiplier, next_ws_backoff, BinaryIngestSummary, KiteWsDriver, MarketHub,
    QuoteSnapshot, KITE_WS_URL, WS_READ_TIMEOUT_SECS, WS_STABLE_SESSION_SECS,
};
pub use om_market_history::{CandleInterval, RetentionPolicy};
pub use reconciler::{
    aggregate_positions_pnl, apply_broker_snapshot_to_order, detect_position_mismatches,
    run_reconciliation_cycle, FillShortfallSummary, ReconciledSnapshots, ReconciliationReport,
    UNKNOWN_ESCALATION_SECS,
};
pub use server::{read_bounded_line, BoundedLineError, CoreRouter, IpcServer, MAX_IPC_LINE_BYTES};
