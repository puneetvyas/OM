//! One dedicated thread per account and mode (`docs/EXECUTION-INVARIANTS.md`).
//!
//! | Module | Responsibility |
//! | --- | --- |
//! | `off_thread` | Where a command enters, and the slow work kept off the account's thread |
//! | `mailbox` | Waiting commands; Halt first |
//! | `runtime` | The account's state and the work repeated on every tick |
//! | `commands` | Answering one command |
//! | `flatten` | Driving Flatten sessions |
//! | `broker_view` | Last known positions, holdings and margins |
//! | `snapshot` | State handed to the Risk Gate |
//! | `pnl` | P&L and the daily loss limit |
//! | `schedule` | When to reconcile and re-read positions |
//!
//! The thread knows its broker only as a `BrokerAdapter`; nothing here depends on which one it is.

mod broker_view;
mod commands;
mod flatten;
mod lock_state;
mod mailbox;
mod off_thread;
mod pnl;
mod runtime;
mod schedule;
mod snapshot;

pub use lock_state::TradingLockStatus;

use crate::clock::WallClock;
use crate::device_auth::{DenyAllAuthenticator, DeviceAuthenticator};
use crate::history_sink::OffPathHistorySink;
use crate::market_data::MarketHub;
use crate::reconciler::ReconciliationReport;
use crate::session_ctl::SessionController;
use chrono::Utc;
use mailbox::{Envelope, InternalAuditEvent, Mailbox, Refused};
use om_broker::{BrokerAdapter, MarketCalendar, SntpMeasurement};
use om_domain::{OmConfig, TradingMode};
use om_ipc::{exit_codes, IpcCommand, IpcResponse};
use om_storage::{Ledger, SecretString};
use runtime::{run_account_thread, AccountParts};
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;
use tokio::sync::oneshot;

/// Optional provider that captures a consistent Paper Engine snapshot `(filename, bytes)` for
/// bundling into an encrypted backup (`SEC-3`).
pub type PaperSnapshotProvider =
    Arc<dyn Fn(chrono::DateTime<Utc>) -> Result<(String, Vec<u8>), String> + Send + Sync>;

/// Off-actor backup worker configuration (`SEC-3`) so SQLite snapshotting
/// encryption, verification, and file I/O never block Halt/Cancel on the account thread.
#[derive(Clone)]
pub struct BackupServiceConfig {
    pub db_path: PathBuf,
    pub anchor_path: Option<PathBuf>,
    pub protected_dir: Option<PathBuf>,
    pub audit_key: SecretString,
    pub paper_snapshot_provider: Option<PaperSnapshotProvider>,
}

/// Settings for one account's thread.
pub struct AccountActorConfig {
    pub account_id: String,
    pub mode: TradingMode,
    pub base_config: OmConfig,
    pub calendar: MarketCalendar,
    pub registered_static_ips: Vec<String>,
    pub observed_egress_ip: Option<String>,
    pub clock_measurement: Option<SntpMeasurement>,
    pub periodic_reconcile_secs: u64,
    /// Idle trading lock timeout in seconds (`SEC-2`).
    pub idle_lock_timeout_secs: u64,
    /// Longest pause between background sweeps, 5 to 250 ms.
    pub tick_interval_ms: u64,
    /// Optional OAuth session controller for `tt session login` / `logout` (`ACC-1`).
    pub session_controller: Option<Arc<dyn SessionController>>,
    /// Device authenticator required before unlocking a locked trading session (`SEC-2`).
    pub device_authenticator: Arc<dyn DeviceAuthenticator>,
    /// Optional off-actor backup worker configuration (`SEC-3`).
    pub backup_service: Option<BackupServiceConfig>,
    /// Protected OM home directory that backup destinations must never target.
    pub protected_home_dir: Option<PathBuf>,
    /// Optional injectable wall clock for deterministic multi-day soak tests.
    pub wall_clock: Option<WallClock>,
}

impl AccountActorConfig {
    pub fn paper_default(account_id: impl Into<String>, base_config: OmConfig) -> Self {
        Self {
            account_id: account_id.into(),
            mode: TradingMode::Paper,
            periodic_reconcile_secs: base_config.operations.reconcile_open_orders_interval_secs,
            idle_lock_timeout_secs: base_config.operations.idle_lock_timeout_secs,
            base_config,
            calendar: MarketCalendar::default(),
            registered_static_ips: Vec::new(),
            observed_egress_ip: None,
            clock_measurement: None,
            tick_interval_ms: 50,
            session_controller: None,
            device_authenticator: Arc::new(DenyAllAuthenticator),
            backup_service: None,
            protected_home_dir: None,
            wall_clock: None,
        }
    }
}

