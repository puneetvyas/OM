//! Headless OM Core daemon (`om-core`, Phase 1D-1).
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `ipc` | Versioned NDJSON local IPC protocol (`schema_version = 1`), zero secrets, `CLI-5` exit codes |
//! | `history_sink` | Off-path bounded background market-history writer (`ADR-23`) |
//! | `market_hub` | Live instrument master, quote cache, dual-clock `StalenessTracker`, WS postback buffer, Kite WS driver |
//! | `reconciler` | WS-buffer-first startup & periodic reconciliation (`ADR-09`, `ADR-10`, `ADR-13`) |
//! | `actor` | Dedicated blocking OS thread per `(account_id, TradingMode)` owning `AccountExecutor` + `Ledger` |
//! | `server` | Async Unix domain socket (`0600`) IPC server |

pub mod actor;
pub mod history_sink;
pub mod ipc;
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
    exit_codes, send_ipc_request, IpcCommand, IpcError, IpcRequest, IpcResponse, ModifyOrderParams,
    PlaceOrderParams, IPC_SCHEMA_VERSION,
};
pub use market_hub::{BinaryIngestSummary, KiteWsDriver, MarketHub, QuoteSnapshot, KITE_WS_URL};
pub use om_market_history::CandleInterval;
pub use reconciler::{
    aggregate_positions_pnl, apply_broker_snapshot_to_order, run_reconciliation_cycle,
    FillShortfallSummary, ReconciledSnapshots, ReconciliationReport, UNKNOWN_ESCALATION_SECS,
};
pub use server::{CoreRouter, IpcServer};
