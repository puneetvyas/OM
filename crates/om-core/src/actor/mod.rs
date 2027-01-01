//! One dedicated thread per account and mode (`docs/EXECUTION-INVARIANTS.md`).
//!
//! | Module | Responsibility |
//! | --- | --- |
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
use om_storage::{
    create_encrypted_backup_from_paths_with_paper, verify_encrypted_backup, BackupSnapshotSource,
    Ledger, SecretString,
};
use runtime::{run_account_thread, AccountParts};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// Optional provider that captures a consistent Paper Engine snapshot `(filename, bytes)` for
/// bundling into an encrypted backup (`SEC-3`, `C1-16`, `X1-13`).
pub type PaperSnapshotProvider =
    Arc<dyn Fn(chrono::DateTime<Utc>) -> Result<(String, Vec<u8>), String> + Send + Sync>;

/// Off-actor backup worker configuration (`SEC-3`, `C1-10`, `X1-18`) so SQLite snapshotting,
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
    /// OAuth exchange completes (`C2-4`, `X2-6`). Unreachable from public IPC.
    pub fn record_session_logged_in(&self, user_id: Option<String>, session_state: String) {
        let _ = self
            .mailbox
            .post_internal(InternalAuditEvent::SessionLoggedIn {
                user_id,
                session_state,
            });
    }

    /// Sends one command and waits for the answer.
    ///
    /// Interactive and heavy I/O work — OAuth login/logout, OS device authentication for unlock,
    /// and encrypted backup creation/verification — executes on `spawn_blocking` off the account's
    /// thread so Halt, Cancel, Flatten, and reconciliation stay responsive at all times.
    pub async fn execute(&self, request_id: String, command: IpcCommand) -> IpcResponse {
        match &command {
            IpcCommand::SessionLogin { timeout_secs, .. } => {
                return self.execute_session_login(request_id, *timeout_secs).await;
            }
            IpcCommand::SessionLogout { .. } => {
                return self.execute_session_logout(request_id).await;
            }
            IpcCommand::RiskUnlock {
                confirm: true,
                note,
                ..
            } => {
                if note.trim().is_empty() {
                    return IpcResponse::err(
                        request_id,
                        exit_codes::INVALID_INPUT,
                        "UNLOCK_NOTE_REQUIRED",
                        "unlocking trading requires a non-empty --note for the audit log",
                        None,
                    );
                }
                let auth = Arc::clone(&self.device_authenticator);
                let reason = format!(
                    "Unlock OM trading for {} ({:?})",
                    self.account_id, self.mode
                );
                let auth_res =
                    tokio::task::spawn_blocking(move || auth.authenticate(&reason)).await;
                match auth_res {
                    Ok(Ok(())) => {}
                    Ok(Err(msg)) => {
                        return IpcResponse::err(
                            request_id,
                            exit_codes::BLOCKED,
                            "DEVICE_AUTH_FAILED",
                            msg,
                            None,
                        );
                    }
                    Err(e) => {
                        return IpcResponse::err(
                            request_id,
                            exit_codes::INFRA_ERROR,
                            "DEVICE_AUTH_ERROR",
                            format!("device authentication worker failed: {e}"),
                            None,
                        );
                    }
                }
            }
            IpcCommand::BackupVerify { path, .. } => {
                if let Some(svc) = self.backup_service.clone() {
                    return self
                        .execute_backup_verify_off_actor(request_id, svc, path.clone())
                        .await;
                }
            }
            IpcCommand::BackupCreate { out_path, .. } => {
                if let Some(svc) = self.backup_service.clone() {
                    return self
                        .execute_backup_create_off_actor(request_id, svc, out_path.clone())
                        .await;
                }
            }
            _ => {}
        }
        self.post_to_actor(request_id, command).await
    }

    async fn execute_session_login(&self, request_id: String, timeout_secs: u64) -> IpcResponse {
        let Some(ctl) = self.session_controller.clone() else {
            return IpcResponse::err(
                request_id,
                exit_codes::INVALID_INPUT,
                "LOGIN_NOT_CONFIGURED",
                "no broker session controller is configured for this account (store app credentials via `om-core --store-kite-credentials` and set OM_KITE_API_KEY)",
                None,
            );
        };
        let account_id = self.account_id.clone();
        let mode = self.mode;
        let timeout = Duration::from_secs(timeout_secs.clamp(5, 600));
        let res = tokio::task::spawn_blocking(move || {
            ctl.start_login(&account_id, mode, timeout, Utc::now())
        })
        .await;
        match res {
            Ok(Ok(started)) => IpcResponse::ok(request_id, serde_json::json!(started)),
            Ok(Err(e)) => IpcResponse::err(
                request_id,
                crate::exit_code::exit_code_for_broker_error(&e),
                "SESSION_LOGIN_FAILED",
                e.to_string(),
                None,
            ),
            Err(e) => IpcResponse::err(
                request_id,
                exit_codes::INFRA_ERROR,
                "SESSION_LOGIN_FAILED",
                format!("session login task failed: {e}"),
                None,
            ),
        }
    }

    async fn execute_session_logout(&self, request_id: String) -> IpcResponse {
        let Some(ctl) = self.session_controller.clone() else {
            return IpcResponse::err(
                request_id,
                exit_codes::INVALID_INPUT,
                "LOGOUT_NOT_AVAILABLE",
                "no broker session controller is configured for this account, so nothing was logged out",
                None,
            );
        };
        let account_id = self.account_id.clone();
        let mode = self.mode;
        let res =
            tokio::task::spawn_blocking(move || ctl.logout(&account_id, mode, Utc::now())).await;
        match res {
            Ok(Ok(result)) => {
                // Record a tiny fast internal audit event on the account actor.
                let _ = self
                    .mailbox
                    .post_internal(InternalAuditEvent::SessionLoggedOut);
                IpcResponse::ok(request_id, serde_json::json!(result))
            }
            Ok(Err(e)) => IpcResponse::err(
                request_id,
                crate::exit_code::exit_code_for_broker_error(&e),
                "SESSION_LOGOUT_FAILED",
                e.to_string(),
                None,
            ),
            Err(e) => IpcResponse::err(
                request_id,
                exit_codes::INFRA_ERROR,
                "SESSION_LOGOUT_FAILED",
                format!("session logout task failed: {e}"),
                None,
            ),
        }
    }

    async fn execute_backup_verify_off_actor(
        &self,
        request_id: String,
        svc: BackupServiceConfig,
        path: String,
    ) -> IpcResponse {
        let trimmed = path.trim().to_string();
        if trimmed.is_empty() {
            return IpcResponse::err(
                request_id,
                exit_codes::INVALID_INPUT,
                "INVALID_BACKUP_PATH",
                "backup path must not be empty",
                None,
            );
        }
        let res = tokio::task::spawn_blocking(move || {
            verify_encrypted_backup(Path::new(&trimmed), &svc.audit_key)
        })
        .await;
        match res {
            Ok(Ok(ver)) => IpcResponse::ok(request_id, serde_json::json!(ver)),
            Ok(Err(e)) => IpcResponse::err(
                request_id,
                exit_codes::INFRA_ERROR,
                "BACKUP_VERIFY_FAILED",
                format!("encrypted backup verification failed: {e}"),
                None,
            ),
            Err(e) => IpcResponse::err(
                request_id,
                exit_codes::INFRA_ERROR,
                "BACKUP_VERIFY_FAILED",
                format!("backup verify worker failed: {e}"),
                None,
            ),
        }
    }

    async fn execute_backup_create_off_actor(
        &self,
        request_id: String,
        svc: BackupServiceConfig,
        out_path: String,
    ) -> IpcResponse {
        let trimmed = out_path.trim().to_string();
        if trimmed.is_empty() {
            return IpcResponse::err(
                request_id,
                exit_codes::INVALID_INPUT,
                "INVALID_BACKUP_PATH",
                "backup output path must not be empty",
                None,
            );
        }
        let res = tokio::task::spawn_blocking(move || {
            let now = Utc::now();
            let source = BackupSnapshotSource {
                db_path: svc.db_path,
                anchor_path: svc.anchor_path,
                protected_dir: svc.protected_dir,
            };
            // Capture anchor -> VACUUM INTO -> Paper snapshot in strictly consistent order (`C2-2`, `X1-13`).
            let provider_closure = svc.paper_snapshot_provider.as_ref().map(|p| {
                let p = Arc::clone(p);
                move |ts: chrono::DateTime<Utc>| p(ts).map_err(om_storage::StorageError::Domain)
            });
            create_encrypted_backup_from_paths_with_paper(
                &source,
                &svc.audit_key,
                Path::new(&trimmed),
                now,
                provider_closure.as_ref().map(|f| {
                    f as &dyn Fn(
                        chrono::DateTime<Utc>,
                    )
                        -> Result<(String, Vec<u8>), om_storage::StorageError>
                }),
            )
        })
        .await;
        match res {
            Ok(Ok(mut summary)) => {
                // Record the audit row via private internal mailbox event (never public IPC, `C2-5`).
                let (tx, rx) = oneshot::channel();
                match self
                    .mailbox
                    .post_internal(InternalAuditEvent::BackupCreated {
                        path: summary.path.display().to_string(),
                        reply: tx,
                    }) {
                    Ok(()) => match rx.await {
                        Ok(Ok(wo)) => summary.write_outcome = wo,
                        Ok(Err(e)) => summary.write_outcome = format!("AuditFailed: {e}"),
                        Err(_) => summary.write_outcome = "AuditFailed: actor closed".into(),
                    },
                    Err(_) => summary.write_outcome = "AuditFailed: actor unavailable".into(),
                }
                IpcResponse::ok(request_id, serde_json::json!(summary))
            }
            Ok(Err(e)) => IpcResponse::err(
                request_id,
                exit_codes::INFRA_ERROR,
                "BACKUP_FAILED",
                format!("encrypted backup failed: {e}"),
                None,
            ),
            Err(e) => IpcResponse::err(
                request_id,
                exit_codes::INFRA_ERROR,
                "BACKUP_FAILED",
                format!("backup worker failed: {e}"),
                None,
            ),
        }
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