/// Sends commands to an account's thread. Cheap to clone.
#[derive(Clone)]
pub struct AccountActorHandle {
    account_id: String,
    mode: TradingMode,
    mailbox: Arc<Mailbox>,
    session_controller: Option<Arc<dyn SessionController>>,
    device_authenticator: Arc<dyn DeviceAuthenticator>,
    backup_service: Option<BackupServiceConfig>,
}

/// Owns an account's thread. Dropping it stops the thread and waits for it to finish.
pub struct AccountActorGuard {
    handle: AccountActorHandle,
    thread: Option<JoinHandle<()>>,
}

impl AccountActorGuard {
    pub fn handle(&self) -> AccountActorHandle {
        self.handle.clone()
    }

    pub fn shutdown(self) {}
}

impl Drop for AccountActorGuard {
    fn drop(&mut self) {
        self.handle.mailbox.request_shutdown();
        if let Some(thread) = self.thread.take() {
            // A panic was already printed by the thread itself.
            let _ = thread.join();
        }
    }
}

impl AccountActorHandle {
    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn mode(&self) -> TradingMode {
        self.mode
    }

    /// Posts a private `SESSION_LOGGED_IN` audit event to the account thread after a background
    /// OAuth exchange completes. Unreachable from public IPC.
    pub fn record_session_logged_in(&self, user_id: Option<String>, session_state: String) {
        let _ = self
            .mailbox
            .post_internal(InternalAuditEvent::SessionLoggedIn {
                user_id,
                session_state,
            });
    }

    async fn post_to_actor(&self, request_id: String, command: IpcCommand) -> IpcResponse {
        let may_change_orders = command.may_change_orders();
        let (reply, answer) = oneshot::channel();
        let posted = self.mailbox.post(Envelope {
            request_id: request_id.clone(),
            command,
            reply,
            received: Instant::now(),
        });
        let account = format!("account '{}' ({:?})", self.account_id, self.mode);
        if let Err(refused) = posted {
            let message = match refused {
                Refused::Full => format!("{account} has too many commands waiting"),
                Refused::Closed => format!("{account} is stopped"),
            };
            return IpcResponse::err(
                request_id,
                exit_codes::INFRA_ERROR,
                "ACTOR_UNAVAILABLE",
                message,
                None,
            );
        }
        match answer.await {
            Ok(response) => response,
            Err(_) => IpcResponse::err(
                request_id,
                if may_change_orders {
                    exit_codes::UNKNOWN_ORDER
                } else {
                    exit_codes::INFRA_ERROR
                },
                "ACTOR_CLOSED",
                format!("{account} stopped before answering"),
                None,
            ),
        }
    }
}

/// Starts an account's thread and waits for its first reconciliation.
///
/// Commands are served only after that has succeeded, so no order is judged against a ledger that
/// has not been compared with the broker.
pub fn spawn_account_actor(
    cfg: AccountActorConfig,
    ledger: Ledger,
    adapter: Arc<dyn BrokerAdapter>,
    hub: Arc<MarketHub>,
    history_sink: Option<Arc<OffPathHistorySink>>,
) -> Result<(AccountActorGuard, ReconciliationReport), String> {
    let handle = AccountActorHandle {
        account_id: cfg.account_id.clone(),
        mode: cfg.mode,
        mailbox: Arc::new(Mailbox::new()),
        session_controller: cfg.session_controller.clone(),
        device_authenticator: Arc::clone(&cfg.device_authenticator),
        backup_service: cfg.backup_service.clone(),
    };
    let mailbox = Arc::clone(&handle.mailbox);
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let parts = AccountParts {
        cfg,
        ledger,
        adapter,
        hub,
        history_sink,
    };
    let thread = thread::Builder::new()
        .name(format!("om-actor-{}-{:?}", handle.account_id, handle.mode))
        .spawn(move || run_account_thread(parts, mailbox, started_tx))
        .map_err(|e| format!("cannot start account thread: {e}"))?;
    let guard = AccountActorGuard {
        handle,
        thread: Some(thread),
    };
    let report = started_rx
        .recv()
        .map_err(|_| "account thread ended during startup".to_string())??;
    Ok((guard, report))
}
