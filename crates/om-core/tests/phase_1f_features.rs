//! Phase 1F core feature tests:
//! - Safe prior-day absent order handling + explicit operator resolution (`INT-4`)
//! - Durable IST-date-scoped accepted position differences across restarts & pruning (Migration 005)
//! - Durable idle & manual trading lock with OS device-auth gate & queue withdrawal (`SEC-2`)
//! - Off-actor encrypted ledger backup with Paper bundle, no-clobber & home lock (`SEC-3`)
//! - Non-blocking OAuth login/logout, unified Keychain status & live-feed supervisor (`ACC-1`, `ADR-15`)
//! - Daily instrument diff & quarantined duplicate surfacing in `doctor` (`MKT-1`, `ACC-3`)

#[allow(dead_code)]
mod support;

use chrono::{DateTime, Duration, Utc};
use om_broker::{
    BrokerAdapter, HttpRequest, HttpResponse, HttpTransport, InstrumentMasterDiff,
    KiteSessionManager, PositionEntry,
};
use om_core::{
    spawn_account_actor, supervise_feed, AccountActorConfig, BackupServiceConfig,
    DeviceAuthenticator, ExclusiveFileLock, KiteOAuthSessionController, LiveFeedAuth, MarketHub,
    PaperSnapshotProvider, SessionController, WallClock,
};
use om_domain::{
    Exchange, InstrumentDiff, Money, OmConfig, Order, OrderEvent, OrderRole, OrderSource,
    OrderType, Product, Side, Validity,
};
use om_ipc::{exit_codes, IpcCommand};
use om_risk::{PaperBrokerAdapter, PaperEngineConfig};
use om_storage::{AccountRecord, FileAuditAnchor, InMemorySecretStore, Ledger, SecretString};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant};
use support::{instrument, ledger, open_test_calendar, price, tick, Rig, ACCOUNT, INFY, PAPER};
use tokio::sync::watch;
use uuid::Uuid;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("om-1f-{tag}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct ToggleAuthenticator(Arc<AtomicBool>);
impl DeviceAuthenticator for ToggleAuthenticator {
    fn authenticate(&self, _reason: &str) -> Result<(), String> {
        if self.0.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err("operator cancelled OS device authentication".into())
        }
    }
}

fn save_open_order(
    ledger: &mut Ledger,
    broker_order_id: &str,
    validity: Validity,
    created_utc: DateTime<Utc>,
    filled: u64,
    make_unknown: bool,
) -> Order {
    let mut order = Order::new_draft(
        ACCOUNT,
        PAPER,
        OrderSource::Cli,
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        INFY,
        Side::Buy,
        Product::MIS,
        OrderType::Limit,
        validity,
        10,
        Some(price("1500.00")),
        None,
        None,
        None,
        None,
        created_utc,
    )
    .unwrap();
    ledger
        .save_order_transition(&mut order, None, "Draft", "{}", created_utc)
        .unwrap();
    let from = Some(order.state);
    order
        .apply(OrderEvent::BeginRiskCheck, created_utc)
        .unwrap();
    ledger
        .save_order_transition(&mut order, from, "RiskCheck", "{}", created_utc)
        .unwrap();
    let from = Some(order.state);
    order
        .apply(OrderEvent::RiskPassedAndDequeued, created_utc)
        .unwrap();
    ledger
        .save_order_transition(&mut order, from, "Submitting", "{}", created_utc)
        .unwrap();

    if make_unknown {
        let from = Some(order.state);
        order
            .apply(OrderEvent::SubmissionAmbiguous, created_utc)
            .unwrap();
        ledger
            .save_order_transition(&mut order, from, "Unknown", "{}", created_utc)
            .unwrap();
        return order;
    }

    let from = Some(order.state);
    order
        .apply(
            OrderEvent::BrokerAcknowledged {
                broker_order_id: broker_order_id.into(),
                sub_status: Some("OPEN".into()),
            },
            created_utc,
        )
        .unwrap();
    ledger
        .save_order_transition(&mut order, from, "Ack", "{}", created_utc)
        .unwrap();

    if filled > 0 {
        let from = Some(order.state);
        order
            .apply(
                OrderEvent::TradeFill {
                    broker_order_id: broker_order_id.into(),
                    cumulative_filled: filled,
                },
                created_utc,
            )
            .unwrap();
        ledger
            .save_order_transition(&mut order, from, "PartialFill", "{}", created_utc)
            .unwrap();
    }
    order
}

