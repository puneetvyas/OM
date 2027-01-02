use super::*;
use crate::audit::{FileAuditAnchor, InMemoryAuditAnchor};
use om_domain::{
    Exchange, OrderEvent, OrderRole, OrderSource, OrderState, OrderType, Product, Side, Validity,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn test_key() -> SecretString {
    SecretString::new("test-hmac-key-256")
}

fn sample_account(halted: bool) -> AccountRecord {
    AccountRecord {
        account_id: "test-account".into(),
        label: "Test account".into(),
        color_hex: "#38bdf8".into(),
        mode_default: TradingMode::Paper,
        bod_capital: Money::from_str_exact("500000.00").unwrap(),
        is_halted: halted,
        halt_reason: None,
        updated_utc: Utc::now(),
    }
}

#[test]
fn open_orders_are_scoped_to_account_and_mode_and_exclude_closed_ones() {
    let mut ledger = Ledger::open_in_memory(test_key(), None).unwrap();
    ledger.upsert_account(&sample_account(false)).unwrap();
    let now = Utc::now();
    let live = make_live_order(&mut ledger, "OPEN1", 10, now);
    let mut closed = make_live_order(&mut ledger, "DONE1", 10, now);
    closed
        .apply(
            OrderEvent::ClosedZeroFill {
                broker_order_id: Some("DONE1".into()),
                plain_reason: "Cancelled".into(),
                raw_reason: None,
            },
            now,
        )
        .unwrap();
    ledger
        .save_order_transition(
            &mut closed,
            Some(OrderState::Acknowledged),
            "Closed",
            "{}",
            now,
        )
        .unwrap();

    let open = ledger
        .load_open_orders(&live.account_id, live.mode)
        .unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].internal_id, live.internal_id);
    let other_mode = match live.mode {
        TradingMode::Paper => TradingMode::Live,
        TradingMode::Live => TradingMode::Paper,
    };
    assert!(ledger
        .load_open_orders(&live.account_id, other_mode)
        .unwrap()
        .is_empty());
    assert!(ledger
        .load_open_orders("nobody", live.mode)
        .unwrap()
        .is_empty());
}

#[test]
fn admission_snapshot_is_the_first_approval_whatever_is_decided_later() {
    let mut ledger = Ledger::open_in_memory(test_key(), None).unwrap();
    ledger.upsert_account(&sample_account(false)).unwrap();
    let order = make_live_order(&mut ledger, "ADM1", 10, Utc::now());
    for (result, snapshot) in [("WARN", "1"), ("PASS", "2"), ("PASS", "3"), ("BLOCK", "4")] {
        ledger
            .record_risk_decision(&RiskDecisionRecord {
                decision_id: Uuid::now_v7(),
                internal_id: order.internal_id,
                result: result.into(),
                rules_json: "[]".into(),
                snapshot_json: snapshot.into(),
                override_note: None,
                decided_utc: Utc::now(),
            })
            .unwrap();
    }
    let id = order.internal_id;
    assert_eq!(
        ledger.load_admission_snapshot(id).unwrap().as_deref(),
        Some("2")
    );
    assert_eq!(
        ledger.load_latest_decision_snapshot(id).unwrap().as_deref(),
        Some("4")
    );
    assert_eq!(
        ledger.load_admission_snapshot(Uuid::now_v7()).unwrap(),
        None
    );
}

fn make_live_order(ledger: &mut Ledger, broker_id: &str, qty: u64, now: DateTime<Utc>) -> Order {
    let mut order = Order::new_draft(
        "test-account",
        TradingMode::Paper,
        OrderSource::Cli,
        OrderRole::Entry,
        Exchange::NSE,
        "INFY",
        408065,
        Side::Buy,
        Product::CNC,
        OrderType::Limit,
        Validity::Day,
        qty,
        Some(Price::from_str_exact("1500.00").unwrap()),
        None,
        None,
        None,
        None,
        now,
    )
    .unwrap();
    ledger
        .save_order_transition(&mut order, None, "Draft", "{}", now)
        .unwrap();
    order.apply(OrderEvent::BeginRiskCheck, now).unwrap();
    order.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
    ledger
        .save_order_transition(
            &mut order,
            Some(OrderState::RiskCheck),
            "Submitting",
            "{}",
            now,
        )
        .unwrap();
    order
        .apply(
            OrderEvent::BrokerAcknowledged {
                broker_order_id: broker_id.into(),
                sub_status: Some("OPEN".into()),
            },
            now,
        )
        .unwrap();
    ledger
        .save_order_transition(
            &mut order,
            Some(OrderState::Submitting),
            "Acknowledged",
            "{}",
            now,
        )
        .unwrap();
    order
}

struct FlakyAnchor {
    fail: Arc<AtomicBool>,
    fail_load_io: Arc<AtomicBool>,
    inner: InMemoryAuditAnchor,
}
impl AuditAnchorStore for FlakyAnchor {
    fn save_anchor(&self, anchor: &AuditAnchor) -> Result<(), AnchorStoreError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(AnchorStoreError::Io("disk full".into()));
        }
        self.inner.save_anchor(anchor)
    }
    fn load_anchor(&self) -> Result<Option<AuditAnchor>, AnchorStoreError> {
        if self.fail_load_io.load(Ordering::SeqCst) {
            return Err(AnchorStoreError::Io("temporary I/O error".into()));
        }
        self.inner.load_anchor()
    }
    fn quarantine_malformed_anchor(
        &self,
        _suffix: &str,
    ) -> Result<Option<String>, AnchorStoreError> {
        Ok(None)
    }
}

#[test]
fn halt_unknown_account_fails_and_upsert_preserves_halt() {
    let mut ledger =
        Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default()))).unwrap();
    let now = Utc::now();

    assert!(matches!(
        ledger.set_account_halted("nonexistent", true, Some("test"), now),
        Err(StorageError::AccountNotFound(_))
    ));
    let audit_count: i64 = ledger
        .connection()
        .query_row("SELECT COUNT(*) FROM audit_log", [], |r| r.get(0))
        .unwrap();
    assert_eq!(audit_count, 0);

    ledger.upsert_account(&sample_account(false)).unwrap();
    ledger
        .set_account_halted("test-account", true, Some("daily loss"), now)
        .unwrap();
    assert!(ledger.is_account_halted("test-account").unwrap());

    let mut refreshed = sample_account(false);
    refreshed.bod_capital = Money::from_str_exact("600000.00").unwrap();
    ledger.upsert_account(&refreshed).unwrap();
    assert!(ledger.is_account_halted("test-account").unwrap());
}

