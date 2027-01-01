use super::*;

#[test]
fn typed_commands_reject_modify_on_place_and_replace_modifies_in_place() {
    let mut ledger = open_test_ledger_with_account("ACC1");
    let now = sample_utc();
    let now_mono = Instant::now();
    let cfg = default_config();
    let paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("1000000")),
        now,
    );
    paper.on_market_tick(Exchange::NSE, "INFY", make_tick(408065, "1500", now));
    let ctx = AccountExecutionContext::new("ACC1", TradingMode::Paper, &paper, now).unwrap();
    let mut executor = AccountExecutor::new(ctx, &cfg).unwrap();
    recover_on_start(&mut executor, &mut ledger, &cfg);
    let provider = MutableStateProvider::new(base_portfolio(), fresh_market("1500"));

    // P0-A: ExecutionCommand::Place MUST reject RiskAction::ModifyOrder cleanly!
    let mut bad_place = base_equity_req(10, "1480");
    bad_place.action = RiskAction::ModifyOrder {
        existing_quantity: 10,
        existing_filled_quantity: 0,
        existing_mod_count: 0,
        existing_reserved_exposure: money("14800"),
        existing_reserved_margin: money("14800"),
    };
    assert!(matches!(
        executor.submit(
            &mut ledger,
            ExecutionCommand::Place(Box::new(bad_place)),
            &provider,
            &cfg,
            now_mono,
        ),
        Err(ExecutionError::InvalidCommand(_))
    ));
    assert!(paper.fetch_orders().unwrap().items.is_empty());

    // Place a live resting Limit order via Place + dispatch_ready
    let place_req = base_equity_req(10, "1480");
    let receipt = executor
        .submit(
            &mut ledger,
            ExecutionCommand::Place(Box::new(place_req)),
            &provider,
            &cfg,
            now_mono,
        )
        .unwrap();
    assert!(matches!(receipt, SubmissionReceipt::Queued { .. }));
    let evs = executor
        .dispatch_ready(&mut ledger, &provider, &cfg, now, now_mono)
        .events;
    let live_order = match &evs[0] {
        ExecutionEvent::Acknowledged { order, .. } => (**order).clone(),
        other => panic!("expected Acknowledged, got {other:?}"),
    };
    assert_eq!(paper.fetch_orders().unwrap().items.len(), 1);

    // Modify via ExecutionCommand::Replace -> calls modify_order in-place (still 1 order, NOT 2!)
    let replace_receipt = executor
        .submit(
            &mut ledger,
            ExecutionCommand::Replace(Box::new(ReplaceOrderCommand {
                internal_id: live_order.internal_id,
                underlying: "INFY".into(),
                is_option: false,
                contract_multiplier: Decimal::ONE,
                new_order_type: OrderType::Limit,
                new_validity: Validity::Day,
                new_quantity: 15,
                new_price: Some(price("1485")),
                new_trigger_price: None,
                new_market_protection: None,
                estimated_new_margin: None,
                existing_reserved_exposure: money("14800"),
                existing_reserved_margin: money("14800"),
                overrides: RiskOverrides::default(),
                now_utc: now + Duration::seconds(1),
            })),
            &provider,
            &cfg,
            now_mono + StdDuration::from_millis(500),
        )
        .unwrap();
    match replace_receipt {
        SubmissionReceipt::ReplaceCompleted { outcome, order, .. } => {
            assert_eq!(outcome, ReplaceOutcome::Accepted);
            assert_eq!(order.quantity, 15);
            assert_eq!(order.price, Some(price("1485")));
            assert_eq!(order.mod_count, 1);
        }
        other => panic!("expected ReplaceCompleted, got {other:?}"),
    }
    // Broker STILL has ONLY 1 order (modified in place, zero duplicate order!)
    let broker_orders = paper.fetch_orders().unwrap().items;
    assert_eq!(broker_orders.len(), 1);
    assert_eq!(broker_orders[0].quantity, 15);
    assert_eq!(broker_orders[0].price, Some(price("1485")));

    // Cancel via ExecutionCommand::Cancel consumes rate budget!
    let slots_before = executor
        .queue_stats(now_mono + StdDuration::from_millis(500))
        .available_slots;
    let cancel_rec = executor
        .submit(
            &mut ledger,
            ExecutionCommand::Cancel(CancelOrderCommand {
                internal_id: live_order.internal_id,
                reason: "Operator cancel".into(),
                now_utc: now + Duration::seconds(2),
            }),
            &provider,
            &cfg,
            now_mono + StdDuration::from_millis(500),
        )
        .unwrap();
    assert!(matches!(
        cancel_rec,
        SubmissionReceipt::CancelCompleted { result, .. } if result.broker_accepted
    ));
    let slots_after = executor
        .queue_stats(now_mono + StdDuration::from_millis(500))
        .available_slots;
    assert_eq!(slots_after, slots_before.saturating_sub(1));
}