#[tokio::test]
async fn prior_day_absent_orders_are_flagged_unverified_and_resolved_explicitly_by_operator() {
    let mut led = ledger();
    let now = Utc::now();
    let yesterday = now - Duration::days(2);

    let old_unfilled = save_open_order(&mut led, "OLD-1", Validity::Day, yesterday, 0, false);
    let old_partial = save_open_order(&mut led, "OLD-2", Validity::Day, yesterday, 4, false);
    let same_day = save_open_order(&mut led, "TODAY-1", Validity::Day, now, 0, false);
    let old_unknown = save_open_order(&mut led, "UNK-1", Validity::Day, yesterday, 0, true);

    let rig = Rig::start_with(led, |_| {});
    let report = rig.reconcile().await;

    let show = |id: Uuid| {
        let acct = rig.account.clone();
        async move {
            acct.execute(
                "show".into(),
                IpcCommand::OrderShow {
                    account_id: ACCOUNT.into(),
                    mode: PAPER,
                    internal_id: id,
                },
            )
            .await
            .data
            .unwrap()["order"]
                .clone()
        }
    };

    // Absent prior-day orders MUST NOT be silently guessed NotFilled/PartiallyCancelled.
    assert_eq!(
        show(old_unfilled.internal_id).await["state"],
        "Acknowledged"
    );
    assert_eq!(
        show(old_partial.internal_id).await["state"],
        "PartiallyFilled"
    );
    assert_eq!(show(same_day.internal_id).await["state"], "Acknowledged");
    assert_ne!(show(old_unknown.internal_id).await["state"], "NotFilled");

    // Both prior-day absent orders are flagged in `unverified_prior_day_orders` and hold INFY.
    let unverified: Vec<String> = report["unverified_prior_day_orders"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();
    assert!(unverified.contains(&old_unfilled.internal_id.to_string()));
    assert!(unverified.contains(&old_partial.internal_id.to_string()));
    assert!(!unverified.contains(&same_day.internal_id.to_string()));
    assert!(!rig.risk_status().await["held_unknown_symbols"]
        .as_array()
        .unwrap()
        .is_empty());

    // Resolving a same-day order or supplying filled < already_filled is rejected.
    let bad_today = rig
        .send(IpcCommand::OrderResolvePriorDay {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id: same_day.internal_id,
            final_filled_qty: 0,
            confirm: true,
            note: "should fail".into(),
        })
        .await;
    assert!(!bad_today.ok);
    assert_eq!(bad_today.exit_code, exit_codes::INVALID_INPUT);

    let bad_less = rig
        .send(IpcCommand::OrderResolvePriorDay {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id: old_partial.internal_id,
            final_filled_qty: 2,
            confirm: true,
            note: "cannot erase filled 4".into(),
        })
        .await;
    assert!(!bad_less.ok);
    assert_eq!(bad_less.exit_code, exit_codes::INVALID_INPUT);

    // Explicit operator resolution settles old_unfilled -> NotFilled (0 filled) and
    // old_partial -> PartiallyCancelled (6 filled, verified on Zerodha contract note).
    let prev = rig
        .send(IpcCommand::OrderResolvePriorDay {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id: old_unfilled.internal_id,
            final_filled_qty: 0,
            confirm: false,
            note: "checked Zerodha orderbook: expired unfilled".into(),
        })
        .await;
    assert!(prev.ok);
    assert_eq!(prev.data.unwrap()["preview"], true);
    assert_eq!(
        show(old_unfilled.internal_id).await["state"],
        "Acknowledged"
    );

    let res1 = rig
        .send(IpcCommand::OrderResolvePriorDay {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id: old_unfilled.internal_id,
            final_filled_qty: 0,
            confirm: true,
            note: "checked Zerodha orderbook: expired unfilled".into(),
        })
        .await;
    assert!(res1.ok, "resolve 1 failed: {res1:?}");
    assert_eq!(show(old_unfilled.internal_id).await["state"], "NotFilled");

    let res2 = rig
        .send(IpcCommand::OrderResolvePriorDay {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            internal_id: old_partial.internal_id,
            final_filled_qty: 6,
            confirm: true,
            note: "contract note confirmed 6/10 filled".into(),
        })
        .await;
    assert!(res2.ok, "resolve 2 failed: {res2:?}");
    let settled = show(old_partial.internal_id).await;
    assert_eq!(settled["state"], "PartiallyCancelled");
    assert_eq!(settled["filled_quantity"], 6);
}

#[tokio::test]
async fn accepted_position_differences_persist_prune_on_resolve_and_expire_next_ist_day() {
    let dir = temp_dir("accepted-diffs");
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let key = SecretString::new("durable-diff-test-hmac-key");
    let clock_val = Arc::new(Mutex::new(Utc::now()));
    let clock: WallClock = {
        let cv = Arc::clone(&clock_val);
        Arc::new(move || *cv.lock().unwrap())
    };

    let open_db = || {
        let mut led = Ledger::open(
            &db_path,
            key.clone(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        if led.get_account(ACCOUNT).unwrap().is_none() {
            led.upsert_account(&AccountRecord {
                account_id: ACCOUNT.into(),
                label: "Restart test".into(),
                color_hex: "#2563EB".into(),
                mode_default: PAPER,
                bod_capital: Money::from_str_exact("1000000.00").unwrap(),
                is_halted: false,
                halt_reason: None,
                updated_utc: *clock_val.lock().unwrap(),
            })
            .unwrap();
        }
        led
    };

    let make_pos = |qty: i64| PositionEntry {
        exchange: Exchange::NSE,
        tradingsymbol: "INFY".into(),
        instrument_token: INFY,
        product: Product::MIS,
        quantity: qty,
        overnight_quantity: 0,
        average_price: price("1500.00"),
        last_price: price("1500.00"),
        realised_pnl: Money::ZERO,
        unrealised_pnl: Money::ZERO,
        total_pnl: Money::ZERO,
    };

    // Run 1: external +5 halts; atomic resume accepts +5 for today's IST date.
    {
        let c = Arc::clone(&clock);
        let rig = Rig::start_with_actor_cfg(open_db(), |_| {}, |a| a.wall_clock = Some(c), |_| {});
        *rig.broker.positions.lock().unwrap() = Some(vec![make_pos(5)]);
        rig.reconcile().await;
        assert_eq!(rig.risk_status().await["is_halted"], true);
        let resumed = rig
            .send(IpcCommand::RiskResume {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                confirm: true,
                note: "known external trade of 5".into(),
            })
            .await;
        assert!(resumed.ok, "resume failed: {resumed:?}");
        assert_eq!(rig.risk_status().await["is_halted"], false);
    }

    // Run 2 (same IST day restart): +5 does NOT halt. Then it resolves (qty=0) -> pruned in DB!
    {
        let c = Arc::clone(&clock);
        let rig = Rig::start_with_actor_cfg(
            open_db(),
            |_| {},
            |a| a.wall_clock = Some(c),
            |b| *b.positions.lock().unwrap() = Some(vec![make_pos(5)]),
        );
        assert_eq!(rig.risk_status().await["is_halted"], false);

        *rig.broker.positions.lock().unwrap() = Some(Vec::new());
        rig.reconcile().await;
        assert_eq!(rig.risk_status().await["is_halted"], false);
    }

    // Run 3 (same IST day restart AFTER resolution): re-introducing +5 MUST halt because pruning
    // was persisted immediately!
    {
        let c = Arc::clone(&clock);
        let rig = Rig::start_with_actor_cfg(
            open_db(),
            |_| {},
            |a| a.wall_clock = Some(c),
            |b| *b.positions.lock().unwrap() = Some(vec![make_pos(5)]),
        );
        assert_eq!(
            rig.risk_status().await["is_halted"],
            true,
            "re-introduced diff after pruning must halt even across restart"
        );
        // Re-run reconciliation after clearing cold-boot halt so `position_mismatches` records +5,
        // then accept +5 again on Day 1 and test continuous-run IST rollover to Day 2 WITHOUT restart (`X1-3`)!
        assert!(
            rig.send(IpcCommand::RiskResume {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                confirm: true,
                note: "clear cold boot".into(),
            })
            .await
            .ok
        );
        rig.reconcile().await;
        assert_eq!(rig.risk_status().await["is_halted"], true);
        assert!(
            rig.send(IpcCommand::RiskResume {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                confirm: true,
                note: "re-accepted +5 on day 1".into(),
            })
            .await
            .ok
        );
        assert_eq!(rig.risk_status().await["is_halted"], false);

        // Continuous-run rollover (NO restart!): advance wall clock to Day 2 and reconcile -> MUST halt!
        *clock_val.lock().unwrap() += Duration::days(1);
        rig.reconcile().await;
        assert_eq!(
            rig.risk_status().await["is_halted"],
            true,
            "continuous-run IST date rollover must expire accepted difference without restart"
        );
    }

    // Run 4 (NEXT IST day after restart): Day 1's accepted diff MUST NOT carry over into Day 2!
    {
        let c = Arc::clone(&clock);
        let rig = Rig::start_with_actor_cfg(
            open_db(),
            |_| {},
            |a| a.wall_clock = Some(c),
            |b| *b.positions.lock().unwrap() = Some(vec![make_pos(5)]),
        );
        assert_eq!(
            rig.risk_status().await["is_halted"],
            true,
            "prior IST day accepted difference must expire on the next trading day"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn trading_lock_requires_device_auth_survives_restart_and_withdraws_queued_entries() {
    let dir = temp_dir("sec2-lock");
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let key = SecretString::new("sec2-lock-hmac-key");
    let allow_auth = Arc::new(AtomicBool::new(false));

    let open_db = || {
        let mut led = Ledger::open(
            &db_path,
            key.clone(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        if led.get_account(ACCOUNT).unwrap().is_none() {
            led.upsert_account(&AccountRecord {
                account_id: ACCOUNT.into(),
                label: "SEC-2".into(),
                color_hex: "#2563EB".into(),
                mode_default: PAPER,
                bod_capital: Money::from_str_exact("1000000.00").unwrap(),
                is_halted: false,
                halt_reason: None,
                updated_utc: Utc::now(),
            })
            .unwrap();
        }
        led
    };

    // Run 1: exhaust rate limit of 1/s so a 2nd entry is queued, then lock -> queued entry MUST
    // be withdrawn immediately and never sent!
    let queued_id: Uuid;
    {
        let auth = Arc::new(ToggleAuthenticator(Arc::clone(&allow_auth)));
        let rig = Rig::start_with_actor_cfg(
            open_db(),
            |c| {
                c.risk.internal_max_orders_per_sec = 1;
                c.operations.idle_lock_timeout_secs = 600;
            },
            |a| a.device_authenticator = auth,
            |_| {},
        );

        let first = rig
            .place(|p| {
                p.price = Some(price("1400.00"));
                p.request_id = Some("lock-q-1".into());
            })
            .await;
        assert!(first.ok);
        let second = rig
            .place(|p| {
                p.price = Some(price("1401.00"));
                p.request_id = Some("lock-q-2".into());
            })
            .await;
        assert!(second.ok);
        let d2 = second.data.unwrap();
        assert_eq!(d2["status"], "queued", "second order should wait in queue");
        queued_id = d2["internal_id"].as_str().unwrap().parse().unwrap();

        let locked = rig
            .send(IpcCommand::RiskLock {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                note: Some("stepping away".into()),
            })
            .await;
        assert!(locked.ok, "lock failed: {locked:?}");
        assert!(
            locked.data.unwrap()["withdrawn_queued_orders"]
                .as_u64()
                .unwrap_or(0)
                >= 1
        );

        // Wait past rate window: the withdrawn order MUST stay Blocked and never reach broker.
        tokio::time::sleep(StdDuration::from_millis(1150)).await;
        let show = rig
            .send(IpcCommand::OrderShow {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                internal_id: queued_id,
            })
            .await;
        assert_eq!(show.data.unwrap()["order"]["state"], "Blocked");
        assert_eq!(rig.broker.paper.fetch_orders().unwrap().items.len(), 1);
    }

    // Run 2 (restart on same SQLite ledger): lock MUST still be active!
    {
        let auth = Arc::new(ToggleAuthenticator(Arc::clone(&allow_auth)));
        let rig =
            Rig::start_with_actor_cfg(open_db(), |_| {}, |a| a.device_authenticator = auth, |_| {});
        assert_eq!(
            rig.risk_status().await["is_locked"],
            true,
            "trading lock must survive daemon restart"
        );

        // Unlock while OS device auth denies -> stays locked (`DEVICE_AUTH_FAILED`)!
        let denied = rig
            .send(IpcCommand::RiskUnlock {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                confirm: true,
                note: "should fail without OS auth".into(),
            })
            .await;
        assert!(!denied.ok);
        assert_eq!(denied.exit_code, exit_codes::BLOCKED);
        assert_eq!(denied.error.unwrap().code, "DEVICE_AUTH_FAILED");
        assert_eq!(rig.risk_status().await["is_locked"], true);

        // Grant OS device auth -> unlock succeeds and persists!
        allow_auth.store(true, Ordering::SeqCst);
        let unlocked = rig
            .send(IpcCommand::RiskUnlock {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                confirm: true,
                note: "back at desk with OS auth".into(),
            })
            .await;
        assert!(unlocked.ok, "unlock failed: {unlocked:?}");
        assert_eq!(rig.risk_status().await["is_locked"], false);
    }

    // Run 3 (restart after unlock): stays unlocked.
    {
        let auth = Arc::new(ToggleAuthenticator(Arc::clone(&allow_auth)));
        let rig =
            Rig::start_with_actor_cfg(open_db(), |_| {}, |a| a.device_authenticator = auth, |_| {});
        assert_eq!(rig.risk_status().await["is_locked"], false);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn encrypted_backup_runs_off_actor_enforces_no_clobber_and_home_lock() {
    let home = temp_dir("ipc-backup-home");
    let out_dir = temp_dir("ipc-backup-out");
    let key = SecretString::new("ipc-backup-test-hmac-key");
    let db_path = home.join("ledger.db");
    let anchor_path = home.join("audit.anchor");

    let mut led = Ledger::open(
        &db_path,
        key.clone(),
        Box::new(FileAuditAnchor::new(&anchor_path)),
    )
    .unwrap();
    led.upsert_account(&AccountRecord {
        account_id: ACCOUNT.into(),
        label: "Backup IPC".into(),
        color_hex: "#2563EB".into(),
        mode_default: PAPER,
        bod_capital: Money::from_str_exact("1000000.00").unwrap(),
        is_halted: false,
        halt_reason: None,
        updated_utc: Utc::now(),
    })
    .unwrap();

    let paper_provider: PaperSnapshotProvider =
        Arc::new(|_| Ok(("paper-ACC-R2.json".into(), br#"{"paper":"ok"}"#.to_vec())));
    let svc = BackupServiceConfig {
        db_path: db_path.clone(),
        anchor_path: Some(anchor_path.clone()),
        protected_dir: Some(home.clone()),
        audit_key: key.clone(),
        paper_snapshot_provider: Some(paper_provider),
    };
    let home_clone = home.clone();
    let rig = Rig::start_with_actor_cfg(
        led,
        |_| {},
        |a| {
            a.backup_service = Some(svc);
            a.protected_home_dir = Some(home_clone);
        },
        |_| {},
    );

    let backup_path = out_dir.join("daily.ombackup");
    // Fire concurrent order placement while off-actor backup runs (`C2-2`, `X1-13`, `X2-3`):
    // anchor is read before VACUUM INTO and Paper snapshot after, so backup verifies cleanly!
    let (created, placed) = tokio::join!(
        rig.send(IpcCommand::BackupCreate {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            out_path: backup_path.display().to_string(),
        }),
        rig.place(|p| {
            p.price = Some(price("1400.00"));
            p.request_id = Some("concurrent-backup-order".into());
        })
    );
    assert!(placed.ok, "concurrent order failed: {placed:?}");
    assert!(created.ok, "backup create failed: {created:?}");
    let cdata = created.data.unwrap();
    assert_eq!(cdata["has_paper_snapshot"], true);
    assert!(
        !cdata["write_outcome"]
            .as_str()
            .unwrap_or("")
            .starts_with("AuditFailed"),
        "backup audit write must succeed: {cdata}"
    );

    // No-clobber: creating at the same path again MUST fail.
    let clobber = rig
        .send(IpcCommand::BackupCreate {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            out_path: backup_path.display().to_string(),
        })
        .await;
    assert!(!clobber.ok, "backup must refuse overwriting existing file");

    // Protected directory: writing inside OM home dir MUST fail.
    let inside_home = rig
        .send(IpcCommand::BackupCreate {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            out_path: home.join("ledger.db").display().to_string(),
        })
        .await;
    assert!(!inside_home.ok, "backup must refuse protected home dir");

    // Relative path MUST fail at daemon boundary.
    let rel = rig
        .send(IpcCommand::BackupCreate {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            out_path: "relative.ombackup".into(),
        })
        .await;
    assert!(!rel.ok, "backup must refuse relative path");

    // Verify succeeds and reports both SQLite integrity + Paper snapshot.
    let verified = rig
        .send(IpcCommand::BackupVerify {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            path: backup_path.display().to_string(),
        })
        .await;
    assert!(verified.ok, "backup verify failed: {verified:?}");
    let vdata = verified.data.unwrap();
    assert_eq!(vdata["has_anchor"], true);
    assert_eq!(vdata["has_paper_snapshot"], true);
    assert_eq!(vdata["sqlite_integrity_ok"], true);

    // Home lock prevents concurrent restore while daemon holds the lock.
    let _lock = ExclusiveFileLock::acquire_om_home(&home).unwrap();
    assert!(
        ExclusiveFileLock::acquire_om_home(&home).is_err(),
        "second home lock acquisition (as in offline restore) must be refused while daemon holds lock"
    );

    // Flip a byte -> verify fails closed.
    let mut bytes = std::fs::read(&backup_path).unwrap();
    let idx = bytes.len() - 1;
    bytes[idx] ^= 0xFF;
    std::fs::write(&backup_path, bytes).unwrap();
    let bad = rig
        .send(IpcCommand::BackupVerify {
            account_id: ACCOUNT.into(),
            mode: PAPER,
            path: backup_path.display().to_string(),
        })
        .await;
    assert!(!bad.ok);
    assert_eq!(bad.exit_code, exit_codes::INFRA_ERROR);

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&out_dir);
}

#[tokio::test]
async fn oauth_login_is_non_blocking_updates_status_supervises_feed_and_surfaces_instrument_diff() {
    struct MockTokenTransport;
    impl HttpTransport for MockTokenTransport {
        fn execute(
            &self,
            _req: &HttpRequest,
        ) -> Result<HttpResponse, om_broker::HttpTransportError> {
            Ok(HttpResponse {
                status: 200,
                body: serde_json::json!({
                    "status": "success",
                    "data": {
                        "user_id": "AB1234",
                        "access_token": "tok-super-secret-xyz"
                    }
                })
                .to_string()
                .into_bytes(),
            })
        }
    }

    let store = Arc::new(InMemorySecretStore::default());
    let mgr = KiteSessionManager::new(ACCOUNT, PAPER, "06:00", store.as_ref()).unwrap();
    mgr.store_app_credentials(
        &SecretString::new("kite-api-key-test"),
        &SecretString::new("kite-api-secret-test"),
    )
    .unwrap();

    let (feed_tx, feed_rx) = watch::channel::<Option<LiveFeedAuth>>(None);
    let (shut_tx, shut_rx) = watch::channel(false);
    let feed_starts = Arc::new(AtomicUsize::new(0));
    let feed_active = Arc::new(AtomicBool::new(false));
    let fs_c = Arc::clone(&feed_starts);
    let fa_c = Arc::clone(&feed_active);
    let supervisor = tokio::spawn(supervise_feed(feed_rx, shut_rx, move |_auth, mut stop| {
        fs_c.fetch_add(1, Ordering::SeqCst);
        fa_c.store(true, Ordering::SeqCst);
        let fa_done = Arc::clone(&fa_c);
        tokio::spawn(async move {
            let _ = stop.wait_for(|v| *v).await;
            fa_done.store(false, Ordering::SeqCst);
        })
    }));

    // Wire login audit hook (just like production `main.rs`, `C2-4`, `X2-6`).
    let audit_actor: Arc<std::sync::OnceLock<om_core::AccountActorHandle>> =
        Arc::new(std::sync::OnceLock::new());
    let audit_actor_hook = Arc::clone(&audit_actor);
    let ctl = Arc::new(
        KiteOAuthSessionController::new(
            Arc::clone(&store) as Arc<dyn om_storage::SecretStore>,
            Arc::new(MockTokenTransport),
        )
        .with_callback_port(0)
        .with_expected_user_id("AB1234")
        .with_feed_auth_channel(feed_tx)
        .with_audit_hook(Arc::new(move |_acct, _mode, res| {
            if let Ok(info) = res {
                if let Some(h) = audit_actor_hook.get() {
                    h.record_session_logged_in(info.user_id.clone(), format!("{:?}", info.state));
                }
            }
        })),
    );

    let now = Utc::now();
    let calendar = open_test_calendar(now);
    let hub = Arc::new(MarketHub::new(5, calendar.clone(), None));
    let diff = InstrumentMasterDiff {
        previous_count: 1,
        current_count: 2,
        added_tokens: vec![999999],
        removed_tokens: Vec::new(),
        changed: vec![InstrumentDiff {
            instrument_token: INFY,
            tradingsymbol: "INFY".into(),
            lot_size_changed: Some((1, 2)),
            tick_size_changed: None,
            expiry_changed: None,
        }],
    };
    let ist = chrono::FixedOffset::east_opt(5 * 3600 + 30 * 60).unwrap();
    hub.load_instruments_with_report(
        vec![instrument(Exchange::NSE, "INFY", INFY)],
        Some(now.with_timezone(&ist).date_naive()),
        Some(diff),
        vec![888888],
    );
    hub.ingest_tick(tick(INFY, "1500.00", now), Instant::now());

    let paper = Arc::new(PaperBrokerAdapter::with_calendar(
        PaperEngineConfig::with_capital(ACCOUNT, Money::from_str_exact("1000000.00").unwrap()),
        calendar.clone(),
        now,
    ));
    let cfg = OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap();
    let (guard, _) = spawn_account_actor(
        AccountActorConfig {
            calendar,
            session_controller: Some(Arc::clone(&ctl) as Arc<dyn SessionController>),
            ..AccountActorConfig::paper_default(ACCOUNT, cfg)
        },
        ledger(),
        paper as Arc<dyn BrokerAdapter>,
        Arc::clone(&hub),
        None,
    )
    .unwrap();
    let acct = guard.handle();
    let _ = audit_actor.set(acct.clone());

    // 1) `SessionLogin` returns IMMEDIATELY (`status == "pending"`) without blocking actor!
    let t0 = Instant::now();
    let login = acct
        .execute(
            "login".into(),
            IpcCommand::SessionLogin {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                timeout_secs: 30,
            },
        )
        .await;
    assert!(login.ok, "login failed: {login:?}");
    assert!(
        t0.elapsed() < StdDuration::from_secs(2),
        "SessionLogin must return immediately, took {:?}",
        t0.elapsed()
    );
    let login_json = serde_json::to_string(&login).unwrap();
    assert!(!login_json.contains("tok-super-secret-xyz"));
    let login_data = login.data.unwrap();
    assert_eq!(login_data["status"], "pending");
    let login_url = login_data["login_url"].as_str().unwrap();
    let callback_url = login_data["callback_url"].as_str().unwrap();

    // 2) While OAuth browser callback is STILL pending, `RiskHalt` completes immediately!
    let halt_t0 = Instant::now();
    let halt = acct
        .execute(
            "halt".into(),
            IpcCommand::RiskHalt {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                note: Some("halt during pending oauth".into()),
            },
        )
        .await;
    assert!(halt.ok);
    assert!(
        halt_t0.elapsed() < StdDuration::from_millis(500),
        "Halt must never block on pending OAuth login"
    );

    // 3) Complete the real loopback redirect with the CSRF `state` token -> session becomes
    // SignedIn in unified Keychain bundle AND live feed supervisor starts immediately!
    let state = login_url
        .split("state%3D")
        .nth(1)
        .or_else(|| login_url.split("state=").nth(1))
        .unwrap_or_else(|| panic!("state nonce missing from login_url: {login_url}"))
        .split('&')
        .next()
        .unwrap();
    let addr = callback_url
        .strip_prefix("http://")
        .unwrap()
        .strip_suffix("/callback")
        .unwrap();
    let mut stream = TcpStream::connect(addr).unwrap();
    write!(
        stream,
        "GET /callback?request_token=req-123&status=success&state={state} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut http_reply = String::new();
    let _ = stream.read_to_string(&mut http_reply);
    assert!(http_reply.contains("200 OK"), "{http_reply}");

    // Wait briefly for background token exchange & feed supervisor startup.
    let mut signed_in = false;
    for _ in 0..30 {
        let st = acct
            .execute(
                "st".into(),
                IpcCommand::SessionStatus {
                    account_id: ACCOUNT.into(),
                    mode: PAPER,
                },
            )
            .await;
        // Paper mode keeps `session` = Paper adapter (`C2-8`), and surfaces Kite OAuth in `kite_session`!
        if st
            .data
            .as_ref()
            .and_then(|d| d["kite_session"]["state"].as_str())
            == Some("SignedIn")
            && feed_active.load(Ordering::SeqCst)
        {
            signed_in = true;
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(50)).await;
    }
    assert!(
        signed_in,
        "kite_session should become SignedIn and live feed should start after OAuth callback"
    );
    assert_eq!(feed_starts.load(Ordering::SeqCst), 1);

    // 4) `SessionLogout` clears Keychain, updates `kite_session` to Unauthenticated, and stops feed!
    let logout = acct
        .execute(
            "logout".into(),
            IpcCommand::SessionLogout {
                account_id: ACCOUNT.into(),
                mode: PAPER,
            },
        )
        .await;
    assert!(logout.ok, "logout failed: {logout:?}");
    let st_after = acct
        .execute(
            "st2".into(),
            IpcCommand::SessionStatus {
                account_id: ACCOUNT.into(),
                mode: PAPER,
            },
        )
        .await;
    assert_eq!(
        st_after.data.unwrap()["kite_session"]["state"],
        "Unauthenticated"
    );
    for _ in 0..20 {
        if !feed_active.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(25)).await;
    }
    assert!(
        !feed_active.load(Ordering::SeqCst),
        "live feed driver must stop on logout"
    );

    // 4b) Logout invalidates an in-flight OAuth login BEFORE callback (`X2-2`): a late callback
    //     cannot persist a token or restart the live feed!
    let login2 = acct
        .execute(
            "login2".into(),
            IpcCommand::SessionLogin {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                timeout_secs: 30,
            },
        )
        .await;
    assert!(login2.ok);
    let d2 = login2.data.unwrap();
    let url2 = d2["login_url"].as_str().unwrap().to_string();
    let cb2 = d2["callback_url"].as_str().unwrap().to_string();
    let logout2 = acct
        .execute(
            "logout2".into(),
            IpcCommand::SessionLogout {
                account_id: ACCOUNT.into(),
                mode: PAPER,
            },
        )
        .await;
    assert!(logout2.ok);
    let st2 = url2
        .split("state%3D")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    let addr2 = cb2
        .strip_prefix("http://")
        .unwrap()
        .strip_suffix("/callback")
        .unwrap();
    if let Ok(mut s) = TcpStream::connect(addr2) {
        let _ = write!(
            s,
            "GET /callback?request_token=req-late&status=success&state={st2} HTTP/1.1\r\nHost: {addr2}\r\nConnection: close\r\n\r\n"
        );
        let mut buf = String::new();
        let _ = s.read_to_string(&mut buf);
    }
    tokio::time::sleep(StdDuration::from_millis(150)).await;
    let st_late = acct
        .execute(
            "st-late".into(),
            IpcCommand::SessionStatus {
                account_id: ACCOUNT.into(),
                mode: PAPER,
            },
        )
        .await;
    assert_eq!(
        st_late.data.unwrap()["kite_session"]["state"],
        "Unauthenticated",
        "late OAuth callback after logout must NOT sign back in"
    );
    assert!(
        !feed_active.load(Ordering::SeqCst),
        "late OAuth callback after logout must NOT restart live feed"
    );

    // 5) `doctor` surfaces daily instrument diff & quarantined duplicate token in premarket checks
    //    AND `audit_chain` includes the audited login/logout events!
    let doc = acct
        .execute(
            "doc".into(),
            IpcCommand::Doctor {
                account_id: ACCOUNT.into(),
                mode: PAPER,
            },
        )
        .await;
    assert!(doc.ok);
    let doc_data = doc.data.unwrap();
    assert_eq!(doc_data["audit_chain"]["ok"], true);
    assert!(
        doc_data["audit_chain"]["entries_checked"]
            .as_u64()
            .unwrap_or(0)
            >= 2,
        "expected SESSION_LOGGED_IN and SESSION_LOGGED_OUT audit entries"
    );
    let doc_text = serde_json::to_string(&doc_data["premarket"]).unwrap();
    assert!(
        doc_text.contains("888888")
            || doc_text.contains("duplicate")
            || doc_text.contains("changed")
    );

    let _ = shut_tx.send(true);
    let _ = supervisor.await;
    guard.shutdown();
}

#[tokio::test]
async fn resolve_eod_refuses_broker_listed_or_unsupported_order_and_recovery_enforces_persisted_lock(
) {
    let dir = temp_dir("eod-and-lock-recovery");
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let key = SecretString::new("eod-lock-recovery-hmac-key");
    let now = Utc::now();
    let yesterday = now - Duration::days(2);

    // 1) Seed a prior-day Day order whose broker ID is absent at startup (so flagged unverified),
    //    then inject an unsupported broker order row -> resolve-eod MUST refuse (`C3-3`, `X2-1`)!
    {
        let mut led = ledger();
        let flagged_prior = save_open_order(
            &mut led,
            "UNSUP-PRIOR-1",
            Validity::Day,
            yesterday,
            0,
            false,
        );
        let rig = Rig::start_with(led, |_| {});
        let rep = rig.reconcile().await;
        assert!(rep["unverified_prior_day_orders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(&flagged_prior.internal_id.to_string())));

        // Now broker returns an unsupported row -> absence can no longer be proven!
        rig.broker
            .extra_unsupported_orders
            .lock()
            .unwrap()
            .push(om_broker::UnsupportedBrokerRow {
                index: 0,
                identifier: Some("UNSUP-PRIOR-1".into()),
                reason: "unsupported product CO".into(),
                raw_json: serde_json::json!({"order_id": "UNSUP-PRIOR-1", "product": "CO"}),
            });
        let refused_unsup = rig
            .send(IpcCommand::OrderResolvePriorDay {
                account_id: ACCOUNT.into(),
                mode: PAPER,
                internal_id: flagged_prior.internal_id,
                final_filled_qty: 0,
                confirm: true,
                note: "cannot resolve while unsupported rows exist".into(),
            })
            .await;
        assert!(!refused_unsup.ok);
        assert_eq!(refused_unsup.exit_code, exit_codes::BLOCKED);
        assert_eq!(
            refused_unsup.error.unwrap().code,
            "BROKER_ORDERS_INCOMPLETE"
        );
    }

    // 2) Real approved, unexpired RiskCheck entry (`X3-3`):
    //    First create a genuinely approved queued entry via a saturated 1/s rate limiter and save
    //    it to disk. Prove an UNLOCKED restart dispatches it to the broker, while a LOCKED restart
    //    withdraws it (`Blocked`, zero broker dispatch)!
    for (tag, persist_lock) in [("unlocked-control", false), ("locked-restart", true)] {
        let sub_dir = dir.join(tag);
        std::fs::create_dir_all(&sub_dir).unwrap();
        let sub_db = sub_dir.join("ledger.db");
        let sub_anc = sub_dir.join("audit.anchor");
        let open_sub = || {
            let mut l = Ledger::open(
                &sub_db,
                key.clone(),
                Box::new(FileAuditAnchor::new(&sub_anc)),
            )
            .unwrap();
            if l.get_account(ACCOUNT).unwrap().is_none() {
                l.upsert_account(&AccountRecord {
                    account_id: ACCOUNT.into(),
                    label: "X3-3".into(),
                    color_hex: "#2563EB".into(),
                    mode_default: PAPER,
                    bod_capital: Money::from_str_exact("1000000.00").unwrap(),
                    is_halted: false,
                    halt_reason: None,
                    updated_utc: Utc::now(),
                })
                .unwrap();
            }
            l
        };

        // Run A: place 2 CNC orders within 3% of LTP (1495 & 1496 vs 1500) under 1/s cap so
        // order #2 is genuinely approved (`PASS` risk_decisions + RiskCheck) and stays queued!
        let queued_id: Uuid;
        {
            let now_a = Utc::now();
            let cal_a = open_test_calendar(now_a);
            let hub_a = Arc::new(MarketHub::new(5, cal_a.clone(), None));
            hub_a.load_instruments(
                vec![instrument(Exchange::NSE, "INFY", INFY)],
                Some(now_a.date_naive()),
            );
            hub_a.ingest_tick(tick(INFY, "1500.00", now_a), Instant::now());
            let paper_a = Arc::new(PaperBrokerAdapter::with_calendar(
                PaperEngineConfig::with_capital(
                    ACCOUNT,
                    Money::from_str_exact("1000000.00").unwrap(),
                ),
                cal_a.clone(),
                now_a,
            ));
            paper_a.register_instrument(
                Exchange::NSE,
                "INFY",
                INFY,
                false,
                rust_decimal::Decimal::new(5, 2),
            );
            paper_a.on_market_tick(Exchange::NSE, "INFY", tick(INFY, "1500.00", now_a));
            let mut cfg_a =
                OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap();
            cfg_a.risk.internal_max_orders_per_sec = 1;
            cfg_a.risk.queue_ttl_secs = 30;
            let (guard_a, _) = spawn_account_actor(
                AccountActorConfig {
                    calendar: cal_a,
                    ..AccountActorConfig::paper_default(ACCOUNT, cfg_a)
                },
                open_sub(),
                paper_a as Arc<dyn BrokerAdapter>,
                hub_a,
                None,
            )
            .unwrap();
            let h_a = guard_a.handle();
            let make_place = |px: &str, qty: u64, rid: String| {
                IpcCommand::OrderPlace(Box::new(om_ipc::PlaceOrderParams {
                    account_id: ACCOUNT.into(),
                    mode: PAPER,
                    exchange: Exchange::NSE,
                    tradingsymbol: "INFY".into(),
                    side: Side::Buy,
                    product: Product::CNC,
                    order_type: OrderType::Limit,
                    validity: Validity::Day,
                    quantity: qty,
                    price: Some(price(px)),
                    trigger_price: None,
                    planned_stop_price: None,
                    market_protection: None,
                    role: OrderRole::Entry,
                    request_id: Some(rid),
                    confirm: true,
                    confirm_warnings: true,
                    override_note: Some("x3-3".into()),
                }))
            };
            assert!(
                h_a.execute(
                    "p1".into(),
                    make_place("1495.00", 5, format!("{tag}-first"))
                )
                .await
                .ok
            );
            let q = h_a
                .execute(
                    "p2".into(),
                    make_place("1496.00", 6, format!("{tag}-queued")),
                )
                .await;
            assert!(q.ok, "queued order failed: {q:?}");
            let qd = q.data.unwrap();
            assert_eq!(qd["status"], "queued");
            queued_id = qd["internal_id"].as_str().unwrap().parse().unwrap();
            guard_a.shutdown();
        }

        if persist_lock {
            let mut l = open_sub();
            l.save_trading_lock_state(
                ACCOUNT,
                PAPER,
                true,
                Some("persisted lock before restart"),
                Some(Utc::now()),
                Some("persisted lock"),
                Utc::now(),
            )
            .unwrap();
        }

        // Run B: restart on same ledger with fresh INFY quote already on hub so recovery requeues
        // the approved CNC RiskCheck entry cleanly!
        let now_b = Utc::now();
        let cal_b = open_test_calendar(now_b);
        let hub_b = Arc::new(MarketHub::new(5, cal_b.clone(), None));
        hub_b.load_instruments(
            vec![instrument(Exchange::NSE, "INFY", INFY)],
            Some(now_b.date_naive()),
        );
        hub_b.ingest_tick(tick(INFY, "1500.00", now_b), Instant::now());
        let paper_b = Arc::new(PaperBrokerAdapter::with_calendar(
            PaperEngineConfig::with_capital(ACCOUNT, Money::from_str_exact("1000000.00").unwrap()),
            cal_b.clone(),
            now_b,
        ));
        paper_b.register_instrument(
            Exchange::NSE,
            "INFY",
            INFY,
            false,
            rust_decimal::Decimal::new(5, 2),
        );
        paper_b.on_market_tick(Exchange::NSE, "INFY", tick(INFY, "1500.00", now_b));
        let mut cfg_b =
            OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap();
        cfg_b.risk.internal_max_orders_per_sec = 8;
        cfg_b.risk.queue_ttl_secs = 30;
        let (guard_b, boot_b) = spawn_account_actor(
            AccountActorConfig {
                calendar: cal_b,
                ..AccountActorConfig::paper_default(ACCOUNT, cfg_b)
            },
            open_sub(),
            Arc::clone(&paper_b) as Arc<dyn BrokerAdapter>,
            hub_b,
            None,
        )
        .unwrap();
        assert_eq!(
            boot_b.recovered_requeued, 1,
            "both control and locked restarts must genuinely requeue the approved RiskCheck order: {boot_b:?}"
        );
        let h_b = guard_b.handle();
        tokio::time::sleep(StdDuration::from_millis(250)).await;
        let show = h_b
            .execute(
                "show".into(),
                IpcCommand::OrderShow {
                    account_id: ACCOUNT.into(),
                    mode: PAPER,
                    internal_id: queued_id,
                },
            )
            .await;
        let ord_json = show.data.unwrap()["order"].clone();
        let st = ord_json["state"].as_str().unwrap().to_string();
        if persist_lock {
            assert_eq!(
                st, "Blocked",
                "locked restart must withdraw genuinely approved queued entry: {ord_json}"
            );
            assert!(
                ord_json["reject_reason_plain"]
                    .as_str()
                    .unwrap_or("")
                    .contains("persisted lock"),
                "withdrawal reason must cite trading lock: {ord_json}"
            );
            assert_eq!(
                paper_b.fetch_orders().unwrap().items.len(),
                0,
                "locked restart must dispatch 0 orders"
            );
        } else {
            assert_eq!(
                st, "Acknowledged",
                "unlocked control restart must dispatch the genuinely approved queued entry: {ord_json}"
            );
            assert_eq!(paper_b.fetch_orders().unwrap().items.len(), 1);
        }
        guard_b.shutdown();
    }

    // 3) Fail-closed startup lock when persisted unlocked row's `updated_utc` is older than
    //    `idle_lock_timeout_secs` (simulating a failed first idle-lock write before restart, `X1-5`).
    {
        let mut stale_led = Ledger::open(
            &db_path,
            key.clone(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        stale_led
            .upsert_account(&AccountRecord {
                account_id: ACCOUNT.into(),
                label: "X1-5".into(),
                color_hex: "#2563EB".into(),
                mode_default: PAPER,
                bod_capital: Money::from_str_exact("1000000.00").unwrap(),
                is_halted: false,
                halt_reason: None,
                updated_utc: now,
            })
            .unwrap();
        let old_unlock = now - Duration::seconds(600);
        stale_led
            .save_trading_lock_state(
                ACCOUNT,
                PAPER,
                false,
                None,
                None,
                Some("unlocked long ago"),
                old_unlock,
            )
            .unwrap();
        let rig2 = Rig::start_configured(
            stale_led,
            |c| c.operations.idle_lock_timeout_secs = 60,
            |_| {},
        );
        assert_eq!(
            rig2.risk_status().await["is_locked"],
            true,
            "startup must fail closed to locked when idle timeout elapsed since last recorded unlock"
        );
    }

    // 4) Unclean exit without clean-shutdown sentinel (`X1-3`): a raw DB row in
    //    `accepted_position_diffs` lacking `__SESSION_CLEAN__` (as after a crash or failed prune)
    //    MUST NOT suppress a mismatch halt on restart!
    {
        let unclean_dir = dir.join("unclean-diffs");
        std::fs::create_dir_all(&unclean_dir).unwrap();
        let mut led = Ledger::open(
            unclean_dir.join("ledger.db"),
            key.clone(),
            Box::new(FileAuditAnchor::new(unclean_dir.join("audit.anchor"))),
        )
        .unwrap();
        led.upsert_account(&AccountRecord {
            account_id: ACCOUNT.into(),
            label: "X1-3".into(),
            color_hex: "#2563EB".into(),
            mode_default: PAPER,
            bod_capital: Money::from_str_exact("1000000.00").unwrap(),
            is_halted: false,
            halt_reason: None,
            updated_utc: now,
        })
        .unwrap();
        let today_ist = now
            .with_timezone(&om_broker::ist_offset())
            .date_naive()
            .to_string();
        let mut raw_diffs = std::collections::BTreeMap::new();
        raw_diffs.insert("NSE:INFY:MIS".to_string(), 5i64);
        led.save_accepted_position_diffs(ACCOUNT, PAPER, &raw_diffs, &today_ist, "unclean", now)
            .unwrap();
        let rig_u = Rig::start_with(led, |b| {
            *b.positions.lock().unwrap() = Some(vec![PositionEntry {
                exchange: Exchange::NSE,
                tradingsymbol: "INFY".into(),
                instrument_token: INFY,
                product: Product::MIS,
                quantity: 5,
                overnight_quantity: 0,
                average_price: price("1500.00"),
                last_price: price("1500.00"),
                realised_pnl: Money::ZERO,
                unrealised_pnl: Money::ZERO,
                total_pnl: Money::ZERO,
            }]);
        });
        assert_eq!(
            rig_u.risk_status().await["is_halted"],
            true,
            "stale accepted diffs without clean-shutdown sentinel must fail closed and halt"
        );
    }

    // 4b) If clearing the clean-shutdown sentinel fails at startup (`X1-3`, `C4-3`, `X5-1`, `C5-1`),
    //     startup MUST fail closed with the sentinel-clear error rather than continuing with stale
    //     accepted differences, and removing the trigger allows the exact same ledger to start!
    {
        let sf_dir = dir.join("sentinel-clear-fail");
        std::fs::create_dir_all(&sf_dir).unwrap();
        let sf_db = sf_dir.join("ledger.db");
        let sf_anchor = sf_dir.join("audit.anchor");
        let sf_key = SecretString::new("sentinel-clear-fail-key");
        let mut led = Ledger::open(
            &sf_db,
            sf_key.clone(),
            Box::new(FileAuditAnchor::new(&sf_anchor)),
        )
        .unwrap();
        led.upsert_account(&AccountRecord {
            account_id: ACCOUNT.into(),
            label: "Sentinel Clear Fail".into(),
            color_hex: "#2563EB".into(),
            mode_default: PAPER,
            bod_capital: Money::from_str_exact("1000000.00").unwrap(),
            is_halted: false,
            halt_reason: None,
            updated_utc: now,
        })
        .unwrap();
        let today_ist = now
            .with_timezone(&om_broker::ist_offset())
            .date_naive()
            .to_string();
        let mut raw_diffs = std::collections::BTreeMap::new();
        raw_diffs.insert("NSE:INFY:MIS".to_string(), 5i64);
        raw_diffs.insert("__SESSION_CLEAN__".to_string(), 1i64);
        led.save_accepted_position_diffs(ACCOUNT, PAPER, &raw_diffs, &today_ist, "clean", now)
            .unwrap();
        led.connection()
            .execute_batch(
                "CREATE TRIGGER fail_clear_clean_sentinel
                 BEFORE DELETE ON accepted_position_diffs
                 WHEN OLD.instrument = '__SESSION_CLEAN__'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated sentinel clear failure');
                 END;",
            )
            .unwrap();
        let cal = open_test_calendar(now);
        let hub = Arc::new(MarketHub::new(5, cal.clone(), None));
        let broker = Arc::new(PaperBrokerAdapter::with_calendar(
            PaperEngineConfig::with_capital(ACCOUNT, Money::from_str_exact("1000000.00").unwrap()),
            cal.clone(),
            now,
        ));
        let err = spawn_account_actor(
            AccountActorConfig {
                calendar: cal.clone(),
                ..AccountActorConfig::paper_default(
                    ACCOUNT,
                    OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap(),
                )
            },
            led,
            Arc::clone(&broker) as Arc<dyn BrokerAdapter>,
            Arc::clone(&hub),
            None,
        )
        .err()
        .expect("startup must fail closed when clearing clean-shutdown sentinel fails");
        let err_text = err.to_string();
        assert!(
            err_text.contains("cannot clear clean-shutdown accepted-diff sentinel")
                && err_text.contains("simulated sentinel clear failure"),
            "expected injected sentinel-clear failure, got: {err_text}"
        );

        // Removing the injected trigger allows the exact same ledger to start cleanly!
        let led_ok =
            Ledger::open(&sf_db, sf_key, Box::new(FileAuditAnchor::new(&sf_anchor))).unwrap();
        led_ok
            .connection()
            .execute_batch("DROP TRIGGER fail_clear_clean_sentinel;")
            .unwrap();
        let (guard_ok, _) = spawn_account_actor(
            AccountActorConfig {
                calendar: cal,
                ..AccountActorConfig::paper_default(
                    ACCOUNT,
                    OmConfig::from_toml_str(include_str!("../../../config/defaults.toml")).unwrap(),
                )
            },
            led_ok,
            broker as Arc<dyn BrokerAdapter>,
            hub,
            None,
        )
        .expect("same ledger must start cleanly after removing sentinel-clear failure trigger");
        guard_ok.shutdown();
    }

    // 5) Logout DURING a paused OAuth token exchange (`X2-2`, `C3-2`) MUST prevent the exchanged
    //    token from ever being written to Keychain or starting the live feed!
    {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        struct PausingTransport {
            entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }
        impl HttpTransport for PausingTransport {
            fn execute(
                &self,
                _req: &HttpRequest,
            ) -> Result<HttpResponse, om_broker::HttpTransportError> {
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.lock().unwrap().take() {
                    let _ = rx.recv();
                }
                Ok(HttpResponse {
                    status: 200,
                    body: serde_json::json!({
                        "status": "success",
                        "data": { "user_id": "AB1234", "access_token": "tok-must-never-persist" }
                    })
                    .to_string()
                    .into_bytes(),
                })
            }
        }

        let store = Arc::new(InMemorySecretStore::default());
        let mgr = KiteSessionManager::new(ACCOUNT, PAPER, "06:00", store.as_ref()).unwrap();
        mgr.store_app_credentials(&SecretString::new("k-api"), &SecretString::new("k-secret"))
            .unwrap();
        let (ftx, frx) = watch::channel::<Option<LiveFeedAuth>>(None);
        let ctl = KiteOAuthSessionController::new(
            Arc::clone(&store) as Arc<dyn om_storage::SecretStore>,
            Arc::new(PausingTransport {
                entered: Mutex::new(Some(entered_tx)),
                release: Mutex::new(Some(release_rx)),
            }),
        )
        .with_callback_port(0)
        .with_expected_user_id("AB1234")
        .with_feed_auth_channel(ftx);

        let started = ctl
            .start_login(ACCOUNT, PAPER, StdDuration::from_secs(10), Utc::now())
            .unwrap();
        let state = started
            .login_url
            .split("state%3D")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap();
        let addr = started
            .callback_url
            .strip_prefix("http://")
            .unwrap()
            .strip_suffix("/callback")
            .unwrap();
        let mut s = TcpStream::connect(addr).unwrap();
        write!(
            s,
            "GET /callback?request_token=req-mid&status=success&state={state} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut buf = String::new();
        let _ = s.read_to_string(&mut buf);

        // Wait until the OAuth worker is paused INSIDE `HttpTransport::execute`!
        entered_rx
            .recv_timeout(StdDuration::from_secs(5))
            .expect("transport must enter exchange");
        // Logout while token exchange is in flight!
        ctl.logout(ACCOUNT, PAPER, Utc::now()).unwrap();
        // Now release the HTTP response!
        let _ = release_tx.send(());
        std::thread::sleep(StdDuration::from_millis(150));

        // Keychain session MUST remain unauthenticated and feed watch MUST remain None!
        let info = ctl.session_info(ACCOUNT, PAPER, Utc::now()).unwrap();
        assert_eq!(
            info.state,
            om_broker::SessionState::Unauthenticated,
            "token from exchange interrupted by logout must NEVER be persisted"
        );
        assert!(frx.borrow().is_none(), "live feed auth must remain None");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