#[test]
fn multi_trade_fills_for_full_and_ioc_partial_cancel_and_overfill_guard() {
    let mut ledger =
        Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default()))).unwrap();
    ledger.upsert_account(&sample_account(false)).unwrap();
    let now = Utc::now();

    // Case 1: Order update says 100 filled, then individual trades of 40 and 60 arrive.
    let mut o1 = make_live_order(&mut ledger, "B-FULL", 100, now);
    let mut stale_o1 = o1.clone();
    o1.apply(
        OrderEvent::TradeFill {
            broker_order_id: "B-FULL".into(),
            cumulative_filled: 100,
        },
        now,
    )
    .unwrap();

    let wrong_order_fill = FillRecord {
        fill_id: Uuid::now_v7(),
        internal_id: Uuid::now_v7(),
        broker_order_id: "B-FULL".into(),
        broker_trade_id: "T-WRONG".into(),
        qty: 40,
        price: Price::from_str_exact("1500").unwrap(),
        est_charges: Money::ZERO,
        actual_charges: None,
        filled_utc: now,
    };
    assert!(matches!(
        ledger.record_fill_and_order_transition(
            &mut o1,
            OrderState::Acknowledged,
            "Fill1",
            "{}",
            &wrong_order_fill,
            now
        ),
        Err(StorageError::FillOrderMismatch(_))
    ));

    let t1 = FillRecord {
        fill_id: Uuid::now_v7(),
        internal_id: o1.internal_id,
        broker_order_id: "B-FULL".into(),
        broker_trade_id: "T-40".into(),
        qty: 40,
        price: Price::from_str_exact("1499.50").unwrap(),
        est_charges: Money::from_str_exact("8.00").unwrap(),
        actual_charges: None,
        filled_utc: now,
    };
    assert_eq!(
        ledger
            .record_fill_and_order_transition(
                &mut o1,
                OrderState::Acknowledged,
                "Fill40",
                "{}",
                &t1,
                now
            )
            .unwrap(),
        FillWriteOutcome::Applied {
            write: WriteOutcome::Committed,
            fills: FillCompleteness::Incomplete { missing: 60 },
        }
    );

    // Phase 1B shortfall query finds o1 missing 60 shares.
    let shortfalls = ledger.find_orders_with_fill_shortfall().unwrap();
    assert_eq!(shortfalls.len(), 1);
    assert_eq!(shortfalls[0].order.internal_id, o1.internal_id);
    assert_eq!(shortfalls[0].recorded_fills_qty, 40);
    assert_eq!(shortfalls[0].missing_qty, 60);

    // Same price with different trailing-zero formatting ("1499.50" vs "1499.5")
    // MUST be treated as DuplicateIgnored, NOT ConflictingDuplicateFill.
    let mut t1_reformatted = t1.clone();
    t1_reformatted.price = Price::from_str_exact("1499.5").unwrap();
    assert_eq!(
        ledger
            .record_fill_and_order_transition(
                &mut o1,
                OrderState::Filled,
                "Fill40DupFormat",
                "{}",
                &t1_reformatted,
                now
            )
            .unwrap(),
        FillWriteOutcome::DuplicateIgnored
    );

    let t2 = FillRecord {
        fill_id: Uuid::now_v7(),
        internal_id: o1.internal_id,
        broker_order_id: "B-FULL".into(),
        broker_trade_id: "T-60".into(),
        qty: 60,
        price: Price::from_str_exact("1500.00").unwrap(),
        est_charges: Money::from_str_exact("10.00").unwrap(),
        actual_charges: None,
        filled_utc: now,
    };
    assert_eq!(
        ledger
            .record_fill_and_order_transition(&mut o1, OrderState::Filled, "Fill60", "{}", &t2, now)
            .unwrap(),
        FillWriteOutcome::Applied {
            write: WriteOutcome::Committed,
            fills: FillCompleteness::Complete,
        }
    );
    assert!(ledger.find_orders_with_fill_shortfall().unwrap().is_empty());

    // Duplicate replay with identical qty & price is ignored
    assert_eq!(
        ledger
            .record_fill_and_order_transition(
                &mut o1,
                OrderState::Filled,
                "Fill60Dup",
                "{}",
                &t2,
                now
            )
            .unwrap(),
        FillWriteOutcome::DuplicateIgnored
    );

    // Conflicting duplicate trade_id (different price or qty) MUST return ConflictingDuplicateFill!
    let mut t2_bad_price = t2.clone();
    t2_bad_price.price = Price::from_str_exact("1505.00").unwrap();
    assert!(matches!(
        ledger.record_fill_and_order_transition(
            &mut o1,
            OrderState::Filled,
            "Fill60ConflictPrice",
            "{}",
            &t2_bad_price,
            now
        ),
        Err(StorageError::ConflictingDuplicateFill { .. })
    ));
    let mut t2_bad_qty = t2.clone();
    t2_bad_qty.qty = 55;
    assert!(matches!(
        ledger.record_fill_and_order_transition(
            &mut o1,
            OrderState::Filled,
            "Fill60ConflictQty",
            "{}",
            &t2_bad_qty,
            now
        ),
        Err(StorageError::ConflictingDuplicateFill { .. })
    ));

    // Over-fill (sum 105 > 100) MUST fail & roll back!
    let t_over = FillRecord {
        fill_id: Uuid::now_v7(),
        internal_id: o1.internal_id,
        broker_order_id: "B-FULL".into(),
        broker_trade_id: "T-OVER".into(),
        qty: 5,
        price: Price::from_str_exact("1500.00").unwrap(),
        est_charges: Money::ZERO,
        actual_charges: None,
        filled_utc: now,
    };
    assert!(matches!(
        ledger.record_fill_and_order_transition(
            &mut o1,
            OrderState::Filled,
            "OverFill",
            "{}",
            &t_over,
            now
        ),
        Err(StorageError::FillQuantityExceedsOrder {
            fills_sum: 105,
            order_filled: 100
        })
    ));

    // Stale copy rejected by optimistic version guard
    assert!(matches!(
        ledger.save_order_transition(
            &mut stale_o1,
            Some(OrderState::Acknowledged),
            "Stale",
            "{}",
            now
        ),
        Err(StorageError::StaleOrderVersion {
            expected_version: 3,
            ..
        })
    ));

    // Case 2: IOC order closes PartiallyCancelled with 40 filled, from trades of 15 and 25.
    let mut o2 = make_live_order(&mut ledger, "B-IOC", 100, now);
    o2.apply(
        OrderEvent::ClosedPartialCancelled {
            broker_order_id: "B-IOC".into(),
            cumulative_filled: 40,
            reason: "IOC partial".into(),
        },
        now,
    )
    .unwrap();

    let ioc1 = FillRecord {
        fill_id: Uuid::now_v7(),
        internal_id: o2.internal_id,
        broker_order_id: "B-IOC".into(),
        broker_trade_id: "T-IOC-15".into(),
        qty: 15,
        price: Price::from_str_exact("1500.00").unwrap(),
        est_charges: Money::from_str_exact("3.00").unwrap(),
        actual_charges: None,
        filled_utc: now,
    };
    assert_eq!(
        ledger
            .record_fill_and_order_transition(
                &mut o2,
                OrderState::Acknowledged,
                "Ioc15",
                "{}",
                &ioc1,
                now
            )
            .unwrap(),
        FillWriteOutcome::Applied {
            write: WriteOutcome::Committed,
            fills: FillCompleteness::Incomplete { missing: 25 },
        }
    );
    let shortfalls_ioc = ledger.find_orders_with_fill_shortfall().unwrap();
    assert_eq!(shortfalls_ioc.len(), 1);
    assert_eq!(shortfalls_ioc[0].order.internal_id, o2.internal_id);
    assert_eq!(shortfalls_ioc[0].recorded_fills_qty, 15);
    assert_eq!(shortfalls_ioc[0].missing_qty, 25);

    let ioc2 = FillRecord {
        fill_id: Uuid::now_v7(),
        internal_id: o2.internal_id,
        broker_order_id: "B-IOC".into(),
        broker_trade_id: "T-IOC-25".into(),
        qty: 25,
        price: Price::from_str_exact("1500.25").unwrap(),
        est_charges: Money::from_str_exact("5.00").unwrap(),
        actual_charges: None,
        filled_utc: now,
    };
    assert_eq!(
        ledger
            .record_fill_and_order_transition(
                &mut o2,
                OrderState::PartiallyCancelled,
                "Ioc25",
                "{}",
                &ioc2,
                now
            )
            .unwrap(),
        FillWriteOutcome::Applied {
            write: WriteOutcome::Committed,
            fills: FillCompleteness::Complete,
        }
    );
    assert!(ledger.find_orders_with_fill_shortfall().unwrap().is_empty());
}