#[test]
fn submit_and_dispatch_strictly_correlated_by_internal_id() {
    let mut ledger = open_test_ledger_with_account("ACC1");
    let now = sample_utc();
    let now_mono = Instant::now();
    let cfg = default_config();
    let paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("1000000")),
        now,
    );
    paper.on_market_tick(Exchange::NSE, "AAA", make_tick(101, "100", now));
    paper.on_market_tick(Exchange::NSE, "BBB", make_tick(102, "200", now));
    let ctx = AccountExecutionContext::new("ACC1", TradingMode::Paper, &paper, now).unwrap();
    let mut executor = AccountExecutor::new(ctx, &cfg).unwrap();
    recover_on_start(&mut executor, &mut ledger, &cfg);
    let provider = MutableStateProvider::new(base_portfolio(), fresh_market("100"));
    provider.set_market("BBB", fresh_market("200"));

    // Submit AAA then BBB without dispatching yet -> EACH submit() returns Queued with ITS OWN internal_id!
    let mut req_a = base_equity_req(10, "99");
    req_a.tradingsymbol = "AAA".into();
    req_a.underlying = "AAA".into();
    req_a.instrument_token = 101;
    let id_a = req_a.internal_id;

    let mut req_b = base_equity_req(10, "199");
    req_b.tradingsymbol = "BBB".into();
    req_b.underlying = "BBB".into();
    req_b.instrument_token = 102;
    let id_b = req_b.internal_id;

    let rec_a = executor
        .submit(
            &mut ledger,
            ExecutionCommand::Place(Box::new(req_a)),
            &provider,
            &cfg,
            now_mono,
        )
        .unwrap();
    assert!(matches!(rec_a, SubmissionReceipt::Queued { internal_id, .. } if internal_id == id_a));

    let rec_b = executor
        .submit(
            &mut ledger,
            ExecutionCommand::Place(Box::new(req_b)),
            &provider,
            &cfg,
            now_mono,
        )
        .unwrap();
    // Submitting BBB NEVER returns AAA's outcome!
    assert!(matches!(rec_b, SubmissionReceipt::Queued { internal_id, .. } if internal_id == id_b));

    // Inject HTTP 429 on first broker call (AAA) -> AAA gets RateLimitedNotAccepted, BBB gets Acknowledged!
    paper.inject_place_fault(PaperFault::RateLimited("429 on AAA".into()));
    let events = executor
        .dispatch_ready(&mut ledger, &provider, &cfg, now, now_mono)
        .events;
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        ExecutionEvent::RateLimitedNotAccepted { internal_id, .. } if *internal_id == id_a
    ));
    assert!(matches!(
        &events[1],
        ExecutionEvent::Acknowledged { internal_id, .. } if *internal_id == id_b
    ));
}

