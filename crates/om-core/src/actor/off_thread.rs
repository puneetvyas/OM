//! Where a command enters, and the slow work kept off the account's thread.
//!
//! Signing in and out, backups and device authentication can take seconds or wait for a person.
//! They run on a blocking worker, so Halt, Cancel, Flatten and reconciliation are never held up.
//! [`OffThread::claim`] is the only place that decides this. The ledger is still written only by
//! the account's thread, which records the result through an [`InternalAuditEvent`].

use super::mailbox::InternalAuditEvent;
use super::{AccountActorHandle, BackupServiceConfig};
use chrono::Utc;
use om_ipc::{exit_codes, IpcCommand, IpcResponse};
use om_storage::{
    create_encrypted_backup_from_paths_with_paper, verify_encrypted_backup, BackupSnapshotSource,
};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;

/// A command answered without the account's thread.
enum OffThread {
    SignIn {
        timeout_secs: u64,
    },
    SignOut,
    CreateBackup {
        service: BackupServiceConfig,
        out_path: String,
    },
    VerifyBackup {
        service: BackupServiceConfig,
        path: String,
    },
}

impl OffThread {
    /// The off-thread work for `command`, or `None` if the account's thread answers it.
    ///
    /// Without a backup service the ledger has no file to copy, so the thread that owns it has to
    /// make the backup.
    fn claim(command: &IpcCommand, backup: Option<&BackupServiceConfig>) -> Option<Self> {
        match command {
            IpcCommand::SessionLogin { timeout_secs, .. } => Some(Self::SignIn {
                timeout_secs: *timeout_secs,
            }),
            IpcCommand::SessionLogout { .. } => Some(Self::SignOut),
            IpcCommand::BackupCreate { out_path, .. } => backup.map(|service| Self::CreateBackup {
                service: service.clone(),
                out_path: out_path.clone(),
            }),
            IpcCommand::BackupVerify { path, .. } => backup.map(|service| Self::VerifyBackup {
                service: service.clone(),
                path: path.clone(),
            }),
            _ => None,
        }
    }
}

impl AccountActorHandle {
    /// Sends one command and waits for the answer.
    pub async fn execute(&self, request_id: String, command: IpcCommand) -> IpcResponse {
        match OffThread::claim(&command, self.backup_service.as_ref()) {
            Some(OffThread::SignIn { timeout_secs }) => {
                return self.sign_in(request_id, timeout_secs).await
            }
            Some(OffThread::SignOut) => return self.sign_out(request_id).await,
            Some(OffThread::CreateBackup { service, out_path }) => {
                return self.create_backup(request_id, service, out_path).await
            }
            Some(OffThread::VerifyBackup { service, path }) => {
                return self.verify_backup(request_id, service, path).await
            }
            None => {}
        }
        if let IpcCommand::RiskUnlock {
            confirm: true,
            note,
            ..
        } = &command
        {
            if let Err(refused) = self.authenticate_unlock(&request_id, note).await {
                return *refused;
            }
        }
        self.post_to_actor(request_id, command).await
    }

    /// Asks the operator to prove who they are. The account's thread unlocks only after this.
    async fn authenticate_unlock(
        &self,
        request_id: &str,
        note: &str,
    ) -> Result<(), Box<IpcResponse>> {
        let refuse = |exit_code, code: &str, message: String| {
            Err(Box::new(IpcResponse::err(
                request_id, exit_code, code, message, None,
            )))
        };
        if note.trim().is_empty() {
            return refuse(
                exit_codes::INVALID_INPUT,
                "UNLOCK_NOTE_REQUIRED",
                "unlocking trading requires a non-empty --note for the audit log".into(),
            );
        }
        let auth = Arc::clone(&self.device_authenticator);
        let reason = format!(
            "Unlock OM trading for {} ({:?})",
            self.account_id, self.mode
        );
        match tokio::task::spawn_blocking(move || auth.authenticate(&reason)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => refuse(exit_codes::BLOCKED, "DEVICE_AUTH_FAILED", message),
            Err(e) => refuse(
                exit_codes::INFRA_ERROR,
                "DEVICE_AUTH_ERROR",
                format!("device authentication worker failed: {e}"),
            ),
        }
    }

    async fn sign_in(&self, request_id: String, timeout_secs: u64) -> IpcResponse {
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

    async fn sign_out(&self, request_id: String) -> IpcResponse {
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

    async fn verify_backup(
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

    async fn create_backup(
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
            // Capture anchor -> VACUUM INTO -> Paper snapshot in strictly consistent order.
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
                // Record the audit row via private internal mailbox event (never public IPC).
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
}
