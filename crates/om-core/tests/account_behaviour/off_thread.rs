//! Slow work that must never hold up the account's thread: signing in and backups.

use super::support::{ledger, Rig, ACCOUNT, PAPER};
use chrono::{DateTime, Utc};
use om_broker::{BrokerError, SessionInfo};
use om_core::{BackupServiceConfig, SessionController, SessionLoginStart, SessionLogoutResult};
use om_domain::TradingMode;
use om_ipc::IpcCommand;
use om_storage::{FileAuditAnchor, Ledger, SecretString};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// Well above a healthy answer, well below the wait each test imposes on the slow work.
const PROMPT: Duration = Duration::from_secs(5);

/// A sign-in that does not return until the test lets it.
struct HeldSignIn {
    started: Mutex<mpsc::Sender<()>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl SessionController for HeldSignIn {
    fn start_login(
        &self,
        _: &str,
        _: TradingMode,
        _: Duration,
        _: DateTime<Utc>,
    ) -> Result<SessionLoginStart, BrokerError> {
        self.started.lock().unwrap().send(()).unwrap();
        let _ = self.release.lock().unwrap().recv();
        Err(BrokerError::Connectivity("released by the test".into()))
    }
    fn logout(
        &self,
        _: &str,
        _: TradingMode,
        _: DateTime<Utc>,
    ) -> Result<SessionLogoutResult, BrokerError> {
        Err(BrokerError::Connectivity("not used".into()))
    }
    fn session_info(
        &self,
        _: &str,
        _: TradingMode,
        _: DateTime<Utc>,
    ) -> Result<SessionInfo, BrokerError> {
        Err(BrokerError::Connectivity("not used".into()))
    }
}

/// Waits for the slow work to begin without blocking the test's own runtime.
async fn begun(started: mpsc::Receiver<()>) {
    tokio::task::spawn_blocking(move || started.recv_timeout(PROMPT))
        .await
        .unwrap()
        .expect("the slow work must start");
}

#[tokio::test]
async fn halt_answers_while_a_sign_in_is_held_up() {
    let (started_tx, started) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let controller = Arc::new(HeldSignIn {
        started: Mutex::new(started_tx),
        release: Mutex::new(release_rx),
    });
    let rig = Rig::start_with_actor_cfg(
        ledger(),
        |_| {},
        |cfg| cfg.session_controller = Some(controller),
        |_| {},
    );
    let account = rig.account.clone();
    let sign_in = tokio::spawn(async move {
        account
            .execute(
                "sign-in".into(),
                IpcCommand::SessionLogin {
                    account_id: ACCOUNT.into(),
                    mode: PAPER,
                    timeout_secs: 60,
                },
            )
            .await
    });
    begun(started).await;

    let halted = tokio::time::timeout(PROMPT, rig.halt()).await;
    assert!(!sign_in.is_finished(), "the sign-in must still be held");
    release.send(()).unwrap();

    assert!(halted.expect("Halt must not wait for a sign-in").ok);
    assert_eq!(
        sign_in.await.unwrap().error.unwrap().code,
        "SESSION_LOGIN_FAILED"
    );
}

#[tokio::test]
async fn halt_answers_while_a_backup_is_held_up() {
    let dir = std::env::temp_dir().join(format!("om-held-backup-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = SecretString::new("held-backup-test-key");
    let (db_path, anchor_path) = (dir.join("ledger.db"), dir.join("audit.anchor"));
    let mut saved = Ledger::open(
        &db_path,
        key.clone(),
        Box::new(FileAuditAnchor::new(&anchor_path)),
    )
    .unwrap();
    let account = ledger().get_account(ACCOUNT).unwrap().unwrap();
    saved.upsert_account(&account).unwrap();

    let (started_tx, started) = mpsc::channel();
    let (release, release_rx) = mpsc::channel::<()>();
    let gate = Mutex::new((started_tx, release_rx));
    let service = BackupServiceConfig {
        db_path,
        anchor_path: Some(anchor_path),
        protected_dir: None,
        audit_key: key,
        paper_snapshot_provider: Some(Arc::new(move |_| {
            let gate = gate.lock().unwrap();
            // The Halt writes to the ledger, so the backup may take its snapshot again.
            let _ = gate.0.send(());
            let _ = gate.1.recv();
            Ok(("paper.json".into(), b"{}".to_vec()))
        })),
    };
    let rig = Rig::start_with_actor_cfg(
        saved,
        |_| {},
        |cfg| cfg.backup_service = Some(service),
        |_| {},
    );
    let account = rig.account.clone();
    let out_path = dir.join("held.ombackup").display().to_string();
    let backup = tokio::spawn(async move {
        account
            .execute(
                "backup".into(),
                IpcCommand::BackupCreate {
                    account_id: ACCOUNT.into(),
                    mode: PAPER,
                    out_path,
                },
            )
            .await
    });
    begun(started).await;

    let halted = tokio::time::timeout(PROMPT, rig.halt()).await;
    assert!(!backup.is_finished(), "the backup must still be held");
    drop(release);

    assert!(halted.expect("Halt must not wait for a backup").ok);
    let backup = backup.await.unwrap();
    assert!(backup.ok, "the released backup must finish: {backup:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