#[test]
fn dequeue_revalidates_ledger_halt_stale_manual_limit_persists_queued_and_isolates_accounts() {
    let mut ledger = open_test_ledger_with_account("ACC1");
    ledger
        .upsert_account(&AccountRecord {
            account_id: "ACC2".into(),
            label: "Second".into(),
            color_hex: "#16A34A".into(),
            mode_default: TradingMode::Paper,
            bod_capital: money("1000000"),
            is_halted: false,
            halt_reason: None,
            updated_utc: sample_utc(),
        })
        .unwrap();

    let now = sample_utc();
    let now_mono = Instant::now();
    let cfg = default_config();

    let paper1 = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("1000000")),
        now,
    );
    let paper2 = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC2", money("1000000")),
        now,
    );
    let mut exec1 = AccountExecutor::new(
        AccountExecutionContext::new("ACC1", TradingMode::Paper, &paper1, now).unwrap(),
        &cfg,
    )
    .unwrap();
    recover_on_start(&mut exec1, &mut ledger, &cfg);
    let mut exec2 = AccountExecutor::new(
        AccountExecutionContext::new("ACC2", TradingMode::Paper, &paper2, now).unwrap(),
        &cfg,
    )
    .unwrap();
    recover_on_start(&mut exec2, &mut ledger, &cfg);

    let provider = MutableStateProvider::new(base_portfolio(), fresh_market("1500"));

    // Submit ACC1 order & ACC2 order -> BOTH persisted at RiskCheck in SQLite BEFORE dispatch!
    let req1 = base_equity_req(10, "1480");
    let id1 = req1.internal_id;
    exec1
        .submit(
            &mut ledger,
            ExecutionCommand::Place(Box::new(req1)),
            &provider,
            &cfg,
            now_mono,
        )
        .unwrap();

    let mut req2 = base_equity_req(5, "1480");
    req2.account_id = "ACC2".into();
    let id2 = req2.internal_id;
    exec2
        .submit(
            &mut ledger,
            ExecutionCommand::Place(Box::new(req2)),
            &provider,
            &cfg,
            now_mono,
        )
        .unwrap();

    // Queued orders ALREADY have persisted RiskCheck rows + RiskDecisionRecord in SQLite!
    assert_eq!(
        ledger.find_by_internal_id(id1).unwrap().unwrap().state,
        OrderState::RiskCheck
    );
    let rd_count: i64 = ledger
        .connection()
        .query_row("SELECT COUNT(*) FROM risk_decisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rd_count, 2);

    // Dispatching ACC2 NEVER touches or loses ACC1's queued order!
    let ev2 = exec2
        .dispatch_ready(&mut ledger, &provider, &cfg, now, now_mono)
        .events;
    assert!(
        matches!(&ev2[0], ExecutionEvent::Acknowledged { internal_id, .. } if *internal_id == id2)
    );
    assert_eq!(exec1.queue_stats(now_mono).total_queued(), 1);

    // #7 / P0-F: Halt ACC1 directly in SQLite while caller's provider still claims is_halted = false!
    ledger
        .set_account_halted("ACC1", true, Some("Manual halt"), now)
        .unwrap();
    let ev1 = exec1
        .dispatch_ready(&mut ledger, &provider, &cfg, now, now_mono)
        .events;
    assert!(matches!(
        &ev1[0],
        ExecutionEvent::DroppedAtDequeue {
            internal_id,
            reason: DequeueDropReason::AccountHalted,
            ..
        } if *internal_id == id1
    ));
    // Persisted row transitioned cleanly to Blocked (zero missing records)!
    assert_eq!(
        ledger.find_by_internal_id(id1).unwrap().unwrap().state,
        OrderState::Blocked
    );
    assert!(paper1.fetch_orders().unwrap().items.is_empty());

    // Resume ACC1, test P0-F manual Limit order turning Stale before dequeue without confirm_stale_manual_limit!
    ledger
        .set_account_halted("ACC1", false, Some("Resume"), now)
        .unwrap();
    let req_stale_lim = base_equity_req(10, "1485"); // manual Limit approved on Fresh tick, confirm_stale_manual_limit=false
    let id_stale = req_stale_lim.internal_id;
    exec1
        .submit(
            &mut ledger,
            ExecutionCommand::Place(Box::new(req_stale_lim)),
            &provider,
            &cfg,
            now_mono,
        )
        .unwrap();
    // Feed turns Stale before dispatch!
    provider.set_default_market(RiskMarketSnapshot {
        last_price: Some(price("1500")),
        tick_freshness: TickFreshness::Stale,
    });
    let ev_stale = exec1
        .dispatch_ready(&mut ledger, &provider, &cfg, now, now_mono)
        .events;
    assert!(matches!(
        &ev_stale[0],
        ExecutionEvent::DroppedAtDequeue {
            internal_id,
            reason: DequeueDropReason::StalePrice { .. },
            ..
        } if *internal_id == id_stale
    ));
}