#[test]
fn audit_truncation_reopen_wrong_key_sync_guard_and_crash_behind_anchor() {
    let dir = std::env::temp_dir().join(format!("om_trunc_test_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let now = Utc::now();

    // 1) Create 3 audit rows (account upsert, halt, resume) -> anchor at seq=3.
    {
        let mut ledger = Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        ledger
            .set_account_halted("test-account", true, Some("drill"), now)
            .unwrap();
        ledger
            .set_account_halted("test-account", false, Some("clear"), now)
            .unwrap();

        // Mid-session truncation: delete rows 2..=3 -> ordinary write MUST fail closed,
        // latch integrity_failed, make is_account_halted return true, and NOT overwrite the anchor!
        ledger
            .connection()
            .execute("DELETE FROM audit_log WHERE seq >= 2", [])
            .unwrap();
        assert!(!ledger.is_integrity_failed());
        assert!(matches!(
            ledger.set_account_halted("test-account", true, Some("after trunc"), now),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(ledger.is_integrity_failed());
        assert!(ledger.is_account_halted("test-account").unwrap());
        assert!(matches!(
            ledger.verify_audit_chain(),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(matches!(
            ledger.sync_anchor(),
            Err(StorageError::AuditIntegrity(_))
        ));
        let untouched_anchor = FileAuditAnchor::new(&anchor_path)
            .load_anchor()
            .unwrap()
            .unwrap();
        assert_eq!(untouched_anchor.seq, 3);
    }

    // 2) Reopening the truncated DB MUST FAIL BEFORE ANY WRITE (cannot overwrite anchor)!
    let reopen_trunc = Ledger::open(
        &db_path,
        test_key(),
        Box::new(FileAuditAnchor::new(&anchor_path)),
    );
    assert!(matches!(reopen_trunc, Err(StorageError::AuditIntegrity(_))));

    // 3) Clean DB + wrong HMAC key MUST FAIL on open!
    let db2 = dir.join("ledger2.db");
    let anchor2 = dir.join("audit2.anchor");
    {
        let mut l2 =
            Ledger::open(&db2, test_key(), Box::new(FileAuditAnchor::new(&anchor2))).unwrap();
        l2.upsert_account(&sample_account(false)).unwrap();
        l2.set_account_halted("test-account", true, Some("h"), now)
            .unwrap();
    }
    let wrong_key = Ledger::open(
        &db2,
        SecretString::new("WRONG-KEY"),
        Box::new(FileAuditAnchor::new(&anchor2)),
    );
    assert!(matches!(wrong_key, Err(StorageError::AuditIntegrity(_))));

    // 4) Crash between DB commit (seq=2) and anchor save (anchor still validly signed at seq=1):
    // Reopening MUST SUCCEED and sync_anchor() advances cleanly from 1 -> 2!
    let db3 = dir.join("ledger3.db");
    let anchor3 = dir.join("audit3.anchor");
    {
        let mut l3 =
            Ledger::open(&db3, test_key(), Box::new(FileAuditAnchor::new(&anchor3))).unwrap();
        l3.upsert_account(&sample_account(false)).unwrap();
        let saved_anchor_seq1 = std::fs::read_to_string(&anchor3).unwrap();
        l3.set_account_halted("test-account", true, Some("halt"), now)
            .unwrap();
        // Simulate crash before anchor update by restoring valid signed anchor at seq=1
        std::fs::write(&anchor3, saved_anchor_seq1).unwrap();
    }
    {
        let mut l3_reopen =
            Ledger::open(&db3, test_key(), Box::new(FileAuditAnchor::new(&anchor3))).unwrap();
        assert!(l3_reopen.verify_audit_chain().is_ok());
        l3_reopen.sync_anchor().unwrap();
        let head_anchor = FileAuditAnchor::new(&anchor3)
            .load_anchor()
            .unwrap()
            .unwrap();
        assert_eq!(head_anchor.seq, 2);
    }

    // 5) Deleted anchor file fails Ledger::open; explicit operator recovery logs AUDIT_ANCHOR_RECOVERED and re-anchors!
    std::fs::remove_file(&anchor3).unwrap();
    assert!(matches!(
        Ledger::open(&db3, test_key(), Box::new(FileAuditAnchor::new(&anchor3)),),
        Err(StorageError::AuditIntegrity(_))
    ));
    let mut recovered = Ledger::operator_recover_missing_anchor(
        &db3,
        test_key(),
        Box::new(FileAuditAnchor::new(&anchor3)),
        "restored from Time Machine backup",
        now,
    )
    .unwrap();
    assert!(recovered.verify_audit_chain().is_ok());
    let (rec_seq, rec_event_type, rec_payload): (i64, String, String) = recovered
        .connection()
        .query_row(
            "SELECT seq, event_type, payload_json FROM audit_log ORDER BY seq DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(rec_seq, 3);
    assert_eq!(rec_event_type, "AUDIT_ANCHOR_RECOVERED");
    assert!(rec_payload.contains("restored from Time Machine backup"));
    let rec_anchor = FileAuditAnchor::new(&anchor3)
        .load_anchor()
        .unwrap()
        .unwrap();
    assert_eq!(rec_anchor.seq, 3);

    // 6) Wiping the entire audit_log PLUS deleting the anchor file on a non-empty DB MUST fail open & recovery!
    drop(recovered);
    {
        let raw = Connection::open(&db3).unwrap();
        raw.execute("DELETE FROM audit_log", []).unwrap();
    }
    std::fs::remove_file(&anchor3).unwrap();
    assert!(matches!(
        Ledger::open(&db3, test_key(), Box::new(FileAuditAnchor::new(&anchor3))),
        Err(StorageError::AuditIntegrity(_))
    ));
    assert!(matches!(
        Ledger::operator_recover_missing_anchor(
            &db3,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor3)),
            "cannot recover wiped log",
            now,
        ),
        Err(StorageError::AuditIntegrity(_))
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sync_anchor_rejects_tail_deletion_when_anchor_is_behind_expected_head() {
    let now = Utc::now();
    let make_behind_truncated = || {
        let fail = Arc::new(AtomicBool::new(false));
        let fail_load_io = Arc::new(AtomicBool::new(false));
        let anchor = Box::new(FlakyAnchor {
            fail: Arc::clone(&fail),
            fail_load_io,
            inner: InMemoryAuditAnchor::default(),
        });
        let mut ledger = Ledger::open_in_memory(test_key(), Some(anchor)).unwrap();
        // Row 1 committed & anchored at seq=1.
        assert_eq!(
            ledger.upsert_account(&sample_account(false)).unwrap(),
            WriteOutcome::Committed
        );
        // Simulate external anchor failure for rows 2 and 3 -> anchor stays at seq=1 while expected_head is seq=3.
        fail.store(true, Ordering::SeqCst);
        assert!(matches!(
            ledger
                .set_account_halted("test-account", true, Some("h1"), now)
                .unwrap(),
            WriteOutcome::CommittedAnchorPending { .. }
        ));
        assert!(matches!(
            ledger
                .set_account_halted("test-account", false, Some("r1"), now)
                .unwrap(),
            WriteOutcome::CommittedAnchorPending { .. }
        ));
        assert!(!ledger.is_account_halted("test-account").unwrap());
        // Attacker deletes row 3 of 3 while anchor is still at seq=1, then disk recovers.
        ledger
            .connection()
            .execute("DELETE FROM audit_log WHERE seq = 3", [])
            .unwrap();
        fail.store(false, Ordering::SeqCst);
        ledger
    };

    // Path A: verify_audit_chain independently rejects the deleted tail and latches halt!
    let mut l_verify = make_behind_truncated();
    assert!(matches!(
        l_verify.verify_audit_chain(),
        Err(StorageError::AuditIntegrity(_))
    ));
    assert!(l_verify.is_integrity_failed());
    assert!(l_verify.is_account_halted("test-account").unwrap());

    // Path B: sync_anchor independently rejects the deleted tail and latches halt!
    let mut l_sync = make_behind_truncated();
    assert!(matches!(
        l_sync.sync_anchor(),
        Err(StorageError::AuditIntegrity(_))
    ));
    assert!(l_sync.is_integrity_failed());
    assert!(l_sync.is_account_halted("test-account").unwrap());
}

#[test]
fn corrupted_anchor_latches_integrity_failure_and_blocks_overwrite() {
    let dir = std::env::temp_dir().join(format!("om_corrupt_anchor_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let now = Utc::now();

    // Case 1: Malformed anchor detected by sync_anchor() latches integrity_failed and blocks later writes.
    {
        let mut ledger = Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        assert!(!ledger.is_account_halted("test-account").unwrap());

        let corrupt_payload = "{corrupted anchor json";
        std::fs::write(&anchor_path, corrupt_payload).unwrap();

        assert!(matches!(
            ledger.sync_anchor(),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(ledger.is_integrity_failed());
        assert!(ledger.is_account_halted("test-account").unwrap());

        // Subsequent ordinary write MUST be blocked and MUST NOT overwrite the corrupted anchor!
        assert!(matches!(
            ledger.set_account_halted("test-account", true, Some("after corrupt"), now),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert_eq!(
            std::fs::read_to_string(&anchor_path).unwrap(),
            corrupt_payload
        );
    }

    // Case 2: Reopening refuses the malformed anchor with AuditIntegrity.
    assert!(matches!(
        Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path))
        ),
        Err(StorageError::AuditIntegrity(_))
    ));

    // Case 3: Even without calling sync_anchor() first, a direct ordinary write detects
    // the malformed anchor, latches integrity_failed, and leaves the evidence untouched.
    let db2 = dir.join("ledger2.db");
    let anchor2 = dir.join("audit2.anchor");
    {
        let mut l2 =
            Ledger::open(&db2, test_key(), Box::new(FileAuditAnchor::new(&anchor2))).unwrap();
        l2.upsert_account(&sample_account(false)).unwrap();
        let corrupt_payload = "not-json-at-all";
        std::fs::write(&anchor2, corrupt_payload).unwrap();

        assert!(matches!(
            l2.set_account_halted("test-account", true, Some("direct write"), now),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(l2.is_integrity_failed());
        assert!(l2.is_account_halted("test-account").unwrap());
        assert_eq!(std::fs::read_to_string(&anchor2).unwrap(), corrupt_payload);
    }

    // Case 4: Transient AnchorStoreError::Io on load_anchor during sync_anchor() returns
    // StorageError::Anchor WITHOUT latching integrity_failed, allowing clean recovery!
    let fail_save = Arc::new(AtomicBool::new(false));
    let fail_load = Arc::new(AtomicBool::new(false));
    let mut l3 = Ledger::open_in_memory(
        test_key(),
        Some(Box::new(FlakyAnchor {
            fail: Arc::clone(&fail_save),
            fail_load_io: Arc::clone(&fail_load),
            inner: InMemoryAuditAnchor::default(),
        })),
    )
    .unwrap();
    l3.upsert_account(&sample_account(false)).unwrap();
    fail_load.store(true, Ordering::SeqCst);
    assert!(matches!(l3.sync_anchor(), Err(StorageError::Anchor(_))));
    assert!(!l3.is_integrity_failed());
    fail_load.store(false, Ordering::SeqCst);
    l3.sync_anchor().unwrap();
    assert!(l3.verify_audit_chain().is_ok());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn transient_sqlite_error_does_not_latch_integrity_failure() {
    let mut ledger =
        Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default()))).unwrap();
    let now = Utc::now();
    ledger.upsert_account(&sample_account(false)).unwrap();
    let mut order = make_live_order(&mut ledger, "B-DISK", 50, now);

    // Simulate transient SQLite write failure on audit_log (e.g., full disk).
    ledger
        .connection()
        .execute(
            "CREATE TRIGGER fail_audit_insert BEFORE INSERT ON audit_log
                 BEGIN SELECT RAISE(ABORT, 'simulated disk full'); END;",
            [],
        )
        .unwrap();

    assert!(matches!(
        ledger.set_account_halted("test-account", true, Some("during fault"), now),
        Err(StorageError::Sqlite(_))
    ));
    assert!(!ledger.is_integrity_failed());
    assert!(!ledger.is_account_halted("test-account").unwrap());

    order
        .apply(
            OrderEvent::TradeFill {
                broker_order_id: "B-DISK".into(),
                cumulative_filled: 50,
            },
            now,
        )
        .unwrap();
    let fill = FillRecord {
        fill_id: Uuid::now_v7(),
        internal_id: order.internal_id,
        broker_order_id: "B-DISK".into(),
        broker_trade_id: "T-DISK-50".into(),
        qty: 50,
        price: Price::from_str_exact("1500.00").unwrap(),
        est_charges: Money::from_str_exact("5.00").unwrap(),
        actual_charges: None,
        filled_utc: now,
    };
    assert!(matches!(
        ledger.record_fill_and_order_transition(
            &mut order,
            OrderState::Acknowledged,
            "FillDuringFault",
            "{}",
            &fill,
            now
        ),
        Err(StorageError::Sqlite(_))
    ));
    assert!(!ledger.is_integrity_failed());

    // Clear simulated disk fault -> fill and verification MUST succeed without restart!
    ledger
        .connection()
        .execute("DROP TRIGGER fail_audit_insert", [])
        .unwrap();
    assert_eq!(
        ledger
            .record_fill_and_order_transition(
                &mut order,
                OrderState::Acknowledged,
                "FillAfterFault",
                "{}",
                &fill,
                now
            )
            .unwrap(),
        FillWriteOutcome::Applied {
            write: WriteOutcome::Committed,
            fills: FillCompleteness::Complete,
        }
    );
    assert!(ledger.verify_audit_chain().is_ok());
}

#[test]
fn verify_audit_chain_tampering_latches_halt_and_blocks_writes() {
    let mut ledger =
        Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default()))).unwrap();
    let now = Utc::now();
    ledger.upsert_account(&sample_account(false)).unwrap();
    ledger
        .set_account_halted("test-account", true, Some("h"), now)
        .unwrap();
    ledger
        .set_account_halted("test-account", false, Some("r"), now)
        .unwrap();
    assert!(!ledger.is_account_halted("test-account").unwrap());

    // Tamper with audit row 1 mid-session (expected_head at seq=3 is unchanged!).
    ledger
        .connection()
        .execute(
            "UPDATE audit_log SET payload_json = '{\"tampered\":true}' WHERE seq = 1",
            [],
        )
        .unwrap();

    // verify_audit_chain() MUST fail, latch integrity_failed, halt trading, and block subsequent writes!
    assert!(matches!(
        ledger.verify_audit_chain(),
        Err(StorageError::AuditIntegrity(_))
    ));
    assert!(ledger.is_integrity_failed());
    assert!(ledger.is_account_halted("test-account").unwrap());
    assert!(matches!(
        ledger.set_account_halted("test-account", false, Some("should block"), now),
        Err(StorageError::AuditIntegrity(_))
    ));
}

#[cfg(unix)]
#[test]
fn unreadable_anchor_dir_is_transient_io_not_deleted_anchor() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreMode(std::path::PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    let dir = std::env::temp_dir().join(format!("om_perm_anchor_{}", Uuid::now_v7()));
    let anchor_dir = dir.join("anchors");
    std::fs::create_dir_all(&anchor_dir).unwrap();
    let _restore = RestoreMode(anchor_dir.clone());
    let db_path = dir.join("ledger.db");
    let anchor_path = anchor_dir.join("audit.anchor");

    let mut ledger = Ledger::open(
        &db_path,
        test_key(),
        Box::new(FileAuditAnchor::new(&anchor_path)),
    )
    .unwrap();
    ledger.upsert_account(&sample_account(false)).unwrap();
    assert!(!ledger.is_account_halted("test-account").unwrap());

    // Make anchor folder unreadable -> MUST be reported as transient Anchor I/O error, NOT MissingAnchor!
    std::fs::set_permissions(&anchor_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

    assert!(matches!(ledger.sync_anchor(), Err(StorageError::Anchor(_))));
    assert!(!ledger.is_integrity_failed());
    assert!(matches!(
        ledger.verify_audit_chain(),
        Err(StorageError::Anchor(_))
    ));
    assert!(!ledger.is_integrity_failed());
    assert!(!ledger.is_account_halted("test-account").unwrap());

    // Restore permissions -> verification and sync recover cleanly!
    std::fs::set_permissions(&anchor_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    ledger.sync_anchor().unwrap();
    assert!(ledger.verify_audit_chain().is_ok());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn zero_byte_anchor_recovery_quarantines_evidence_and_audits() {
    let dir = std::env::temp_dir().join(format!("om_zero_anchor_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let now = Utc::now();

    {
        let mut ledger = Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        ledger
            .set_account_halted("test-account", true, Some("h"), now)
            .unwrap();
    }

    // Simulate power cut leaving a zero-byte anchor file.
    std::fs::write(&anchor_path, b"").unwrap();
    assert!(matches!(
        Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path))
        ),
        Err(StorageError::AuditIntegrity(_))
    ));

    // Explicit operator recovery verifies the intact HMAC chain, moves the 0-byte anchor aside as evidence,
    // records AUDIT_ANCHOR_RECOVERED with the quarantine path, and writes a fresh signed anchor.
    let mut recovered = Ledger::operator_recover_missing_anchor(
        &db_path,
        test_key(),
        Box::new(FileAuditAnchor::new(&anchor_path)),
        "power cut left 0-byte anchor",
        now,
    )
    .unwrap();
    assert!(recovered.verify_audit_chain().is_ok());

    let (rec_seq, rec_event, rec_payload): (i64, String, String) = recovered
        .connection()
        .query_row(
            "SELECT seq, event_type, payload_json FROM audit_log ORDER BY seq DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(rec_seq, 3);
    assert_eq!(rec_event, "AUDIT_ANCHOR_RECOVERED");
    let parsed: serde_json::Value = serde_json::from_str(&rec_payload).unwrap();
    assert_eq!(parsed["recovery_kind"], "malformed_anchor");
    let quarantined = parsed["quarantined_anchor_path"]
        .as_str()
        .expect("quarantined_anchor_path must be recorded");
    assert!(std::path::Path::new(quarantined).exists());
    assert_eq!(std::fs::read(quarantined).unwrap(), b"");

    drop(recovered);
    let mut reopened = Ledger::open(
        &db_path,
        test_key(),
        Box::new(FileAuditAnchor::new(&anchor_path)),
    )
    .unwrap();
    assert!(reopened.verify_audit_chain().is_ok());

    // If the DB itself is tampered AND the anchor is malformed, recovery MUST fail and NOT move the anchor!
    let db2 = dir.join("ledger2.db");
    let anchor2 = dir.join("audit2.anchor");
    {
        let mut l2 =
            Ledger::open(&db2, test_key(), Box::new(FileAuditAnchor::new(&anchor2))).unwrap();
        l2.upsert_account(&sample_account(false)).unwrap();
        l2.connection()
            .execute(
                "UPDATE audit_log SET payload_json = '{\"bad\":1}' WHERE seq = 1",
                [],
            )
            .unwrap();
    }
    std::fs::write(&anchor2, b"corrupt").unwrap();
    assert!(matches!(
        Ledger::operator_recover_missing_anchor(
            &db2,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor2)),
            "must fail on tampered DB",
            now,
        ),
        Err(StorageError::AuditIntegrity(_))
    ));
    assert_eq!(std::fs::read(&anchor2).unwrap(), b"corrupt");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn binary_non_utf8_anchor_latches_blocks_and_recovers_with_evidence() {
    let dir = std::env::temp_dir().join(format!("om_bin_anchor_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let now = Utc::now();
    let binary_corrupt: &[u8] = &[0xFF, 0xFE, 0x00, 0xFF];

    {
        let mut ledger = Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        assert!(!ledger.is_account_halted("test-account").unwrap());

        // Replace anchor with invalid UTF-8 binary bytes.
        std::fs::write(&anchor_path, binary_corrupt).unwrap();

        // Ordinary write MUST fail with AuditIntegrity, latch halt, and preserve binary evidence!
        assert!(matches!(
            ledger.set_account_halted("test-account", true, Some("after bin corrupt"), now),
            Err(StorageError::AuditIntegrity(_))
        ));
        assert!(ledger.is_integrity_failed());
        assert!(ledger.is_account_halted("test-account").unwrap());
        assert_eq!(std::fs::read(&anchor_path).unwrap(), binary_corrupt);
    }

    // Open refuses binary corruption with AuditIntegrity.
    assert!(matches!(
        Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path))
        ),
        Err(StorageError::AuditIntegrity(_))
    ));

    // Operator recovery quarantines the exact binary evidence and re-anchors cleanly.
    let mut recovered = Ledger::operator_recover_missing_anchor(
        &db_path,
        test_key(),
        Box::new(FileAuditAnchor::new(&anchor_path)),
        "binary corruption on anchor",
        now,
    )
    .unwrap();
    assert!(recovered.verify_audit_chain().is_ok());
    let payload: String = recovered
        .connection()
        .query_row(
            "SELECT payload_json FROM audit_log ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(parsed["recovery_kind"], "malformed_anchor");
    let quarantined = parsed["quarantined_anchor_path"].as_str().unwrap();
    assert_eq!(std::fs::read(quarantined).unwrap(), binary_corrupt);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_sqlite_column_type_in_audit_log_latches_halt_and_blocks_writes() {
    let now = Utc::now();

    // Case A: BLOB placed in row 1's TEXT `payload_json` -> verify_audit_chain MUST return
    // AuditIntegrity (not Sqlite), latch halt, and block subsequent writes!
    let mut l1 =
        Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default()))).unwrap();
    l1.upsert_account(&sample_account(false)).unwrap();
    l1.set_account_halted("test-account", true, Some("h"), now)
        .unwrap();
    l1.set_account_halted("test-account", false, Some("r"), now)
        .unwrap();
    assert!(!l1.is_account_halted("test-account").unwrap());

    l1.connection()
        .execute(
            "UPDATE audit_log SET payload_json = X'DEADBEEF' WHERE seq = 1",
            [],
        )
        .unwrap();

    assert!(matches!(
        l1.verify_audit_chain(),
        Err(StorageError::AuditIntegrity(_))
    ));
    assert!(l1.is_integrity_failed());
    assert!(l1.is_account_halted("test-account").unwrap());
    assert!(matches!(
        l1.set_account_halted("test-account", false, Some("must block"), now),
        Err(StorageError::AuditIntegrity(_))
    ));

    // Case B: BLOB placed in latest row's `entry_hash` -> direct write's head check MUST
    // also classify InvalidColumnType as AuditIntegrity and latch halt!
    let mut l2 =
        Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default()))).unwrap();
    l2.upsert_account(&sample_account(false)).unwrap();
    l2.connection()
        .execute(
            "UPDATE audit_log SET entry_hash = X'01020304' WHERE seq = 1",
            [],
        )
        .unwrap();
    assert!(matches!(
        l2.set_account_halted("test-account", true, Some("head blob"), now),
        Err(StorageError::AuditIntegrity(_))
    ));
    assert!(l2.is_integrity_failed());
    assert!(l2.is_account_halted("test-account").unwrap());
}

#[test]
fn anchor_read_io_failure_defers_replacement_without_overwriting_anchor() {
    let fail_save = Arc::new(AtomicBool::new(false));
    let fail_load = Arc::new(AtomicBool::new(false));
    let shared_inner = Arc::new(InMemoryAuditAnchor::default());

    struct SharedFlakyAnchor {
        fail_save: Arc<AtomicBool>,
        fail_load: Arc<AtomicBool>,
        inner: Arc<InMemoryAuditAnchor>,
    }
    impl AuditAnchorStore for SharedFlakyAnchor {
        fn save_anchor(&self, anchor: &AuditAnchor) -> Result<(), AnchorStoreError> {
            if self.fail_save.load(Ordering::SeqCst) {
                return Err(AnchorStoreError::Io("disk full".into()));
            }
            self.inner.save_anchor(anchor)
        }
        fn load_anchor(&self) -> Result<Option<AuditAnchor>, AnchorStoreError> {
            if self.fail_load.load(Ordering::SeqCst) {
                return Err(AnchorStoreError::Io("transient read error".into()));
            }
            self.inner.load_anchor()
        }
        fn quarantine_malformed_anchor(
            &self,
            suffix: &str,
        ) -> Result<Option<String>, AnchorStoreError> {
            self.inner.quarantine_malformed_anchor(suffix)
        }
    }

    let mut ledger = Ledger::open_in_memory(
        test_key(),
        Some(Box::new(SharedFlakyAnchor {
            fail_save: Arc::clone(&fail_save),
            fail_load: Arc::clone(&fail_load),
            inner: Arc::clone(&shared_inner),
        })),
    )
    .unwrap();
    let now = Utc::now();

    // Row 1 commits and anchors at seq=1.
    assert_eq!(
        ledger.upsert_account(&sample_account(false)).unwrap(),
        WriteOutcome::Committed
    );
    assert_eq!(shared_inner.load_anchor().unwrap().unwrap().seq, 1);

    // Anchor read fails transiently while anchor write remains operational!
    fail_load.store(true, Ordering::SeqCst);
    let outcome = ledger
        .set_account_halted("test-account", true, Some("during read fault"), now)
        .unwrap();
    // SQLite commits cleanly, does NOT latch integrity_failed, returns CommittedAnchorPending,
    // AND does NOT overwrite the unverified seq=1 anchor!
    assert!(matches!(
        outcome,
        WriteOutcome::CommittedAnchorPending { .. }
    ));
    assert!(!ledger.is_integrity_failed());
    assert!(ledger.is_account_halted("test-account").unwrap());
    assert_eq!(shared_inner.load_anchor().unwrap().unwrap().seq, 1);

    // Once anchor reads recover, sync_anchor verifies seq=1 anchor + chain + expected_head (seq=2)
    // and cleanly advances the external anchor to seq=2.
    fail_load.store(false, Ordering::SeqCst);
    ledger.sync_anchor().unwrap();
    assert_eq!(shared_inner.load_anchor().unwrap().unwrap().seq, 2);
    assert!(ledger.verify_audit_chain().is_ok());
}

#[test]
fn dropped_audit_table_latches_halt() {
    let mut ledger =
        Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default()))).unwrap();
    ledger.upsert_account(&sample_account(false)).unwrap();
    assert!(!ledger.is_account_halted("test-account").unwrap());

    // Drop audit_log table mid-session -> verify_audit_chain MUST classify SQLITE_ERROR as
    // AuditIntegrity and latch integrity_failed so trading halts immediately!
    ledger
        .connection()
        .execute("DROP TABLE audit_log", [])
        .unwrap();
    assert!(matches!(
        ledger.verify_audit_chain(),
        Err(StorageError::AuditIntegrity(_))
    ));
    assert!(ledger.is_integrity_failed());
    assert!(ledger.is_account_halted("test-account").unwrap());
}

#[test]
fn edited_anchor_file_signature_invalid() {
    let dir = std::env::temp_dir().join(format!("om_anchor_sig_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let now = Utc::now();

    let mut ledger = Ledger::open(
        &db_path,
        test_key(),
        Box::new(FileAuditAnchor::new(&anchor_path)),
    )
    .unwrap();
    ledger.upsert_account(&sample_account(false)).unwrap();
    ledger
        .set_account_halted("test-account", true, Some("drill"), now)
        .unwrap();

    let first_hash: String = ledger
        .connection()
        .query_row("SELECT entry_hash FROM audit_log WHERE seq = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    let forged = serde_json::json!({
        "seq": 1,
        "entry_hash": first_hash,
        "updated_utc": now.to_rfc3339(),
        "signature": "0000deadbeef"
    });
    std::fs::write(&anchor_path, forged.to_string()).unwrap();
    let err = ledger.verify_audit_chain().unwrap_err();
    assert!(err.to_string().contains("signature invalid"), "got: {err}");
    assert!(matches!(
        ledger.sync_anchor(),
        Err(StorageError::AuditIntegrity(_))
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn anchor_write_failure_reports_committed_anchor_pending_and_recovers() {
    let fail = Arc::new(AtomicBool::new(true));
    let anchor = Box::new(FlakyAnchor {
        fail: Arc::clone(&fail),
        fail_load_io: Arc::new(AtomicBool::new(false)),
        inner: InMemoryAuditAnchor::default(),
    });
    let mut ledger = Ledger::open_in_memory(test_key(), Some(anchor)).unwrap();
    let now = Utc::now();

    let out = ledger.upsert_account(&sample_account(false)).unwrap();
    assert!(matches!(out, WriteOutcome::CommittedAnchorPending { .. }));
    let out2 = ledger
        .set_account_halted("test-account", true, Some("halt"), now)
        .unwrap();
    assert!(matches!(out2, WriteOutcome::CommittedAnchorPending { .. }));
    assert!(ledger.is_account_halted("test-account").unwrap());

    fail.store(false, Ordering::SeqCst);
    ledger.sync_anchor().unwrap();
    assert!(ledger.verify_audit_chain().is_ok());
}

#[test]
fn on_disk_reopen_preserves_halt_version_submitted_utc_and_anchor() {
    let dir = std::env::temp_dir().join(format!("om_reopen_test_{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("ledger.db");
    let anchor_path = dir.join("audit.anchor");
    let now = Utc::now();
    let tag_str: String;

    {
        let mut ledger = Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        ledger.upsert_account(&sample_account(false)).unwrap();
        let mut order = Order::new_draft(
            "test-account",
            TradingMode::Paper,
            OrderSource::Cli,
            OrderRole::Entry,
            Exchange::NSE,
            "INFY",
            408065,
            Side::Buy,
            Product::CNC,
            OrderType::Limit,
            Validity::Day,
            10,
            Some(Price::from_str_exact("1500.00").unwrap()),
            None,
            None,
            Some("req-disk-1".into()),
            None,
            now,
        )
        .unwrap();
        tag_str = order.client_tag.as_str().to_string();
        ledger
            .save_order_transition(&mut order, None, "Draft", "{}", now)
            .unwrap();
        order.apply(OrderEvent::BeginRiskCheck, now).unwrap();
        order.apply(OrderEvent::RiskPassedAndDequeued, now).unwrap();
        ledger
            .save_order_transition(
                &mut order,
                Some(OrderState::RiskCheck),
                "Submitting",
                "{}",
                now,
            )
            .unwrap();
        ledger
            .set_account_halted("test-account", true, Some("persisted halt"), now)
            .unwrap();
    }

    {
        let mut reopened = Ledger::open(
            &db_path,
            test_key(),
            Box::new(FileAuditAnchor::new(&anchor_path)),
        )
        .unwrap();
        assert!(reopened.is_account_halted("test-account").unwrap());
        let (promoted, outcome) = reopened.promote_submitting_to_unknown_on_boot(now).unwrap();
        assert_eq!(promoted, 1);
        assert_eq!(outcome, WriteOutcome::Committed);
        let o = reopened.find_by_client_tag(&tag_str).unwrap().unwrap();
        assert_eq!(o.state, OrderState::Unknown { escalated: false });
        assert_eq!(o.version, 3);
        assert!(o.submitted_utc.is_some());
        assert!(reopened.verify_audit_chain().is_ok());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn only_orders_that_left_count_as_submissions() {
    let mut ledger = Ledger::open_in_memory(
        test_key(),
        Some(Box::new(crate::audit::InMemoryAuditAnchor::default())),
    )
    .unwrap();
    ledger.upsert_account(&sample_account(false)).unwrap();
    let account = sample_account(false).account_id;
    let now = Utc::now();
    let written = now - chrono::Duration::hours(3);
    let mut save = |mode, sent_utc, events: &[OrderEvent]| {
        let mut order = Order::new_draft(
            &account,
            mode,
            OrderSource::Cli,
            OrderRole::Entry,
            Exchange::NSE,
            "INFY",
            408065,
            Side::Buy,
            Product::MIS,
            OrderType::Limit,
            Validity::Day,
            10,
            Some(Price::from_str_exact("1500").unwrap()),
            None,
            None,
            None,
            None,
            written,
        )
        .unwrap();
        let mut from = None;
        for event in std::iter::once(None).chain(events.iter().cloned().map(Some)) {
            if let Some(event) = event {
                order.apply(event, sent_utc).unwrap();
            }
            ledger
                .save_order_transition(&mut order, from, "fixture", "{}", sent_utc)
                .unwrap();
            from = Some(order.state);
        }
        order.internal_id
    };
    use OrderEvent::{BeginRiskCheck, RiskBlocked, RiskPassedAndDequeued};
    let blocked = RiskBlocked { reason: "x".into() };
    let paper = TradingMode::Paper;
    let sent = save(paper, now, &[BeginRiskCheck, RiskPassedAndDequeued]);
    let queued = save(paper, now, &[BeginRiskCheck]);
    save(paper, now, &[]);
    save(paper, now, &[BeginRiskCheck, blocked]);
    save(paper, written, &[BeginRiskCheck, RiskPassedAndDequeued]);
    save(
        TradingMode::Live,
        now,
        &[BeginRiskCheck, RiskPassedAndDequeued],
    );

    let since = now - chrono::Duration::seconds(10);
    let found = ledger.submissions_since(&account, paper, since).unwrap();
    let mut ids: Vec<_> = found.iter().map(|o| o.internal_id).collect();
    ids.sort();
    let mut expected = [sent, queued];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(found.iter().all(|o| o.submitted_utc == now));
}

/// 200,000 orders is several years of heavy use.
#[test]
fn reads_made_for_every_order_stay_fast_in_a_large_ledger() {
    use super::orders::{COUNT_ORDERS_SINCE, SUBMISSIONS_SINCE};
    let mut ledger = Ledger::open_in_memory(
        test_key(),
        Some(Box::new(crate::audit::InMemoryAuditAnchor::default())),
    )
    .unwrap();
    ledger.upsert_account(&sample_account(false)).unwrap();
    let account = sample_account(false).account_id;
    let now = Utc::now();
    ledger
        .connection()
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200000)
             INSERT INTO orders (internal_id, client_tag, account_id, mode, source_json, role,
                 exchange, tradingsymbol, instrument_token, side, product, order_type,
                 validity_json, quantity, state, pending_op_json, submitted_utc, created_utc,
                 updated_utc)
             SELECT printf('%032x', i), 'T' || i, ?1, 'paper', '\"Cli\"', 'E', 'NSE', 'INFY', 1,
                 'Buy', 'MIS', 'Limit', '\"Day\"', 1, 'Filled', '{}', ?2, ?2, ?2 FROM n",
            params![account, (now - chrono::Duration::days(30)).to_rfc3339()],
        )
        .unwrap();

    for sql in [SUBMISSIONS_SINCE, COUNT_ORDERS_SINCE] {
        let plan: Vec<String> = ledger
            .connection()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params![account, "paper", now.to_rfc3339()], |r| r.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let reads: Vec<_> = plan.iter().filter(|step| step.contains("orders")).collect();
        assert!(!reads.is_empty());
        for step in reads {
            assert!(
                step.contains("_utc>?") || step.contains("state=?"),
                "reads the whole account: {step}"
            );
        }
    }

    let started = std::time::Instant::now();
    for _ in 0..20 {
        let paper = TradingMode::Paper;
        assert!(ledger
            .submissions_since(&account, paper, now)
            .unwrap()
            .is_empty());
        assert_eq!(ledger.count_orders_since(&account, paper, now).unwrap(), 0);
    }
    let each = started.elapsed() / 20;
    println!("both reads with 200,000 orders: {each:?}");
    // Far above the fraction of a millisecond it takes, and far below a full read.
    assert!(each < std::time::Duration::from_millis(5), "{each:?}");
}

#[test]
fn batch_latches_a_diverged_audit_head_when_a_later_update_would_be_stale() {
    let mut ledger =
        Ledger::open_in_memory(test_key(), Some(Box::new(InMemoryAuditAnchor::default()))).unwrap();
    ledger.upsert_account(&sample_account(false)).unwrap();
    let now = Utc::now();
    let mut first = make_live_order(&mut ledger, "BATCH1", 10, now);
    let mut second = make_live_order(&mut ledger, "BATCH2", 10, now);
    let first_version = first.version;
    second.version = second.version.saturating_sub(1);
    ledger
        .connection()
        .execute(
            "UPDATE audit_log SET entry_hash = 'diverged' WHERE seq = (SELECT MAX(seq) FROM audit_log)",
            [],
        )
        .unwrap();

    let err = ledger
        .save_order_transitions_batch(
            &mut [
                (
                    &mut first,
                    Some(OrderState::Acknowledged),
                    "Touch".into(),
                    "{}".into(),
                ),
                (
                    &mut second,
                    Some(OrderState::Acknowledged),
                    "Touch".into(),
                    "{}".into(),
                ),
            ],
            now,
        )
        .unwrap_err();

    assert!(
        matches!(err, StorageError::AuditIntegrity(_)),
        "a diverged head must latch before the stale update is reported: {err:?}"
    );
    assert!(ledger.is_integrity_failed());
    let stored = ledger
        .find_by_internal_id(first.internal_id)
        .unwrap()
        .expect("first order");
    assert_eq!(stored.version, first_version);
}