#[test]
fn confirm_warning_draft_no_unique_conflict_and_chronological_order_events() {
    let mut ledger = open_test_ledger_with_account("ACC1");
    let now = sample_utc();
    let now_mono = Instant::now();
    let cfg = default_config();
    let paper = PaperBrokerAdapter::new(
        PaperEngineConfig::with_capital("ACC1", money("1000000")),
        now,
    );
    paper.on_market_tick(Exchange::NSE, "INFY", make_tick(408065, "1500", now));
    let mut exec = AccountExecutor::new(
        AccountExecutionContext::new("ACC1", TradingMode::Paper, &paper, now).unwrap(),
        &cfg,
    )
    .unwrap();
    recover_on_start(&mut exec, &mut ledger, &cfg);
    let provider = MutableStateProvider::new(base_portfolio(), fresh_market("1500"));

    // Limit price 1400 on LTP 1500 (> 3% band) with explicit request_id -> triggers WARN (Draft)!
    let mut warn_req = base_equity_req(10, "1400");
    warn_req.request_id = Some("cli-req-idempotent-42".into());
    let rec = exec
        .submit(
            &mut ledger,
            ExecutionCommand::Place(Box::new(warn_req)),
            &provider,
            &cfg,
            now_mono,
        )
        .unwrap();
    let (draft_id, original_tag) = match rec {
        SubmissionReceipt::WarnRequiresConfirm {
            internal_id, order, ..
        } => {
            assert_eq!(order.state, OrderState::Draft);
            assert_eq!(order.request_id.as_deref(), Some("cli-req-idempotent-42"));
            (internal_id, order.client_tag.clone())
        }
        other => panic!("expected WarnRequiresConfirm, got {other:?}"),
    };

    // P1-A / #10: Confirm saved Draft via ExecutionCommand::ConfirmWarningDraft -> ZERO UNIQUE error!
    let confirm_rec = exec
        .submit(
            &mut ledger,
            ExecutionCommand::ConfirmWarningDraft {
                internal_id: draft_id,
                overrides: RiskOverrides {
                    confirm_limit_band: true,
                    override_note: Some("Verified limit band".into()),
                    ..RiskOverrides::default()
                },
                now_utc: now + Duration::seconds(1),
            },
            &provider,
            &cfg,
            now_mono + StdDuration::from_millis(200),
        )
        .unwrap();
    match confirm_rec {
        SubmissionReceipt::Queued {
            internal_id, order, ..
        } => {
            assert_eq!(internal_id, draft_id);
            assert_eq!(order.client_tag, original_tag);
            assert_eq!(order.request_id.as_deref(), Some("cli-req-idempotent-42"));
            assert_eq!(order.state, OrderState::RiskCheck);
        }
        other => panic!("expected Queued after ConfirmWarningDraft, got {other:?}"),
    }

    let evs = exec
        .dispatch_ready(
            &mut ledger,
            &provider,
            &cfg,
            now + Duration::seconds(1),
            now_mono + StdDuration::from_millis(200),
        )
        .events;
    assert!(
        matches!(&evs[0], ExecutionEvent::Acknowledged { internal_id, .. } if *internal_id == draft_id)
    );

    // P1-B: Verify order_events are recorded strictly in chronological order (NO inverted Draft after RiskCheck)!
    let mut stmt = ledger
        .connection()
        .prepare(
            "SELECT from_state, to_state, event_label FROM order_events WHERE internal_id = ?1 ORDER BY event_id ASC",
        )
        .unwrap();
    let rows: Vec<(Option<String>, String, String)> = stmt
        .query_map([draft_id.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        rows,
        vec![
            (None, "Draft".into(), "DraftWarnConfirm".into()),
            (
                Some("Draft".into()),
                "RiskCheck".into(),
                "ConfirmDraftRiskCheck".into()
            ),
            (
                Some("RiskCheck".into()),
                "Submitting".into(),
                "Submitting".into()
            ),
            (
                Some("Submitting".into()),
                "Acknowledged".into(),
                "BrokerAcknowledged".into()
            ),
        ]
    );
}
